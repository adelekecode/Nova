//! Backs up a running server, and creates another from the backup.

mod support;

use std::{
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use support::ServerProcess;
use tempfile::{TempDir, tempdir};

const PATIENCE: Duration = Duration::from_secs(60);

struct Client(BufReader<TcpStream>);

impl Client {
    fn open(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        Self(BufReader::new(stream))
    }

    fn send(&mut self, command: &str) -> String {
        self.0
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())
            .unwrap();
        let mut answer = String::new();
        self.0.read_line(&mut answer).unwrap();
        answer.trim_end().to_owned()
    }
}

struct Places(TempDir);

impl Places {
    fn new() -> Self {
        let places = Self(tempdir().unwrap());
        fs::create_dir(places.backups()).unwrap();
        places
    }

    fn data(&self) -> PathBuf {
        self.0.path().join("data")
    }

    fn backups(&self) -> PathBuf {
        self.0.path().join("backups")
    }

    /// Starts a server for a data directory, which can make backups.
    fn serve(&self, data: &Path) -> (ServerProcess, Client) {
        let backups = self.backups();
        let mut server = ServerProcess::spawn_with(
            data,
            &[
                "--backup-dir",
                backups.to_str().unwrap(),
                "--min-free-disk-bytes",
                "0",
            ],
        );
        let client = Client::open(server.wait_until_ready());
        (server, client)
    }
}

/// Runs a command that needs no server.
fn run(arguments: &[&str]) -> (Option<i32>, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .args(arguments)
        .output()
        .unwrap();
    let text = [stdout, stderr].map(|bytes| String::from_utf8(bytes).unwrap());
    (status.code(), text.concat())
}

fn check(backup: &Path) -> (Option<i32>, String) {
    run(&["check-backup", backup.to_str().unwrap()])
}

fn restore(backup: &Path, data: &Path, options: &[&str]) -> (Option<i32>, String) {
    let (backup, data) = (backup.to_str().unwrap(), data.to_str().unwrap());
    // Only a few settings can follow the subcommand.
    let arguments = [
        "--min-free-disk-bytes",
        "0",
        "restore",
        backup,
        "--data-dir",
        data,
    ];
    run(&[&arguments, options].concat())
}

/// Returns the value of a field in the answer to `BACKUP STATUS`.
fn field(status: &str, name: &str) -> String {
    let start = format!(" {name}=");
    let (_, rest) = status
        .split_once(&start)
        .unwrap_or_else(|| panic!("no {name} in {status}"));
    rest.split(' ').next().unwrap().to_owned()
}

const QUESTIONS: [&str; 8] = [
    "QUERY cpu 0 9000000000000",
    "QUERY cpu 0 9000000000000 AVG EVERY 60000 BY host",
    "QUERY mem 0 9000000000000 COUNT",
    "RANGE room 0 9000000000000",
    "LIST METRICS",
    "LIST SERIES cpu",
    "TOP LABELS",
    "RETENTION",
];

