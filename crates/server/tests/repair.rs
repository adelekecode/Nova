//! Runs the real server binary's `repair` command against damaged databases.

mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use nova_engine::{
    Description, Engine, EngineLimits, MemoryLimits, Rollup, RollupFunctions, RollupOutput,
    list_segments,
};
use nova_types::{Point, Retention, Selector, SeriesKey};
use nova_wal::to_earlier_format;
use support::ServerProcess;
use tempfile::{TempDir, tempdir};

/// Lets only one of these tests run at a time.
///
/// A process that one of them starts holds copies of all open files for a moment, which includes the lock
/// of a database that another one has open. That database would stay locked after it was closed.
fn run_alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run(data_directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        // Another server on this machine can use the usual port.
        .env("NOVA_LISTEN", "127.0.0.1:0")
        .args(arguments)
        .arg("--data-dir")
        .arg(data_directory)
        .output()
        .unwrap()
}

fn rollup_of_cpu() -> Rollup {
    let selector: Selector = "cpu".parse().unwrap();
    Rollup {
        name: Rollup::default_name(&selector.metric, 60_000),
        selector,
        width_ms: 60_000,
        functions: RollupFunctions::ALL,
        retention: Retention::FOREVER,
        output: RollupOutput::Named,
    }
}

/// Creates a database of three writes whose second write is damaged.
fn damaged_database() -> TempDir {
    let directory = tempdir().unwrap();
    let series = "cpu".parse::<SeriesKey>().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    let mut lengths = Vec::new();
    for timestamp in [100, 200, 300] {
        engine
            .write(series.clone(), &Point::new(timestamp, 1.5))
            .unwrap();
        lengths.push(fs::read(engine.wal_path()).unwrap().len());
    }
    let wal_path = engine.wal_path();
    drop(engine);

    let mut log = fs::read(&wal_path).unwrap();
    log[lengths[1] - 1] ^= 1;
    fs::write(wal_path, log).unwrap();
    directory
}

#[test]
fn a_damaged_database_starts_by_itself() {
    let _alone = run_alone();
    let directory = damaged_database();
    let wal_path = directory.path().join("nova.wal");
    let damaged = fs::read(&wal_path).unwrap();
    let mut server = ServerProcess::spawn(directory.path());
    let mut client = TcpStream::connect(server.wait_until_ready()).unwrap();
    client.write_all(b"INFO\n").unwrap();
    let mut info = String::new();
    BufReader::new(client).read_line(&mut info).unwrap();
    let missing = " segments_unusable=0 gaps=0 points_missing=0 damaged_logs=1";
    assert!(info.trim_end().ends_with(missing), "{info}");
    server.kill();
    // Every intact write is there, and the log is kept as it is. Once its points are in a segment, which can be the case
    // by now, it has another name.
    let renamed = directory.path().join("nova.wal.damaged-1");
    let kept = if renamed.exists() { renamed } else { wal_path };
    assert_eq!(fs::read(kept).unwrap(), damaged);
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(
        engine
            .range(&"cpu".parse::<SeriesKey>().unwrap(), 0, 400)
            .unwrap(),
        vec![Point::new(100, 1.5), Point::new(300, 1.5)]
    );
    let damaged_logs = engine.status().damaged_logs;
    assert_eq!(damaged_logs.len(), 1);
    assert_eq!((damaged_logs[0].writes, damaged_logs[0].points), (2, 2));
}

