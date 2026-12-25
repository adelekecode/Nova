//! Databases that earlier versions made, which every later version has to open and answer for as they did.
//!
//! `tests/databases/<version>` at the root of the repository has the data directory that a version left, and
//! `expected.json` with what it answered. RFC 0023 explains why. `make_a_test_database` makes such a directory, and
//! only runs when asked to.

mod support;

use std::{
    env,
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nova_protocol::parse_rollup_list;
use serde_json::{Value, json};
use support::ServerProcess;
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
