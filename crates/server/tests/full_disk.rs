//! Runs a server on a disk that is really full.

mod support;

use std::{
    env,
    fmt::Write as _,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime},
};

use support::{ServerProcess, ready_address};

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
#[expect(
    clippy::disallowed_methods,
    reason = "it fills a real disk, which only the system can say is full"
)]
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

// A replica that puts a copy in place on a full disk.

/// The points of the primary, in segments of this many, so that a new replica needs a copy of them.
const COPY_POINTS: usize = 200_000;
const COPY_SEGMENT_POINTS: usize = 1_000;
const COPY_TIME: i64 = 1_700_000_000_000;
/// How long after the replica begins to put the copy in place it is killed, so that it stops at a different moment.
const KILLED_AFTER: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_millis(2),
    Duration::from_millis(10),
    Duration::from_millis(40),
    Duration::from_millis(200),
];
/// How long a replica has to follow, or to say that it waits, before the test makes room.
const OUTCOME: Duration = Duration::from_secs(10);
const START_WAITS: &str = "the disk is full, so the start waits";
const PUTS_IN_PLACE: &str = "putting the copy from the primary in place";

/// A server whose output a thread collects, so that a test can look at it while the server says nothing.
struct Watched {
    child: Child,
    written: Arc<Mutex<String>>,
}

