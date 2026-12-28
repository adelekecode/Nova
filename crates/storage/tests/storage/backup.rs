//! Backups: the list of files is read as it was written, and any change to a file is found.

use std::{collections::BTreeSet, fs, io::ErrorKind, path::Path};

use nova_storage::{
    Backup, BackupEntry, BackupFile, CheckedBackup, DescriptionFile, FaultReason, RestoreWriter,
    Segment, StorageError, StoredDeletion, StoredDescription, StoredRule, StoredTarget,
    check_backup, store_deletions, store_rules,
};
use proptest::{collection::vec, prelude::*, sample::Index};
use tempfile::{TempDir, tempdir};

use crate::layout::{self, NEWEST, PLAIN, sample};

/// The bytes of the magic number and the version, before those that the checksum covers.
const HEADER_BYTES: usize = 12;

/// Writes the list of a backup with these files, as they are now.
fn list(directory: &Path, files: &[(BackupFile, u32)]) -> Backup {
    let files = files.iter().map(|&(file, damaged_blocks)| {
        let contents = fs::read(file.path(directory)).unwrap();
        BackupEntry {
            file,
            bytes: contents.len() as u64,
            checksum: crc32fast::hash(&contents),
            damaged_blocks,
        }
    });
    let backup = Backup {
        timestamp: 1_765_678_500_000,
        retention_ms: 86_400_000,
        version: "0.1.0".to_owned(),
        points: 9,
        files: files.collect(),
        left_out_segments: 0,
    };
    backup.store(directory).unwrap();
    backup
}

fn files() -> Vec<(BackupFile, u32)> {
    vec![
        (BackupFile::Rules, 0),
        (BackupFile::Deletions, 0),
        (BackupFile::Descriptions, 0),
        (BackupFile::Manifest, 0),
        (BackupFile::Segment(3), 0),
        (BackupFile::Segment(1), 1),
    ]
}

fn deletion(selector: &str) -> StoredDeletion {
    StoredDeletion {
        first_log: 9,
        first_segment: 4,
        time: 1_765_678_000_000,
        start: 0,
        end: 1000,
        target: StoredTarget::Matching(selector.to_owned()),
        rollups: Vec::new(),
    }
}

/// Creates a backup with every kind of file, and one block that was damaged before.
fn backup() -> (TempDir, Backup) {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let rule = |selector: &str| StoredRule {
        selector: selector.to_owned(),
        retention_ms: 1000,
    };
    store_rules(path, &vec![rule("cpu"), rule("mem")].into()).unwrap();
    store_deletions(path, &[deletion("cpu"), deletion("mem"), deletion("disk")]).unwrap();
    let (mut descriptions, _, _) = DescriptionFile::open(path).unwrap();
    let described = StoredDescription {
        series: "cpu".to_owned(),
        retention_ms: None,
        labels: vec![("room".to_owned(), "kitchen".to_owned())],
    };
    descriptions.add(&[described]).unwrap();

    fs::create_dir(path.join("segments")).unwrap();
    let write = |file: BackupFile, contents: &[u8]| fs::write(file.path(path), contents).unwrap();
    write(
        BackupFile::Manifest,
        &layout::manifest_requiring(7, 5, 9, &[3, 1]),
    );
    let mut segment = layout::segment(NEWEST, &sample(), &PLAIN);
    write(BackupFile::Segment(3), &segment);
    let start = layout::blocks_range(&segment).start;
    segment[start + 3] ^= 1;
    write(BackupFile::Segment(1), &segment);
    // A backup has one copy of each small file, as the writer leaves it.
    for name in ["RULES.2", "DELETIONS.2", "DESCRIPTIONS.2"] {
        fs::remove_file(path.join(name)).unwrap();
    }
    let backup = list(path, &files());
    (directory, backup)
}

