//! Writing the directory of a backup: it is complete, or it isn't there.

use std::{fs, path::Path, sync::Arc};

use nova_storage::{
    Backup, BackupFile, BackupState, BackupWriter, Gap, GapFault, RequiredFiles, RestoreWriter,
    RollupFunctions, RollupOutput, SegmentStore, StorageError, StoredDeletion, StoredDescription,
    StoredRollup, StoredRule, StoredRules, StoredTarget, check_backup, load_deletions, load_rules,
    needs, position, read_descriptions,
};
use nova_types::SeriesKey;
use tempfile::{TempDir, tempdir};

use crate::layout::{Series, assert_holds, names, sample, write_segment};

/// A store with two segments.
fn store() -> (TempDir, SegmentStore) {
    let directory = tempdir().unwrap();
    let mut store = SegmentStore::open(directory.path()).unwrap();
    for (series, first_log) in [(series(), 3), (series()[..1].to_vec(), 5)] {
        let segment = Arc::new(write_segment(&mut store, &series));
        store.commit(&[segment], first_log).unwrap();
    }
    (directory, store)
}

/// The writer fills each block before starting another, so each series has one.
fn series() -> Vec<Series> {
    let series = sample().into_iter();
    series
        .map(|(key, blocks)| (key, vec![blocks.concat()]))
        .collect()
}

fn state(store: &SegmentStore) -> BackupState {
    BackupState {
        timestamp: 1_765_678_500_000,
        retention_ms: 5000,
        version: "0.1.0".to_owned(),
        generation: store.generation(),
        first_log: store.first_log(),
        segments: store.numbers(),
        required: store.required_files(),
        rollups: store.rollups().to_vec(),
    }
}

fn never_expired(_: &SeriesKey) -> i64 {
    i64::MIN
}

fn add_segments(writer: &mut BackupWriter, store: &SegmentStore) {
    // Those that are deleted soon come first, so the order can be any.
    for segment in store.segments().iter().rev() {
        let copied = writer.add_segment(segment, never_expired, |_| true);
        assert!(copied.unwrap().unwrap().is_original_usable);
    }
}

fn back_up(directory: &Path, name: &str, store: &SegmentStore) -> Result<Backup, StorageError> {
    let mut writer = BackupWriter::start(directory, name)?;
    add_segments(&mut writer, store);
    writer.finish(state(store))
}

fn rule() -> StoredRule {
    StoredRule {
        selector: "cpu".to_owned(),
        retention_ms: 1000,
    }
}

fn deletion() -> StoredDeletion {
    StoredDeletion {
        first_log: 5,
        first_segment: 3,
        time: 1_765_678_000_000,
        start: 0,
        end: 1000,
        target: StoredTarget::Series("cpu".to_owned()),
        rollups: Vec::new(),
    }
}

/// Too many for one record of the file.
fn descriptions() -> Vec<StoredDescription> {
    let described = (0..30_000).map(|number| StoredDescription {
        series: format!("described-{number:05}"),
        retention_ms: None,
        labels: vec![("room".to_owned(), "kitchen".to_owned())],
    });
    described.collect()
}

#[test]
fn a_backup_has_everything_that_was_added() {
    let (_source, mut store) = store();
    store.require(RequiredFiles::DELETIONS).unwrap();
    let directory = tempdir().unwrap();
    let mut writer = BackupWriter::start(directory.path(), "2026-12-14T021500Z").unwrap();
    assert!(writer.leftovers().is_empty());
    add_segments(&mut writer, &store);
    writer.add_rules(&vec![rule()].into()).unwrap();
    writer.add_deletions(&[deletion()]).unwrap();
    let descriptions = descriptions();
    for part in descriptions.chunks(20_000) {
        writer.add_descriptions(part).unwrap();
    }
    assert_eq!(
        names(directory.path()),
        [".lock", "2026-12-14T021500Z.partial"]
    );
    let backup = writer.finish(state(&store)).unwrap();
    assert_eq!(names(directory.path()), [".lock", "2026-12-14T021500Z"]);

    let path = directory.path().join("2026-12-14T021500Z");
    assert_eq!(
        names(&path),
        ["BACKUP", "DELETIONS", "DESCRIPTIONS", "RULES", "segments"]
    );
    let checked = check_backup(&path).unwrap();
    assert!(checked.is_intact(), "{checked:?}");
    assert_eq!((checked.rules, checked.deletions), (1, 1));
    assert_eq!(checked.descriptions, 30_000);
    assert_eq!(checked.backup, backup);
    assert_eq!(
        (backup.timestamp, backup.retention_ms),
        (1_765_678_500_000, 5000)
    );
    assert_eq!(backup.points, 13);
    assert_eq!(load_rules(&path).unwrap(), vec![rule()].into());
    assert_eq!(load_deletions(&path).unwrap().unwrap(), [deletion()]);
    assert!(read_descriptions(&path).unwrap() == descriptions);

    // Its segments are a store like the original. Opening it can change it, which is fine in a test.
    let copy = SegmentStore::open(path.join("segments")).unwrap();
    assert_eq!(copy.numbers(), store.numbers());
    assert_eq!(copy.required_files(), store.required_files());
    assert_eq!(
        (copy.generation(), copy.first_log()),
        (store.generation(), store.first_log())
    );
    assert!(copy.orphans().is_empty());
    assert_holds(&copy.segments()[0], &series());
    assert_holds(&copy.segments()[1], &series()[..1]);
}