#[test]
fn damaged_database_can_be_checked_repaired_and_started() {
    let _alone = run_alone();
    let directory = damaged_database();
    let wal_path = directory.path().join("nova.wal");
    let damaged = fs::read(&wal_path).unwrap();

    let check = run(directory.path(), &["repair"]);
    let output = String::from_utf8(check.stdout).unwrap();
    assert_eq!(check.status.code(), Some(2), "{output}");
    assert!(output.contains("2 points in 2 writes"), "{output}");
    assert!(output.contains("checksum mismatch"), "{output}");
    assert_eq!(fs::read(&wal_path).unwrap(), damaged);

    let repair = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repair.status.code(), Some(0));
    let backup = directory.path().join("nova.wal.damaged-1");
    assert_eq!(fs::read(backup).unwrap(), damaged);
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(0));

    let mut server = ServerProcess::spawn(directory.path());
    server.wait_until_ready();
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(1));
    server.kill();
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(
        engine
            .range(&"cpu".parse::<SeriesKey>().unwrap(), 0, 400)
            .unwrap(),
        vec![Point::new(100, 1.5), Point::new(300, 1.5)]
    );
}

/// Checks each of these, which must not change the log.
fn check_refused(directory: &Path, log: &[u8], cases: &[(&[&str], i32, &str)], list: &[String]) {
    for (arguments, status, message) in cases {
        let output = run(directory, arguments);
        let text = text(&output);
        assert_eq!(output.status.code(), Some(*status), "{text}");
        for expected in list.iter().map(String::as_str).chain([*message]) {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert_eq!(fs::read(directory.join("nova.wal")).unwrap(), log);
    }
}

#[test]
fn records_from_a_newer_version_are_listed_and_only_dropped_on_request() {
    let _alone = run_alone();
    let directory = damaged_database();
    let wal_path = directory.path().join("nova.wal");
    // Only a log in the current format can have them, and a repair writes one.
    let repaired = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repaired.status.code(), Some(0));
    let mut log = fs::read(&wal_path).unwrap();
    let salt = u32::from_le_bytes(log[16..20].try_into().unwrap());
    let payload = b"\x00\xFF";
    let fields = [2, crc32fast::hash(payload)].map(u32::to_le_bytes).concat();
    let mut checksum = crc32fast::Hasher::new_with_initial(salt);
    checksum.update(&fields);
    let unknown = [&fields[..], &checksum.finalize().to_le_bytes()[..], payload].concat();
    let start = log.len();
    log.extend(&unknown);
    log.extend(&unknown);
    fs::write(&wal_path, &log).unwrap();

    let list = [
        "Newer version   2 records".to_owned(),
        format!("bytes {start} to {}\n", start + unknown.len() - 1),
        format!("bytes {} to {}\n", log.len() - unknown.len(), log.len() - 1),
        "2 points in 2 writes".to_owned(),
    ];
    let cases: [(&[&str], _, _); 3] = [
        (&["repair"], 2, "Nothing was changed."),
        (&["repair", "--apply"], 1, "were not changed"),
        (
            &["repair", "--drop-unknown-records"],
            2,
            "the same command with --apply",
        ),
    ];
    check_refused(directory.path(), &log, &cases, &list);

    let output = run(
        directory.path(),
        &["repair", "--apply", "--drop-unknown-records"],
    );
    let text = text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains(&list[1]), "{text}");
    let backup = directory.path().join("nova.wal.damaged-2");
    assert_eq!(fs::read(backup).unwrap(), log);
    let engine = Engine::open(directory.path()).unwrap();
    let series = "cpu".parse::<SeriesKey>().unwrap();
    assert_eq!(engine.range(&series, 0, 400).unwrap().len(), 2);
}