/// Checks a backup in which something is wrong, and returns each file with what is wrong with it.
fn faults(directory: &Path) -> Vec<(String, FaultReason)> {
    let checked = check_backup(directory).unwrap();
    assert!(!checked.is_intact());
    let faults = checked.faults.into_iter().map(|fault| {
        let path = fault.path.strip_prefix(directory).unwrap();
        (path.to_str().unwrap().replace('\\', "/"), fault.reason)
    });
    faults.collect()
}

#[test]
fn an_intact_backup_says_what_it_has() {
    let (directory, written) = backup();
    // Somebody may have put a file there.
    fs::write(directory.path().join("notes.txt"), "before the move").unwrap();
    let checked = check_backup(directory.path()).unwrap();
    assert!(checked.is_intact(), "{checked:?}");
    let CheckedBackup {
        backup,
        rules,
        deletions,
        descriptions,
        ..
    } = checked;
    assert_eq!((rules, deletions, descriptions), (2, 3, 1));
    assert_eq!(backup, written);
    // Damage from before is known, and no reason to refuse the backup.
    assert_eq!(backup.damaged_blocks(), 1);
    let sizes = files().into_iter().map(|(file, _)| {
        let metadata = fs::metadata(file.path(directory.path()));
        metadata.unwrap().len()
    });
    assert_eq!(backup.bytes(), sizes.sum());
}

#[test]
fn every_change_to_a_file_is_found() {
    let (directory, _) = backup();
    let directory = directory.path();
    for (file, _) in files() {
        let path = file.path(directory);
        let intact = fs::read(&path).unwrap();
        let expect = |is_expected: fn(&FaultReason) -> bool| {
            let faults = faults(directory);
            assert_eq!(faults.len(), 1, "{faults:?}");
            assert_eq!(faults[0].0, file.to_string());
            assert!(is_expected(&faults[0].1), "{faults:?}");
        };
        for position in 0..intact.len() {
            let mut changed = intact.clone();
            changed[position] ^= 1;
            fs::write(&path, &changed).unwrap();
            expect(|reason| matches!(reason, FaultReason::Checksum));
        }
        fs::write(&path, &intact[1..]).unwrap();
        expect(|reason| matches!(reason, FaultReason::Length { .. }));
        fs::write(&path, [&intact[..], &[0]].concat()).unwrap();
        expect(|reason| matches!(reason, FaultReason::Length { .. }));
        fs::remove_file(&path).unwrap();
        expect(|reason| matches!(reason, FaultReason::Missing));
        fs::create_dir(&path).unwrap();
        expect(|reason| matches!(reason, FaultReason::Missing));
        fs::remove_dir(&path).unwrap();
        fs::write(&path, &intact).unwrap();
    }
    assert!(check_backup(directory).unwrap().is_intact());

    // All of them are named, and not only the first.
    fs::remove_file(directory.join("RULES")).unwrap();
    let [first, second] = [3, 1].map(|number| BackupFile::Segment(number).path(directory));
    fs::copy(&first, &second).unwrap();
    let names: Vec<_> = faults(directory)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["RULES", "segments/00000000000000000001.seg"]);

    fs::remove_file(directory.join("BACKUP")).unwrap();
    assert_eq!(check_backup(directory).unwrap_err().code(), "NO_BACKUP");
}

/// Only the files in the list are read, and only if they are regular files: a pipe or a device can make reading wait
/// or never end. A second copy of a small file isn't in the list, but would be read with it, so it is a fault.
#[test]
fn a_backup_is_read_only_from_regular_files_in_its_list() {
    let (directory, _) = backup();
    let directory = directory.path();
    for name in ["segments/MANIFEST.2", "RULES.2", "DELETIONS.2"] {
        fs::write(directory.join(name), b"another copy").unwrap();
    }
    let names: Vec<_> = faults(directory)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["RULES.2", "DELETIONS.2", "segments/MANIFEST.2"]);
    for name in ["segments/MANIFEST.2", "RULES.2", "DELETIONS.2"] {
        fs::remove_file(directory.join(name)).unwrap();
    }
    assert!(check_backup(directory).unwrap().is_intact());
    #[cfg(unix)]
    for file in [BackupFile::Rules, BackupFile::Segment(3)] {
        let path = file.path(directory);
        let intact = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let faults = faults(directory);
        assert!(
            matches!(&faults[..], [(name, FaultReason::Missing)] if *name == file.to_string()),
            "{faults:?}"
        );
        fs::remove_file(&path).unwrap();
        fs::write(&path, intact).unwrap();
    }
}