#[test]
fn a_restored_server_gives_the_same_answers() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    let now = "1700000000000".parse::<i64>().unwrap();
    for host in ["a", "b c"] {
        for number in 0..300 {
            let time = now + number * 1000;
            let command = format!("WRITE cpu{{host=\"{host}\"}} {time} {}.5", number % 7);
            assert_eq!(client.send(&command), "OK");
        }
    }
    for command in [
        "BATCH mem 1 2 mem 3 4 room 5 NaN room 6 -inf",
        "RETENTION SET mem 9000d",
        "RETENTION SET mem forever",
        "RETENTION SET other 1d",
        "DELETE cpu{host=\"a\"} 1700000005000 1700000100000",
        "DELETE room 5 5",
    ] {
        assert_eq!(client.send(command), "OK", "{command}");
    }
    let before = QUESTIONS.map(|question| client.send(question));
    assert!(
        before.iter().all(|answer| !answer.starts_with("ERR")),
        "{before:?}"
    );

    let answer = client.send("BACKUP START nightly");
    let words: Vec<_> = answer.split(' ').collect();
    assert!(
        matches!(words[..], ["BACKUP", "nightly", _, _, "0", "0", "0"]),
        "{answer}"
    );
    let refused = client.send("BACKUP START nightly");
    assert!(refused.starts_with("ERR BACKUP_EXISTS "), "{refused}");
    for name in ["../a", "a/b", ".a", "a.partial"] {
        let refused = client.send(&format!("BACKUP START {name}"));
        assert!(refused.starts_with("ERR INVALID_INPUT "), "{refused}");
    }
    let status = client.send("BACKUP STATUS");
    assert_eq!(field(&status, "running"), "none");
    assert_eq!(field(&status, "last_result"), "complete");
    assert_eq!(field(&status, "newest"), "nightly");
    assert_eq!(field(&status, "newest_points"), words[2]);

    // What comes later isn't a part of it.
    for command in ["WRITE cpu 7 7", "DELETE mem ALL", "RETENTION REMOVE other"] {
        assert_eq!(client.send(command), "OK");
    }
    server.kill();

    let backup = places.backups().join("nightly");
    let (code, output) = check(&backup);
    assert_eq!(code, Some(0), "{output}");
    for expected in [
        "can be restored",
        "Other limits    2",
        "Default limit   forever",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let restored = places.0.path().join("new/data");
    let (code, output) = restore(&backup, &restored, &[]);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("passwords"), "{output}");
    let (_server, mut client) = places.serve(&restored);
    assert_eq!(QUESTIONS.map(|question| client.send(question)), before);

    // Neither a database nor the backup is ever written over.
    let (code, output) = restore(&backup, &restored, &[]);
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("isn't empty"), "{output}");
    let (code, output) = run(&[
        "--listen",
        "127.0.0.1:0",
        "--data-dir",
        backup.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("nova-server restore"), "{output}");
}

#[test]
fn a_backup_that_was_damaged_later_is_refused() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE cpu 1 2");
    assert!(client.send("BACKUP START a").starts_with("BACKUP a 1 "));
    server.kill();
    let backup = places.backups().join("a");
    let segment = damage_first_block(&backup.join("segments"));

    let restored = places.0.path().join("new");
    for (code, output) in [check(&backup), restore(&backup, &restored, &[])] {
        assert_eq!(code, Some(1), "{output}");
        let name = segment.file_name().unwrap().to_str().unwrap();
        assert!(output.contains(name), "{output}");
    }
    assert!(!restored.exists());
    let (code, output) = check(&places.backups());
    assert_eq!(code, Some(1), "{output}");
}

#[test]
fn damage_in_the_database_is_told_apart_from_a_broken_backup() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE cpu 1 2");
    client.send("BACKUP START intact");
    server.kill();
    let segments = places.data().join("segments");
    damage_first_block(&segments);

    let (_server, mut client) = places.serve(&places.data());
    let answer = client.send("BACKUP START damaged");
    assert!(
        answer.starts_with("BACKUP damaged 1 ") && answer.ends_with(" 1 0 0"),
        "{answer}"
    );
    let backup = places.backups().join("damaged");
    let restored = places.0.path().join("new");
    for (code, output) in [check(&backup), restore(&backup, &restored, &[])] {
        assert_eq!(code, Some(3), "{output}");
        assert!(output.contains("WARNING: 1 block is damaged"), "{output}");
    }
    let (code, output) = run(&["repair", "--data-dir", restored.to_str().unwrap()]);
    assert_eq!(code, Some(2), "{output}");
}

