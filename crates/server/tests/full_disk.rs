//! Runs a server on a disk that is really full.

mod support;

use std::{
    env,
    fmt::Write as _,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use support::ServerProcess;

const PATIENCE: Duration = Duration::from_secs(30);
/// Once writes go on, what has expired can wait for the next time that Nova looks for it, which is once a minute.
const NEXT_ROUND: Duration = Duration::from_secs(60);
const SEGMENT_POINTS: usize = 20_000;
const POINTS: usize = 20 * SEGMENT_POINTS;
const BATCH_POINTS: usize = 500;

struct Client(BufReader<TcpStream>);

impl Client {
    fn open(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        Self(BufReader::new(stream))
    }

    fn send(&mut self, command: &str) -> String {
        let command = format!("{command}\n");
        self.0.get_mut().write_all(command.as_bytes()).unwrap();
        let mut response = String::new();
        self.0.read_line(&mut response).unwrap();
        response.trim_end().to_owned()
    }
}

fn start(directory: &Path, retention: &str) -> (ServerProcess, Client) {
    let arguments = [
        // The disk always counts as filling up, so space is kept from the start.
        "--warn-free-disk-bytes=1000000000000",
        "--min-free-disk-bytes=1000000",
        "--max-segment-points=20000",
        "--expiry-delay-ms=0",
        retention,
    ];
    let mut server = ServerProcess::spawn_with(directory, &arguments);
    let client = Client::open(server.wait_until_ready());
    (server, client)
}

fn now() -> u128 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_millis()
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "waited for: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Returns the names and sizes of everything in a directory.
fn sizes(directory: &Path) -> Vec<(String, u64)> {
    let entries = fs::read_dir(directory).unwrap().map(Result::unwrap);
    let mut found: Vec<_> = entries
        .map(|entry| {
            let bytes = entry.metadata().map_or(0, |metadata| metadata.len());
            (entry.file_name().to_string_lossy().into_owned(), bytes)
        })
        .collect();
    found.sort();
    found
}

/// Returns the size of all segment files.
fn segment_bytes(directory: &Path) -> u64 {
    let entries = fs::read_dir(directory.join("segments")).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    paths
        .filter(|path| path.extension().is_some_and(|found| found == "seg"))
        .filter_map(|path| fs::metadata(path).ok())
        .map(|metadata| metadata.len())
        .sum()
}

fn files(directory: &Path, extension: &str) -> usize {
    let entries = fs::read_dir(directory).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    paths
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .count()
}

/// Writes to a file until not a single byte is left.
fn fill_disk(path: &Path) {
    let mut file = File::create(path).unwrap();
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
}

/// When the disk fills up.
#[derive(Clone, Copy, PartialEq)]
enum Filled {
    /// While the server runs and writes, which can use the space that it keeps.
    Running,
    /// While the server is stopped.
    Stopped,
    /// While the server is stopped, after another program used the space that it kept.
    StoppedWithoutReserve,
}

/// Tests on `NOVA_TEST_DISK` take turns, since one fills the disk.
static TEST_DISK: Mutex<()> = Mutex::new(());

/// `NOVA_TEST_DISK` is a directory on a disk that this test can fill up. About 64 MiB are enough.
fn test_disk() -> Option<(std::ffi::OsString, MutexGuard<'static, ()>)> {
    let Some(disk) = env::var_os("NOVA_TEST_DISK") else {
        println!("skipped, since NOVA_TEST_DISK isn't set");
        return None;
    };
    Some((
        disk,
        TEST_DISK.lock().unwrap_or_else(PoisonError::into_inner),
    ))
}

#[test]
fn a_full_disk_recovers_once_data_expires() {
    if let Some((disk, _turn)) = test_disk() {
        recovers_once_data_expires(Path::new(&disk), Filled::Running);
    }
}

#[test]
fn a_disk_that_fills_up_while_stopped_recovers() {
    if let Some((disk, _turn)) = test_disk() {
        recovers_once_data_expires(Path::new(&disk), Filled::Stopped);
    }
}

#[test]
fn a_full_disk_recovers_without_the_space_that_was_kept() {
    if let Some((disk, _turn)) = test_disk() {
        recovers_once_data_expires(Path::new(&disk), Filled::StoppedWithoutReserve);
    }
}

/// APFS reports free space that can't be used, so this shows whether enough is kept.
#[cfg(target_os = "macos")]
#[test]
fn a_full_disk_recovers_on_a_mac() {
    on_a_mac(Filled::Running);
}

#[cfg(target_os = "macos")]
#[test]
fn a_disk_that_fills_up_while_stopped_recovers_on_a_mac() {
    on_a_mac(Filled::Stopped);
}

/// Not even an empty file fits then, while APFS still reports some free space.
#[cfg(target_os = "macos")]
#[test]
fn a_full_disk_recovers_on_a_mac_without_the_space_that_was_kept() {
    on_a_mac(Filled::StoppedWithoutReserve);
}

#[cfg(target_os = "macos")]
fn on_a_mac(filled: Filled) {
    if let Some(image) = image::Image::attach() {
        recovers_once_data_expires(&image.mounted, filled);
    } else {
        println!("skipped, since there is no hdiutil");
    }
}

/// Writes recent points in batches until one is refused. Returns how many were confirmed.
fn write_until_refused(client: &mut Client, mut timestamp: u128) -> usize {
    let mut confirmed = 0;
    // More than the whole disk holds, so this ends.
    let mut bytes = 0;
    loop {
        let mut command = "BATCH".to_owned();
        for _ in 0..BATCH_POINTS {
            write!(command, " cpu {timestamp} 1").unwrap();
            timestamp += 1;
        }
        bytes += command.len();
        assert!(bytes < 64 << 20, "writes were never refused");
        let answer = client.send(&command);
        if answer != "OK" {
            assert!(answer.starts_with("ERR DISK_FULL "), "{answer}");
            return confirmed;
        }
        confirmed += BATCH_POINTS;
    }
}

fn recovers_once_data_expires(disk: &Path, filled: Filled) {
    let disk = tempfile::tempdir_in(disk).unwrap();
    let directory = disk.path().join("data");
    let (mut server, mut client) = start(&directory, "--retention=forever");
    // Nothing is deleted without a point that is newer. This one is in the last segment.
    let recent_batch = POINTS / BATCH_POINTS - 1;
    // Numbers that hardly get smaller.
    let mut value = 1_u32;
    for batch in 0..POINTS / BATCH_POINTS {
        let mut command = "BATCH".to_owned();
        for point in 0..BATCH_POINTS {
            value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mut timestamp = (batch * BATCH_POINTS + point) as u128;
            if batch == recent_batch && point == 0 {
                timestamp = now();
            }
            write!(command, " cpu {timestamp} {}", f64::from(value).sqrt()).unwrap();
        }
        assert_eq!(client.send(&command), "OK");
    }
    // This starts a new log, so that the last segment is written.
    assert_eq!(client.send(&format!("WRITE cpu {} 1", now() + 1)), "OK");
    wait_until("the space for later", || directory.join("RESERVE").exists());
    // The first log stays as a note for earlier versions.
    wait_until("an almost empty log", || files(&directory, "wal") <= 2);
    let count = format!("QUERY cpu 0 {} COUNT", i64::MAX);
    // The two recent points so far.
    let mut recent = 2;
    if filled == Filled::Running {
        fill_disk(&disk.path().join("filler"));
        // The last block of the log, or the space that the server gave up, can still have room.
        recent += write_until_refused(&mut client, now() + 2);
    }
    let all = client.send(&count);
    assert!(all.ends_with(&format!(" {}", POINTS - 1 + recent)), "{all}");
    server.kill();
    // Another program fills the disk while the server is stopped. A running server could use the space it keeps before
    // the disk is full, and then not have it at the start.
    if filled == Filled::StoppedWithoutReserve {
        fs::remove_file(directory.join("RESERVE")).unwrap();
    }
    if filled != Filled::Running {
        fill_disk(&disk.path().join("filler"));
    }
    let stored = segment_bytes(&directory);

    // It can start like this. Deleting what has expired then makes room.
    let (mut server, mut client) = start(&directory, "--retention=1d");
    let started = Instant::now();
    loop {
        let answer = client.send(&format!("WRITE other {} 1", now()));
        if answer == "OK" {
            break;
        }
        if started.elapsed() >= PATIENCE {
            server.kill();
            let (_, output) = server.wait_for_exit();
            panic!(
                "waited for writes, the last answer was: {answer}\nwhat the server wrote:\n{output}"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
    // Only the recent points are left.
    let left = client.send(&count);
    assert!(left.ends_with(&format!(" {recent}")), "{left}");
    // The files of the expired points are gone. The recent points can be in several small segments: writes went on
    // until the disk was full, or points that were written while room was being made were moved to disk apart. Merging
    // so few points makes no room, so nothing has to.
    let patience = if filled == Filled::Running {
        PATIENCE
    } else {
        NEXT_ROUND + PATIENCE
    };
    let started = Instant::now();
    while segment_bytes(&directory) >= stored / 10 {
        if started.elapsed() >= patience {
            let points = client.send(&count);
            let found = [&directory, &directory.join("segments")].map(|place| sizes(place));
            server.kill();
            let (_, output) = server.wait_for_exit();
            panic!(
                "waited for the space of expired points, and found {found:?}\nwith the points: {points}\nwhat the \
                 server wrote:\n{output}"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
    // The recent points are still there without those files.
    let left = client.send(&count);
    assert!(left.ends_with(&format!(" {recent}")), "{left}");
    server.kill();
}

#[cfg(target_os = "macos")]
mod image {
    use std::{
        io::ErrorKind,
        path::PathBuf,
        process::{Child, Command, Stdio},
    };

    use tempfile::TempDir;

    /// Waits until nobody has the other end of its input anymore, which is so however the test ends. Signals from the
    /// terminal reach it too, but must not stop it.
    const CLEAN_UP: &str = r#"
        trap '' INT TERM HUP
        cat
        # The server outlives a test that was killed.
        pkill -KILL -f "$1/mounted/"
        for attempt in 1 2 3 4 5; do
            mount | grep -qF "$1/mounted" || break
            hdiutil detach -quiet -force "$1/mounted" && break
            sleep 1
        done
        rm -f "$1/disk.dmg"
        rmdir "$1/mounted" "$1"
    "#;

    /// A disk of 64 MB in a file. It is removed at the end, also if the test fails or is interrupted.
    pub struct Image {
        pub mounted: PathBuf,
        cleaner: Child,
    }

    impl Image {
        /// Returns `None` if the system can't do this.
        pub fn attach() -> Option<Self> {
            match Command::new("hdiutil").arg("info").output() {
                Err(error) if error.kind() == ErrorKind::NotFound => return None,
                found => drop(found.unwrap()),
            }
            let directory = TempDir::new().unwrap().keep().canonicalize().unwrap();
            let cleaner = Command::new("sh")
                .args(["-c", CLEAN_UP, "sh"])
                .arg(&directory)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let image = Self {
                mounted: directory.join("mounted"),
                cleaner,
            };
            std::fs::create_dir(&image.mounted).unwrap();
            let file = directory.join("disk.dmg");
            let run = |command: &mut Command| {
                let output = command.output().unwrap();
                assert!(output.status.success(), "{output:?}");
            };
            run(Command::new("hdiutil")
                .args(["create", "-quiet", "-size", "64m", "-fs", "APFS"])
                .args(["-volname", "nova-test"])
                .arg(&file));
            run(Command::new("hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .args([&image.mounted, &file]));
            Some(image)
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            drop(self.cleaner.stdin.take());
            let _ = self.cleaner.wait();
        }
    }
}
