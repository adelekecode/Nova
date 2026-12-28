//! Databases that earlier versions made, which every later version has to open and answer for as they did.
//!
//! `tests/databases/<version>` at the root of the repository has the data directory that a version left, and
//! `expected.json` with what it answered. RFC 0023 explains why. `make_a_test_database` makes such a directory, and
//! only runs when asked to.

mod support;

use std::{
    env,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nova_protocol::parse_rollup_list;
use serde_json::{Value, json};
use support::{ServerProcess, ready_address};
use tempfile::tempdir;

const PATIENCE: Duration = Duration::from_secs(60);

/// Where most points are, on the minute, in November 2023. No limit in the database hides them before 2123.
const T0: i64 = 1_700_000_040_000;
const STEP: i64 = 10_000;
/// In 2191. Series whose old points a limit hides keep one point this late, so that they are always listed.
const FUTURE: i64 = 7_000_000_000_000;
/// Every question covers this time and no more.
const START: i64 = -8_000_000_000_000;
const END: i64 = 8_000_000_000_000;
/// Where the test writes, after every time that a question covers, so that no expected answer changes.
const LATER: i64 = 8_100_000_000_000;
/// After every point that the test of a full disk writes.
const END_OF_WRITES: i64 = LATER + 1_000_000_000;

const CPU_A: &str = r#"cpu{host="a"}"#;
const CPU_BC: &str = r#"cpu{host="b c"}"#;
const POWER: &str = r#"power{site="a"}"#;
const COUNTER: &str = r#"requests_total{job="api"}"#;
const CELLAR: &str = r#"temp{room="cellar"}"#;
const ODD_VALUES: &str = "odd.values";
const ODD_METRIC: &str = "app-1_up:total.v2";
const HALL_TEMP: &str = r#"hall.temp{sensor="1"}"#;
const HALL_HUMIDITY: &str = "hall.humidity";
const DOOR: &str = "door.opened";
const LOG_ONLY: &str = r#"log.only{"zone name"="eu west"}"#;
/// A rule from one series into another, as `TS.CREATERULE` makes it, with all points of the source in the first
/// segment.
const WIND: &str = "wind.speed";
const WIND_AVG: &str = "wind.speed.avg";
const REQUESTS: [&str; 6] = [
    r#"requests{"http route"="/cart",service.name="shop",method="GET"}"#,
    r#"requests{"http route"="/cart",service.name="shop",method="POST"}"#,
    r#"requests{"http route"="/old/checkout",service.name="shop",method="GET"}"#,
    r#"requests{"http route"="/a b\tc\nd\re\"f\\g",service.name="é🚀東京مرحبا",method="GET"}"#,
    r#"requests{"http route"="/x",service.name="a=b,c{d}e",method="\u{2028}\u{85}\u{1b}"}"#,
    r#"requests{"é"="1","multi\nline"="2","with \"quote\""="3","a=b"="4",_private="5","http route"="/names",service.name="shop",method="PUT"}"#,
];
const ROLLUP_VALUES: [&str; 4] = [
    r#"power:1m:min{site="a"}"#,
    r#"power:1m:max{site="a"}"#,
    r#"power:1m:sum{site="a"}"#,
    r#"power:1m:count{site="a"}"#,
];

/// Files that a stopped server leaves which aren't part of the database: the lock, which every start creates again,
/// and the space that is kept for a full disk.
const NOT_COPIED: [&str; 3] = ["nova.lock", "RESERVE", "RESERVE.tmp"];

/// A connection that uses Nova's own protocol.
struct Client(BufReader<TcpStream>);

impl Client {
    fn open(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        Self(BufReader::new(stream))
    }

    /// Returns the answer exactly, without the end of its line.
    fn send(&mut self, command: &str) -> String {
        self.0
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())
            .unwrap();
        let mut answer = String::new();
        self.0.read_line(&mut answer).unwrap();
        assert!(answer.ends_with('\n'), "no answer to {command}");
        answer.pop();
        answer
    }
}

/// A connection that uses the protocol of Redis.
struct Redis(BufReader<TcpStream>);

impl Redis {
    fn open(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        Self(BufReader::new(stream))
    }

    /// Sends a command as clients of Redis do, and returns the whole answer as it arrived.
    fn send(&mut self, words: &[&str]) -> String {
        let mut request = format!("*{}\r\n", words.len());
        for word in words {
            write!(request, "${}\r\n{word}\r\n", word.len()).unwrap();
        }
        self.0.get_mut().write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        self.read_reply(&mut answer);
        String::from_utf8(answer).unwrap()
    }

    fn read_reply(&mut self, answer: &mut Vec<u8>) {
        let start = answer.len();
        self.0.read_until(b'\n', answer).unwrap();
        let line = String::from_utf8(answer[start..].to_vec()).unwrap();
        let count = || line[1..].trim_end().parse::<i64>().unwrap();
        match line.chars().next().expect("an answer") {
            // A string can have line breaks, so its length counts.
            '$' | '=' | '!' => {
                if let Ok(length) = usize::try_from(count()) {
                    let mut bytes = vec![0; length + 2];
                    self.0.read_exact(&mut bytes).unwrap();
                    answer.extend_from_slice(&bytes);
                }
            }
            '*' | '~' | '>' => {
                for _ in 0..count() {
                    self.read_reply(answer);
                }
            }
            '%' | '|' => {
                for _ in 0..2 * count() {
                    self.read_reply(answer);
                }
            }
            _ => {}
        }
    }
}

/// A connection for each protocol.
struct Session {
    nova: Client,
    redis: Redis,
}

impl Session {
    fn open(address: SocketAddr) -> Self {
        Self {
            nova: Client::open(address),
            redis: Redis::open(address),
        }
    }