#[test]
fn a_fault_says_which_file_and_why() {
    let (directory, _) = backup();
    let path = directory.path().join("RULES");
    let intact = fs::read(&path).unwrap();
    let message = || {
        let checked = check_backup(directory.path()).unwrap();
        let message = checked.faults[0].to_string();
        let path = path.to_str().unwrap();
        message.strip_prefix(path).unwrap().to_owned()
    };
    fs::write(&path, b"NVRL").unwrap();
    let expected = intact.len();
    assert_eq!(message(), format!(" has 4 bytes instead of {expected}"));
    fs::write(&path, vec![0; expected]).unwrap();
    assert_eq!(message(), " doesn't match its checksum");
    fs::remove_file(&path).unwrap();
    assert_eq!(message(), " is missing");

    // From a newer build, which wrote it as it is.
    let rules = [&layout::header(*b"NVRL", 9)[..], &[0; 4]].concat();
    fs::write(&path, rules).unwrap();
    list(directory.path(), &files());
    assert_eq!(message(), " uses unsupported format version 9");
}

#[test]
fn a_fault_of_the_disk_or_of_a_block_says_what_it_is() {
    let error = std::io::Error::other("the disk is broken");
    let reason = FaultReason::Unreadable(error).to_string();
    assert_eq!(reason, "can't be read: the disk is broken");
    let error = StorageError::InvalidInput("it is too new");
    let reason = FaultReason::Unusable(error).to_string();
    assert_eq!(reason, "can't be used: invalid input: it is too new");
}

#[test]
fn a_list_that_is_too_long_is_not_read() {
    let (directory, _) = backup();
    let path = directory.path().join("BACKUP");
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    // This takes no space on the disk.
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    let error = check_backup(directory.path()).unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
}

/// The list has a checksum, so only a list with the right one reaches these checks.
#[test]
fn a_list_with_the_right_checksum_can_still_be_wrong() {
    let (directory, _) = backup();
    let path = directory.path().join("BACKUP");
    let intact = fs::read(&path).unwrap();
    let body = &intact[HEADER_BYTES..intact.len() - 4];
    let version = body
        .windows(5)
        .position(|window| window == b"0.1.0")
        .unwrap();
    let mut longer = body.to_vec();
    longer.push(0);
    let mut with_control = body.to_vec();
    with_control[version + 1] = b'\n';
    for (body, reason) in [
        (longer, "there is more after the last file"),
        (with_control, "the version of Nova has control characters"),
    ] {
        let mut contents = intact[..HEADER_BYTES].to_vec();
        contents.extend_from_slice(&body);
        contents.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        fs::write(&path, contents).unwrap();
        let error = Backup::load(directory.path()).unwrap_err();
        assert_eq!(error.code(), "CORRUPT");
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn a_file_is_not_the_directory_of_a_backup() {
    let (directory, _) = backup();
    let error = check_backup(&directory.path().join("RULES")).unwrap_err();
    // Something is there, so this doesn't say that there is no backup.
    assert_eq!(error.code(), "IO");
}

#[test]
fn the_list_and_the_manifest_name_the_same_segments() {
    for numbers in [&[3][..], &[3, 1, 2]] {
        let (directory, _) = backup();
        let manifest = layout::manifest(5, 9, numbers);
        fs::write(BackupFile::Manifest.path(directory.path()), manifest).unwrap();
        list(directory.path(), &files());
        let faults = faults(directory.path());
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].0, "BACKUP");
    }
}

