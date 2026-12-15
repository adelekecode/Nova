use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use nova_storage::{
    DescriptionFile, RequiredFiles, SegmentStore, StoredDescription, StoredRule, store_rules,
};
use nova_types::{Retention, SeriesKey};
use tempfile::tempdir;

use super::{LimitFile, find_missing};
use crate::{
    Description, Engine, EngineError, EngineOptions,
    checkpoint::tests::{remove_both, second_copy, write_both},
    inspect_segments,
    retention::tests::{Setup, key, key_selector, read, wait_until, write},
};

const BOTH: [LimitFile; 2] = [LimitFile::Rules, LimitFile::Descriptions];

fn years(number: u64) -> Retention {
    Retention::from_millis(number * 365 * 24 * 60 * 60 * 1_000)
}

fn forever() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Sets a limit that is kept in one of the files. No point of these tests ever reaches it.
fn set_limit(engine: &Engine, file: LimitFile, series: &str) -> Result<(), EngineError> {
    let retention = years(900);
    match file {
        LimitFile::Rules => engine.set_retention(key_selector(series), retention),
        LimitFile::Descriptions => {
            let description = Description {
                retention: Some(retention),
                labels: Vec::new(),
            };
            engine.create_series(key(series), description)
        }
    }
}

fn has_limit(engine: &Engine, file: LimitFile, series: &str) -> bool {
    match file {
        LimitFile::Rules => !engine.retention_rules().is_empty(),
        LimitFile::Descriptions => {
            let series: SeriesKey = key(series);
            engine.description(&series).is_some()
        }
    }
}

fn required(directory: &Path) -> RequiredFiles {
    SegmentStore::read_required_files(&directory.join("segments")).unwrap()
}

/// Returns the contents of all files.
fn contents(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut contents = BTreeMap::new();
    for directory in [directory.to_owned(), directory.join("segments")] {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                contents.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    contents
}

fn open(directory: &Path) -> Result<Engine, EngineError> {
    Engine::open_with_options(directory, EngineOptions::default())
}

#[test]
fn a_database_is_not_opened_without_its_limits() {
    for (file, other) in [(BOTH[0], BOTH[1]), (BOTH[1], BOTH[0])] {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let engine = open(directory).unwrap();
        assert_eq!(required(directory), RequiredFiles::default());
        set_limit(&engine, file, "cpu").unwrap();
        // At once, and not only when points are moved to disk.
        assert_eq!(required(directory), file.required());
        drop(engine);
        let path = directory.join(file.to_string());
        let intact = fs::read(&path).unwrap();
        assert!(find_missing(directory, file).unwrap().is_none());

        remove_both(&path);
        // A start would remove this, but it has to leave everything alone.
        fs::write(directory.join("segments/00000000000000000009.seg.tmp"), "").unwrap();
        let before = contents(directory);
        let code = format!("MISSING_{file}");
        for error in [
            open(directory).err().unwrap(),
            inspect_segments(directory, Retention::FOREVER).unwrap_err(),
        ] {
            assert_eq!(error.code(), code);
            let command = format!("nova-server repair --without {file} --apply");
            let message = error.to_string();
            assert!(message.contains(&command), "{message}");
            assert!(message.contains(path.to_str().unwrap()), "{message}");
        }
        assert!(find_missing(directory, other).unwrap().is_none());
        let missing = find_missing(directory, file).unwrap().unwrap();
        // The database stays closed until there is a decision.
        let error = open(directory).err().unwrap();
        assert_eq!(error.code(), "DATA_DIRECTORY_LOCKED");
        assert_eq!(contents(directory), before);

        // A backup helps, and then nothing is missing. The second copy is written again from it.
        fs::write(&path, &intact).unwrap();
        drop(missing);
        assert!(has_limit(&open(directory).unwrap(), file, "cpu"));

        remove_both(&path);
        let missing = find_missing(directory, file).unwrap().unwrap();
        missing.give_up().unwrap();
        assert!(find_missing(directory, file).unwrap().is_none());
        for _ in 0..2 {
            let engine = open(directory).unwrap();
            assert!(!has_limit(&engine, file, "cpu"));
            set_limit(&engine, file, "cpu").unwrap();
            drop(engine);
            assert!(has_limit(&open(directory).unwrap(), file, "cpu"));
            remove_both(&path);
            find_missing(directory, file)
                .unwrap()
                .unwrap()
                .give_up()
                .unwrap();
        }
    }
}

/// Only a missing file can be given up. Damage needs another decision, because some of it may be readable.
#[test]
fn a_damaged_file_is_not_given_up() {
    for file in BOTH {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        assert!(find_missing(directory, file).is_err());
        let engine = open(directory).unwrap();
        let error = find_missing(directory, file).unwrap_err();
        assert_eq!(error.code(), "DATA_DIRECTORY_LOCKED");
        set_limit(&engine, file, "cpu").unwrap();
        drop(engine);
        write_both(&directory.join(file.to_string()), b"damaged");
        assert_eq!(open(directory).err().unwrap().code(), "CORRUPT");
        assert!(find_missing(directory, file).unwrap().is_none());
    }
}

/// Databases from before this have the files, but their manifest doesn't say so.
#[test]
fn files_that_exist_already_are_required_from_the_next_manifest_on() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    let setup = forever();
    drop(setup.open(directory));
    let add_files = || {
        let retention_ms = years(900).millis().unwrap().get();
        let rule = StoredRule {
            selector: "cpu".to_owned(),
            retention_ms,
        };
        store_rules(directory, &[rule]).unwrap();
        let description = StoredDescription {
            series: "mem".to_owned(),
            retention_ms: Some(retention_ms),
            labels: Vec::new(),
        };
        let (mut file, ..) = DescriptionFile::open(directory).unwrap();
        file.add(&[description]).unwrap();
    };
    add_files();
    let manifest = directory.join("segments/MANIFEST");
    let before = fs::read(&manifest).unwrap();
    drop(setup.open(directory));
    // Opening alone changes nothing, so earlier builds can still open it, and nothing has to exist.
    assert_eq!(fs::read(&manifest).unwrap(), before);
    for file in BOTH {
        remove_both(&directory.join(file.to_string()));
        assert!(find_missing(directory, file).unwrap().is_none());
    }
    drop(setup.open(directory));

    add_files();
    let engine = setup.open(directory);
    write(&engine, "cpu", 0..4);
    let both = RequiredFiles::RULES.with(RequiredFiles::DESCRIPTIONS);
    wait_until("the next manifest", || required(directory) == both);
    drop(engine);
    assert_eq!(read(&setup.open(directory), "cpu"), [0, 1, 2, 3]);
}