    /// Sends a command of `expected.json`: text for Nova's own protocol, or a list of words for that of Redis.
    fn ask(&mut self, command: &Value) -> String {
        match command {
            Value::String(text) => self.nova.send(text),
            Value::Array(words) => {
                let words: Vec<_> = words
                    .iter()
                    .map(|word| word.as_str().expect("a word is text"))
                    .collect();
                self.redis.send(&words)
            }
            _ => {
                panic!("a command is text, or a list of words for the protocol of Redis: {command}")
            }
        }
    }
}

fn repository() -> PathBuf {
    fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap()
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "waited too long for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Copies a data directory without what isn't part of the database.
fn copy_database(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| NOT_COPIED.contains(&name)) {
            continue;
        }
        copy_tree(&entry.path(), &to.join(name));
    }
}

fn copy_tree(from: &Path, to: &Path) {
    if from.is_dir() {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        }
    } else {
        fs::copy(from, to).unwrap();
    }
}

/// A series with 12,288 bytes of names and labels, the most that a client may write, with a name of a label in quotes
/// and every kind of escape.
fn long_series() -> String {
    let odd = r#""http route"="a\nb\r\t\"\\\u{1b}\u{85}\u{2028}é""#;
    let odd_bytes = "http route".len() + "a\nb\r\t\"\\\u{1b}\u{85}\u{2028}é".len() + 2;
    let fill = 12_288 - "long".len() - odd_bytes - "v.1".len() - 2;
    format!("long{{{odd},v.1=\"{}\"}}", "x".repeat(fill))
}

/// Every series that the database has, as a client writes it.
fn all_series() -> Vec<String> {
    let mut series = [
        CPU_A,
        CPU_BC,
        POWER,
        COUNTER,
        CELLAR,
        ODD_VALUES,
        ODD_METRIC,
        HALL_TEMP,
        HALL_HUMIDITY,
        DOOR,
        LOG_ONLY,
        WIND,
        WIND_AVG,
    ]
    .into_iter()
    .chain(REQUESTS)
    .chain(ROLLUP_VALUES)
    .map(str::to_owned)
    .collect::<Vec<_>>();
    series.push(long_series());
    series
}

/// Whether an answer is the expected one. How far a rollup is depends on the clock and on when it last looked at the
/// segments, so only what defines it has to be the same.
fn is_same(expected: &str, found: &str) -> bool {
    if expected.starts_with("ROLLUPS ") {
        let definitions = |answer: &str| {
            parse_rollup_list(answer).ok().map(|rollups| {
                rollups
                    .into_iter()
                    .map(|rollup| (rollup.name, rollup.definition))
                    .collect::<Vec<_>>()
            })
        };
        let expected = definitions(expected);
        return expected.is_some() && expected == definitions(found);
    }
    expected == found
}

// The test that every release's database passes.

#[test]
fn every_earlier_database_opens_with_the_same_answers() {
    let databases = repository().join("tests/databases");
    let entries =
        fs::read_dir(&databases).unwrap_or_else(|error| panic!("{}: {error}", databases.display()));
    let mut versions: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    assert!(
        !versions.is_empty(),
        "{} has no databases",
        databases.display()
    );
    for version in versions {
        check_database(&version);
    }
}

fn check_database(version: &Path) {
    let name = version.file_name().unwrap().to_string_lossy().into_owned();
    let expected = read_expected(version, &name);
    let places = tempdir().unwrap();
    let data = places.path().join("data");
    copy_database(&version.join("data"), &data);

    let (mut server, mut session) = serve(&data);
    compare(&mut session, &expected, &format!("{name} as it was made"));
    let written = write_new_points(&mut session.nova, &expected);
    let all: Vec<_> = expected.iter().cloned().chain(written).collect();
    compare(&mut session, &all, &format!("{name} after new points"));
    drop(session);
    server.kill();

    let (mut server, mut session) = serve(&data);
    compare(&mut session, &all, &format!("{name} after a restart"));
    drop(session);
    server.kill();

    migrate(&data);
    let (_server, mut session) = serve(&data);
    compare(&mut session, &all, &format!("{name} after migrate"));
}

/// Brings every file of the copy to the newest format, with the same settings as the server.
fn migrate(data: &Path) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nova-server"));
    command
        .args([
            "--min-free-disk-bytes",
            "0",
            "migrate",
            "--apply",
            "--data-dir",
        ])
        .arg(data);
    for (name, _) in env::vars_os() {
        if name.to_str().is_none_or(|name| name.starts_with("NOVA_")) {
            command.env_remove(name);
        }
    }
    let output = command.output().unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(printed.contains("newest format"), "{printed}");
}

// An upgrade on a full disk.

/// What is left on the disk as today's build first opens an earlier database: nothing, a block, and more each time, up
/// to more than the first new files need. So the disk fills at a different moment of the start.
const FREE_BYTES: [u64; 7] = [0, 4 << 10, 12 << 10, 16 << 10, 64 << 10, 256 << 10, 1 << 20];
/// The space that a server keeps for a full disk, as on a disk of 160 MiB. Only its size counts.
const RESERVE_BYTES: usize = 8 << 20;
/// Writes are refused below this many free bytes in the case that tests the limit, before the disk is really full.
const MIN_FREE_BYTES: u64 = 32 << 20;
/// While writes are refused, the server looks at the free space every second (RFC 0012).
const LOOKS_AGAIN: Duration = Duration::from_secs(1);
const BATCH_POINTS: u64 = 500;

/// What happens after today's build has run on the full disk.
#[derive(Clone, Copy, Debug)]
enum Then<'a> {
    /// Room comes back while it runs.
    RoomComesBack,
    /// It is stopped while the disk is full, and the build that made the database, the `nova-server` given, opens it
    /// again once there is room. Then today's build opens what that one left.
    GoingBack(&'a Path),
}

/// A moment of the start, or of the writes after it, at which the disk can be full. The log names the file that didn't
/// fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Moment {
    /// A new log, at the start or when the log is replaced.
    NewLog,
    /// Moving points from memory to disk.
    Checkpoint,
    /// A segment that merges others, at the start or later.
    NewSegment,
    /// The manifest that lists a new segment.
    Manifest,
    /// The state of replication.
    Replication,
}