/// Without its deletions, for example, the backup would show points again that were deleted.
#[test]
fn files_that_the_manifest_requires_are_listed() {
    let small = [
        BackupFile::Deletions,
        BackupFile::Rules,
        BackupFile::Descriptions,
    ];
    for (bit, missing) in small.into_iter().enumerate() {
        let (directory, _) = backup();
        let mut files = files();
        files.retain(|(file, _)| *file != missing);
        list(directory.path(), &files);
        let found = faults(directory.path());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "BACKUP");
        // A database that never had the file doesn't need it.
        let manifest = layout::manifest_requiring(7 & !(1 << bit), 5, 9, &[3, 1]);
        fs::write(BackupFile::Manifest.path(directory.path()), manifest).unwrap();
        list(directory.path(), &files);
        assert!(check_backup(directory.path()).unwrap().is_intact());
    }
}

/// A restore starts from the manifest of the backup, and copies files only as they were when the backup was checked.
#[test]
fn a_restore_copies_files_only_as_they_were_checked() {
    let (empty, target) = (tempdir().unwrap(), tempdir().unwrap());
    let error = RestoreWriter::start(empty.path(), target.path(), 0).unwrap_err();
    let is_missing =
        matches!(&error, StorageError::Io { source, .. } if source.kind() == ErrorKind::NotFound);
    assert!(is_missing, "{error}");
    let error = RestoreWriter::first_log_of(empty.path()).unwrap_err();
    let is_missing =
        matches!(&error, StorageError::Io { source, .. } if source.kind() == ErrorKind::NotFound);
    assert!(is_missing, "{error}");

    let (directory, backup) = backup();
    let mut writer = RestoreWriter::start(directory.path(), target.path(), 0).unwrap();
    assert_eq!(writer.numbers(), [3, 1]);
    let first_log = RestoreWriter::first_log_of(directory.path()).unwrap();
    assert_eq!(first_log, writer.first_log());
    let entry = |file| {
        backup
            .files
            .iter()
            .find(|entry| entry.file == file)
            .unwrap()
    };
    // The new database gets a manifest of its own, once everything else is there.
    let error = writer.copy(entry(BackupFile::Manifest)).unwrap_err();
    assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
    let copied = |file: BackupFile| fs::read(file.path(target.path())).ok();
    writer.copy(entry(BackupFile::Rules)).unwrap();
    let rules = fs::read(BackupFile::Rules.path(directory.path())).unwrap();
    assert_eq!(copied(BackupFile::Rules), Some(rules));

    // A file that changed after the check is not copied.
    let path = BackupFile::Segment(3).path(directory.path());
    let mut contents = fs::read(&path).unwrap();
    let last = contents.len() - 1;
    contents[last] ^= 1;
    fs::write(&path, contents).unwrap();
    let error = writer.copy(entry(BackupFile::Segment(3))).unwrap_err();
    assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
    assert_eq!(copied(BackupFile::Segment(3)), None);
}

/// The copy of an index isn't in the list, so its checksums are all that protect it. One that gives its segment an
/// impossible length makes the segment count as damaged, which a restore checks first, and takes no memory for it.
#[test]
fn a_copy_of_an_index_with_an_impossible_length_is_a_fault() {
    let (directory, _) = backup();
    let path = BackupFile::Segment(1).path(directory.path());
    let mut segment = layout::segment(NEWEST, &sample(), &PLAIN);
    fs::write(&path, &segment).unwrap();
    Segment::open(&path).unwrap().write_index_copy().unwrap();
    crate::index_copy::claim_length(&path.with_extension("index"), NEWEST, 1 << 60);
    segment[1] ^= 1;
    fs::write(&path, &segment).unwrap();
    list(directory.path(), &files());

    let faults = faults(directory.path());
    assert_eq!(faults.len(), 1, "{faults:?}");
    assert_eq!(faults[0].0, "segments/00000000000000000001.seg");
}

