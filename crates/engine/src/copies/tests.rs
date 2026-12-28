use std::{fs, path::Path};

use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

use super::{COPIES_DIRECTORY_NAME, MOVING_FILE_NAME, check_copy, install_copy, remove_copies};
use crate::{DiskLimits, Engine, EngineOptions, ReplicationOptions, last_change, restore::restore};

const STREAM: [u8; 16] = [6; 16];

fn options(start: u64) -> EngineOptions {
    EngineOptions {
        replication: Some(ReplicationOptions {
            stream: STREAM,
            term: (1, [2; 16]),
            start,
            keep_log_bytes: 1 << 30,
        }),
        ..EngineOptions::default()
    }
}

fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

fn timestamps(engine: &Engine) -> Vec<i64> {
    let points = engine.range(&key("cpu"), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// Copies the files of a copy as a replica receives them.
fn receive(copy: &super::ReplicaCopy, into: &Path) {
    for file in &copy.files {
        let target = into.join(&file.path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(copy.path.join(&file.path), &target).unwrap();
        assert_eq!(super::checksum(&target).unwrap(), (file.len, file.checksum));
    }
}

#[test]
fn a_copy_takes_the_place_of_a_replicas_data_and_the_stream_goes_on_after_it() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(0)).unwrap();
    for timestamp in 1..=3 {
        primary
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    // What a server notes about its own last change stays with it.
    let noted = primary_directory.path().join(last_change::FILE_NAME);
    fs::write(noted, b"the primary's").unwrap();
    let copy = primary.make_copy().unwrap();
    assert_eq!(copy.position, 3);
    assert_eq!(Some(copy.checksum), primary.change_checksum(3).unwrap());
    assert!(
        copy.path
            .starts_with(primary_directory.path().join(COPIES_DIRECTORY_NAME))
    );
    assert!(!copy.files.is_empty());
    assert!(
        copy.files
            .iter()
            .all(|file| !file.path.contains(last_change::FILE_NAME))
    );
    // The primary goes on, and the copy stays as it was.
    primary.write(key("cpu"), &Point::new(4, 1.0)).unwrap();
    assert_eq!(timestamps(&primary), [1, 2, 3, 4]);

    // A replica with other data, which goes, and a file of its own, which stays.
    let replica = replica_directory.path();
    let old = Engine::open(replica).unwrap();
    old.write(key("cpu"), &Point::new(100, 1.0)).unwrap();
    drop(old);
    fs::write(replica.join("REPLICATION"), b"stays").unwrap();
    // The last change of the data that goes.
    fs::write(replica.join(last_change::FILE_NAME), b"goes").unwrap();
    let incoming = replica.join("incoming").join("copy");
    receive(&copy, &incoming);
    install_copy(replica, &incoming, &["REPLICATION"], DiskLimits::default()).unwrap();
    assert!(!replica.join("incoming").exists());
    assert!(!replica.join(last_change::FILE_NAME).exists());
    assert_eq!(fs::read(replica.join("REPLICATION")).unwrap(), b"stays");

    let replica = Engine::open_with_options(replica, options(copy.position)).unwrap();
    assert_eq!(timestamps(&replica), [1, 2, 3]);
    assert_eq!(replica.replication_position(), Some(3));
    // The change after the copy is the next one there.
    let mut cursor = primary.find_change(3).unwrap().unwrap();
    let mut payloads = Vec::new();
    primary
        .read_changes(&mut cursor, 10, &mut payloads)
        .unwrap();
    assert_eq!(replica.apply_changes(&payloads).unwrap(), 4);
    assert_eq!(timestamps(&replica), [1, 2, 3, 4]);

    primary.remove_copy(&copy).unwrap();
    assert!(!copy.path.exists());
    drop(primary);
    remove_copies(primary_directory.path()).unwrap();
    assert!(
        !primary_directory
            .path()
            .join(COPIES_DIRECTORY_NAME)
            .exists()
    );
}

#[test]
fn an_interrupted_installation_is_finished_by_the_next_one() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(0)).unwrap();
    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let copy = primary.make_copy().unwrap();
    let replica = replica_directory.path();
    let incoming = replica.join("incoming").join("copy");
    receive(&copy, &incoming);

    // The copy was restored, and the old data was gone, when the server stopped while moving.
    let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
    restore(&incoming, &installing, crate::RestoreOptions::default()).unwrap();
    fs::write(replica.join(MOVING_FILE_NAME), b"").unwrap();
    let first = fs::read_dir(&installing).unwrap().next().unwrap().unwrap();
    fs::rename(first.path(), replica.join(first.file_name())).unwrap();
    install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
    assert!(!replica.join(MOVING_FILE_NAME).exists());
    let replica = Engine::open_with_options(replica, options(copy.position)).unwrap();
    assert_eq!(timestamps(&replica), [1]);
}