/// The rest of a backup that was damaged later, on purpose: a damaged file with limits has to be named, and the command
/// says what it did and exits with 3.
#[test]
fn allow_damage_restores_what_is_left() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE cpu 1 2");
    assert_eq!(client.send("RETENTION SET cpu 9000d"), "OK");
    assert!(client.send("BACKUP START a").starts_with("BACKUP a 1 "));
    server.kill();
    let backup = places.backups().join("a");
    let segment = damage_first_block(&backup.join("segments"));
    let rules = backup.join("RULES");
    let mut bytes = fs::read(&rules).unwrap();
    bytes[20] ^= 1;
    fs::write(&rules, bytes).unwrap();
    let restored = places.0.path().join("new");

    let (code, output) = restore(&backup, &restored, &["--without", "RULES"]);
    assert_eq!(code, Some(2), "{output}");
    let (code, output) = restore(&backup, &restored, &[]);
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("--allow-damage"), "{output}");
    let (code, output) = restore(&backup, &restored, &["--allow-damage"]);
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("--without RULES"), "{output}");
    assert!(!restored.exists());

    let (code, output) = restore(
        &backup,
        &restored,
        &["--allow-damage", "--without", "RULES"],
    );
    assert_eq!(code, Some(3), "{output}");
    let name = segment.file_name().unwrap().to_str().unwrap();
    assert!(
        output.contains("were damaged since the backup was made"),
        "{output}"
    );
    assert!(output.contains(name), "{output}");
    assert!(output.contains("RULES was missing or damaged"), "{output}");
    assert!(
        output
            .contains("--allow-damage --without RULES: lacks 1 segment copied with damage, RULES"),
        "{output}"
    );
    let (code, output) = run(&["repair", "--data-dir", restored.to_str().unwrap()]);
    assert_eq!(code, Some(2), "{output}");
    let (_server, mut client) = places.serve(&restored);
    assert_eq!(client.send("RETENTION"), "RETENTION forever 0");
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// A DELETE by mistake is undone with a backup and the logs after it, up to the moment before it, as the guide says.
#[test]
fn a_restore_with_logs_goes_to_the_moment_before_a_mistake() {
    let places = Places::new();
    let data = places.data();
    let archive = ["--log-archive-max-bytes", "1GiB"];
    let backups = places.backups();
    let arguments = [
        &[
            "--backup-dir",
            backups.to_str().unwrap(),
            "--min-free-disk-bytes",
            "0",
        ][..],
        &archive,
    ]
    .concat();
    let mut server = ServerProcess::spawn_with(&data, &arguments);
    let mut client = Client::open(server.wait_until_ready());
    for command in ["WRITE cpu 1 1", "WRITE cpu 2 2", "WRITE cpu 3 3"] {
        assert_eq!(client.send(command), "OK");
    }
    assert!(client.send("BACKUP START a").starts_with("BACKUP a 3 "));
    assert_eq!(client.send("WRITE cpu 4 4"), "OK");
    // A whole second after the last write that is to stay, and a mark more than that before the mistake.
    let moment = (now_ms() / 1000 + 2) * 1000;
    thread::sleep(Duration::from_millis(
        u64::try_from(moment + 1200 - now_ms()).unwrap(),
    ));
    for command in ["DELETE cpu ALL", "WRITE cpu 5 5"] {
        assert_eq!(client.send(command), "OK");
    }
    server.kill();

    let backup = backups.join("a");
    let until = nova_engine::UtcTime::from_millis(moment).to_string();
    let logs = data.to_str().unwrap();
    let restored = places.0.path().join("restored");
    let (code, output) = restore(&backup, &restored, &["--logs", logs, "--until", &until]);
    assert_eq!(code, Some(0), "{output}");
    for expected in [
        "Carried out     1 change ",
        "Stopped at      ",
        "Between marks   ",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert!(
        output.contains(&format!("--logs {logs} --until {until}")),
        "{output}"
    );
    {
        let (_server, mut client) = places.serve(&restored);
        assert_eq!(client.send("RANGE cpu 0 10"), "POINTS 4 1 1;2 2;3 3;4 4");
    }

    // Without a moment, to the end.
    let everything = places.0.path().join("everything");
    let (code, output) = restore(&backup, &everything, &["--logs", logs]);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("the end of the logs"), "{output}");
    let (_server, mut client) = places.serve(&everything);
    assert_eq!(client.send("RANGE cpu 0 10"), "POINTS 1 5 5");

    // A moment before the backup, and one in the future, are refused, and nothing is written.
    let refused = places.0.path().join("refused");
    for until in ["2000-01-01T00:00:00Z", "2999-01-01T00:00:00Z"] {
        let (code, output) = restore(&backup, &refused, &["--logs", logs, "--until", until]);
        assert_eq!(code, Some(1), "{output}");
        assert!(!refused.exists());
    }
    let (code, output) = restore(&backup, &refused, &["--until", "2000-01-01T00:00:00Z"]);
    assert_eq!(code, Some(2), "{output}");
}

