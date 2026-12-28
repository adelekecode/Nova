use std::{
    fs,
    io::{self, ErrorKind, Write as _},
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use tempfile::tempdir;

use super::{Added, MAX_WAITING_BYTES, PATIENCE, RecordFile, State, Writer, append, lock, to_json};
use crate::admin::{Client, Entry, Text};

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Adds one line.
fn add(file: &RecordFile, line: &str) -> io::Result<()> {
    let Added { written, failure } = file.add(&[line.to_owned()]);
    match failure {
        None => {
            assert_eq!(written, 1);
            Ok(())
        }
        Some((lines, error)) => {
            assert_eq!((written, lines), (0, 1));
            Err(error)
        }
    }
}

fn lines(numbers: std::ops::Range<usize>) -> Vec<String> {
    numbers.map(|number| format!("line {number:04}")).collect()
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
    add(&RecordFile::new(path.clone(), 1000), "a").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(read(&path), "a\n");
}

#[test]
fn a_full_file_makes_way_for_a_new_one() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 100);
    for number in 0..40 {
        add(&file, &format!("line {number:04}")).unwrap();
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
    add(&file, "next").unwrap();
    add(&file, "last").unwrap();
    assert_eq!(read(&path), "whole\nhal\nnext\nlast\n");
}

#[test]
fn a_file_that_was_moved_away_is_created_again() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 1000);
    add(&file, "a").unwrap();
    fs::rename(&path, directory.path().join("moved")).unwrap();
    add(&file, "b").unwrap();
    assert_eq!(read(&path), "b\n");
}

/// Watches what this thread makes durable, and makes the directory's synchronizations fail while `fails` says so.
/// Returns what was synchronized, in order: `file`, or `directory` with its path.
fn watch_syncs(
    fails: impl Fn() -> bool + Send + Sync + 'static,
) -> (Arc<Mutex<Vec<String>>>, nova_wal::sync::watch::Watch) {
    use nova_wal::sync::watch::{Synced, watch};
    let this = thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&synced);
    let watch = watch(move |what| {
        if thread::current().id() != this {
            return None;
        }
        let (name, result) = match what {
            Synced::File(_) => ("file".to_owned(), Ok(())),
            Synced::Directory(path) if fails() => (
                format!("failed directory {}", path.display()),
                Err(ErrorKind::StorageFull.into()),
            ),
            Synced::Directory(path) => (format!("directory {}", path.display()), Ok(())),
        };
        seen.lock().unwrap().push(name);
        Some(result)
    });
    (synced, watch)
}

/// A line in a new file is confirmed only once the name of the file is on the disk, which a loss of power would undo
/// otherwise, and the line with it.
#[test]
fn the_name_of_a_new_file_is_durable_before_its_first_line() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 1000);
    let (synced, _watch) = watch_syncs(|| false);
    add(&file, "a").unwrap();
    let name = format!("directory {}", directory.path().display());
    assert_eq!(*synced.lock().unwrap(), [name, "file".to_owned()]);
}

/// A new file whose name couldn't be made durable is gone again, so that the next line creates it again, and makes its
/// name durable, before it is confirmed.
#[test]
fn a_new_file_whose_name_fails_is_created_again_for_the_next_line() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 1000);
    let fails = Arc::new(AtomicBool::new(true));
    let (synced, _watch) = watch_syncs({
        let fails = Arc::clone(&fails);
        move || fails.load(Ordering::Relaxed)
    });
    let error = add(&file, "a").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::StorageFull);
    assert!(!path.exists(), "the file without a durable name is left");
    fails.store(false, Ordering::Relaxed);
    synced.lock().unwrap().clear();
    add(&file, "b").unwrap();
    let name = format!("directory {}", directory.path().display());
    assert_eq!(*synced.lock().unwrap(), [name, "file".to_owned()]);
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
    add(&file, "a").unwrap_err();
    assert!(!target.exists());
    fs::write(&target, "untouched").unwrap();
    add(&file, "a").unwrap_err();
    assert_eq!(read(&target), "untouched");
    for path in [directory.path(), Path::new("/dev/null")] {
        add(&RecordFile::new(path.to_owned(), 1000), "a").unwrap_err();
    }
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

#[test]
fn many_lines_go_through_as_many_files_as_they_need() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let file = RecordFile::new(path.clone(), 100);
    let all = lines(0..23);
    let (mut rest, mut kept) = (&all[..], Vec::new());
    while !rest.is_empty() {
        let added = file.add(rest);
        assert!(added.failure.is_none() && added.written > 0);
        rest = &rest[added.written..];
        let text = read(&path);
        assert!(text.len() <= 100, "{}", text.len());
        kept.extend(text.lines().map(str::to_owned));
    }
    // 10 bytes each, so three files, and only the last two of them are kept.
    assert_eq!(kept, all);
    assert_eq!(read(&file.earlier()).lines().count(), 10);
    assert_eq!(read(&path).lines().count(), 3);
    // One that is longer than a file has one of its own.
    add(&file, &"x".repeat(200)).unwrap();
    assert_eq!(read(&path).len(), 201);
}