/// Only a segment is worth having with damage. A segment of another database doesn't become a part of the new one.
#[test]
fn a_restore_refuses_files_that_do_not_belong_in_the_new_database() {
    let (directory, backup) = backup();
    let target = tempdir().unwrap();
    let mut writer = RestoreWriter::start(directory.path(), target.path(), 0).unwrap();
    for entry in &backup.files {
        let copied = writer.copy_as_it_is(entry);
        if matches!(entry.file, BackupFile::Segment(_)) {
            copied.unwrap();
        } else {
            let error = copied.unwrap_err();
            assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
            assert!(!entry.file.path(target.path()).exists());
        }
    }
    let other = Segment::open(BackupFile::Segment(3).path(directory.path())).unwrap();
    let error = writer.add(&other).unwrap_err();
    assert!(matches!(error, StorageError::InvalidInput(_)), "{error}");
}

/// Values of a rollup that can't be calculated again stay frozen, and never less than they were.
#[test]
fn a_restore_freezes_rollups_and_forgets_them_without_their_rules() {
    let (directory, _) = backup();
    let rollups = [(1, 1, 500, 100), (4, 2, 900, i64::MIN)];
    let manifest = layout::manifest_with_rollups(7, 5, 9, &[3, 1], &rollups);
    fs::write(BackupFile::Manifest.path(directory.path()), manifest).unwrap();
    let target = tempdir().unwrap();
    let mut writer = RestoreWriter::start(directory.path(), target.path(), 0).unwrap();
    let frozen = |writer: &RestoreWriter| -> Vec<_> {
        let rollups = writer.rollups().iter();
        rollups
            .map(|rollup| (rollup.number, rollup.frozen))
            .collect()
    };
    writer.freeze_rollup(1, 300);
    writer.freeze_rollup(1, 200);
    writer.freeze_rollup(2, 800);
    assert_eq!(frozen(&writer), [(1, 300), (4, i64::MIN)]);
    writer.forget_rollups();
    assert_eq!(frozen(&writer), []);
}

/// Larger than what is read at once.
#[test]
fn large_files_are_read_to_the_end() {
    let (directory, _) = backup();
    let directory = directory.path();
    let path = BackupFile::Deletions.path(directory);
    store_deletions(directory, &[deletion(&"cpu".repeat(1_000_000))]).unwrap();
    fs::remove_file(directory.join("DELETIONS.2")).unwrap();
    let mut contents = fs::read(&path).unwrap();
    list(directory, &files());
    assert!(check_backup(directory).unwrap().is_intact());
    for position in [0, 1_048_576, contents.len() - 1] {
        contents[position] ^= 1;
        fs::write(&path, &contents).unwrap();
        assert!(matches!(faults(directory)[0].1, FaultReason::Checksum));
        contents[position] ^= 1;
    }
}

