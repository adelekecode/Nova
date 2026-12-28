use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use tempfile::tempdir;

use super::{MAX_WAITING_BYTES, PATIENCE, RecordFile, State, Writer, lock, to_json};
use crate::admin::{Client, Entry, Text};

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn wait_until(mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it takes too long"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn an_entry_is_one_object_of_json() {
    let command = Text::new("DELETE cpu{a=\"b\\\"c\"}\n{\"time\":1}\r\u{202e} ä");
    let entry = Entry {
        number: 7,
        time: UNIX_EPOCH + Duration::from_millis(1_766_540_000_123),
        client: Client {
            user: Some("an\"na\n".into()),
            address: Some([192, 0, 2, 7].into()),
        },
        command: command.finish(),
        result: "OK",
        count: 1,
    };
    let line = to_json(&entry);
    assert!(!line.contains(['\n', '\r', '\u{202e}']), "{line}");
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["time"], 1_766_540_000_123_u64);
    assert_eq!(value["number"], 7);
    assert_eq!(value["user"], "an\"na\n");
    assert_eq!(value["address"], "192.0.2.7");
    assert_eq!(
        value["command"],
        "DELETE cpu{a=\"b\\\"c\"}\\n{\"time\":1}\\r\\u{202e} ä"
    );
    assert_eq!(value["result"], "OK");
    let nobody = Entry {
        client: Client::default(),
        ..entry
    };
    let value: serde_json::Value = serde_json::from_str(&to_json(&nobody)).unwrap();
    assert!(value["user"].is_null() && value["address"].is_null());
}

#[test]
fn only_its_owner_can_read_the_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    RecordFile::new(path.clone(), 1000).add("a").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(read(&path), "a\n");
}

#[test]
fn a_full_file_makes_way_for_a_new_one() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 100);
    for number in 0..40 {
        file.add(&format!("line {number:04}")).unwrap();
        for path in [path.clone(), file.earlier()] {
            let length = fs::metadata(path).map_or(0, |file| file.len());
            assert!(length <= 100, "{length}");
        }
    }
    // Nothing is lost between the two, and nothing else is there.
    let lines = read(&file.earlier()) + &read(&path);
    let lines: Vec<_> = lines.lines().collect();
    let expected: Vec<_> = (40 - lines.len()..40)
        .map(|n| format!("line {n:04}"))
        .collect();
    assert!(lines.len() > 9);
    assert_eq!(lines, expected);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
}

#[test]
fn a_line_that_was_cut_off_doesnt_spoil_the_next() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    fs::write(&path, "whole\nhal").unwrap();
    let file = RecordFile::new(path.clone(), 1000);
    file.add("next").unwrap();
    file.add("last").unwrap();
    assert_eq!(read(&path), "whole\nhal\nnext\nlast\n");
}

#[test]
fn a_file_that_was_moved_away_is_created_again() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 1000);
    file.add("a").unwrap();
    fs::rename(&path, directory.path().join("moved")).unwrap();
    file.add("b").unwrap();
    assert_eq!(read(&path), "b\n");
}

#[test]
fn links_and_directories_are_refused() {
    let directory = tempdir().unwrap();
    let (path, target) = (
        directory.path().join("link"),
        directory.path().join("target"),
    );
    let file = RecordFile::new(path.clone(), 1000);
    // One that leads nowhere mustn't create anything either.
    symlink(&target, &path).unwrap();
    file.add("a").unwrap_err();
    assert!(!target.exists());
    fs::write(&target, "untouched").unwrap();
    file.add("a").unwrap_err();
    assert_eq!(read(&target), "untouched");
    RecordFile::new(directory.path().to_owned(), 1000)
        .add("a")
        .unwrap_err();
    RecordFile::new("/dev/null".into(), 1000)
        .add("a")
        .unwrap_err();
    // Another name for a file elsewhere.
    let other = directory.path().join("other");
    fs::write(&other, "untouched").unwrap();
    let path = directory.path().join("hard");
    fs::hard_link(&other, &path).unwrap();
    RecordFile::new(path, 1000).add("a").unwrap_err();
    assert_eq!(read(&other), "untouched");
}

#[test]
fn a_problem_is_reported_until_a_line_is_written() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("later/audit.json");
    let writer = Writer::start(RecordFile::new(path.clone(), 1000));
    // Also before there is anything to write.
    wait_until(|| writer.problem().is_some());
    let _ = writer.add_line("a".to_owned()).unwrap().blocking_recv();
    let problem = writer.problem().unwrap();
    assert!(problem.ends_with("only the log has: 1"), "{problem}");
    fs::create_dir(path.parent().unwrap()).unwrap();
    let _ = writer.add_line("b".to_owned()).unwrap().blocking_recv();
    assert_eq!(writer.problem(), None);
    assert_eq!(read(&path), "b\n");
}

/// Whoever hands over a line never waits, and nothing grows without a limit.
#[test]
fn a_disk_that_hangs_holds_up_nobody_else() {
    let (go_on, blocked) = mpsc::channel::<()>();
    let writer = Writer::start_with("audit.json".into(), move |line| {
        if line.is_some() {
            blocked
                .recv()
                .map_err(|_| io::Error::from(ErrorKind::TimedOut))?;
        }
        Ok(())
    });
    let mut first = writer.add_line("first".to_owned()).unwrap();
    // The file was opened, so what waits is the line.
    wait_until(|| lock(&writer.state).waiting.len() == 1);
    first.try_recv().unwrap_err();
    assert_eq!(writer.problem(), None);

    // After a while, nobody waits for it anymore.
    lock(&writer.state).waiting[0] = Instant::now().checked_sub(PATIENCE).unwrap();
    assert!(
        writer
            .problem()
            .unwrap()
            .contains("hasn't answered for 10 seconds")
    );
    assert!(writer.add_line("second".to_owned()).is_none());

    let line = "x".repeat(MAX_WAITING_BYTES / 4);
    for _ in 0..10 {
        assert!(writer.add_line(line.clone()).is_none());
    }
    let State {
        waiting_bytes,
        missing,
        ..
    } = *lock(&writer.state);
    assert!(waiting_bytes <= MAX_WAITING_BYTES, "{waiting_bytes}");
    assert_eq!(missing, 7);

    // It answers again, and writes what waited.
    for _ in 0..5 {
        go_on.send(()).unwrap();
    }
    first.blocking_recv().unwrap();
    wait_until(|| lock(&writer.state).waiting_bytes == 0);
    assert_eq!(writer.problem(), None);
}
