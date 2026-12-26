//! The note `NEEDS`: a later version than this one stops every way of opening a database or restoring a backup, and
//! nothing is changed. Without a note, or with a damaged one, everything goes on as before.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use nova_engine::{
    Engine, RepairOptions, RestoreOptions, inspect_segments, list_segments, needs, repair_logs,
    restore,
};
use nova_types::Point;
use tempfile::tempdir;

/// Every file below a directory, with its contents.
fn files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![directory.to_owned()];
    while let Some(next) = waiting.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                waiting.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

fn database(directory: &Path) {
    let engine = Engine::open(directory).unwrap();
    engine
        .write("cpu".parse().unwrap(), &Point::new(1, 1.0))
        .unwrap();
}

#[test]
fn a_database_that_needs_a_later_version_is_neither_opened_nor_changed() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    database(directory);
    // The first release reads everything that the builds of today write, so they write no note.
    assert_eq!(needs::read(directory), needs::Note::Missing);

    fs::write(directory.join(needs::FILE_NAME), "nova 999.0.0\nmore\n").unwrap();
    let before = files(directory);
    let error = Engine::open(directory).err().unwrap();
    assert_eq!(error.code(), "NEEDS_NEWER_VERSION");
    let this = needs::Version::this();
    assert_eq!(
        error.to_string(),
        format!(
            "this database needs Nova 999.0.0 or later, and this is {this}. Nothing was changed. Install 999.0.0, or \
             restore a backup from before the upgrade"
        )
    );
    assert_eq!(
        list_segments(directory).unwrap_err().code(),
        "NEEDS_NEWER_VERSION"
    );
    let inspected = inspect_segments(directory, None).err().unwrap();
    assert_eq!(inspected.code(), "NEEDS_NEWER_VERSION");
    let repaired = repair_logs(directory, RepairOptions::default()).unwrap_err();
    assert_eq!(repaired.code(), "NEEDS_NEWER_VERSION");
    assert_eq!(files(directory), before);
}

#[test]
fn without_a_readable_note_a_database_opens_as_before() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    database(directory);
    let note = directory.join(needs::FILE_NAME);
    let this = needs::Version::this();
    for text in [
        format!("nova {this}\n"),
        "nova 0.0.1\n".to_owned(),
        format!("nova {this}-rc.1\nlater lines\n"),
    ] {
        fs::write(&note, &text).unwrap();
        drop(Engine::open(directory).unwrap());
        // A note that says enough stays as it is.
        assert_eq!(fs::read_to_string(&note).unwrap(), text);
    }
    for damaged in ["", "nova\n", "redis 1.0.0\n", "nova 1.0\n"] {
        fs::write(&note, damaged).unwrap();
        let engine = Engine::open(directory).unwrap();
        assert_eq!(
            engine.range(&"cpu".parse().unwrap(), 0, 10).unwrap().len(),
            1
        );
        drop(engine);
        // Nobody knows what it said, so it names the version that has just read the files.
        assert_eq!(needs::read(directory), needs::Note::Needs(this));
    }
    fs::remove_file(&note).unwrap();
    drop(Engine::open(directory).unwrap());
    assert_eq!(needs::read(directory), needs::Note::Missing);
}

#[test]
fn a_backup_that_needs_a_later_version_is_not_restored() {
    let backup = tempdir().unwrap();
    let target = tempdir().unwrap();
    let target = target.path().join("restored");
    // The note is checked before anything else of the backup.
    fs::write(backup.path().join(needs::FILE_NAME), "nova 999.0.0\n").unwrap();
    let error = restore(backup.path(), &target, RestoreOptions::default()).unwrap_err();
    assert_eq!(error.code(), "NEEDS_NEWER_VERSION");
    assert!(
        error
            .to_string()
            .starts_with("this backup needs Nova 999.0.0 or later"),
        "{error}"
    );
    assert!(!target.exists());
}

/// Every format that this build writes, with its newest version, and the release that reads them all.
///
/// If this fails, a format changed. Then decide whether `needs::WRITTEN` rises: it is the first release that reads
/// everything that this build writes. Before the first release, it stays, since that release reads its own formats.
/// After it, a format that the last release can't read raises it to the next one. Say what changed in
/// `docs/COMPATIBILITY.md`, and then change this copy. The files of replication have their own copy in that crate.
#[test]
fn the_formats_that_this_build_writes() {
    let storage = nova_storage::WRITTEN_FORMATS.to_vec();
    let logs = nova_wal::WRITTEN_FORMATS.to_vec();
    let commands = (
        "kind of command in logs",
        u32::from(nova_engine::NEWEST_COMMAND),
    );
    let found: Vec<_> = storage.into_iter().chain(logs).chain([commands]).collect();
    let expected = [
        ("segment", 2),
        ("copy of the index of a segment", 1),
        ("MANIFEST", 3),
        ("RULES", 2),
        ("DELETIONS", 2),
        ("DESCRIPTIONS", 1),
        ("GAPS", 1),
        ("BACKUP", 2),
        ("POSITION", 1),
        ("TIMES", 1),
        ("WAITING", 1),
        ("log", 2),
        ("marker of the newest kind of record", 0xF8),
        ("newest kind of mark", 4),
        ("command record", 1),
        ("position record", 1),
        ("kind of command in logs", 8),
    ];
    assert_eq!(found, expected);
    assert_eq!(needs::WRITTEN, needs::FIRST_RELEASE);
}