/// A copy that was damaged after it arrived fails its check before anything of the database changes, and leaves
/// nothing behind but itself.
#[test]
fn a_damaged_copy_fails_its_check_and_changes_nothing() {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(0)).unwrap();
    primary.write(key("cpu"), &Point::new(1, 1.0)).unwrap();
    let copy = primary.make_copy().unwrap();
    let replica = replica_directory.path();
    let incoming = replica.join("incoming").join("copy");
    receive(&copy, &incoming);
    fs::write(replica.join("OLD"), b"old data").unwrap();
    let segment = copy
        .files
        .iter()
        .find(|file| {
            Path::new(&file.path)
                .extension()
                .is_some_and(|kind| kind == "seg")
        })
        .unwrap();
    let path = incoming.join(&segment.path);
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&path, &bytes).unwrap();

    for error in [
        check_copy(replica, &incoming, DiskLimits::default()).unwrap_err(),
        install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap_err(),
    ] {
        assert!(
            error.to_string().contains("doesn't match its checksum"),
            "{error}"
        );
    }
    assert!(!replica.join(super::INSTALLING_DIRECTORY_NAME).exists());
    assert_eq!(fs::read(replica.join("OLD")).unwrap(), b"old data");

    // Intact again, it is checked once, and put in place.
    bytes[last] ^= 1;
    fs::write(&path, &bytes).unwrap();
    check_copy(replica, &incoming, DiskLimits::default()).unwrap();
    assert!(replica.join(super::INSTALLING_DIRECTORY_NAME).exists());
    install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
    assert!(!replica.join("OLD").exists());
    let replica = Engine::open_with_options(replica, options(copy.position)).unwrap();
    assert_eq!(timestamps(&replica), [1]);
}

/// Returns the segments under a directory, with how many names each has, on systems that tell.
fn segment_names(directory: &Path) -> Vec<(std::ffi::OsString, u64)> {
    let mut found: Vec<_> = fs::read_dir(directory.join("segments"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "seg"))
        .map(|entry| {
            #[cfg(unix)]
            let names = std::os::unix::fs::MetadataExt::nlink(&entry.metadata().unwrap());
            #[cfg(not(unix))]
            let names = 1;
            (entry.file_name(), names)
        })
        .collect();
    found.sort();
    found
}

/// Makes a replica directory with a copy of a primary's three points in it, as it arrives.
fn replica_with_copy() -> (tempfile::TempDir, std::path::PathBuf, u64) {
    let (primary_directory, replica_directory) = (tempdir().unwrap(), tempdir().unwrap());
    let primary = Engine::open_with_options(primary_directory.path(), options(0)).unwrap();
    for timestamp in 1..=3 {
        primary
            .write(key("cpu"), &Point::new(timestamp, 1.0))
            .unwrap();
    }
    let copy = primary.make_copy().unwrap();
    let incoming = replica_directory.path().join("incoming").join("copy");
    receive(&copy, &incoming);
    (replica_directory, incoming, copy.position)
}

/// Where the file system can, the check of a copy restores its segments as links to the copy's, so that it needs no
/// room for them. Once in place, the copy is gone, and each segment has one name.
#[test]
fn a_checked_copy_lends_its_segments() {
    let (replica_directory, incoming, position) = replica_with_copy();
    let replica = replica_directory.path();
    check_copy(replica, &incoming, DiskLimits::default()).unwrap();
    let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
    let restored = segment_names(&installing);
    assert!(!restored.is_empty());
    if cfg!(unix) {
        assert!(
            restored.iter().all(|(_, names)| *names == 2),
            "{restored:?}"
        );
    }
    install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
    assert!(!replica.join("incoming").exists());
    let names = segment_names(replica);
    assert!(names.iter().all(|(_, names)| *names == 1), "{names:?}");
    let replica = Engine::open_with_options(replica, options(position)).unwrap();
    assert_eq!(timestamps(&replica), [1, 2, 3]);
}

