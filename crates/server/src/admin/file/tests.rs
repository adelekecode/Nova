use std::{
    fs::{self, File},
    io::{self, ErrorKind, Write as _},
    os::unix::fs::{FileExt as _, MetadataExt, symlink},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use tempfile::tempdir;

use super::{
    Added, Disk, GROUP_BYTES, MAX_WAITING_BYTES, PATIENCE, RecordFile, State, Writer, append, lock,
    to_json,
};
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
    // Another name for a file elsewhere.
    let other = directory.path().join("other");
    fs::write(&other, "untouched").unwrap();
    let path = directory.path().join("hard");
    fs::hard_link(&other, &path).unwrap();
    add(&RecordFile::new(path, 1000), "a").unwrap_err();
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

/// A disk with room for some bytes.
struct SmallDisk(usize);

impl Disk for SmallDisk {
    fn write(&mut self, mut file: &File, bytes: &[u8]) -> io::Result<usize> {
        // In small parts, as a disk may do.
        let count = bytes.len().min(self.0).min(4);
        if count == 0 {
            return Err(ErrorKind::StorageFull.into());
        }
        self.0 -= count;
        file.write(&bytes[..count])
    }
}

/// A disk that becomes full keeps the lines that are in the file whole, wherever it stops.
#[test]
fn a_full_disk_cuts_no_line() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let (text, ends) = ("\none\ntwo\nthree\n", [5, 9, 15]);
    for room in 0..=text.len() {
        fs::write(&path, "hal").unwrap();
        let file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let (whole, error) = append(&file, 3, text, &ends, &mut SmallDisk(room));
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

/// What would be in the file after a power cut.
#[derive(Default)]
struct Durable {
    bytes: Vec<u8>,
    /// From where on the system knows that it has to write.
    dirty: Option<usize>,
}

/// A disk that says what is durable. A synchronization can fail, and the system then forgets what it didn't write, as
/// Linux does.
struct UnsureDisk {
    durable: Arc<Mutex<Durable>>,
    /// What each synchronization waits for, and whether it succeeds. Without a sender, all of them do.
    syncs: mpsc::Receiver<bool>,
    begun: mpsc::Sender<()>,
}

impl Disk for UnsureDisk {
    fn write(&mut self, mut file: &File, bytes: &[u8]) -> io::Result<usize> {
        let length = usize::try_from(file.metadata()?.len()).unwrap();
        self.durable.lock().unwrap().dirty.get_or_insert(length);
        file.write(bytes)
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        let _ = self.begun.send(());
        let succeeds = match self.syncs.recv_timeout(Duration::from_secs(20)) {
            Ok(succeeds) => succeeds,
            Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => panic!("nobody expected this synchronization"),
        };
        let mut bytes = vec![0; usize::try_from(file.metadata()?.len()).unwrap()];
        file.read_exact_at(&mut bytes, 0)?;
        let mut durable = self.durable.lock().unwrap();
        let dirty = durable.dirty.take().unwrap_or(bytes.len());
        durable.bytes.resize(bytes.len(), 0);
        if !succeeds {
            return Err(io::Error::other("the disk is broken"));
        }
        durable.bytes[dirty..].copy_from_slice(&bytes[dirty..]);
        Ok(())
    }

    fn cut(&mut self, file: &File, length: u64) -> io::Result<()> {
        let mut durable = self.durable.lock().unwrap();
        durable.bytes.truncate(usize::try_from(length).unwrap());
        file.set_len(length)
    }
}

/// Returns a writer to a file on such a disk, and what to control it with.
fn start_on_unsure_disk(
    path: &Path,
) -> (
    Writer,
    Arc<Mutex<Durable>>,
    mpsc::Sender<bool>,
    mpsc::Receiver<()>,
) {
    let (durable, (go_on, syncs), (begun, begins)) =
        (Arc::default(), mpsc::channel(), mpsc::channel());
    let mut disk = UnsureDisk {
        durable: Arc::clone(&durable),
        syncs,
        begun,
    };
    let file = RecordFile::new(path.to_owned(), 1_000_000);
    let writer = Writer::start_with(path.to_owned(), move |lines| {
        if lines.is_empty() {
            Added::all(lines)
        } else {
            file.add_with(lines, &mut disk)
        }
    });
    (writer, durable, go_on, begins)
}

#[test]
fn a_line_is_durable_and_not_only_written_once_its_client_goes_on() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let (writer, durable, go_on, _begins) = start_on_unsure_disk(&path);
    // Every synchronization succeeds at once.
    drop(go_on);
    thread::scope(|scope| {
        for client in 0..8 {
            let (writer, durable) = (&writer, &durable);
            scope.spawn(move || {
                for line in lines(client * 100..client * 100 + 50) {
                    let written = writer.add_line(line.clone()).unwrap();
                    written.blocking_recv().unwrap();
                    let text = String::from_utf8(durable.lock().unwrap().bytes.clone()).unwrap();
                    assert!(text.lines().any(|durable| durable == line), "{line}");
                }
            });
        }
    });
    assert_eq!(writer.problem(), None);
}

/// A synchronization that succeeds later says nothing about what an earlier one lost.
#[test]
fn all_lines_of_a_failed_synchronization_are_missing_for_good() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("audit.json");
    let (writer, durable, go_on, begins) = start_on_unsure_disk(&path);
    let wait = Duration::from_secs(20);
    let first = writer.add_line("first".to_owned()).unwrap();
    begins.recv_timeout(wait).unwrap();
    let mut group: Vec<_> = lines(0..3)
        .into_iter()
        .map(|line| writer.add_line(line).unwrap())
        .collect();
    go_on.send(true).unwrap();
    first.blocking_recv().unwrap();
    begins.recv_timeout(wait).unwrap();
    for written in &mut group {
        written.try_recv().unwrap_err();
    }
    go_on.send(false).unwrap();
    for written in group {
        written.blocking_recv().unwrap();
    }
    let problem = writer.problem().unwrap();
    assert!(
        problem.contains("the disk is broken") && problem.ends_with("only the log has: 3"),
        "{problem}"
    );

    let later = writer.add_line("later".to_owned()).unwrap();
    go_on.send(true).unwrap();
    later.blocking_recv().unwrap();
    // Neither a hole nor a line that may not be there.
    let durable = String::from_utf8(durable.lock().unwrap().bytes.clone()).unwrap();
    assert_eq!(durable, "first\nlater\n");
    assert_eq!(read(&path), durable);
}