impl Watched {
    fn start(data: &Path, config: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nova-server"));
        for (name, _) in env::vars_os() {
            if name.to_str().is_none_or(|name| name.starts_with("NOVA_")) {
                command.env_remove(name);
            }
        }
        let mut child = command
            .env("NO_COLOR", "1")
            .args(["--no-banner", "--listen", "127.0.0.1:0", "--data-dir"])
            .arg(data)
            .arg("--config")
            .arg(config)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start server");
        let output = BufReader::new(child.stdout.take().expect("server output"));
        let written = Arc::new(Mutex::new(String::new()));
        let collected = Arc::clone(&written);
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let mut collected = collected.lock().unwrap_or_else(PoisonError::into_inner);
                collected.push_str(&line);
                collected.push('\n');
            }
        });
        Self { child, written }
    }

    fn written(&self) -> String {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The address that it last said it is ready on.
    fn address(&self) -> Option<SocketAddr> {
        let written = self.written();
        written
            .contains("Nova is ready")
            .then(|| ready_address(&written))
    }

    /// How many points of `cpu` it has, if it answers.
    fn points(&self) -> Option<usize> {
        let stream = TcpStream::connect(self.address()?).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut stream = BufReader::new(stream);
        let end = COPY_TIME + i64::try_from(COPY_POINTS).unwrap();
        stream
            .get_mut()
            .write_all(format!("QUERY cpu {COPY_TIME} {end} COUNT COMBINED\n").as_bytes())
            .ok()?;
        let mut answer = String::new();
        stream.read_line(&mut answer).ok()?;
        if answer.starts_with("SERIES 0") {
            return Some(0);
        }
        answer.trim_end().rsplit(' ').next()?.parse().ok()
    }

    /// Ends it with `SIGKILL` at once.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Waits until it has every point of the primary.
    fn wait_for_every_point(&self, when: &str) {
        let started = Instant::now();
        while self.points() != Some(COPY_POINTS) {
            assert!(
                started.elapsed() < PATIENCE,
                "{when}, the replica has {:?} of {COPY_POINTS} points: {}",
                self.points(),
                self.written()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Stops it as a person or systemd would, and checks that it ends cleanly.
    fn stop(mut self) {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}: {}", self.written());
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a replica that was killed while it put a copy in place left of it.
fn left_of_copy(data: &Path) -> String {
    let mut left = Vec::new();
    for name in ["incoming", "installing", "MOVING-COPY", "COPIED"] {
        if data.join(name).exists() {
            left.push(name);
        }
    }
    left.join(", ")
}

/// Starts a primary in `directory` that keeps no logs for replicas, so that a new one needs a copy, and writes its
/// points.
fn primary_with_points(directory: &Path) -> Watched {
    let primary_config = directory.join("nova.toml");
    fs::write(
        &primary_config,
        format!(
            "replication = true\nreplication_log_bytes = 0\nmax_segment_points = {COPY_SEGMENT_POINTS}\n"
        ),
    )
    .unwrap();
    let primary = Watched::start(&directory.join("data"), &primary_config);
    wait_until("the primary is ready", || primary.address().is_some());
    let primary_address = primary.address().unwrap();
    let mut client = Client::open(primary_address);
    for first in (0..COPY_POINTS).step_by(BATCH_POINTS) {
        let mut command = "BATCH".to_owned();
        for point in first..first + BATCH_POINTS {
            // Values that don't compress to almost nothing, so that the copy has a size.
            let value = f64::from(u32::try_from(point).unwrap()).sqrt();
            write!(
                command,
                " cpu {} {value}",
                COPY_TIME + i64::try_from(point).unwrap()
            )
            .unwrap();
        }
        assert_eq!(client.send(&command), "OK");
    }
    wait_until("the primary has its points", || {
        primary.points() == Some(COPY_POINTS)
    });
    primary
}

/// A new replica that is killed while it puts a copy of its primary in place, at different moments, and starts again
/// on a disk that is full, goes on by itself once there is room, with every point of the primary. In at least one case,
/// the start that finishes putting the copy in place found the disk full and waited.
#[test]
fn a_replica_that_stopped_putting_a_copy_in_place_goes_on_after_a_full_disk() {
    let Some((disk, _turn)) = test_disk() else {
        return;
    };
    let disk = Path::new(&disk);
    // Its disk isn't the one that fills.
    let primary_directory = tempfile::Builder::new()
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let primary = primary_with_points(primary_directory.path());
    let primary_address = primary.address().unwrap();
    let replica_config = disk.join("replica.toml");
    fs::write(
        &replica_config,
        format!("replica_of = \"{primary_address}\"\nreplica_name = \"on-a-full-disk\"\n"),
    )
    .unwrap();
    let filler = disk.join("filler");
    let mut waited = Vec::new();
    for after in KILLED_AFTER {
        let data = disk.join(format!("replica-{}", after.as_millis()));
        let mut replica = Watched::start(&data, &replica_config);
        let began = Instant::now();
        while !replica.written().contains(PUTS_IN_PLACE) {
            assert!(
                began.elapsed() < PATIENCE,
                "no copy came: {}",
                replica.written()
            );
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(after);
        replica.kill();
        let left = left_of_copy(&data);
        fill_disk(&filler);

        let replica = Watched::start(&data, &replica_config);
        let began = Instant::now();
        while began.elapsed() < OUTCOME
            && replica.points() != Some(COPY_POINTS)
            && !replica.written().contains(START_WAITS)
        {
            thread::sleep(Duration::from_millis(50));
        }
        let written = replica.written();
        let outcome = if let Some(line) = written.lines().find(|line| line.contains(START_WAITS)) {
            assert!(
                replica.points().is_none(),
                "a start that waits answers clients"
            );
            waited.push(after);
            format!("the start waits: {line}")
        } else if replica.points() == Some(COPY_POINTS) {
            "it started on the full disk with every point".to_owned()
        } else {
            let warned = written
                .lines()
                .filter(|line| line.contains("WARN") || line.contains("ERROR"));
            format!("neither: {}", warned.collect::<Vec<_>>().join(" | "))
        };
        println!("killed {after:?} after it began, leaving [{left}]: {outcome}");
        let room = Instant::now();
        fs::remove_file(&filler).unwrap();
        replica.wait_for_every_point(&format!(
            "killed {after:?} after it began, once there is room"
        ));
        println!(
            "killed {after:?} after it began: it followed {:?} after there was room",
            room.elapsed()
        );
        replica.stop();
        fs::remove_dir_all(&data).unwrap();
    }
    primary.stop();
    assert!(
        !waited.is_empty(),
        "no start that finished putting the copy in place found the disk full"
    );
}