/// A file system without links gets copies of the segments.
#[test]
fn without_links_a_checked_copy_is_copied() {
    let (replica_directory, incoming, position) = replica_with_copy();
    let replica = replica_directory.path();
    nova_storage::pretend_no_links(true);
    let checked = check_copy(replica, &incoming, DiskLimits::default());
    nova_storage::pretend_no_links(false);
    checked.unwrap();
    let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
    let restored = segment_names(&installing);
    assert!(!restored.is_empty());
    assert!(
        restored.iter().all(|(_, names)| *names == 1),
        "{restored:?}"
    );
    for (name, _) in &restored {
        let segments = |root: &Path| fs::read(root.join("segments").join(name)).unwrap();
        assert_eq!(segments(&installing), segments(&incoming));
    }
    install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
    let replica = Engine::open_with_options(replica, options(position)).unwrap();
    assert_eq!(timestamps(&replica), [1, 2, 3]);
}

/// A check that stopped after some links is done again, and an installation that stopped while it moved linked
/// segments is finished. The copy's files stay as they arrived until it is in place.
#[test]
fn an_interruption_after_the_links_changes_nothing_of_the_copy() {
    for stops_moving in [false, true] {
        let (replica_directory, incoming, position) = replica_with_copy();
        let replica = replica_directory.path();
        let received =
            |name: &std::ffi::OsString| fs::read(incoming.join("segments").join(name)).unwrap();
        let before: Vec<_> = segment_names(&incoming)
            .iter()
            .map(|(name, _)| (name.clone(), received(name)))
            .collect();
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
        if stops_moving {
            // The old data was gone, and some of the restored copy in place.
            fs::write(replica.join(MOVING_FILE_NAME), b"").unwrap();
            let first = fs::read_dir(&installing).unwrap().next().unwrap().unwrap();
            fs::rename(first.path(), replica.join(first.file_name())).unwrap();
        } else {
            // As if the restore had stopped after the links, before its end.
            fs::write(installing.join(crate::restore::MARKER_FILE_NAME), b"").unwrap();
            let (name, _) = &segment_names(&installing)[0];
            fs::remove_file(installing.join("segments").join(name)).unwrap();
            check_copy(replica, &incoming, DiskLimits::default()).unwrap();
            assert!(!installing.join(crate::restore::MARKER_FILE_NAME).exists());
            assert_eq!(segment_names(&installing).len(), before.len());
        }
        for (name, bytes) in &before {
            assert_eq!(&received(name), bytes);
        }
        install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
        assert!(!replica.join(MOVING_FILE_NAME).exists());
        let names = segment_names(replica);
        assert!(names.iter().all(|(_, names)| *names == 1), "{names:?}");
        let replica = Engine::open_with_options(replica, options(position)).unwrap();
        assert_eq!(timestamps(&replica), [1, 2, 3], "{stops_moving}");
    }
}

/// An installation that stopped after it moved everything, before or after it deleted the empty folder, is finished by
/// the next attempt, which checks first: the copy isn't restored again over what is in place already.
#[test]
fn a_check_after_the_move_began_only_lets_it_finish() {
    for is_folder_gone in [false, true] {
        let (replica_directory, incoming, position) = replica_with_copy();
        let replica = replica_directory.path();
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
        fs::write(replica.join(MOVING_FILE_NAME), b"").unwrap();
        for entry in fs::read_dir(&installing).unwrap() {
            let entry = entry.unwrap();
            fs::rename(entry.path(), replica.join(entry.file_name())).unwrap();
        }
        if is_folder_gone {
            fs::remove_dir(&installing).unwrap();
        }
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        let restored = fs::read_dir(&installing).map_or(0, Iterator::count);
        assert_eq!(restored, 0);
        install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
        assert!(!installing.exists() && !replica.join(MOVING_FILE_NAME).exists());
        let replica = Engine::open_with_options(replica, options(position)).unwrap();
        assert_eq!(timestamps(&replica), [1, 2, 3]);
    }
}