/// Without its deletions, for example, a restored database would show points again that were deleted.
#[test]
fn required_files_can_not_be_forgotten() {
    let (_source, mut store) = store();
    let all = RequiredFiles::DELETIONS
        .with(RequiredFiles::RULES)
        .with(RequiredFiles::DESCRIPTIONS);
    store.require(all).unwrap();
    let directory = tempdir().unwrap();
    // The database has them also when there is nothing in them anymore.
    let write = |forgotten: Option<usize>| {
        let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
        add_segments(&mut writer, &store);
        if forgotten != Some(0) {
            writer.add_deletions(&[]).unwrap();
        }
        if forgotten != Some(1) {
            writer.add_rules(&StoredRules::default()).unwrap();
        }
        if forgotten != Some(2) {
            writer.add_descriptions(&[]).unwrap();
        }
        writer.finish(state(&store))
    };
    for forgotten in 0..3 {
        let error = write(Some(forgotten)).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT");
        assert_eq!(names(directory.path()), [".lock"]);
    }
    write(None).unwrap();
    let checked = check_backup(&directory.path().join("a")).unwrap();
    assert!(checked.is_intact());
    assert_eq!(
        (checked.deletions, checked.rules, checked.descriptions),
        (0, 0, 0)
    );
}

#[test]
fn a_database_without_anything_has_a_backup_too() {
    let source = tempdir().unwrap();
    let store = SegmentStore::open(source.path()).unwrap();
    let directory = tempdir().unwrap();
    back_up(directory.path(), "empty", &store).unwrap();
    let path = directory.path().join("empty");
    assert_eq!(names(&path), ["BACKUP", "segments"]);
    let checked = check_backup(&path).unwrap();
    assert!(checked.is_intact());
    assert_eq!(checked.backup.points, 0);
}

/// The note with the version that the files need comes along, without being listed, and only if a later version than
/// the first release is needed.
#[test]
fn a_backup_has_the_note_of_the_version_that_it_needs() {
    let source = tempdir().unwrap();
    let store = SegmentStore::open(source.path()).unwrap();
    let directory = tempdir().unwrap();
    for (name, needed) in [
        ("first", needs::FIRST_RELEASE),
        ("later", needs::Version::new(0, 3, 0)),
    ] {
        let mut writer = BackupWriter::start(directory.path(), name).unwrap();
        writer.add_note(needed).unwrap();
        writer.finish(state(&store)).unwrap();
        let path = directory.path().join(name);
        let checked = check_backup(&path).unwrap();
        assert!(checked.is_intact());
        let listed = checked
            .backup
            .files
            .iter()
            .map(|entry| entry.file.to_string());
        assert!(listed.into_iter().all(|file| file != needs::FILE_NAME));
        if needed == needs::FIRST_RELEASE {
            assert_eq!(needs::read(&path), needs::Note::Missing);
        } else {
            assert_eq!(names(&path), ["BACKUP", "NEEDS", "segments"]);
            assert_eq!(needs::read(&path), needs::Note::Needs(needed));
            let error = needs::check_backup(&path, needs::Version::new(0, 2, 9)).unwrap_err();
            assert!(error.is_backup);
        }
    }
}

/// Where the logs after a backup begin is a note that isn't listed either, and the backup is intact with or without it.
#[test]
fn a_backup_has_the_position_of_the_logs_after_it() {
    let source = tempdir().unwrap();
    let store = SegmentStore::open(source.path()).unwrap();
    let directory = tempdir().unwrap();
    let start = position::LogStart {
        stream: [7; 16],
        term: (2, [8; 16]),
        position: 42,
    };
    let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
    writer.add_position(&start).unwrap();
    writer.finish(state(&store)).unwrap();
    let path = directory.path().join("a");
    assert!(check_backup(&path).unwrap().is_intact());
    assert_eq!(names(&path), ["BACKUP", "POSITION", "segments"]);
    assert_eq!(position::read(&path).unwrap(), position::Noted::At(start));
}

