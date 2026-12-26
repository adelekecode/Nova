//! Answers of version 1 of Nova's protocol must not change, because the programs of other people rely on them.

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use tempfile::tempdir;

const ANSWERS: &str = include_str!("protocol/version-1.txt");
const PATIENCE: Duration = Duration::from_secs(30);

/// Ends the server also if a test fails.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the file says about an answer.
/// Returns whether a request only reads what rollups keep: the list of rollups, or a query of their values, whose
/// names have a colon.
fn is_about_rollups(request: &str) -> bool {
    let mut words = request.split(' ');
    match words.next() {
        Some("ROLLUP") => words.next().is_none(),
        Some("QUERY") => words.next().is_some_and(|selector| selector.contains(':')),
        _ => false,
    }
}

fn is_as_expected(answer: &str, expected: &str) -> bool {
    let (kind, expected) = expected.split_at(2);
    match kind {
        "= " => {
            let mut words = answer.split(' ');
            for expected in expected.split(' ') {
                let is_right = match (words.next(), expected) {
                    (_, "<more>") => return true,
                    (Some(word), "<any>") => !word.is_empty(),
                    (Some(word), "<empty>") => word.is_empty(),
                    (word, expected) => word == Some(expected),
                };
                if !is_right {
                    return false;
                }
            }
            words.next().is_none()
        }
        "~ " => {
            let mut words = answer.split(' ');
            let mut names = expected.split(' ');
            words.next() == names.next()
                && names.all(|name| {
                    let mut facts = words.clone().filter_map(|word| word.split_once('='));
                    facts.any(|(found, _)| found == name)
                })
        }
        "! " => answer
            .strip_prefix("ERR ")
            .is_some_and(|error| error.split(' ').next() == Some(expected)),
        _ => false,
    }
}

#[test]
fn the_file_is_compared_word_by_word() {
    for (answer, expected) in [
        ("OK", "= OK"),
        ("POINTS 0 ", "= POINTS 0 <empty>"),
        ("BACKUP a 7 0", "= BACKUP a <any> 0 <more>"),
        ("BACKUP a 7 0 1 2", "= BACKUP a <any> 0 <more>"),
        ("INFO b=1 new=2 a=3", "~ INFO a b"),
        ("ERR IO some text", "! IO"),
    ] {
        assert!(is_as_expected(answer, expected), "{answer} for {expected}");
    }
    for (answer, expected) in [
        ("OK ", "= OK"),
        ("OK 1", "= OK"),
        ("OK", "= OK 1"),
        ("POINTS 0", "= POINTS 0 <empty>"),
        ("POINTS 0 1", "= POINTS 0 <empty>"),
        ("BACKUP a", "= BACKUP a <any>"),
        ("INFO b=1 aa=3", "~ INFO a b"),
        ("INFORM a=1", "~ INFO a"),
        ("ERR IOX", "! IO"),
        ("IO", "! IO"),
    ] {
        assert!(!is_as_expected(answer, expected), "{answer} for {expected}");
    }
}

#[test]
fn answers_of_version_1_stay_the_same() {
    let (data, backups) = (tempdir().unwrap(), tempdir().unwrap());
    let mut server = Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .args(["--listen", "127.0.0.1:0", "--no-banner", "--data-dir"])
        .arg(data.path())
        .env("NOVA_BACKUP_DIR", backups.path())
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let log = BufReader::new(server.stdout.take().unwrap());
    let _server = Server(server);
    let mut log = log.lines().map(Result::unwrap);
    let address = log
        .find_map(|line| {
            let (_, address) = line.split_once("Nova is ready address=")?;
            Some(address.to_owned())
        })
        .expect("the log says the address");
    // The server must never wait for somebody to read its log.
    std::thread::spawn(move || log.for_each(drop));

    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut answers = BufReader::new(stream.try_clone().unwrap()).lines();
    let mut lines = ANSWERS
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .peekable();
    let (mut requests, mut wrong) = (0, Vec::new());
    while let Some(line) = lines.next() {
        let request = line.strip_prefix("> ").expect("a request");
        let expected = lines.next_if(|line| !line.starts_with('>'));
        writeln!(stream, "{request}").unwrap();
        let mut answer = answers.next().expect("an answer").unwrap();
        requests += 1;
        // Rollups get their values in rounds in the background, and the first may not have run yet. Reading them
        // changes nothing, so it is asked again until the round is done.
        let started = Instant::now();
        while is_about_rollups(request)
            && !expected.is_some_and(|expected| is_as_expected(&answer, expected))
            && started.elapsed() < PATIENCE
        {
            thread::sleep(Duration::from_millis(10));
            writeln!(stream, "{request}").unwrap();
            answer = answers.next().expect("an answer").unwrap();
        }
        if !expected.is_some_and(|expected| is_as_expected(&answer, expected)) {
            let expected = expected.unwrap_or("nothing");
            wrong.push(format!(
                "> {request}\n  expected {expected}\n  answered {answer}"
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    assert!(requests >= 60);
}