/// A disk that becomes full keeps the lines that are in the file whole, wherever it stops.
#[test]
fn a_full_disk_cuts_no_line() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let (text, ends) = ("\none\ntwo\nthree\n", [5, 9, 15]);
    for room in 0..=text.len() {
        fs::write(&path, "hal").unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let shared = file.try_clone().unwrap();
        let mut left = room;
        let (whole, error) = append(&shared, 3, text, &ends, |part| {
            // In small parts, as a disk may do.
            let bytes = part.len().min(left).min(4);
            if bytes == 0 {
                return Err(ErrorKind::StorageFull.into());
            }
            left -= bytes;
            file.write(&part[..bytes])
        });
        let expected = ends.iter().filter(|end| **end <= room).count();
        assert_eq!(whole, expected, "{room}");
        assert_eq!(error.is_none(), room == text.len(), "{room}");
        let end = whole.checked_sub(1).map_or(0, |last| ends[last]);
        assert_eq!(read(&path), format!("hal{}", &text[..end]), "{room}");
    }
}

/// While one line is written, others arrive. They are written together, and in their order.
#[test]
fn lines_that_wait_are_written_together() {
    let (go_on, blocked) = mpsc::channel::<()>();
    let (sender, calls) = mpsc::channel::<Vec<String>>();
    let writer = Writer::start_with("audit.json".into(), move |lines| {
        if !lines.is_empty() {
            sender.send(lines.to_vec()).unwrap();
            let _ = blocked.recv();
        }
        Added::all(lines)
    });
    let first = writer.add_line("first".to_owned()).unwrap();
    let wait = Duration::from_secs(20);
    assert_eq!(calls.recv_timeout(wait).unwrap(), ["first"]);
    let mut waiting: Vec<_> = lines(0..100)
        .into_iter()
        .map(|line| writer.add_line(line).unwrap())
        .collect();
    go_on.send(()).unwrap();
    first.blocking_recv().unwrap();
    assert_eq!(calls.recv_timeout(wait).unwrap(), lines(0..100));
    // None has its answer before all of them are on the disk.
    for written in &mut waiting {
        written.try_recv().unwrap_err();
    }
    go_on.send(()).unwrap();
    for written in waiting {
        written.blocking_recv().unwrap();
    }
    assert_eq!(calls.try_recv().ok(), None);
    assert_eq!(lock(&writer.state).waiting_bytes, 0);
}

/// Each line ends in one way: those before the one that fails are written, and those after it are tried again.
#[test]
fn a_line_that_fails_takes_no_other_with_it() {
    let (go_on, blocked) = mpsc::channel::<()>();
    let (sender, calls) = mpsc::channel::<usize>();
    let mut results = [(1, 0), (2, 1), (0, 3), (4, 0)].into_iter();
    let writer = Writer::start_with("audit.json".into(), move |lines| {
        if lines.is_empty() {
            return Added::all(lines);
        }
        sender.send(lines.len()).unwrap();
        let _ = blocked.recv();
        let (written, failed) = results.next().unwrap();
        let failure = (failed > 0).then(|| (failed, ErrorKind::StorageFull.into()));
        Added { written, failure }
    });
    let first = writer.add_line("first".to_owned()).unwrap();
    let wait = Duration::from_secs(20);
    assert_eq!(calls.recv_timeout(wait).unwrap(), 1);
    let mut waiting: Vec<_> = lines(0..10)
        .into_iter()
        .map(|line| writer.add_line(line).unwrap())
        .collect();
    go_on.send(()).unwrap();
    first.blocking_recv().unwrap();
    let mut left = calls.recv_timeout(wait).unwrap();
    assert_eq!(left, 10);
    let mut lacks = Vec::new();
    for done in [3, 3] {
        go_on.send(()).unwrap();
        left -= done;
        assert_eq!(calls.recv_timeout(wait).unwrap(), left);
        for written in waiting.drain(..done) {
            written.blocking_recv().unwrap();
        }
        waiting[0].try_recv().unwrap_err();
        lacks.push(lock(&writer.state).missing);
    }
    assert_eq!(lacks, [1, 4]);
    assert!(writer.problem().unwrap().ends_with("only the log has: 4"));
    go_on.send(()).unwrap();
    for written in waiting {
        written.blocking_recv().unwrap();
    }
    assert_eq!(writer.problem(), None);
    assert_eq!(lock(&writer.state).waiting_bytes, 0);
}

/// Whoever hands over a line never waits, and nothing grows without a limit.
#[test]
fn a_disk_that_hangs_holds_up_nobody_else() {
    let (go_on, blocked) = mpsc::channel::<()>();
    let writer = Writer::start_with("audit.json".into(), move |lines| {
        if !lines.is_empty() {
            let _ = blocked.recv();
        }
        Added::all(lines)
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

    // It answers again, and writes what waited, all at once.
    for _ in 0..2 {
        go_on.send(()).unwrap();
    }
    first.blocking_recv().unwrap();
    wait_until(|| lock(&writer.state).waiting_bytes == 0);
    assert_eq!(writer.problem(), None);
}