const MOMENTS: [Moment; 5] = [
    Moment::NewLog,
    Moment::Checkpoint,
    Moment::NewSegment,
    Moment::Manifest,
    Moment::Replication,
];

impl Moment {
    /// The moment of a line of the server's log, if it says that something didn't fit.
    fn of(line: &str) -> Option<Self> {
        if !line.contains("No space left on device") {
            return None;
        }
        Some(if line.contains("REPLICATION") {
            Self::Replication
        } else if line.contains("failed to move points from memory to disk") {
            Self::Checkpoint
        } else if line.contains("MANIFEST") {
            Self::Manifest
        } else if line.contains(".seg") || line.contains(".index") {
            Self::NewSegment
        } else if line.contains("new log") || line.contains("WAL") {
            Self::NewLog
        } else {
            panic!("a full disk at an unknown moment: {line}")
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct Case<'a> {
    free: u64,
    /// Writes are refused below this many free bytes, and otherwise only when they fail.
    min_free: u64,
    /// Whether the directory has the space that an earlier start kept. Without it, the disk was full already before
    /// the upgrade.
    reserve: bool,
    replication: bool,
    /// Segments of one point, so that points move to disk while it fills.
    small_segments: bool,
    then: Then<'a>,
}

/// `NOVA_TEST_DISK` is a directory on a disk of its own that this test may fill, such as a RAM disk of 1 GiB. With
/// `NOVA_OLDER_SERVER`, the `nova-server` of the build that made the newest database here, that build opens each
/// directory again too.
#[test]
fn an_upgrade_on_a_full_disk_loses_nothing_and_goes_on_by_itself() {
    let Some(disk) = env::var_os("NOVA_TEST_DISK") else {
        println!("skipped, since NOVA_TEST_DISK isn't set");
        return;
    };
    let disk = Path::new(&disk);
    let older = env::var_os("NOVA_OLDER_SERVER").map(PathBuf::from);
    if older.is_none() {
        println!("the older build doesn't open the directories, since NOVA_OLDER_SERVER isn't set");
    }
    let databases = repository().join("tests/databases");
    let mut versions: Vec<_> = fs::read_dir(&databases)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    let version = versions.pop().expect("a database");
    let name = version.file_name().unwrap().to_string_lossy().into_owned();
    let expected = read_expected(&version, &name);
    println!(
        "{name} has {}RESERVE",
        if version.join("data/RESERVE").exists() {
            ""
        } else {
            "no "
        }
    );
    let mut cases = Vec::new();
    let plain = Case {
        free: 0,
        min_free: 0,
        reserve: false,
        replication: false,
        small_segments: false,
        then: Then::RoomComesBack,
    };
    for reserve in [false, true] {
        for free in FREE_BYTES {
            let case = Case {
                free,
                reserve,
                ..plain
            };
            cases.push(case);
            if let Some(older) = &older {
                cases.push(Case {
                    then: Then::GoingBack(older),
                    ..case
                });
            }
        }
    }
    for free in [0, 8 << 10, 64 << 10] {
        cases.push(Case {
            free,
            replication: true,
            ..plain
        });
    }
    cases.push(Case {
        replication: true,
        reserve: true,
        ..plain
    });
    cases.push(Case {
        free: 16 << 10,
        small_segments: true,
        ..plain
    });
    cases.push(Case {
        free: MIN_FREE_BYTES / 4,
        min_free: MIN_FREE_BYTES,
        ..plain
    });
    let mut hit = Vec::new();
    for case in cases {
        hit.extend(upgrade_on_full_disk(disk, &version, &expected, case));
    }
    let missed: Vec<_> = MOMENTS
        .into_iter()
        .filter(|moment| !hit.contains(moment))
        .collect();
    assert!(
        missed.is_empty(),
        "the disk was never full at these moments: {missed:?}"
    );
}

/// Starts today's build on a copy of an earlier database on a nearly full disk, and writes until that is refused.
/// Returns the moments at which the disk was full.
fn upgrade_on_full_disk(
    disk: &Path,
    version: &Path,
    expected: &[(Value, String)],
    case: Case,
) -> Vec<Moment> {
    let name = format!("{case:?}");
    let place = tempfile::tempdir_in(disk).unwrap();
    let data = place.path().join("data");
    copy_database(&version.join("data"), &data);
    // The build that made it left its lock, which no build deletes. A full disk may not have room for a new one.
    File::create(data.join("nova.lock")).unwrap();
    if case.reserve {
        fs::write(data.join("RESERVE"), vec![0x5a; RESERVE_BYTES]).unwrap();
    }
    let settings = place.path().join("nova.toml");
    let mut written = format!("replication = {}\n", case.replication);
    if case.small_segments {
        written.push_str("max_segment_points = 1\n");
    }
    fs::write(&settings, written).unwrap();
    let filler = place.path().join("filler");
    leave_free(&filler, case.free);
    let min_free = case.min_free.to_string();
    let arguments = [
        "--min-free-disk-bytes",
        min_free.as_str(),
        "--config",
        settings.to_str().unwrap(),
    ];

    let mut server = ServerProcess::spawn_with(&data, &arguments);
    let (waits, start) = server
        .read_until(&[READY, WAITS])
        .unwrap_or_else(|output| panic!("{name}: today's build didn't start:\n{output}"));
    if waits == 1 {
        return wait_for_room(&name, server, start, &data, &arguments, &filler, expected);
    }
    let mut session = Session::open(ready_address(&start));
    compare(&mut session, expected, &format!("{name}: as it was made"));
    // One point at a time, each of which is moved to disk at once, so that a checkpoint finds the disk full before the
    // log does: a segment needs files of its own, and a point in the log only a few bytes.
    let batch = if case.small_segments { 1 } else { BATCH_POINTS };
    let mut confirmed = write_until_refused(&mut session.nova, batch);
    let full = listing(&data);
    let log = match case.then {
        Then::RoomComesBack => {
            fs::remove_file(&filler).unwrap();
            let room = Instant::now();
            loop {
                let answer = session
                    .nova
                    .send(&format!("WRITE {CPU_A} {} 1", after_answers(confirmed)));
                if answer == "OK" {
                    break;
                }
                assert!(answer.starts_with("ERR DISK_FULL "), "{name}: {answer}");
                assert!(
                    room.elapsed() < PATIENCE,
                    "{name}: writes didn't go on: {answer}"
                );
                thread::sleep(Duration::from_millis(20));
            }
            let waited = room.elapsed();
            assert!(
                waited < 3 * LOOKS_AGAIN,
                "{name}: writes went on only after {waited:?}"
            );
            println!("{name}: writes went on {waited:?} after there was room");
            confirmed += 1;
            check_points(
                &mut session,
                expected,
                confirmed,
                &format!("{name}: once there was room"),
            );
            drop(session);
            server.kill();
            let (_, rest) = server.wait_for_exit();
            let mut server = ServerProcess::spawn_with(&data, &arguments);
            let mut session = Session::open(server.wait_until_ready());
            check_points(
                &mut session,
                expected,
                confirmed,
                &format!("{name}: after a restart"),
            );
            rest
        }
        Then::GoingBack(older) => {
            drop(session);
            server.kill();
            let (_, rest) = server.wait_for_exit();
            fs::remove_file(&filler).unwrap();
            go_back(older, &data, &arguments, expected, confirmed, &name);
            rest
        }
    };
    let moments = moments_in(&format!("{start}{log}"));
    println!("{name}: {confirmed} points confirmed, full at {moments:?}, with the files {full}");
    moments
}

/// What the server writes once it is ready.
const READY: &str = "Nova is ready";
/// What it writes once a start waits for room on the disk.
const WAITS: &str = "the disk is full, so the start waits";

/// A start that waits for room on the disk ends at once when it is asked to, and goes on by itself once there is room,
/// without anything lost. Returns the moments at which the disk was full.
fn wait_for_room(
    name: &str,
    mut server: ServerProcess,
    mut log: String,
    data: &Path,
    arguments: &[&str],
    filler: &Path,
    expected: &[(Value, String)],
) -> Vec<Moment> {
    let stopping = Instant::now();
    server.signal("-TERM");
    let (stopped, rest) = server.wait_for_exit();
    let waited = stopping.elapsed();
    assert!(stopped.success(), "{name}: {stopped}\n{log}{rest}");
    assert!(
        waited < LOOKS_AGAIN,
        "{name}: it stopped only after {waited:?}"
    );
    log.push_str(&rest);
    let mut server = ServerProcess::spawn_with(data, arguments);
    let (waits, again) = server
        .read_until(&[READY, WAITS])
        .unwrap_or_else(|output| panic!("{name}: today's build didn't start again:\n{output}"));
    assert_eq!(waits, 1, "{name}: it didn't wait again:\n{again}");
    log.push_str(&again);

    fs::remove_file(filler).unwrap();
    let room = Instant::now();
    let (_, ready) = server
        .read_until(&[READY])
        .unwrap_or_else(|output| panic!("{name}: it didn't go on:\n{log}{output}"));
    let waited = room.elapsed();
    assert!(
        waited < 3 * LOOKS_AGAIN,
        "{name}: it went on only after {waited:?}"
    );
    log.push_str(&ready);
    let mut session = Session::open(ready_address(&ready));
    compare(
        &mut session,
        expected,
        &format!("{name}: once there was room"),
    );
    let answer = session.nova.send(&format!("WRITE {CPU_A} {LATER} 1"));
    assert_eq!(answer, "OK", "{name}");
    check_points(
        &mut session,
        expected,
        1,
        &format!("{name}: once there was room"),
    );
    drop(session);
    server.kill();
    let (_, rest) = server.wait_for_exit();
    log.push_str(&rest);
    let moments = moments_in(&log);
    println!(
        "{name}: the start waited for room, and went on {waited:?} after there was, full at {moments:?}"
    );
    moments
}

fn moments_in(log: &str) -> Vec<Moment> {
    let mut moments: Vec<_> = log.lines().filter_map(Moment::of).collect();
    moments.sort();
    moments.dedup();
    moments
}

/// Opens a database with the older build, which made it, once today's build has run, and then with today's again.
fn go_back(
    older: &Path,
    data: &Path,
    arguments: &[&str],
    expected: &[(Value, String)],
    confirmed: u64,
    name: &str,
) {
    let needs = data.join("NEEDS").exists();
    let new_files: Vec<_> = ["TIMES", "WAITING"]
        .into_iter()
        .filter(|file| data.join(file).exists())
        .collect();
    println!("{name}: NEEDS {needs}, files that the older build doesn't know: {new_files:?}");
    let mut server = ServerProcess::spawn_program(older, data, &["--min-free-disk-bytes", "0"]);
    match server.ready_or_output() {
        Ok((address, _)) => {
            assert!(
                !needs,
                "{name}: the older build started, though NEEDS was written"
            );
            let mut session = Session::open(address);
            let answers = as_the_older_build_answers(expected);
            check_points(
                &mut session,
                &answers,
                confirmed,
                &format!("{name}: in the older build"),
            );
        }
        Err(output) => assert!(
            needs && output.contains("this database needs Nova"),
            "{name}: the older build didn't start, with NEEDS {needs}:\n{output}"
        ),
    }
    server.kill();
    let mut server = ServerProcess::spawn_with(data, arguments);
    let mut session = Session::open(server.wait_until_ready());
    check_points(
        &mut session,
        expected,
        confirmed,
        &format!("{name}: in today's build again"),
    );
}

/// The build of 24 December already showed the newest period of a series of a rule to `TS.RANGE` and `TS.MGET`, which
/// Redis and later builds only show with `LATEST`. So it answers those as they are expected with `LATEST`: the answers
/// without it were changed on purpose in 1c003e13.
fn as_the_older_build_answers(expected: &[(Value, String)]) -> Vec<(Value, String)> {
    expected
        .iter()
        .map(|(command, answer)| {
            let with_latest = words_of(command)
                .filter(|words| ["TS.RANGE", "TS.MGET"].contains(&words[0].as_str()))
                .and_then(|words| {
                    expected.iter().find_map(|(other, answer)| {
                        let mut other = words_of(other)?;
                        let latest = other.iter().position(|word| word == "LATEST")?;
                        other.remove(latest);
                        (other == words).then(|| answer.clone())
                    })
                });
            (
                command.clone(),
                with_latest.unwrap_or_else(|| answer.clone()),
            )
        })
        .collect()
}

fn words_of(command: &Value) -> Option<Vec<String>> {
    let words = command
        .as_array()?
        .iter()
        .map(|word| word.as_str().map(str::to_owned));
    words.collect()
}

/// Fills the disk of `filler` with it until `free` bytes are left, or a little more, to the next whole block.
#[expect(
    clippy::disallowed_methods,
    reason = "it fills a real disk, which only the system can say is full"
)]
fn leave_free(filler: &Path, free: u64) {
    let mut file = File::create(filler).unwrap();
    for size in [1 << 20, 4096, 1] {
        let chunk = vec![0xa5; size];
        loop {
            match file.write_all(&chunk).and_then(|()| file.sync_data()) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::StorageFull => break,
                Err(error) => panic!("{error}"),
            }
        }
    }
    drop(file);
    let file = OpenOptions::new().write(true).open(filler).unwrap();
    let length = file.metadata().unwrap().len();
    file.set_len(length.saturating_sub(free)).unwrap();
    file.sync_all().unwrap();
}

