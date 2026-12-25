use std::{fs, path::Path};

use nova_types::{Point, SeriesKey};
use tempfile::tempdir;

use super::{COPIES_DIRECTORY_NAME, MOVING_FILE_NAME, check_copy, install_copy, remove_copies};
use crate::{Engine, EngineOptions, ReplicationOptions, restore::restore};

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
    let copy = primary.make_copy().unwrap();
    assert_eq!(copy.position, 3);
    assert_eq!(Some(copy.checksum), primary.change_checksum(3).unwrap());
    assert!(
        copy.path
            .starts_with(primary_directory.path().join(COPIES_DIRECTORY_NAME))
    );
    assert!(!copy.files.is_empty());
    // The primary goes on, and the copy stays as it was.
    primary.write(key("cpu"), &Point::new(4, 1.0)).unwrap();
    assert_eq!(timestamps(&primary), [1, 2, 3, 4]);

    // A replica with other data, which goes, and a file of its own, which stays.
    let replica = replica_directory.path();
    let old = Engine::open(replica).unwrap();
    old.write(key("cpu"), &Point::new(100, 1.0)).unwrap();
    drop(old);
    fs::write(replica.join("REPLICATION"), b"stays").unwrap();
    let incoming = replica.join("incoming").join("copy");
    receive(&copy, &incoming);
    install_copy(replica, &incoming, &["REPLICATION"]).unwrap();
    assert!(!replica.join("incoming").exists());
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
    install_copy(replica, &incoming, &[]).unwrap();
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
        check_copy(replica, &incoming).unwrap_err(),
        install_copy(replica, &incoming, &[]).unwrap_err(),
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
    check_copy(replica, &incoming).unwrap();
    assert!(replica.join(super::INSTALLING_DIRECTORY_NAME).exists());
    install_copy(replica, &incoming, &[]).unwrap();
    assert!(!replica.join("OLD").exists());
    let replica = Engine::open_with_options(replica, options(copy.position)).unwrap();
    assert_eq!(timestamps(&replica), [1]);
}

#[test]
fn a_copy_needs_replication_and_a_place_in_the_data_directory() {
    let directory = tempdir().unwrap();
    let engine = Engine::open(directory.path()).unwrap();
    assert!(engine.make_copy().is_err());
    drop(engine);
    let elsewhere = tempdir().unwrap();
    assert!(install_copy(directory.path(), elsewhere.path(), &[]).is_err());
}