#[test]
fn a_log_with_a_damaged_start_is_only_repaired_if_its_format_is_known() {
    let _alone = run_alone();
    let directory = damaged_database();
    let wal_path = directory.path().join("nova.wal");
    let earlier = to_earlier_format(&fs::read(&wal_path).unwrap());
    let repaired = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repaired.status.code(), Some(0));
    let current = fs::read(&wal_path).unwrap();

    // Both copies of the salt are gone.
    let mut log = current;
    log[12..4108].fill(0xAA);
    fs::write(&wal_path, &log).unwrap();
    let message = "can't be repaired. Restore a backup.";
    let cases: [(&[&str], _, _); 3] = [
        (&["repair", "--apply"], 1, "can't tell which format"),
        (&["repair", "--assume-log-format", "current"], 2, message),
        (
            &["repair", "--apply", "--assume-log-format", "current"],
            1,
            message,
        ),
    ];
    check_refused(directory.path(), &log, &cases, &[]);

    log = [&[0xAA; 5000], &earlier[..]].concat();
    fs::write(&wal_path, &log).unwrap();
    let list = ["so the format is unclear".to_owned()];
    let cases: [(&[&str], _, _); 3] = [
        (&["repair"], 2, "Nothing was changed."),
        (&["repair", "--apply"], 1, "--assume-log-format earlier"),
        (
            &["repair", "--assume-log-format", "earlier"],
            2,
            "2 points in 2 writes",
        ),
    ];
    check_refused(directory.path(), &log, &cases, &list);

    let output = run(
        directory.path(),
        &["repair", "--apply", "--assume-log-format", "earlier"],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let engine = Engine::open(directory.path()).unwrap();
    let series = "cpu".parse::<SeriesKey>().unwrap();
    assert_eq!(engine.range(&series, 0, 400).unwrap().len(), 2);
}

/// Creates a database whose second segment has a damaged block, and returns the path of that segment.
fn database_with_damaged_segment() -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let options = EngineLimits {
        memory: MemoryLimits {
            segment_points: 2,
            ..MemoryLimits::default()
        },
        ..EngineLimits::default()
    };
    let engine = Engine::open_with_limits(directory.path(), options).unwrap();
    let write = |name: &str, timestamp, value| {
        let series = name.parse::<SeriesKey>().unwrap();
        engine.write(series, &Point::new(timestamp, value)).unwrap();
    };
    // Reads already use a segment before the manifest lists it. If the engine closes between these, the
    // next start writes it again from the log. The manifest takes 32 bytes, and 8 for each segment.
    let manifest = directory.path().join("segments/MANIFEST");
    let listed = || (fs::metadata(&manifest).unwrap().len() - 32) / 8;
    // Every two points fill a segment.
    for (count, value) in [(1, 1.5), (2, 2.5)] {
        write("cpu", 100, value);
        write("mem", 200, value);
        let deadline = Instant::now() + Duration::from_secs(30);
        while listed() < count {
            assert!(Instant::now() < deadline, "no segment was committed");
            thread::sleep(Duration::from_millis(5));
        }
    }
    drop(engine);

    let newest = list_segments(directory.path()).unwrap().swap_remove(1);
    let segment = newest.segment.unwrap();
    // Series are sorted, so the first block belongs to `cpu`.
    let series = segment.series().next().unwrap();
    let block = series.blocks(i64::MIN, i64::MAX).next().unwrap();
    let position = usize::try_from(block.file_range().start).unwrap();
    let path = newest.path;
    let mut contents = fs::read(&path).unwrap();
    contents[position] ^= 1;
    fs::write(&path, contents).unwrap();
    (directory, path)
}

fn text(output: &Output) -> String {
    let streams = [&output.stdout, &output.stderr].map(|bytes| String::from_utf8_lossy(bytes));
    streams.concat()
}