/// A segment that can't be read isn't in a backup, and the script that deletes old ones must stop at it. So the backup
/// says how many it lacks, also once the server has restarted.
#[test]
fn a_backup_says_how_many_segments_it_lacks() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE cpu 1 2");
    client.send("BACKUP START intact");
    server.kill();
    let segments = places.data().join("segments");
    fs::remove_file(damage_first_block(&segments)).unwrap();

    let (mut server, mut client) = places.serve(&places.data());
    let answer = client.send("BACKUP START lacking");
    assert!(
        answer.starts_with("BACKUP lacking 0 ") && answer.ends_with(" 0 0 1"),
        "{answer}"
    );
    let backup = places.backups().join("lacking");
    let restored = places.0.path().join("new");
    for (code, output) in [check(&backup), restore(&backup, &restored, &[])] {
        assert_eq!(code, Some(3), "{output}");
        assert!(
            output.contains("WARNING: this backup lacks points"),
            "{output}"
        );
    }
    server.kill();

    // The number comes from the backup itself.
    let backups = places.backups();
    let mut server = ServerProcess::spawn_with(
        &places.data(),
        &[
            "--backup-dir",
            backups.to_str().unwrap(),
            "--status-listen",
            "127.0.0.1:0",
        ],
    );
    let status = server.wait_for_status_address();
    let mut client = Client::open(server.wait_until_ready());
    let started = Instant::now();
    while field(&client.send("BACKUP STATUS"), "newest") == "none" {
        assert!(started.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(10));
    }
    let answer = client.send("BACKUP STATUS");
    assert_eq!(field(&answer, "newest"), "lacking");
    assert_eq!(field(&answer, "newest_left_out_segments"), "1");
    let metrics = get(status, "/metrics");
    assert!(
        metrics
            .lines()
            .any(|line| line == "nova_backup_left_out_segments 1"),
        "{metrics}"
    );
    let text = get(status, "/status");
    assert!(
        text.contains("the newest backup lacks the points of 1 segment of"),
        "{text}"
    );
}