/// A restore without its marker counts as finished only if it has every file of the copy. One that was partly deleted
/// when a start stopped, as an earlier build could leave it whatever was deleted first, is restored again.
#[test]
fn a_restore_that_was_partly_deleted_is_restored_again() {
    for lost in ["segments/MANIFEST", "segment", "RESTORING"] {
        let (replica_directory, incoming, position) = replica_with_copy();
        let replica = replica_directory.path();
        let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
        // A first start stops during its restore, and the next one while it deletes what that left.
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        fs::write(installing.join(crate::restore::MARKER_FILE_NAME), b"").unwrap();
        let untouched = installing.join("untouched");
        fs::write(&untouched, b"").unwrap();
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        assert!(
            !untouched.exists(),
            "{lost}: a restore with its marker is done again"
        );
        assert!(super::has_whole_copy(&installing, &incoming), "{lost}");
        fs::write(&untouched, b"").unwrap();
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        assert!(
            untouched.exists(),
            "{lost}: a whole restore isn't done again"
        );
        match lost {
            "segment" => {
                let (name, _) = segment_names(&installing).remove(0);
                fs::remove_file(installing.join("segments").join(name)).unwrap();
            }
            // Only the marker went, which says nothing: the rest is whole.
            "RESTORING" => {}
            _ => fs::remove_file(installing.join(lost)).unwrap(),
        }
        check_copy(replica, &incoming, DiskLimits::default()).unwrap();
        assert_eq!(untouched.exists(), lost == "RESTORING", "{lost}");
        install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
        let replica = Engine::open_with_options(replica, options(position)).unwrap();
        assert_eq!(timestamps(&replica), [1, 2, 3], "{lost}");
    }
}

/// What was restored is renamed before it is deleted, and what a stop left under that name is deleted before anything
/// else. If that can't be deleted, nothing else is.
#[test]
fn a_restore_is_set_aside_before_it_is_deleted() {
    let (replica_directory, incoming, position) = replica_with_copy();
    let replica = replica_directory.path();
    let installing = replica.join(super::INSTALLING_DIRECTORY_NAME);
    let set_aside = replica.join(super::SET_ASIDE_DIRECTORY_NAME);
    check_copy(replica, &incoming, DiskLimits::default()).unwrap();

    // What a stop left, in a directory whose names can't be changed. Anyone may change them as root, though.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = set_aside.join("segments");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("MANIFEST"), b"half").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let is_root = fs::write(locked.join("probe"), b"").is_ok();
        if !is_root {
            assert!(super::remove_restored_copy(replica).is_err());
            assert!(super::has_whole_copy(&installing, &incoming));
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&set_aside).unwrap();
    }

    super::remove_restored_copy(replica).unwrap();
    assert!(!installing.exists() && !set_aside.exists());
    super::remove_restored_copy(replica).unwrap();

    // What a stop left after the rename.
    check_copy(replica, &incoming, DiskLimits::default()).unwrap();
    fs::create_dir_all(set_aside.join("segments")).unwrap();
    fs::write(set_aside.join("segments/MANIFEST"), b"half").unwrap();
    check_copy(replica, &incoming, DiskLimits::default()).unwrap();
    assert!(!set_aside.exists());
    fs::create_dir(&set_aside).unwrap();
    install_copy(replica, &incoming, &[], DiskLimits::default()).unwrap();
    assert!(!set_aside.exists() && !installing.exists());
    let replica = Engine::open_with_options(replica, options(position)).unwrap();
    assert_eq!(timestamps(&replica), [1, 2, 3]);
}

/// A full disk is still recognizable after an installation passed the error on, for a start that waits for room.
#[test]
fn a_full_disk_stays_in_the_chain_of_errors() {
    let error = crate::files::at(
        Path::new("MOVING-COPY"),
        std::io::Error::from(std::io::ErrorKind::StorageFull),
    );
    assert_eq!(error.code(), "DISK_FULL");
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    let mut found = false;
    while let Some(now) = cause {
        found |= now
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull);
        cause = now.source();
    }
    assert!(found);
}