/// A server that ends after a number of steps. Each byte that is written is one.
struct EndingServer(usize);

impl EndingServer {
    fn step(&mut self) -> io::Result<()> {
        self.0 = self.0.checked_sub(1).ok_or(ErrorKind::BrokenPipe)?;
        Ok(())
    }
}

impl Disk for EndingServer {
    fn write(&mut self, mut file: &File, bytes: &[u8]) -> io::Result<usize> {
        self.step()?;
        file.write(&bytes[..1])
    }

    fn sync(&mut self, _: &File) -> io::Result<()> {
        self.step()
    }

    fn cut(&mut self, file: &File, length: u64) -> io::Result<()> {
        self.step()?;
        file.set_len(length)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.step()?;
        fs::rename(from, to)
    }
}

/// Wherever a server ends in a group, also between two files, the lines that it confirmed are whole and in order, and
/// so are those of the next server.
#[test]
fn a_server_that_ends_in_a_group_mixes_no_lines() {
    let (group, next) = (lines(0..15), lines(100..102));
    // 10 bytes each, in files of 100, with two synchronizations and the way from one file to the other.
    let all_steps = 15 * 10 + 3;
    for steps in 0..=all_steps {
        let directory = tempdir().unwrap();
        let file = RecordFile::new(directory.path().join("audit.json"), 100);
        let mut server = EndingServer(steps);
        let mut confirmed = 0;
        while confirmed < group.len() {
            let added = file.add_with(&group[confirmed..], &mut server);
            confirmed += added.written;
            if added.failure.is_some() {
                break;
            }
        }
        assert_eq!(confirmed == group.len(), steps == all_steps, "{steps}");
        let mut rest = &next[..];
        while !rest.is_empty() {
            rest = &rest[file.add(rest).written..];
        }

        let earlier = fs::read_to_string(file.earlier()).unwrap_or_default();
        let latest = read(&file.path);
        let found: Vec<_> = earlier.lines().chain(latest.lines()).collect();
        let whole = group.iter().zip(&found).take_while(|(a, b)| a == b).count();
        assert!(whole >= confirmed, "{steps}: {found:?}");
        // At most one was cut off, on a line of its own.
        let (cut, last) = found[whole..].split_at(found.len() - whole - next.len());
        assert!(cut.len() <= 1, "{steps}: {found:?}");
        assert!(cut.iter().all(|cut| group[whole].starts_with(cut)));
        assert_eq!(last, next, "{steps}");
    }
}

#[test]
fn a_group_takes_little_memory() {
    let directory = tempdir().unwrap();
    let file = RecordFile::new(directory.path().join("audit.json"), 10_000_000);
    let line = "x".repeat(999);
    let added = file.add(&vec![line; 500]);
    assert!(added.failure.is_none());
    assert_eq!(added.written, GROUP_BYTES / 1000);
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