/// Writes points after every expected answer to a series that has some, until a write is refused because the disk is
/// full. Returns how many were confirmed.
fn write_until_refused(nova: &mut Client, batch: u64) -> u64 {
    let mut confirmed = 0;
    loop {
        let mut command = "BATCH".to_owned();
        for point in confirmed..confirmed + batch {
            write!(command, " {CPU_A} {} 1", after_answers(point)).unwrap();
        }
        let answer = nova.send(&command);
        if answer != "OK" {
            assert!(answer.starts_with("ERR DISK_FULL "), "{answer}");
            return confirmed;
        }
        confirmed += batch;
        // More than the disk has room for.
        assert!(confirmed < 4_000_000, "writes were never refused");
    }
}

/// Checks that every answer is as expected, and that the points written after them are all there.
fn check_points(session: &mut Session, expected: &[(Value, String)], confirmed: u64, when: &str) {
    compare(session, expected, when);
    let answer = session
        .nova
        .send(&format!("QUERY cpu {LATER} {END_OF_WRITES} COUNT COMBINED"));
    let found = if answer.starts_with("SERIES 0") {
        0
    } else {
        answer.rsplit(' ').next().unwrap().parse().unwrap()
    };
    assert_eq!(found, confirmed, "{when}: {answer}");
}