fn any_backup() -> impl Strategy<Value = Backup> {
    let file = prop_oneof![
        Just(BackupFile::Rules),
        Just(BackupFile::Deletions),
        Just(BackupFile::Descriptions),
        any::<u64>().prop_map(BackupFile::Segment),
    ];
    let entry = |file: BoxedStrategy<BackupFile>| {
        (file, any::<(u64, u32, u32)>()).prop_map(|(file, (bytes, checksum, damaged_blocks))| {
            let has_blocks = matches!(file, BackupFile::Segment(_));
            BackupEntry {
                file,
                bytes,
                checksum,
                damaged_blocks: if has_blocks { damaged_blocks } else { 0 },
            }
        })
    };
    let others = vec(entry(file.boxed()), 0..8);
    let manifest = entry(Just(BackupFile::Manifest).boxed());
    let fields = any::<(i64, u64, u64)>();
    (fields, r"\PC{0,20}", others, manifest, any::<Index>()).prop_map(
        |((timestamp, retention_ms, points), version, mut files, manifest, position)| {
            let mut seen = BTreeSet::new();
            files.retain(|entry| seen.insert(entry.file.to_string()));
            files.insert(position.index(files.len() + 1), manifest);
            // Only a backup with notes can lack segments.
            let has_gaps = files.iter().any(|entry| entry.file == BackupFile::Gaps);
            Backup {
                timestamp,
                retention_ms,
                version,
                points,
                files,
                left_out_segments: if has_gaps { points % 7 } else { 0 },
            }
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn the_list_round_trips_and_damage_is_found(
        backup in any_backup(),
        position in any::<Index>(),
        // A checksum notices all damage within four consecutive bytes.
        masks in vec(any::<u8>(), 1..=4),
        cut in any::<Index>(),
    ) {
        let directory = tempdir().unwrap();
        backup.store(directory.path()).unwrap();
        prop_assert_eq!(Backup::load(directory.path()).unwrap(), backup);

        let path = directory.path().join("BACKUP");
        let intact = fs::read(&path).unwrap();
        let mut damaged = intact.clone();
        for (byte, mask) in damaged[position.index(intact.len())..].iter_mut().zip(masks) {
            *byte ^= mask;
        }
        prop_assume!(damaged != intact);
        for contents in [damaged, intact[..cut.index(intact.len())].to_vec()] {
            fs::write(&path, &contents).unwrap();
            prop_assert!(Backup::load(directory.path()).is_err());
        }
    }
}

/// A restore that may link segments links only those that are still as the list says, once it has read them through,
/// and copies the small files. A segment that changed since the backup was checked is refused, and nothing of it is
/// in the new database.
#[test]
fn a_restore_links_only_segments_that_are_as_the_list_says() {
    let (directory, backup) = backup();
    let target = tempdir().unwrap();
    let mut writer = RestoreWriter::start(directory.path(), target.path(), 0).unwrap();
    writer.link_checked_segments();
    let is_segment = |entry: &&BackupEntry| matches!(entry.file, BackupFile::Segment(_));
    let segments: Vec<_> = backup.files.iter().filter(is_segment).collect();
    let (changed, intact) = segments.split_first().unwrap();
    let path = changed.file.path(directory.path());
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let error = writer.copy(changed).unwrap_err();
    assert!(matches!(error, StorageError::Damaged { .. }), "{error}");
    assert!(!changed.file.path(target.path()).exists());

    let same_file = |entry: &BackupEntry| {
        let (from, to) = (
            fs::metadata(entry.file.path(directory.path())).unwrap(),
            fs::metadata(entry.file.path(target.path())).unwrap(),
        );
        assert_eq!(from.len(), to.len());
        #[cfg(unix)]
        return std::os::unix::fs::MetadataExt::ino(&from)
            == std::os::unix::fs::MetadataExt::ino(&to);
        #[cfg(not(unix))]
        return true;
    };
    for entry in intact {
        writer.copy(entry).unwrap();
        assert!(same_file(entry), "{}", entry.file);
    }
    for entry in &backup.files {
        if !is_segment(&entry) && entry.file != BackupFile::Manifest {
            writer.copy(entry).unwrap();
            if cfg!(unix) {
                assert!(!same_file(entry), "{}", entry.file);
            }
        }
    }
}

/// Where a segment can't become a link, as on a file system without them, it is copied instead, and is the same as the
/// backup's. Here a file in the way of the link takes the place of such a file system.
#[cfg(unix)]
#[test]
fn a_segment_that_cant_be_linked_is_copied() {
    use std::os::unix::fs::MetadataExt as _;

    let (directory, backup) = backup();
    let target = tempdir().unwrap();
    let mut writer = RestoreWriter::start(directory.path(), target.path(), 0).unwrap();
    writer.link_checked_segments();
    let segment = backup
        .files
        .iter()
        .find(|entry| matches!(entry.file, BackupFile::Segment(_)))
        .unwrap();
    let (from, to) = (
        segment.file.path(directory.path()),
        segment.file.path(target.path()),
    );
    fs::write(&to, b"in the way").unwrap();
    writer.copy(segment).unwrap();
    assert_eq!(fs::read(&to).unwrap(), fs::read(&from).unwrap());
    let (from, to) = (fs::metadata(&from).unwrap(), fs::metadata(&to).unwrap());
    assert_ne!(from.ino(), to.ino());
}