/// Notes about lost points go into a backup of version 2, whose manifest requires them, and only if there are any.
#[test]
fn notes_of_gaps_are_listed_only_if_there_are_any() {
    let (_source, store) = store();
    let directory = tempdir().unwrap();
    let mut writer = BackupWriter::start(directory.path(), "gaps").unwrap();
    let error = writer.add_gaps(1, &[], 0).unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    let note = Gap {
        segment: 99,
        block: None,
        fault: GapFault::Unusable,
        series: None,
        start: 10,
        end: 20,
        points: 4,
        noticed_ms: 1_765_678_500_000,
        summary: None,
    };
    writer.add_gaps(1, &[note], 1).unwrap();
    add_segments(&mut writer, &store);
    let state = BackupState {
        required: store.required_files().with(RequiredFiles::GAPS),
        ..state(&store)
    };
    writer.finish(state).unwrap();
    let checked = check_backup(&directory.path().join("gaps")).unwrap();
    assert!(checked.is_intact(), "{:?}", checked.faults);
    assert!(checked.backup.has_gaps());
    assert_eq!(checked.gaps, 1);
    assert_eq!(checked.backup.left_out_segments, 1);
}

#[cfg(unix)]
#[test]
fn only_the_user_of_the_server_can_read_a_backup() {
    use std::os::unix::fs::PermissionsExt;

    let (_source, store) = store();
    let directory = tempdir().unwrap();
    back_up(directory.path(), "a", &store).unwrap();
    let metadata = fs::metadata(directory.path().join("a")).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
}

#[test]
fn names_can_not_lead_elsewhere() {
    let directory = tempdir().unwrap();
    for name in [
        "",
        ".",
        "..",
        ".lock",
        ".hidden",
        "../a",
        "a/b",
        "a\\b",
        "a b",
        "é",
        "a\0",
        "C:",
        "a.partial",
        ".partial",
        "a.PARTIAL",
    ] {
        let error = BackupWriter::start(directory.path(), name).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT", "{name:?}");
    }
    assert!(names(directory.path()).is_empty());
    for name in [
        "a",
        "-a_b.c",
        "partial",
        "2026-12-14T021500Z",
        "a.partial.b",
    ] {
        drop(BackupWriter::start(directory.path(), name).unwrap());
    }
    assert_eq!(names(directory.path()), [".lock"]);
}

#[test]
fn only_one_backup_is_written_at_a_time_and_none_is_replaced() {
    let (_source, store) = store();
    let directory = tempdir().unwrap();
    let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
    add_segments(&mut writer, &store);
    for name in ["a", "b"] {
        let error = back_up(directory.path(), name, &store).unwrap_err();
        assert_eq!(error.code(), "BACKUP_RUNNING");
    }
    // The other attempts didn't take its files.
    writer.finish(state(&store)).unwrap();
    let error = back_up(directory.path(), "a", &store).unwrap_err();
    assert_eq!(error.code(), "BACKUP_EXISTS");
    back_up(directory.path(), "b", &store).unwrap();
    for name in ["a", "b"] {
        let checked = check_backup(&directory.path().join(name)).unwrap();
        assert!(checked.is_intact());
    }
}

#[test]
fn a_backup_that_is_given_up_leaves_nothing() {
    let (_source, store) = store();
    let directory = tempdir().unwrap();
    let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
    add_segments(&mut writer, &store);
    writer.add_rules(&vec![rule()].into()).unwrap();
    writer.add_descriptions(&descriptions()[..1]).unwrap();
    drop(writer);
    assert_eq!(names(directory.path()), [".lock"]);

    let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
    let copied = writer.add_segment(&store.segments()[0], never_expired, |_| false);
    assert!(copied.unwrap().is_none());
    drop(writer);
    assert_eq!(names(directory.path()), [".lock"]);

    // A segment was forgotten.
    let mut writer = BackupWriter::start(directory.path(), "a").unwrap();
    let copied = writer.add_segment(&store.segments()[0], never_expired, |_| true);
    assert!(copied.unwrap().is_some());
    let error = writer.finish(state(&store)).unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    assert_eq!(names(directory.path()), [".lock"]);
}