/// A segment is damaged so badly that nothing says which series it had, which the server finds out at its start. Answers
/// about series that only it had say that something is missing, and so does `/status`. Once the file and the copy of its
/// index are back from the backup, everything is as before.
#[test]
fn answers_lack_series_of_a_segment_that_is_damaged_at_the_start() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE mem 12 2");
    client.send("BACKUP START intact");
    client.send("WRITE cpu 20 3");
    server.kill();
    let segment = damage_first_block(&places.data().join("segments"));
    for path in [segment.clone(), segment.with_extension("index")] {
        let contents = fs::read(&path).unwrap();
        fs::write(&path, &contents[..contents.len() / 2]).unwrap();
    }
    // Earlier builds don't write down when the points of each segment were, which would narrow down what is missing.
    fs::remove_file(places.data().join("segments/TIMES")).unwrap();

    let serve = |incomplete_answers: &str| {
        let arguments = [
            "--status-listen",
            "127.0.0.1:0",
            "--http-listen",
            "127.0.0.1:0",
            "--incomplete-answers",
            incomplete_answers,
        ];
        let mut server = ServerProcess::spawn_with(&places.data(), &arguments);
        let status = server.wait_for_status_address();
        let http = server.wait_for_http_address();
        let client = Client::open(server.wait_until_ready());
        (server, status, http, client)
    };
    let (mut server, status, http, mut client) = serve("answer");
    let answers = [
        ("QUERY mem 0 50", "SERIES 0 INCOMPLETE 1 mem 0 50 -"),
        (
            "QUERY cpu 0 50",
            "SERIES 1 cpu 1 20 3 INCOMPLETE 1 cpu 0 50 -",
        ),
        ("RANGE mem 0 50", "POINTS 0"),
        ("RANGE cpu 0 50", "POINTS 1 20 3"),
    ];
    for (command, answer) in answers {
        assert_eq!(client.send(command), answer, "{command}");
    }
    let text = get(status, "/status");
    let problem = "problem: 1 segment can't be read, so answers lack its points. Nothing says which series it had; see \
                   docs/guides/problems/segments-missing.md";
    assert!(text.contains(problem), "{text}");
    let metrics = get(status, "/metrics");
    let counted = "nova_incomplete_answers_total 4";
    assert!(metrics.lines().any(|line| line == counted), "{metrics}");
    // Every other way to read points agrees with these.
    let paths = [
        "/v1/query?q=mem%200%2050",
        "/prometheus/api/v1/query?query=mem&time=0.05",
        "/prometheus/api/v1/query_range?query=mem&start=0&end=0.05&step=0.01",
    ];
    let redis = [
        "TS.GET mem",
        "TS.GET cpu",
        "TS.RANGE cpu - +",
        "TS.MGET FILTER host=a",
        "TS.MRANGE - + FILTER host=a",
        "TS.INFO cpu",
    ];
    for path in paths {
        let answer = get_once(http, path);
        assert!(answer.starts_with("HTTP/1.1 200 "), "{path}: {answer}");
    }
    server.kill();

    let (mut server, _, http, mut client) = serve("refuse");
    for (command, _) in answers {
        let answer = client.send(command);
        assert!(answer.starts_with("ERR INCOMPLETE "), "{command}: {answer}");
    }
    // The first byte on a connection decides which protocol it speaks.
    let mut redis_client = Client::open(client.0.get_ref().peer_addr().unwrap());
    for command in redis {
        let answer = ask_as_redis(&mut redis_client, command);
        assert!(answer.starts_with("-INCOMPLETE "), "{command}: {answer}");
    }
    for path in paths {
        let answer = get_once(http, path);
        assert!(!answer.starts_with("HTTP/1.1 200 "), "{path}: {answer}");
        assert!(
            answer.contains("INCOMPLETE") || answer.contains("can't be read"),
            "{path}: {answer}"
        );
    }
    server.kill();

    let name = segment.file_name().unwrap();
    let kept = places.backups().join("intact/segments").join(name);
    fs::copy(&kept, &segment).unwrap();
    let (_server, status, _, mut client) = serve("refuse");
    assert_eq!(client.send("RANGE mem 0 50"), "POINTS 1 12 2");
    assert_eq!(client.send("QUERY mem 0 50"), "SERIES 1 mem 1 12 2");
    assert!(!get(status, "/status").contains("segments-missing"));
}

/// The limit that a server was given isn't stored in its database, so a backup has it.
#[test]
fn points_expire_in_a_restored_server_as_before() {
    let places = Places::new();
    let backups = places.backups();
    let mut server = ServerProcess::spawn_with(
        &places.data(),
        &[
            "--backup-dir",
            backups.to_str().unwrap(),
            "--min-free-disk-bytes",
            "0",
            "--retention",
            "30d",
        ],
    );
    let mut client = Client::open(server.wait_until_ready());
    // The second is new enough by its own clock.
    let newest = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    client.send(&format!("BATCH cpu 1 1 cpu {newest} 2"));
    assert!(client.send("BACKUP START a").starts_with("BACKUP a "));
    server.kill();

    let backup = backups.join("a");
    let restored = places.0.path().join("without");
    let (code, output) = restore(&backup, &restored, &[]);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("Default limit   30d"), "{output}");
    let (_server, mut client) = places.serve(&restored);
    let only = format!("SERIES 1 cpu 1 {newest} 2");
    assert_eq!(client.send(&format!("QUERY cpu 0 {newest}")), only);
    assert_eq!(client.send("RETENTION"), "RETENTION 30d 0");

    let restored = places.0.path().join("with");
    let (code, output) = restore(&backup, &restored, &["--keep-expired"]);
    assert_eq!(code, Some(0), "{output}");
    let is_there = output.contains("--retention forever");
    let mut server = ServerProcess::spawn_with(&restored, &["--retention", "forever"]);
    let mut client = Client::open(server.wait_until_ready());
    let answer = client.send(&format!("QUERY cpu 0 {newest}"));
    // The first server may have removed the old point before the backup.
    if is_there {
        assert_eq!(answer, format!("SERIES 1 cpu 2 1 1 {newest} 2"));
    } else {
        assert_eq!(answer, only);
    }
}