#[test]
fn segments_can_be_listed_checked_and_repaired() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let damaged = fs::read(&path).unwrap();

    let list = run(directory.path(), &["segments", "--series"]);
    let output = text(&list);
    assert_eq!(list.status.code(), Some(0), "{output}");
    for expected in [
        &path.display().to_string(),
        "Times           100 to 200",
        "cpu: 1 point from 100 to 100",
        "2 segments, 4 points",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let output = text(&run(directory.path(), &["segments"]));
    assert!(!output.contains("cpu"), "{output}");

    let check = run(directory.path(), &["repair"]);
    let output = text(&check);
    assert_eq!(check.status.code(), Some(2), "{output}");
    for expected in [
        "2, of which 1 damaged",
        "1 point in 1 of 2 blocks",
        "1 point from 100 to 100",
        "checksum mismatch",
        "1 value from 100 to 100",
        "100 1.5",
        "Nothing was changed",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    // The timestamps are from 1970, so no visible point is lost if there is any limit.
    let output = text(&run(directory.path(), &["repair", "--retention", "1d"]));
    let expected = "nothing visible: 1 point from 100 to 100, which have expired";
    assert!(output.contains(expected), "{output}");
    assert_eq!(fs::read(&path).unwrap(), damaged);

    let repair = run(directory.path(), &["repair", "--apply"]);
    let output = text(&repair);
    assert_eq!(repair.status.code(), Some(0), "{output}");
    let mut backup = path.into_os_string();
    backup.push(".damaged-1");
    assert!(output.contains(backup.to_str().unwrap()), "{output}");
    assert_eq!(fs::read(&backup).unwrap(), damaged);
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(0));

    let engine = Engine::open(directory.path()).unwrap();
    let read = |name: &str| {
        let series = name.parse::<SeriesKey>().unwrap();
        engine.range(&series, 0, 400).unwrap()
    };
    assert_eq!(read("cpu"), [Point::new(100, 1.5)]);
    assert_eq!(read("mem"), [Point::new(200, 2.5)]);
}

/// Adds a series with one block of one point to a segment of version 1. `smallest` is what the index says about
/// its value.
fn add_series(blocks: &mut Vec<u8>, index: &mut Vec<u8>, name: &str, point: &Point, smallest: f64) {
    let timestamp = point.timestamp.to_le_bytes();
    let value = point.value.to_le_bytes();
    // A column that starts with a zero holds every number in full.
    let block = [&[0][..], &timestamp, &[0], &value].concat();
    index.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
    index.extend(name.as_bytes());
    // No labels, one block.
    index.extend([0, 0, 1, 0, 0, 0]);
    index.extend([timestamp, timestamp].concat());
    index.extend([1, 0, 0, 0]);
    index.extend([smallest.to_le_bytes(), value].concat());
    index.extend([9, 0, 0, 0, 9, 0, 0, 0]);
    index.extend(crc32fast::hash(&block).to_le_bytes());
    blocks.extend(block);
}

/// Only a mistake in Nova can cause this, so the points are worth more than what the index says about them.
#[test]
fn a_block_that_is_only_described_wrongly_is_kept() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let (mut blocks, mut index) = (Vec::new(), Vec::new());
    add_series(&mut blocks, &mut index, "cpu", &Point::new(100, 2.5), 1.0);
    add_series(&mut blocks, &mut index, "mem", &Point::new(200, 2.5), 2.5);
    let with_checksum = |bytes: &[u8]| [bytes, &crc32fast::hash(bytes).to_le_bytes()].concat();
    let len = u32::try_from(index.len()).unwrap().to_le_bytes();
    let checksum = crc32fast::hash(&index).to_le_bytes();
    let contents = [
        with_checksum(b"NVSG\x01\0\0\0"),
        blocks,
        index,
        with_checksum(&[len, checksum].concat()),
        b"NVSF".to_vec(),
    ];
    fs::write(&path, contents.concat()).unwrap();

    let check = run(directory.path(), &["repair"]);
    let output = text(&check);
    assert_eq!(check.status.code(), Some(2), "{output}");
    for expected in [
        "2, of which 1 damaged",
        "2 points in 2 of 2 blocks",
        "Misdescribed    1 block. The points are intact",
        "1 point from 100 to 100 (bytes 12 to 29)",
        "Nothing was changed",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert!(!output.contains("This is lost"), "{output}");

    let repair = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repair.status.code(), Some(0), "{}", text(&repair));
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(0));
    let engine = Engine::open(directory.path()).unwrap();
    let cpu = "cpu".parse::<SeriesKey>().unwrap();
    assert_eq!(engine.range(&cpu, 0, 400).unwrap(), [Point::new(100, 2.5)]);
}