#[test]
fn what_interrupted_backups_left_is_removed_if_nova_wrote_all_of_it() {
    let (_source, store) = store();
    let directory = tempdir().unwrap();
    let create = |name: &str, files: &[&str]| {
        let path = directory.path().join(name);
        fs::create_dir_all(path.join("segments")).unwrap();
        for file in files {
            fs::write(path.join(file), "x").unwrap();
        }
    };
    let segment = "segments/00000000000000000001.seg";
    let unfinished = "segments/00000000000000000002.seg.tmp";
    create(
        "old.partial",
        &["RULES", "DESCRIPTIONS", segment, unfinished],
    );
    create(
        "a.partial",
        &["BACKUP.tmp", "NEEDS", "POSITION.new", "segments/MANIFEST"],
    );
    create(
        "c.partial",
        &["GAPS", "GAPS.2", "NEEDS", "segments/TIMES", segment],
    );
    create("mine.partial", &["RULES", "notes.txt", segment]);
    create("also-mine.partial", &["RULES", "segments/notes.txt"]);
    create("complete", &["BACKUP"]);
    fs::write(directory.path().join("file.partial"), "x").unwrap();
    fs::create_dir(directory.path().join("empty.partial")).unwrap();

    let writer = BackupWriter::start(directory.path(), "b").unwrap();
    let mut kept = writer.leftovers().to_vec();
    kept.sort();
    let expected = ["also-mine.partial", "mine.partial"].map(|name| directory.path().join(name));
    assert_eq!(kept, expected);
    drop(writer);
    back_up(directory.path(), "a", &store).unwrap();
    assert_eq!(
        names(directory.path()),
        [
            ".lock",
            "a",
            "also-mine.partial",
            "complete",
            "file.partial",
            "mine.partial"
        ]
    );
    // Nothing is removed from a directory that stays.
    let mine = directory.path().join("mine.partial");
    assert_eq!(names(&mine), ["RULES", "notes.txt", "segments"]);
    assert_eq!(names(&mine.join("segments")).len(), 1);
}

/// Its disk is probably not mounted, and a new directory would be on another one.
#[test]
fn the_directory_of_all_backups_is_not_created() {
    let directory = tempdir().unwrap();
    let missing = directory.path().join("missing");
    let error = BackupWriter::start(&missing, "a").unwrap_err();
    assert_eq!(error.code(), "IO");
    assert!(!missing.exists());
}

fn rules_with_rollup(number: u64) -> StoredRules {
    let rollup = StoredRollup {
        number,
        is_removed: false,
        width_ms: 60_000,
        retention_ms: 0,
        created: 0,
        set_at: 0,
        functions: RollupFunctions::ALL,
        output: RollupOutput::Named,
        selector: "cpu".to_owned(),
        name: "cpu:1m".to_owned(),
    };
    StoredRules {
        rollups: vec![rollup],
        next_rollup: number + 1,
        ..StoredRules::default()
    }
}

/// Otherwise, a rollup could skip segments that it has never read, or points could expire that it still needs.
#[test]
fn a_restored_rollup_is_done_with_the_segments_that_are_left() {
    let (_source, mut store) = store();
    let segments = store.segments().to_vec();
    store.add_rollup(4).unwrap();
    store.finish_rollup_round(4, &segments[..1]).unwrap();
    store.note_rollup_times(4, 70, 60).unwrap();
    let directory = tempdir().unwrap();
    let write = |name, number| {
        let mut writer = BackupWriter::start(directory.path(), name).unwrap();
        add_segments(&mut writer, &store);
        writer.add_rules(&rules_with_rollup(number)).unwrap();
        writer.finish(state(&store)).unwrap()
    };
    write("other-rule", 5);
    let checked = check_backup(&directory.path().join("other-rule")).unwrap();
    let [fault] = &checked.faults[..] else {
        panic!("the rule is missing: {checked:?}");
    };
    assert!(
        fault.to_string().contains("the rule of a rollup"),
        "{fault}"
    );

    let backup = write("good", 4);
    let path = directory.path().join("good");
    let checked = check_backup(&path).unwrap();
    assert!(checked.is_intact(), "{checked:?}");
    assert_eq!((checked.rules, checked.rollups), (0, 1));
    let entry = |number| {
        let mut files = backup.files.iter();
        files
            .find(|entry| entry.file == BackupFile::Segment(number))
            .unwrap()
    };
    for (keeps_first, rewrites, done) in [(true, false, 1), (true, true, 1), (false, false, 0)] {
        let restored = tempdir().unwrap();
        let mut writer = RestoreWriter::start(&path, restored.path(), 0).unwrap();
        let rules = backup
            .files
            .iter()
            .find(|entry| entry.file == BackupFile::Rules);
        writer.copy(rules.unwrap()).unwrap();
        let numbers = writer.numbers().to_vec();
        if rewrites {
            let mut merge = writer.rewrite(&segments[0]).unwrap();
            while merge.step(|_| i64::MIN).unwrap() {}
            writer.add(&merge.finish().unwrap().unwrap()).unwrap();
        } else if keeps_first {
            writer.copy(entry(numbers[0])).unwrap();
        }
        writer.copy(entry(numbers[1])).unwrap();
        writer.finish(store.first_log()).unwrap();
        let restored = SegmentStore::open(restored.path().join("segments")).unwrap();
        let [rollup] = restored.rollups() else {
            panic!("there is one rollup: {restored:?}");
        };
        assert_eq!((rollup.number, rollup.done_segments), (4, done));
        assert_eq!((rollup.complete, rollup.frozen), (70, 60));
    }
}