/// The time of the point at `index` of those that the test of a full disk writes.
fn after_answers(index: u64) -> i64 {
    LATER + i64::try_from(index).unwrap()
}

/// The names and sizes of the files in a directory and the one below it.
fn listing(directory: &Path) -> String {
    let mut found = Vec::new();
    for place in [directory.to_owned(), directory.join("segments")] {
        let Ok(entries) = fs::read_dir(&place) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_file() {
                found.push(format!(
                    "{} {}",
                    entry.file_name().to_string_lossy(),
                    metadata.len()
                ));
            }
        }
    }
    found.sort();
    found.join(", ")
}

fn read_expected(version: &Path, name: &str) -> Vec<(Value, String)> {
    let path = version.join("expected.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}. Make the database with NOVA_MAKE_TEST_DATABASE=tests/databases/{name} cargo test -p \
             nova-server --test databases -- --ignored make_a_test_database",
            path.display()
        )
    });
    let entries: Vec<Value> = serde_json::from_str(&text).unwrap();
    entries
        .into_iter()
        .map(|mut entry| {
            let command = entry["command"].take();
            assert!(!command.is_null(), "an entry without a command: {entry}");
            let answer = entry["answer"].as_str().expect("an answer is text");
            (command, answer.to_owned())
        })
        .collect()
}

fn serve(data: &Path) -> (ServerProcess, Session) {
    let mut server = ServerProcess::spawn_with(data, &["--min-free-disk-bytes", "0"]);
    let session = Session::open(server.wait_until_ready());
    (server, session)
}