#[test]
fn a_segment_read_from_the_copy_of_its_index_is_written_again() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let mut contents = fs::read(&path).unwrap();
    contents.pop();
    fs::write(&path, &contents).unwrap();

    let list = run(directory.path(), &["segments"]);
    assert_eq!(list.status.code(), Some(0), "{}", text(&list));
    assert!(
        text(&list).contains("Damaged, so its copy is used"),
        "{}",
        text(&list)
    );
    let check = run(directory.path(), &["repair"]);
    let output = text(&check);
    assert_eq!(check.status.code(), Some(2), "{output}");
    for expected in [
        "2, of which 1 damaged",
        "Damaged, so its copy was read",
        "Damaged         1 block",
        "Nothing was changed",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }

    let repair = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repair.status.code(), Some(0), "{}", text(&repair));
    let list = run(directory.path(), &["segments"]);
    assert!(!text(&list).contains("copy is used"), "{}", text(&list));
    assert_eq!(run(directory.path(), &["repair"]).status.code(), Some(0));
    let engine = Engine::open(directory.path()).unwrap();
    let mem = "mem".parse::<SeriesKey>().unwrap();
    assert_eq!(engine.range(&mem, 0, 400).unwrap(), [Point::new(200, 2.5)]);
}

#[test]
fn a_segment_without_a_readable_index_is_reported_and_left_alone() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let mut contents = fs::read(&path).unwrap();
    contents.pop();
    fs::write(&path, &contents).unwrap();
    // Neither the index in the file nor its copy can be read.
    let copy = path.with_extension("index");
    let mut copy_contents = fs::read(&copy).unwrap();
    copy_contents.pop();
    fs::write(&copy, copy_contents).unwrap();

    let list = run(directory.path(), &["segments"]);
    assert_eq!(list.status.code(), Some(2), "{}", text(&list));
    let check = run(directory.path(), &["repair"]);
    let output = text(&check);
    assert_eq!(check.status.code(), Some(2), "{output}");
    for expected in ["can't be repaired", "restored from a backup"] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    // That would not change anything.
    assert!(!output.contains("with --apply"), "{output}");
    let repair = run(directory.path(), &["repair", "--apply"]);
    assert_eq!(repair.status.code(), Some(1), "{}", text(&repair));
    assert_eq!(fs::read(&path).unwrap(), contents);
}

/// Restoring a backup in their place would replace newer data.
#[test]
fn segments_that_may_be_intact_are_not_called_damaged() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let check = |expected: &str| {
        let output = run(directory.path(), &["repair"]);
        let text = text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        for expected in [expected, "2, of which 0 damaged", "could not be checked"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("with --apply"), "{text}");
        let list = run(directory.path(), &["segments"]);
        assert_eq!(list.status.code(), Some(2));
        let repair = run(directory.path(), &["repair", "--apply"]);
        assert_eq!(repair.status.code(), Some(1));
    };

    // Version 3, with the checksum of the header.
    let mut contents = fs::read(&path).unwrap();
    let header = [b'N', b'V', b'S', b'G', 3, 0, 0, 0, 0xd5, 0x82, 0x4c, 0x6b];
    contents[..12].copy_from_slice(&header);
    fs::write(&path, &contents).unwrap();
    check("Newer version   It can't be repaired");
    assert_eq!(fs::read(&path).unwrap(), contents);

    #[cfg(unix)]
    {
        // Opening a link to itself fails, also for root.
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&path, &path).unwrap();
        check("Unreadable      It can't be repaired");
    }
}