#[test]
fn a_backup_goes_on_if_nobody_waits_for_it() {
    let places = Places::new();
    let (_server, mut client) = places.serve(&places.data());
    // In batches below their limit of 16 KiB.
    for start in (0..5000).step_by(200) {
        let mut batch = "BATCH".to_owned();
        for time in start..start + 200 {
            write!(batch, " cpu {time} {time}").unwrap();
        }
        assert_eq!(client.send(&batch), "OK");
    }
    let address = client.0.get_ref().peer_addr().unwrap();
    let mut gone = Client::open(address);
    gone.0.get_mut().write_all(b"BACKUP START a\n").unwrap();
    drop(gone);
    let started = Instant::now();
    loop {
        let status = client.send("BACKUP STATUS");
        if field(&status, "last") == "a" {
            assert_eq!(field(&status, "last_result"), "complete");
            break;
        }
        assert!(started.elapsed() < PATIENCE, "{status}");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(check(&places.backups().join("a")).0, Some(0));
}

#[test]
fn backups_need_a_directory_but_the_server_does_not() {
    let places = Places::new();
    let mut server = ServerProcess::spawn(&places.data());
    let mut client = Client::open(server.wait_until_ready());
    for command in ["BACKUP START", "BACKUP STATUS"] {
        let refused = client.send(command);
        assert!(refused.starts_with("ERR NO_BACKUP_DIRECTORY "), "{refused}");
    }
    server.kill();

    // Its disk may be away.
    fs::remove_dir(places.backups()).unwrap();
    let (mut server, mut client) = places.serve(&places.data());
    let refused = client.send("BACKUP START");
    assert!(refused.starts_with("ERR IO "), "{refused}");
    assert_eq!(field(&client.send("BACKUP STATUS"), "last_result"), "IO");
    assert!(!places.backups().exists());
    server.kill();

    let inside = places.data().join("backups");
    let (data, inside) = (places.data(), inside.to_str().unwrap().to_owned());
    let arguments = [
        "--listen",
        "127.0.0.1:0",
        "--data-dir",
        data.to_str().unwrap(),
    ];
    for command in [&[][..], &["check-config"]] {
        let (code, output) = run(&[command, &arguments, &["--backup-dir", &inside]].concat());
        assert_eq!(code, Some(1), "{output}");
        assert!(output.contains("backup_dir can't be used"), "{output}");
    }
}

/// Alerts depend on it, and servers are restarted more often than backups are made.
#[test]
fn the_newest_backup_is_still_known_after_a_restart() {
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    client.send("WRITE cpu 1 2");
    client.send("BACKUP START a");
    let time = field(&client.send("BACKUP STATUS"), "newest_time");
    server.kill();

    let backups = places.backups();
    let mut server = ServerProcess::spawn_with(
        &places.data(),
        &[
            "--backup-dir",
            backups.to_str().unwrap(),
            "--status-listen",
            "127.0.0.1:0",
        ],
    );
    let status = server.wait_for_status_address();
    let mut client = Client::open(server.wait_until_ready());
    let started = Instant::now();
    // It is looked for without holding up the start.
    while field(&client.send("BACKUP STATUS"), "newest") == "none" {
        assert!(started.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(10));
    }
    let answer = client.send("BACKUP STATUS");
    assert_eq!(field(&answer, "newest_time"), time);
    assert_eq!(field(&answer, "last"), "none");

    let metrics = get(status, "/metrics");
    let seconds = time.parse::<f64>().unwrap() / 1000.0;
    for line in [
        format!("nova_backup_last_success_timestamp_seconds {seconds}"),
        "nova_backup_damaged_blocks 0".to_owned(),
        "nova_backup_failures_total 0".to_owned(),
    ] {
        assert!(
            metrics.lines().any(|found| found == line),
            "{line}: {metrics}"
        );
    }
    assert!(
        !metrics.contains("nova_backup_duration_seconds"),
        "{metrics}"
    );
    let text = get(status, "/status");
    assert!(text.contains("\nnewest_backup: a from 20"), "{text}");
    client.send("BACKUP START b");
    let metrics = get(status, "/metrics");
    assert!(
        metrics.contains("\nnova_backup_duration_seconds "),
        "{metrics}"
    );
}

/// The longest series that a client may write, with names of labels in quotes and every kind of escape, is the same after
/// a restart, and in a backup and the server restored from it. One byte more is refused.
#[test]
fn the_longest_names_survive_a_restart_and_a_backup() {
    // 12,288 bytes: the metric, and each name and value with two more.
    let odd = r#""http route"="a\nb\r\t\"\\\u{1b}\u{85}\u{2028}é""#;
    let odd_bytes = "http route".len() + "a\nb\r\t\"\\\u{1b}\u{85}\u{2028}é".len() + 2;
    let fill = 12_288 - 1 - odd_bytes - 3 - 2;
    let series = format!("m{{{odd},v.1=\"{}\"}}", "x".repeat(fill));
    let too_long = format!("m{{{odd},v.1=\"{}\"}}", "x".repeat(fill + 1));
    let questions = [
        "LIST SERIES m".to_owned(),
        format!("RANGE {series} 0 10"),
        r#"QUERY m 0 10 SUM BY "http route",v.1"#.to_owned(),
    ];

    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    assert_eq!(client.send(&format!("WRITE {series} 1 2.5")), "OK");
    let refused = client.send(&format!("WRITE {too_long} 1 2.5"));
    assert!(refused.starts_with("ERR INVALID_LABELS "), "{refused}");
    assert!(
        refused.contains("12,289 bytes of names and labels, and at most 12,288 are allowed"),
        "{refused}"
    );
    let before = questions.clone().map(|question| client.send(&question));
    assert_eq!(before[0], format!("LIST 1 END {series}"));
    assert_eq!(before[1], "POINTS 1 1 2.5");
    assert!(
        before[2].starts_with(r#"SERIES 1 m{"http route"="a\nb"#),
        "{}",
        before[2]
    );

    server.kill();
    let (mut server, mut client) = places.serve(&places.data());
    assert_eq!(
        questions.clone().map(|question| client.send(&question)),
        before
    );
    let answer = client.send("BACKUP START long");
    assert!(answer.starts_with("BACKUP long 1 "), "{answer}");
    server.kill();

    let restored = places.0.path().join("restored");
    let (code, output) = restore(&places.backups().join("long"), &restored, &[]);
    assert_eq!(code, Some(0), "{output}");
    let (_server, mut client) = places.serve(&restored);
    assert_eq!(questions.map(|question| client.send(&question)), before);
}

/// A block that a read found damaged counts on no path. Many answers come from the totals that a segment keeps of each
/// block, without reading it, and they say that points are missing as those that read it do, with and without buckets.
/// Before anything read the block, nobody can know.
#[test]
fn a_damaged_block_counts_on_no_path_once_a_read_found_it() {
    const CPU: &str = "cpu{host=\"a\"}";
    let places = Places::new();
    let (mut server, mut client) = places.serve(&places.data());
    for timestamp in [10, 20, 30, 40] {
        assert_eq!(client.send(&format!("WRITE {CPU} {timestamp} 2")), "OK");
    }
    // A backup moves the points to a segment first.
    client.send("BACKUP START intact");
    server.kill();
    damage_first_block(&places.data().join("segments"));

    let arguments = [
        "--status-listen",
        "127.0.0.1:0",
        "--http-listen",
        "127.0.0.1:0",
        "--incomplete-answers",
        "refuse",
    ];
    let mut server = ServerProcess::spawn_with(&places.data(), &arguments);
    let http = server.wait_for_http_address();
    let mut client = Client::open(server.wait_until_ready());
    // Nothing has read the block, so the totals of its points stand.
    assert_eq!(
        client.send("QUERY cpu 0 100 COUNT"),
        format!("SERIES 1 {CPU} 1 0 4")
    );
    let answer = client.send(&format!("RANGE {CPU} 0 100"));
    assert!(answer.starts_with("ERR INCOMPLETE "), "{answer}");

    let native = [
        "QUERY cpu 0 100 COUNT",
        "QUERY cpu 0 100 SUM",
        "QUERY cpu 0 100 MIN",
        "QUERY cpu 0 100 MAX",
        "QUERY cpu 0 100 AVG",
        "QUERY cpu 0 100 COUNT EVERY 1000",
        "QUERY cpu 0 100 COUNT EVERY 5",
        "QUERY cpu 0 100 COUNT COMBINED",
        "QUERY cpu 0 100 LAST 1",
    ];
    for command in native {
        let answer = client.send(command);
        assert!(answer.starts_with("ERR INCOMPLETE "), "{command}: {answer}");
    }
    let mut redis_client = Client::open(client.0.get_ref().peer_addr().unwrap());
    let redis = [
        "TS.RANGE cpu{host=\"a\"} - + AGGREGATION count 1000",
        "TS.RANGE cpu{host=\"a\"} - + AGGREGATION sum 1000",
        "TS.RANGE cpu{host=\"a\"} - + AGGREGATION max 1000",
        "TS.RANGE cpu{host=\"a\"} - + AGGREGATION count 5",
        "TS.MRANGE - + AGGREGATION count 1000 FILTER host=a",
        "TS.INFO cpu{host=\"a\"}",
    ];
    for command in redis {
        let answer = ask_as_redis(&mut redis_client, command);
        assert!(answer.starts_with("-INCOMPLETE "), "{command}: {answer}");
    }
    let paths = [
        "/v1/query?q=cpu%200%20100%20COUNT",
        "/prometheus/api/v1/query?query=count_over_time(cpu%5B1s%5D)&time=0.1",
        "/prometheus/api/v1/query?query=sum_over_time(cpu%5B1s%5D)&time=0.1",
        "/prometheus/api/v1/query_range?query=count_over_time(cpu%5B1s%5D)&start=0.1&end=0.2&step=0.1",
    ];
    for path in paths {
        let answer = get_once(http, path);
        assert!(!answer.starts_with("HTTP/1.1 200 "), "{path}: {answer}");
        assert!(answer.contains("INCOMPLETE"), "{path}: {answer}");
    }
}

fn get(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

/// Reads the answer to a request over HTTP on a connection that the server closes after it.
fn get_once(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

/// Sends a command as clients of Redis do, and returns the first line of the answer.
fn ask_as_redis(client: &mut Client, command: &str) -> String {
    let words = command.split(' ');
    let mut request = format!("*{}\r\n", words.clone().count());
    for word in words {
        let _ = write!(request, "${}\r\n{word}\r\n", word.len());
    }
    // The last end of a line is the one that `send` adds.
    client.send(request.trim_end_matches('\n'))
}

/// Changes a byte in the first block of the first segment in a directory, so that the block fails its checksum. In
/// version 2 of the format, the first block starts right after the header of 88 bytes.
fn damage_first_block(segments: &Path) -> PathBuf {
    const FIRST_BLOCK: usize = 88;
    let path = fs::read_dir(segments)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .unwrap();
    let mut contents = fs::read(&path).unwrap();
    contents[FIRST_BLOCK] ^= 1;
    fs::write(&path, contents).unwrap();
    path
}