/// Asks every question until all answers are as expected. After a start, the values of a rollup are hidden for a
/// moment, until it has looked at the segments again.
fn compare(session: &mut Session, expected: &[(Value, String)], when: &str) {
    let started = Instant::now();
    loop {
        let wrong: Vec<_> = expected
            .iter()
            .filter_map(|(command, answer)| {
                let found = session.ask(command);
                (!is_same(answer, &found)).then_some((command, answer, found))
            })
            .collect();
        let Some((command, answer, found)) = wrong.first() else {
            return;
        };
        assert!(
            started.elapsed() < PATIENCE,
            "{when}: {} of {} answers differ. The first is for {command}\nexpected: {answer}\nfound:    {found}",
            wrong.len(),
            expected.len()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Writes to series in a segment, in a log, and with the longest name. Only to those that the database has, since a
/// new series would change lists. Returns questions about the new points, with their answers.
fn write_new_points(nova: &mut Client, expected: &[(Value, String)]) -> Vec<(Value, String)> {
    let targets = [CPU_A, REQUESTS[0], LOG_ONLY].map(str::to_owned);
    let mut questions = Vec::new();
    for (number, series) in (0..).zip(targets.into_iter().chain([long_series()])) {
        let asked = format!("RANGE {series} {START} {END}");
        let has_points = expected.iter().any(|(command, answer)| {
            command.as_str() == Some(asked.as_str()) && !answer.starts_with("POINTS 0")
        });
        if !has_points {
            continue;
        }
        let first = LATER + number * 1_000;
        let second = first + 500;
        let command = format!("BATCH {series} {first} 1.5 {series} {second} 2.25");
        assert_eq!(nova.send(&command), "OK", "{command}");
        questions.push((
            Value::String(format!("RANGE {series} {LATER} {}", LATER + 1_000_000)),
            format!("POINTS 2 {first} 1.5;{second} 2.25"),
        ));
    }
    assert!(
        !questions.is_empty(),
        "the database has none of the series that are written to"
    );
    questions
}

// Making a database. Answers must not depend on when they are given: values are whole numbers or halves and quarters,
// so that sums don't change in their last digits when points move to disk, and every series keeps points that no limit
// hides before 2123, so that lists don't change when hidden points are removed.

#[test]
#[ignore = "only makes a database when NOVA_MAKE_TEST_DATABASE names its directory"]
fn make_a_test_database() {
    let Some(target) = env::var_os("NOVA_MAKE_TEST_DATABASE") else {
        return;
    };
    // Relative to the repository, not to the directory of this crate where tests run.
    let target = repository().join(target);
    for made in ["data", "expected.json", "made-by.txt"] {
        let path = target.join(made);
        assert!(
            !path.exists(),
            "{} exists already, and the database of a release never changes",
            path.display()
        );
    }
    let places = tempdir().unwrap();
    let (data, backups) = (places.path().join("data"), places.path().join("backups"));
    fs::create_dir(&backups).unwrap();
    // Backups move every point to disk, which makes segments with exactly the points before them. Points never move
    // to disk because of their age, so the last ones stay in the logs.
    let arguments = [
        "--backup-dir",
        backups.to_str().unwrap(),
        "--min-free-disk-bytes",
        "0",
        "--max-segment-age-ms",
        "0",
    ];
    let mut server = ServerProcess::spawn_with(&data, &arguments);
    let mut session = Session::open(server.wait_until_ready());
    fill(&mut session, &data);
    let answers: Vec<_> = questions()
        .into_iter()
        .map(|command| {
            let answer = session.ask(&command);
            let is_refused = answer.starts_with("ERR ") || answer.starts_with('-');
            assert!(!is_refused, "{command}: {answer}");
            json!({ "command": command, "answer": answer })
        })
        .collect();
    let info = session.nova.send("INFO");
    let made_by = ["version", "git", "profile"].map(|name| field(&info, name));
    drop(session);
    stop_cleanly(&mut server);

    copy_database(&data, &target.join("data"));
    let mut expected = serde_json::to_string_pretty(&answers).unwrap();
    expected.push('\n');
    fs::write(target.join("expected.json"), expected).unwrap();
    fs::write(target.join("made-by.txt"), made_by.join("\n") + "\n").unwrap();
    println!("made {} with {} answers", target.display(), answers.len());
    show_files(&target.join("data"), &target.join("data"));
}

/// Stops the server as an operator would, so that it finishes what it was doing.
#[cfg(unix)]
fn stop_cleanly(server: &mut ServerProcess) {
    server.signal("-TERM");
    let (status, output) = server.wait_for_exit();
    assert!(status.success(), "{output}");
}

#[cfg(not(unix))]
fn stop_cleanly(_server: &mut ServerProcess) {
    panic!("test databases are made on Unix, where a signal stops the server cleanly");
}

/// Prints every file, and warns of empty directories, which git doesn't keep.
fn show_files(root: &Path, directory: &Path) {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    if entries.is_empty() {
        println!(
            "warning: git won't keep the empty directory {}",
            directory.display()
        );
    }
    for path in entries {
        if path.is_dir() {
            show_files(root, &path);
        } else {
            let bytes = fs::metadata(&path).unwrap().len();
            println!(
                "  {} ({bytes} bytes)",
                path.strip_prefix(root).unwrap().display()
            );
        }
    }
}

/// Returns `name=value` from the answer to `INFO`.
fn field(info: &str, name: &str) -> String {
    let start = format!("{name}=");
    info.split(' ')
        .find(|word| word.starts_with(&start))
        .unwrap_or_else(|| panic!("no {name} in {info}"))
        .to_owned()
}

/// Writes what the database has: two segments, points that are only in the logs, limits, a rollup, deletions, series
/// that were described, and names with all kinds of characters.
fn fill(session: &mut Session, data: &Path) {
    write_first_segment(session);
    move_to_disk(&mut session.nova, "first", 1);
    write_second_segment(&mut session.nova);
    move_to_disk(&mut session.nova, "second", 2);
    wait_for_rollup(&mut session.nova);
    write_logs_only(&mut session.nova);

    let segments = field(&session.nova.send("INFO"), "segments");
    assert_eq!(
        segments, "segments=2",
        "the last points have to stay in the logs"
    );
    let has_log = fs::read_dir(data).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        path.extension().is_some_and(|extension| extension == "wal")
            && fs::metadata(&path).unwrap().len() > 0
    });
    assert!(has_log, "no log in {}", data.display());
}

/// Writes points in batches that fit into one record of the log.
fn write_points(nova: &mut Client, points: &[String]) {
    for chunk in points.chunks(50) {
        let command = format!("BATCH {}", chunk.join(" "));
        assert_eq!(nova.send(&command), "OK", "{command}");
    }
}

/// Points of a series at `T0` and every `STEP` after it.
fn series_points(
    series: &str,
    numbers: std::ops::Range<i64>,
    value: impl Fn(i64) -> String,
) -> Vec<String> {
    numbers
        .map(|number| format!("{series} {} {}", T0 + number * STEP, value(number)))
        .collect()
}

fn write_first_segment(session: &mut Session) {
    for command in [
        // Before its points, so that it has them from the start.
        "ROLLUP SET power EVERY 1m",
        "RETENTION SET cpu 100y",
        r#"RETENTION SET temp{room="cellar"} 1d"#,
        r#"RETENTION SET requests{"http route"=~"/old.*"} 1d"#,
        "RETENTION SET billing forever",
    ] {
        assert_eq!(session.nova.send(command), "OK", "{command}");
    }
    let mut points = series_points(CPU_A, 0..60, |number| format!("{}.5", number % 7));
    points.extend(series_points(CPU_BC, 0..60, |number| {
        format!("{}.25", number % 5)
    }));
    // 30 minutes, each with six points.
    points.extend(series_points(POWER, 0..180, |number| {
        (number % 13).to_string()
    }));
    points.extend(series_points(COUNTER, 0..180, |number| {
        (number * 10).to_string()
    }));
    // The limit of a day hides the first point at any time from now on. The others stay until 2191.
    points.extend(
        [T0, FUTURE, FUTURE + 60_000]
            .iter()
            .zip(["4.5", "5.5", "6.5"])
            .map(|(time, value)| format!("{CELLAR} {time} {value}")),
    );
    points.extend(
        [
            "-1000 NaN",
            "0 -0",
            "1000 inf",
            "2000 -inf",
            "3000 1e308",
            "4000 5e-324",
            "5000 -1.5",
        ]
        .map(|point| format!("{ODD_VALUES} {point}")),
    );
    points.extend([format!("{DOOR} {T0} 1"), format!("{DOOR} {} 0", T0 + STEP)]);
    // 30 minutes, each with six points, and one point after them that closes the last minute.
    points.extend(series_points(WIND, 0..181, |number| {
        format!("{}.5", number % 9)
    }));
    describe_series(&mut session.redis);
    write_points(&mut session.nova, &points);
}

/// Creates series with labels that only lists and commands of Redis know, as `TS.CREATE` does in Redis.
fn describe_series(redis: &mut Redis) {
    for words in [
        &[
            "TS.CREATE",
            HALL_TEMP,
            "RETENTION",
            "86400000",
            "LABELS",
            "room",
            "hall",
            "floor name",
            "2nd\nfloor",
            "note",
            "é\u{2028}🚀",
        ][..],
        &["TS.CREATE", HALL_HUMIDITY, "LABELS", "room", "hall"],
        &["TS.CREATE", DOOR, "LABELS", "room", "hall", "é", "ü"],
        &["TS.CREATE", WIND, "LABELS", "site", "roof"],
        &["TS.CREATE", WIND_AVG, "LABELS", "site", "roof"],
        &[
            "TS.CREATERULE",
            WIND,
            WIND_AVG,
            "AGGREGATION",
            "avg",
            "60000",
        ],
    ] {
        assert_eq!(redis.send(words), "+OK\r\n", "{words:?}");
    }
    // Its own limit of a day hides the first point.
    let (old, future) = (T0.to_string(), FUTURE.to_string());
    let words = [
        "TS.MADD",
        HALL_TEMP,
        old.as_str(),
        "20.5",
        HALL_TEMP,
        future.as_str(),
        "21.25",
    ];
    let answer = redis.send(&words);
    assert_eq!(answer, format!("*2\r\n:{T0}\r\n:{FUTURE}\r\n"));
}

/// Makes a backup, which moves all points to disk, and waits until the database has that many segments.
fn move_to_disk(nova: &mut Client, name: &str, segments: usize) {
    let answer = nova.send(&format!("BACKUP START {name}"));
    assert!(answer.starts_with(&format!("BACKUP {name} ")), "{answer}");
    let wanted = format!("segments={segments}");
    wait_until(&wanted, || field(&nova.send("INFO"), "segments") == wanted);
}

fn write_second_segment(nova: &mut Client) {
    let mut points = series_points(CPU_A, 60..120, |number| format!("{}.5", number % 7));
    points.extend(series_points(CPU_BC, 60..120, |number| {
        format!("{}.25", number % 5)
    }));
    for series in REQUESTS {
        points.extend(series_points(series, 0..30, |number| {
            (number % 5 + 1).to_string()
        }));
    }
    points.push(format!("{} {FUTURE} 7", REQUESTS[2]));
    points.extend(series_points(ODD_METRIC, 0..3, |number| number.to_string()));
    write_points(nova, &points);
    let command = format!("WRITE {} {T0} 2.5", long_series());
    assert_eq!(nova.send(&command), "OK");
    // Points of the first segment, which is only written again later.
    let command = format!("DELETE {CPU_A} {} {}", T0 + 10 * STEP, T0 + 14 * STEP);
    assert_eq!(nova.send(&command), "OK", "{command}");
}

/// Waits until the rollup has looked at both segments, and shows its values.
fn wait_for_rollup(nova: &mut Client) {
    let values = format!("RANGE {} {START} {END}", ROLLUP_VALUES[3]);
    wait_until("a value of the rollup for each of 30 minutes", || {
        let rollups = parse_rollup_list(&nova.send("ROLLUP")).expect("a list of rollups");
        let is_done = rollups
            .iter()
            .all(|rollup| rollup.complete.is_some() && rollup.waiting_segments == Some(0));
        is_done && nova.send(&values).starts_with("POINTS 30 ")
    });
    let values = format!("RANGE {WIND_AVG} {START} {END}");
    // The points begin 20 seconds into a minute, so their 30 minutes touch 31 whole ones.
    wait_until("a value of the rule for each of 31 minutes", || {
        nova.send(&values).starts_with("POINTS 31 ")
    });
}

/// Nothing here is for the rollup, whose values would change once these points move to disk.
fn write_logs_only(nova: &mut Client) {
    // At a time that was deleted before, so it stays.
    let mut points = vec![format!("{CPU_A} {} 99", T0 + 12 * STEP)];
    points.extend(series_points(CPU_BC, 120..130, |number| {
        format!("{}.25", number % 5)
    }));
    points.extend(series_points(REQUESTS[0], 30..40, |number| {
        (number % 5 + 1).to_string()
    }));
    points.extend(series_points(LOG_ONLY, 0..10, |number| {
        format!("{number}.75")
    }));
    points.push(format!("{CELLAR} {} 7.5", FUTURE + 120_000));
    write_points(nova, &points);
    let command = format!("WRITE {} {} 3.5", long_series(), T0 + STEP);
    assert_eq!(nova.send(&command), "OK");
    let command = format!(
        r#"DELETE MATCHING requests{{method="POST"}} {T0} {}"#,
        T0 + 5 * STEP
    );
    assert_eq!(nova.send(&command), "OK", "{command}");
}

/// Every question whose answer must stay the same.
fn questions() -> Vec<Value> {
    let text = list_questions()
        .into_iter()
        .chain(query_questions())
        .chain(
            all_series()
                .into_iter()
                .map(|series| format!("RANGE {series} {START} {END}")),
        )
        .chain(["RETENTION", "ROLLUP"].map(str::to_owned))
        .map(Value::String);
    let redis = redis_questions()
        .into_iter()
        .map(|words| Value::Array(words.into_iter().map(Value::String).collect()));
    text.chain(redis).collect()
}

fn list_questions() -> Vec<String> {
    let mut questions: Vec<String> = [
        "LIST METRICS",
        "LIST METRICS LIMIT 2",
        "LIST METRICS AFTER cpu LIMIT 3",
        "LIST LABELS",
        "LIST LABELS requests",
        "LIST LABELS hall.temp",
        r#"LIST VALUES "http route""#,
        r#"LIST VALUES "http route" requests{method="GET"}"#,
        "LIST VALUES service.name",
        "LIST VALUES method",
        "LIST VALUES room",
        "LIST VALUES note",
        r#"LIST VALUES "floor name""#,
        r#"LIST VALUES "é""#,
        r#"LIST VALUES "multi\nline""#,
        r#"LIST VALUES "with \"quote\"""#,
        "LIST VALUES host cpu",
        r#"LIST SERIES hall.temp{room="hall"}"#,
        r#"LIST SERIES requests{"http route"=~"/old.*"}"#,
        r#"LIST SERIES requests{"é"="1"}"#,
        "TOP METRICS",
        "TOP LABELS",
        r#"TOP VALUES "http route""#,
        "TOP VALUES room",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let metrics = [
        "cpu",
        "power",
        "requests_total",
        "temp",
        ODD_VALUES,
        ODD_METRIC,
        "hall.temp",
        HALL_HUMIDITY,
        DOOR,
        "log.only",
        "requests",
        "long",
        "power:1m:min",
        "power:1m:max",
        "power:1m:sum",
        "power:1m:count",
        WIND,
        WIND_AVG,
    ];
    questions.extend(metrics.map(|metric| format!("LIST SERIES {metric}")));
    questions
}

fn query_questions() -> Vec<String> {
    let all = format!("{START} {END}");
    let hour = format!("{T0} {}", T0 + 3_600_000);
    vec![
        format!("QUERY cpu {all}"),
        format!("QUERY cpu {all} AVG BY host"),
        format!("QUERY cpu {hour} MAX EVERY 60000 BY host"),
        format!("QUERY cpu {all} COUNT COMBINED"),
        format!("QUERY cpu {all} FIRST 3"),
        format!("QUERY cpu {all} LAST 2"),
        format!(r#"QUERY cpu{{host=~"b.*"}} {all} MIN"#),
        format!("QUERY power {hour} SUM EVERY 600000"),
        format!("QUERY power:1m:max {all} MAX"),
        format!("QUERY requests_total {all} RATE"),
        format!("QUERY requests_total {hour} RATE EVERY 300000"),
        format!("QUERY requests {all}"),
        format!(r#"QUERY requests {all} SUM BY "http route""#),
        format!(r#"QUERY requests {all} COUNT BY "http route",service.name"#),
        format!(r#"QUERY requests {all} MAX BY "multi\nline""#),
        format!(r#"QUERY requests{{"http route"=~"/c.*"}} {all} AVG BY method"#),
        format!(r#"QUERY requests{{"é"="1"}} {all} LAST 1"#),
        format!(r#"QUERY requests{{method!="GET",service.name="shop"}} {all} SUM"#),
        format!("QUERY temp {all}"),
        format!("QUERY hall.temp {all}"),
        format!("QUERY {DOOR} {all} COUNT"),
        format!(r#"QUERY long {all} SUM BY "http route",v.1"#),
        format!(r#"QUERY log.only {all} AVG BY "zone name""#),
        format!("QUERY {ODD_VALUES} {all}"),
        format!("QUERY {ODD_VALUES} {all} COUNT"),
        format!("QUERY {ODD_METRIC} {all}"),
    ]
}

fn redis_questions() -> Vec<Vec<String>> {
    let (start, end) = (START.to_string(), END.to_string());
    let (t0, hour) = (T0.to_string(), (T0 + 3_600_000).to_string());
    let (start, end, t0, hour) = (start.as_str(), end.as_str(), t0.as_str(), hour.as_str());
    let questions: [&[&str]; 10] = [
        &["TS.RANGE", HALL_TEMP, start, end],
        &["TS.RANGE", DOOR, start, end],
        &["TS.MRANGE", start, end, "WITHLABELS", "FILTER", "room=hall"],
        &["TS.MGET", "WITHLABELS", "FILTER", "room=hall"],
        &["TS.RANGE", CPU_A, t0, hour, "AGGREGATION", "avg", "60000"],
        &["TS.MRANGE", t0, hour, "WITHLABELS", "FILTER", "host=a"],
        &["TS.RANGE", WIND_AVG, start, end],
        &["TS.RANGE", WIND_AVG, start, end, "LATEST"],
        &["TS.MGET", "WITHLABELS", "FILTER", "site=roof"],
        &["TS.MGET", "LATEST", "WITHLABELS", "FILTER", "site=roof"],
    ];
    questions
        .iter()
        .map(|words| words.iter().copied().map(str::to_owned).collect())
        .collect()
}