/// Giving up a lost file is a decision of its own, so nothing else is repaired with it.
#[test]
fn a_lost_file_of_limits_can_be_given_up() {
    let _alone = run_alone();
    let directory = damaged_database();
    let path = directory.path().join("RULES");
    let repair = ["repair", "--without", "RULES"];
    let apply = ["repair", "--without", "RULES", "--apply"];
    let run = |arguments: &[&str]| {
        let output = run(directory.path(), arguments);
        (output.status.code(), text(&output))
    };
    let (status, output) = run(&apply);
    assert_eq!(status, Some(1), "{output}");
    assert!(output.contains("RULES isn't missing"), "{output}");
    assert!(!path.exists());

    let logs = || fs::read(directory.path().join("nova.wal")).unwrap();
    let damaged = logs();
    let intact = {
        let (status, output) = run(&["repair", "--apply"]);
        assert_eq!(status, Some(0), "{output}");
        let engine = Engine::open(directory.path()).unwrap();
        let retention = "900y".parse().unwrap();
        engine
            .set_retention("cpu".parse().unwrap(), retention)
            .unwrap();
        engine.set_rollup(rollup_of_cpu()).unwrap();
        drop(engine);
        fs::write(directory.path().join("nova.wal"), &damaged).unwrap();
        fs::read(&path).unwrap()
    };
    let (status, output) = run(&apply);
    assert_eq!(status, Some(1), "{output}");
    assert_eq!(fs::read(&path).unwrap(), intact);

    fs::remove_file(&path).unwrap();
    fs::remove_file(directory.path().join("RULES.2")).unwrap();
    for arguments in [&[][..], &["repair"]] {
        let (status, output) = run(arguments);
        assert_eq!(status, Some(1), "{output}");
        let expected = "nova-server repair --without RULES --apply";
        assert!(output.contains(expected), "{output}");
    }
    let (status, output) = run(&repair);
    assert_eq!(status, Some(2), "{output}");
    for expected in ["restore the file", "RETENTION SET", "Nothing was changed"] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert!(!path.exists());
    let (status, output) = run(&[&apply[..], &["--retention", "30d"]].concat());
    assert_eq!(status, Some(0), "{output}");
    assert!(output.contains("which is 30d here"), "{output}");
    assert!(output.contains("and all rollups"), "{output}");
    assert!(output.contains("AS <name>"), "{output}");
    assert!(path.exists() && logs() == damaged);
    assert_eq!(run(&["repair", "--apply"]).0, Some(0));
    let engine = Engine::open(directory.path()).unwrap();
    assert!(engine.retention_rules().is_empty());
    assert!(engine.rollups().is_empty());
    drop(engine);

    // Deleted points would be visible again, so there is no such way for them.
    let (status, output) = run(&["repair", "--without", "DELETIONS", "--apply"]);
    assert_eq!(status, Some(2), "{output}");
    assert!(output.contains("invalid value"), "{output}");
}

/// Whatever is lost, a start that is refused and names a command works after exactly that command.
#[test]
fn a_command_that_a_refused_start_names_helps() {
    let _alone = run_alone();
    for lost in [
        &["RULES"][..],
        &["DESCRIPTIONS"],
        &["RULES", "DESCRIPTIONS"],
    ] {
        let directory = tempdir().unwrap();
        let series = |name: &str| name.parse::<SeriesKey>().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let limit: Retention = "900y".parse().unwrap();
        engine.set_retention("cpu".parse().unwrap(), limit).unwrap();
        engine.set_rollup(rollup_of_cpu()).unwrap();
        let description = Description {
            retention: Some(limit),
            labels: vec![("host".to_owned(), "a".to_owned())],
        };
        engine.create_series(series("mem"), description).unwrap();
        for timestamp in [100, 200, 300] {
            let point = Point::new(timestamp, 1.5);
            engine.write(series("cpu"), &point).unwrap();
        }
        engine.delete_series(series("cpu"), 100, 100).unwrap();
        drop(engine);
        for file in lost {
            fs::remove_file(directory.path().join(file)).unwrap();
            fs::remove_file(directory.path().join(format!("{file}.2"))).unwrap();
        }

        // Without the lines of the log before it, which have the time.
        let refusal = || {
            let output = run(directory.path(), &[]);
            assert_eq!(output.status.code(), Some(1), "{}", text(&output));
            let text = text(&output);
            let start = text.find("Error: ").unwrap_or_else(|| panic!("{text}"));
            text[start..].to_owned()
        };
        for _ in lost {
            let refused = refusal();
            let named = refused.split('`').nth(1).unwrap();
            let command: Vec<_> = named.split(' ').collect();
            assert_eq!(command[0], "nova-server", "{refused}");
            // Without `--apply`, it only says what would be lost.
            let (last, preview) = command[1..].split_last().unwrap();
            assert_eq!(*last, "--apply");
            let output = run(directory.path(), preview);
            assert_eq!(output.status.code(), Some(2), "{}", text(&output));
            let has_rollup = text(&output).contains("The database has 1 rollup.");
            assert_eq!(has_rollup, named.contains("RULES"), "{}", text(&output));
            assert_eq!(refusal(), refused);

            let output = run(directory.path(), &command[1..]);
            assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        }
        for _ in 0..2 {
            let engine = Engine::open(directory.path()).unwrap_or_else(|error| {
                panic!("without {lost:?}, still refused after the command: {error}")
            });
            let points = engine.range(&series("cpu"), 0, 1_000).unwrap();
            assert_eq!(points.iter().count(), 2);
            let is_lost = |file: &str| lost.contains(&file);
            assert_eq!(engine.retention_rules().is_empty(), is_lost("RULES"));
            assert_eq!(engine.rollups().is_empty(), is_lost("RULES"));
            let description = engine.description(&series("mem"));
            assert_eq!(description.is_none(), is_lost("DESCRIPTIONS"));
        }
    }
}