/// A copy stays while it is sent, and another replica can ask for one in the same second.
#[test]
fn copies_of_the_same_second_have_names_of_their_own() {
    let directory = tempdir().unwrap();
    // The clock of the test stands still.
    let setup = crate::retention::tests::Setup::default();
    let engine = setup.open_replicated(directory.path());
    engine
        .write(key("cpu"), &Point::new(crate::retention::tests::START, 1.0))
        .unwrap();
    let copies: Vec<_> = (0..3).map(|_| engine.make_copy().unwrap()).collect();
    let name = |copy: &super::ReplicaCopy| {
        let name = copy.path.file_name().unwrap();
        name.to_str().unwrap().to_owned()
    };
    let first = name(&copies[0]);
    let names: Vec<_> = copies.iter().map(name).collect();
    assert_eq!(
        names,
        [first.clone(), format!("{first}-2"), format!("{first}-3")]
    );
    // One that was sent goes, and the others stay whole.
    engine.remove_copy(&copies[0]).unwrap();
    for copy in &copies[1..] {
        let into = tempdir().unwrap();
        receive(copy, into.path());
    }
    let next = engine.make_copy().unwrap();
    assert_eq!(name(&next), first);
}

#[test]
fn a_copy_needs_replication_and_a_place_in_the_data_directory() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    assert!(engine.make_copy().is_err());
    drop(engine);
    let elsewhere = tempdir().unwrap();
    assert!(
        install_copy(
            directory.path(),
            elsewhere.path(),
            &[],
            DiskLimits::default()
        )
        .is_err()
    );
}

fn note(series: Option<&str>, start: i64, end: i64) -> nova_storage::Gap {
    nova_storage::Gap {
        segment: 1,
        block: None,
        fault: nova_storage::GapFault::Missing,
        series: series.map(key),
        start,
        end,
        points: 1,
        noticed_ms: 0,
        summary: None,
    }
}

/// Returns the lines of the changes that [`Engine::points_in_notes`] gives for `notes`, and how many points it counted.
fn points_in_notes(engine: &Engine, notes: &[nova_storage::Gap]) -> (Vec<String>, u64) {
    let mut lines = Vec::new();
    let points = engine
        .points_in_notes(notes, |payload| -> Result<(), crate::EngineError> {
            let described = crate::describe_change(payload)?;
            lines.extend(described.into_iter().map(|line| line.text));
            Ok(())
        })
        .unwrap();
    (lines, points)
}

#[test]
fn the_points_that_notes_name_are_read_as_changes() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(0)).unwrap();
    for series in ["cpu", "mem{host=\"a\"}", "disk"] {
        for timestamp in 1..=10 {
            engine
                .write(key(series), &Point::new(timestamp, 1.5))
                .unwrap();
        }
    }
    // One series in two times that overlap, and every series in another time.
    let notes = [
        note(Some("cpu"), 2, 4),
        note(Some("cpu"), 3, 5),
        note(None, 9, 9),
    ];
    let (mut lines, points) = points_in_notes(&engine, &notes);
    lines.sort();
    let mut expected: Vec<String> = (2..=5)
        .chain([9])
        .map(|timestamp| format!("WRITE cpu {timestamp} 1.5"))
        .chain([
            "WRITE disk 9 1.5".to_owned(),
            "WRITE mem{host=\"a\"} 9 1.5".to_owned(),
        ])
        .collect();
    expected.sort();
    assert_eq!(lines, expected);
    assert_eq!(points, 7);
    // Nothing in a time without points.
    assert_eq!(
        points_in_notes(&engine, &[note(None, 20, 30)]),
        (Vec::new(), 0)
    );
    assert_eq!(points_in_notes(&engine, &[]), (Vec::new(), 0));
}

#[test]
fn a_series_with_more_points_than_one_read_takes_is_read_in_halves() {
    let directory = tempdir().unwrap();
    let engine = Engine::open_with_options(directory.path(), options(0)).unwrap();
    for timestamp in 1..=100 {
        engine
            .write(key("cpu"), &Point::new(timestamp, 1.5))
            .unwrap();
    }
    let mut parts = Vec::new();
    engine
        .read_in_parts(
            &key("cpu"),
            i64::MIN,
            i64::MAX,
            7,
            |points| -> Result<(), crate::EngineError> {
                assert!(points.len() <= 7, "{}", points.len());
                parts.push(points);
                Ok(())
            },
        )
        .unwrap();
    let read: Vec<i64> = parts
        .iter()
        .flatten()
        .map(|point| point.timestamp)
        .collect();
    assert_eq!(read, (1..=100).collect::<Vec<_>>());
    assert!(parts.len() > 100 / 7, "{}", parts.len());
}