/// The limit is durable already, so refusing it would be wrong.
#[test]
fn a_limit_counts_even_if_the_manifest_cannot_be_written() {
    for file in BOTH {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let setup = forever();
        let engine = setup.open(directory);
        let blocker = directory.join("segments/MANIFEST.tmp");
        fs::create_dir(&blocker).unwrap();
        set_limit(&engine, file, "cpu").unwrap();
        assert_eq!(required(directory), RequiredFiles::default());
        assert!(has_limit(&engine, file, "cpu"));
        fs::remove_dir(&blocker).unwrap();
        write(&engine, "mem", 0..4);
        wait_until("the next manifest", || {
            required(directory) == file.required()
        });
        drop(engine);
        assert!(has_limit(&setup.open(directory), file, "cpu"));
    }
}

#[test]
fn a_database_whose_last_limit_was_removed_can_be_opened() {
    let directory = tempdir().unwrap();
    let engine = open(directory.path()).unwrap();
    // Without any change, there is no file that could be missing.
    assert!(!engine.remove_retention(key_selector("cpu")).unwrap());
    assert_eq!(required(directory.path()), RequiredFiles::default());
    set_limit(&engine, LimitFile::Rules, "cpu").unwrap();
    assert!(engine.remove_retention(key_selector("cpu")).unwrap());
    drop(engine);
    assert_eq!(required(directory.path()), RequiredFiles::RULES);
    assert!(open(directory.path()).unwrap().retention_rules().is_empty());
}

/// One copy of each small file is enough. A start writes the other one again, and keeps a damaged one in `damaged/`.
#[test]
fn one_copy_of_each_small_file_is_enough() {
    let directory = tempdir().unwrap();
    let directory = directory.path();
    let engine = open(directory).unwrap();
    for file in BOTH {
        set_limit(&engine, file, "cpu").unwrap();
    }
    engine.delete_series(key("cpu"), 0, 1).unwrap();
    drop(engine);
    let paths = ["segments/MANIFEST", "RULES", "DELETIONS", "DESCRIPTIONS"]
        .map(|name| directory.join(name));
    let is_whole = || {
        let engine = open(directory).unwrap();
        let healed = engine.metrics().copies_healed.get();
        assert!(BOTH.into_iter().all(|file| has_limit(&engine, file, "cpu")));
        drop(engine);
        for path in &paths {
            assert_eq!(
                fs::read(path).unwrap(),
                fs::read(second_copy(path)).unwrap(),
                "{}",
                path.display()
            );
        }
        healed
    };
    assert_eq!(is_whole(), 0);

    // The first copies are damaged, and then the second ones are missing.
    for path in &paths {
        fs::write(path, b"damaged").unwrap();
    }
    assert_eq!(is_whole(), 4);
    let kept = fs::read_dir(directory.join("damaged")).unwrap();
    let kept: Vec<_> = kept
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(kept, [b"damaged"; 4]);
    for path in &paths {
        fs::remove_file(second_copy(path)).unwrap();
    }
    assert_eq!(is_whole(), 4);
    assert_eq!(is_whole(), 0);
}