/// Without a backup, somebody can decide that nobody waits for a lost segment anymore.
#[test]
fn a_lost_segment_can_be_given_up() {
    let _alone = run_alone();
    let (directory, path) = database_with_damaged_segment();
    let records = tempdir().unwrap();
    let audit = records.path().join("audit.jsonl");
    let accept = |arguments: &[&str]| {
        let mut all = vec!["--audit-file", audit.to_str().unwrap(), "repair"];
        all.extend(arguments);
        let output = run(directory.path(), &all);
        (output.status.code(), text(&output))
    };
    // Only one of its blocks is damaged, which is no reason to give up the rest.
    let (code, output) = accept(&["--accept-loss", "2", "--apply"]);
    assert_eq!(code, Some(1), "{output}");
    assert!(
        output.contains("nothing is lost with segment 2 as a whole"),
        "{output}"
    );

    fs::remove_file(&path).unwrap();
    let (code, output) = accept(&[]);
    assert_eq!(code, Some(2), "{output}");
    let lost = [
        "Lost segment    2",
        "is listed in the manifest but missing",
        "  cpu\n    1 point from 100 to 100",
        "  mem\n    1 point from 200 to 200",
        "--accept-loss",
    ];
    for expected in lost {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let (code, output) = accept(&["--accept-loss", "2"]);
    assert_eq!(code, Some(2), "{output}");
    for expected in [&lost[..4], &["Nothing was changed"]].concat() {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert!(!output.contains("replica"), "{output}");
    let (code, output) = accept(&["--accept-loss", "2", "--without", "RULES", "--apply"]);
    assert_eq!(code, Some(2), "{output}");
    assert!(output.contains("cannot be used with"), "{output}");

    let (code, output) = accept(&["--accept-loss", "2", "--apply"]);
    assert_eq!(code, Some(0), "{output}");
    for expected in [&lost[..4], &["These points were given up", ".index.lost-1"]].concat() {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let recorded = fs::read_to_string(&audit).unwrap();
    let lines: Vec<_> = recorded.lines().collect();
    assert_eq!(lines.len(), 2, "{recorded}");
    for (line, result) in lines.iter().zip(["FAILED", "OK"]) {
        assert!(line.contains("repair --apply --accept-loss 2"), "{line}");
        assert!(line.contains(result), "{line}");
    }
    let (code, output) = accept(&[]);
    assert_eq!(code, Some(0), "{output}");
    let engine = Engine::open(directory.path()).unwrap();
    assert_eq!(engine.status().unusable_segments, 0);
    let cpu = "cpu".parse::<SeriesKey>().unwrap();
    assert_eq!(engine.range(&cpu, 0, 400).unwrap(), [Point::new(100, 1.5)]);
}
