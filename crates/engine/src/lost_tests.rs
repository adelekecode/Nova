//! What answers say about points of whole segments that can't be read, above all of series that only those had.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_query::{
    Aggregation, Cancellation, Execution, Function, Incomplete, Limits, Operation, Query,
    Selection, SystemClock, TimeRange,
};
use nova_storage::{Gap, GapFault, check_backup, load_gaps, store_gaps};
use nova_types::{LabelFilter, SeriesKey};
use tempfile::{TempDir, tempdir};

use crate::{
    Description, DiskLimits, Engine, Hint, Reading, RestoreOptions, Rollup, RollupFunctions,
    SeriesFilter, restore,
    retention::tests::{DAY, START, Setup, key, key_selector, let_it_run, read, wait_until, write},
};

const ALL: (i64, i64) = (i64::MIN, i64::MAX);

/// A series, the time in which it lacks points, and how many at most.
type Lacked = (String, i64, i64, Option<u64>);

fn setup() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Creates a database with a segment that has points of `cpu` and is the only one with `mem{host="a"}`, and one that has
/// only `cpu`. Returns the path of the first segment.
fn create(setup: &Setup) -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    let points = [("cpu", 10), ("cpu", 11), (r#"mem{host="a"}"#, 12)];
    let points = points.map(|(series, time)| (key(series), nova_types::Point::new(time, 1.0)));
    engine.write_batch(points).unwrap();
    write(&engine, r#"mem{host="a"}"#, [13]);
    wait_until("the first segment", || engine.disk_segment_count() == 1);
    let segment = Arc::clone(&engine.shared.read_memory().disk()[0]);
    wait_until("the copy of its index", || segment.has_index_copy());
    write(&engine, "cpu", [20, 21, 22, 23]);
    wait_until("the second segment", || engine.disk_segment_count() == 2);
    (directory, segment.path().to_owned())
}

/// Removes the file with the times of all segments, which databases of earlier builds don't have.
fn forget_times(directory: &Path) {
    fs::remove_file(directory.join("segments/TIMES")).unwrap();
}

/// Cuts off the end of a file, where the index of a segment is.
fn cut_short(path: &PathBuf) {
    let contents = fs::read(path).unwrap();
    fs::write(path, &contents[..contents.len() / 2]).unwrap();
}

fn listed(incomplete: &[Incomplete]) -> Vec<Lacked> {
    let listed = incomplete.iter().map(|lacked| {
        let (start, end) = (lacked.range.start(), lacked.range.end());
        (lacked.series.to_string(), start, end, lacked.points)
    });
    listed.collect()
}

fn times((start, end): (i64, i64)) -> TimeRange {
    TimeRange::new(start, end).unwrap()
}

/// Returns the series that a query finds, and what it says it lacks.
fn query(
    engine: &Engine,
    selection: impl Into<Selection>,
    range: (i64, i64),
    operation: Operation,
) -> (Vec<String>, Vec<Lacked>) {
    let query = Query::new(selection, times(range), operation).unwrap();
    let result = engine.query(&query, &Limits::default(), &Cancellation::new());
    let result = result.unwrap();
    let series = result.series.iter().map(|series| series.key.to_string());
    (series.collect(), listed(&result.incomplete))
}

/// Returns what a query of all points in a range by metric says it lacks.
fn lacked(engine: &Engine, selector: &str, range: (i64, i64)) -> Vec<Lacked> {
    query(engine, key_selector(selector), range, Operation::Points).1
}

/// Returns what `RANGE` says it lacks.
fn range_lacks(engine: &Engine, series: &str, (start, end): (i64, i64)) -> Vec<Lacked> {
    let read = engine.start_range(&key(series), start, end).unwrap();
    let read = read.finish_at_most(usize::MAX).unwrap().unwrap();
    listed(&read.incomplete)
}

/// Returns what the newest point of a series says it lacks.
fn latest_lacks(engine: &Engine, series: &str) -> Vec<Lacked> {
    let read = engine.latest(&key(series), &Limits::default(), &Cancellation::new());
    listed(&read.unwrap().incomplete)
}

/// Returns what a calculation elsewhere is told that it lacks, and whether it may lack series that nobody knows.
fn snapshot_lacks(engine: &Engine, hint: Hint) -> (Vec<Lacked>, bool) {
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
    let hints = [hint];
    let reading = Reading {
        filter: SeriesFilter {
            hints: &hints,
            fits: &|series: &SeriesKey| series.metric.as_str() == "mem",
        },
        range: times((0, 100)),
    };
    // The same series twice, as in `mem / mem`.
    let snapshot = engine
        .snapshot(&[reading, reading], &mut execution)
        .unwrap();
    let reader = snapshot.reader();
    for number in 0..snapshot.series(0).len() {
        let points = reader.points(0, number, &mut execution).unwrap();
        points.close(&mut execution);
    }
    (listed(execution.incomplete()), snapshot.lacks_series())
}

fn missing(series: &str, (start, end): (i64, i64)) -> Vec<Lacked> {
    vec![(series.to_owned(), start, end, None)]
}

/// Neither the segment nor the copy of its index can be read at the start, whether they are damaged or gone, and nothing
/// says when its points were. Nothing knows of `mem` then, and every way to ask for it says that something may be
/// missing.
#[test]
fn answers_lack_series_that_nobody_knows() {
    let series = r#"mem{host="a"}"#;
    for is_gone in [false, true] {
        let setup = setup();
        let (directory, path) = create(&setup);
        let kept = [path.clone(), path.with_extension("index")].map(|path| {
            let contents = fs::read(&path).unwrap();
            if is_gone {
                fs::remove_file(&path).unwrap();
            } else {
                cut_short(&path);
            }
            (path, contents)
        });
        forget_times(directory.path());
        let engine = setup.open(directory.path());
        let status = engine.status();
        let segments = (status.unusable_segments, status.missing_segments);
        assert_eq!((segments, status.unlisted_segments), ((1, 1), 1));
        assert!(!engine.has_series(&key(series)));

        // By metric, nothing can say which series are missing.
        assert_eq!(lacked(&engine, "mem", ALL), missing("mem", ALL));
        assert_eq!(lacked(&engine, series, (12, 90)), missing("mem", (12, 90)));
        let count = Operation::Aggregate(Aggregation {
            function: Function::Count,
            bucket_width: None,
            group_by: None,
        });
        let counted = query(&engine, key_selector("mem"), (0, 50), count);
        assert_eq!(counted, (Vec::new(), missing("mem", (0, 50))));
        // By name, it is this one.
        let named = Selection::Series(vec![key(series)]);
        let found = query(&engine, named, (0, 50), Operation::Points);
        assert_eq!(found, (Vec::new(), missing(series, (0, 50))));
        assert_eq!(
            range_lacks(&engine, series, (0, 50)),
            missing(series, (0, 50))
        );
        assert_eq!(latest_lacks(&engine, series), missing(series, ALL));
        // Only points from its newest one on could change what the newest one is.
        let later = (23, i64::MAX);
        assert_eq!(latest_lacks(&engine, "cpu"), missing("cpu", later));
        assert_eq!(
            listed(&engine.missing_points(&key(series))),
            missing(series, ALL)
        );

        // A series that has points in other segments is only named once, whether or not it has labels.
        assert_eq!(lacked(&engine, "cpu", (0, 50)), missing("cpu", (0, 50)));
        assert_eq!(
            range_lacks(&engine, "cpu", (0, 50)),
            missing("cpu", (0, 50))
        );
        assert_eq!(read(&engine, "cpu"), [20, 21, 22, 23]);

        // Searches by label have no metric to name.
        assert!(engine.lacks_series(times((0, 50))));
        let filter = LabelFilter {
            name: "host".to_owned(),
            values: vec!["a".to_owned()],
            is_negated: false,
        };
        let latest = engine.latest_matching(&[filter], &Limits::default(), &Cancellation::new());
        assert!(latest.unwrap().latest.is_empty());
        let by_metric = snapshot_lacks(&engine, Hint::Metrics(vec!["mem", "not a name\0"]));
        assert_eq!(by_metric.0[0], missing("mem", (0, 100))[0]);
        assert!(!by_metric.1);
        let by_label = snapshot_lacks(&engine, Hint::Label("host", vec!["a"]));
        assert_eq!(by_label, (Vec::new(), true));

        // Once the files are back, nothing is missing anymore.
        drop(engine);
        for (path, contents) in kept {
            fs::write(path, contents).unwrap();
        }
        let engine = setup.open(directory.path());
        assert_eq!(engine.status().missing_segments, 0);
        assert_eq!(read(&engine, series), [12, 13]);
        assert_eq!(lacked(&engine, "mem", ALL), []);
        assert_eq!(range_lacks(&engine, series, ALL), []);
        assert_eq!(latest_lacks(&engine, "none"), []);
        assert!(!engine.lacks_series(times(ALL)));
    }
}

/// Nobody knows which series the segment had, but the file with the times of all segments says when its points were. Then
/// only reads of that time say that something may be missing, also in a backup of the database.
#[test]
fn only_reads_of_the_time_of_a_segment_lack_something() {
    let series = r#"mem{host="a"}"#;
    let setup = setup();
    let (directory, path) = create(&setup);
    fs::remove_file(&path).unwrap();
    fs::remove_file(path.with_extension("index")).unwrap();
    let engine = setup.open(directory.path());
    let places = tempdir().unwrap();
    let backup = engine.back_up(places.path(), None).unwrap();
    let restored = places.path().join("restored");
    let options = RestoreOptions {
        keep_expired: true,
        disk: DiskLimits {
            warn_free_bytes: Some(0),
            min_free_bytes: Some(0),
        },
        allow_damage: None,
    };
    restore(&backup.path, &restored, options).unwrap();
    for engine in [engine, setup.open(&restored)] {
        assert!(!engine.has_series(&key(series)));
        for (metric, name) in [("mem", series), ("cpu", "cpu")] {
            let within = |name: &str, start, end| vec![(name.to_owned(), start, end, Some(4))];
            assert_eq!(lacked(&engine, metric, ALL), within(metric, 10, 13));
            assert_eq!(range_lacks(&engine, name, (12, 90)), within(name, 12, 13));
            for range in [(0, 9), (14, 90)] {
                assert_eq!(lacked(&engine, metric, range), []);
                assert_eq!(range_lacks(&engine, name, range), []);
            }
        }
        assert!(engine.lacks_series(times((0, 10))));
        assert!(!engine.lacks_series(times((14, 90))));
        // It can't have had a later point than this one.
        assert_eq!(latest_lacks(&engine, "cpu"), []);
        assert_ne!(latest_lacks(&engine, series), []);
    }
}

/// With the copy of the index, only what the segment had is missing, and it has its names.
#[test]
fn answers_name_the_series_of_a_segment_with_a_copy_of_its_index() {
    let series = r#"mem{host="a"}"#;
    let setup = setup();
    let (directory, path) = create(&setup);
    fs::remove_file(&path).unwrap();
    let engine = setup.open(directory.path());
    let status = engine.status();
    assert_eq!((status.missing_segments, status.unlisted_segments), (1, 0));
    let expected = vec![(series.to_owned(), 12, 13, Some(2))];
    assert_eq!(lacked(&engine, "mem", ALL), expected);
    assert_eq!(range_lacks(&engine, series, ALL), expected);
    assert_eq!(latest_lacks(&engine, series), expected);
    assert_eq!(
        snapshot_lacks(&engine, Hint::Metrics(vec!["mem"])),
        (expected, false)
    );
    // Everything else is whole.
    assert_eq!(lacked(&engine, "disk", ALL), []);
    assert_eq!(range_lacks(&engine, "cpu", (12, 90)), []);
    assert_eq!(latest_lacks(&engine, "disk"), []);
    assert_eq!(latest_lacks(&engine, "cpu"), []);
    assert!(!engine.lacks_series(times(ALL)));
    // The newest point is certain once it is later than all that is missing.
    for (time, expected) in [(5, true), (13, true), (14, false)] {
        write(&engine, series, [time]);
        assert_eq!(
            latest_lacks(&engine, series).is_empty(),
            !expected,
            "{time}"
        );
    }
    // A query has to look for the newest one if points were deleted, and the same is missing then.
    engine.delete_series(key(series), 14, 14).unwrap();
    assert!(!latest_lacks(&engine, series).is_empty());
    write(&engine, series, [15]);
    assert_eq!(latest_lacks(&engine, series), []);
}

/// Points that would have expired aren't missing, unless the limit depends on the series.
#[test]
fn expired_points_of_unknown_series_are_not_missing() {
    let setup = setup();
    let (directory, path) = create(&setup);
    fs::remove_file(&path).unwrap();
    fs::remove_file(path.with_extension("index")).unwrap();
    forget_times(directory.path());
    let engine = setup.open(directory.path());
    engine
        .set_retention(key_selector("mem"), "1d".parse().unwrap())
        .unwrap();
    // Points expire by the newest one.
    write(&engine, "cpu", [10 * DAY]);
    assert_eq!(lacked(&engine, "mem", (0, 50)), []);
    let [(_, start, ..)] = &lacked(&engine, "mem", ALL)[..] else {
        panic!("one time");
    };
    assert!(*start > 50, "{start}");
    engine
        .set_retention(key_selector(r#"mem{host="a"}"#), "30d".parse().unwrap())
        .unwrap();
    assert_eq!(lacked(&engine, "mem", (0, 50)), missing("mem", (0, 50)));
}

/// The notes of a backup name series that no segment of the restored database has. Reads find them as before.
#[test]
fn a_restored_database_knows_the_series_that_it_lacks() {
    let series = r#"mem{host="a"}"#;
    let setup = setup();
    for has_copy in [true, false] {
        let (directory, path) = create(&setup);
        fs::remove_file(&path).unwrap();
        if !has_copy {
            fs::remove_file(path.with_extension("index")).unwrap();
            forget_times(directory.path());
        }
        let engine = setup.open(directory.path());
        let places = tempdir().unwrap();
        let backup = engine.back_up(places.path(), None).unwrap();
        assert!(check_backup(&backup.path).unwrap().gaps > 0);
        let restored = places.path().join("restored");
        let options = RestoreOptions {
            keep_expired: true,
            disk: DiskLimits {
                warn_free_bytes: Some(0),
                min_free_bytes: Some(0),
            },
            allow_damage: None,
        };
        restore(&backup.path, &restored, options).unwrap();
        let engine = setup.open(&restored);
        assert_eq!(engine.status().missing_segments, 0);
        assert_eq!(engine.has_series(&key(series)), has_copy);
        assert_eq!(engine.lacks_series(times(ALL)), !has_copy);
        let by_metric = lacked(&engine, "mem", ALL);
        let by_name = range_lacks(&engine, series, ALL);
        assert_eq!(latest_lacks(&engine, series), by_name);
        if has_copy {
            let expected = vec![(series.to_owned(), 12, 13, Some(2))];
            assert_eq!((by_metric, by_name), (expected.clone(), expected));
        } else {
            assert_eq!(by_metric, missing("mem", ALL));
            assert_eq!(by_name, missing(series, ALL));
        }
    }
}

/// Notes for a segment whose series nobody knows can still say when its points were. Then only reads of that time say
/// that something may be missing, so that a dashboard of the last hour isn't marked for a segment from long ago.
#[test]
fn only_reads_of_the_time_that_a_note_names_lack_something() {
    let setup = setup();
    let directory = tempdir().unwrap();
    drop(setup.open(directory.path()));
    store_gaps(directory.path(), 1, &[note(None, (100, 200))]).unwrap();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", [50, 150, 250]);
    let within = |series: &str, start, end| vec![(series.to_owned(), start, end, Some(7))];
    for (range, expected) in [
        ((0, 99), None),
        ((201, 300), None),
        ((150, 300), Some((150, 200))),
    ] {
        let expected =
            |series| expected.map_or_else(Vec::new, |(start, end)| within(series, start, end));
        for series in ["cpu", "mem"] {
            assert_eq!(
                lacked(&engine, series, range),
                expected(series),
                "{range:?}"
            );
            assert_eq!(
                range_lacks(&engine, series, range),
                expected(series),
                "{range:?}"
            );
        }
        assert_eq!(
            engine.lacks_series(times(range)),
            !expected("cpu").is_empty()
        );
    }
}

/// The newest point of the source of a rule may be in a segment that can't be read. Its destination then lacks the
/// periods that nobody can calculate.
#[test]
fn the_destination_of_a_rule_lacks_what_its_source_does() {
    let setup = setup();
    let (directory, path) = create(&setup);
    let (source, destination) = (key(r#"mem{host="a"}"#), key("mem_1s"));
    let engine = setup.open(directory.path());
    let description = Description::default();
    engine
        .create_series(destination.clone(), description)
        .unwrap();
    let rule = Rollup::into_series(
        &source,
        &destination,
        RollupFunctions::MAX,
        1000,
        "forever".parse().unwrap(),
    );
    engine.set_rollup(rule).unwrap();
    drop(engine);
    let lacks = |engine: &Engine| {
        let result = engine.query_destination(
            &destination,
            times((1000, 9999)),
            &Operation::Points,
            false,
            &Limits::default(),
            &Cancellation::new(),
        );
        !result.unwrap().unwrap().incomplete.is_empty()
    };
    assert!(!lacks(&setup.open(directory.path())));
    fs::remove_file(&path).unwrap();
    fs::remove_file(path.with_extension("index")).unwrap();
    forget_times(directory.path());
    assert!(lacks(&setup.open(directory.path())));
}

/// A note about points of a series, or of any series, from a segment that this database never got.
fn note(series: Option<&str>, (start, end): (i64, i64)) -> Gap {
    Gap {
        segment: 1_000_000,
        block: None,
        fault: GapFault::Unusable,
        series: series.map(key),
        start,
        end,
        points: 7,
        noticed_ms: 0,
        summary: None,
    }
}

/// Returns the notes that a database has on disk: which series they are about, and when.
fn stored(directory: &Path) -> Vec<(Option<String>, i64, i64)> {
    let (_, notes) = load_gaps(directory).unwrap();
    let notes = notes.into_iter().map(|note| {
        let series = note.series.map(|series| series.to_string());
        (series, note.start, note.end)
    });
    notes.collect()
}

/// A note ends once all of its points would have expired, for every series that it can be about. One that doesn't say
/// when its points were stays.
#[test]
fn notes_end_once_their_points_would_have_expired() {
    let setup = Setup::default();
    let directory = tempdir().unwrap();
    drop(setup.open(directory.path()));
    let notes = [
        note(Some("mem"), (100, 200)),
        note(None, (100, 300)),
        note(None, ALL),
    ];
    store_gaps(directory.path(), 1, &notes).unwrap();
    let engine = setup.open(directory.path());
    engine
        .set_retention(key_selector("disk"), "30d".parse().unwrap())
        .unwrap();
    assert!(engine.has_series(&key("mem")));

    // The limit of `mem` is a day, but the second note can be about `disk` too.
    write(&engine, "cpu", [10 * DAY]);
    let left = [(None, 100, 300), (None, i64::MIN, i64::MAX)];
    wait_until("the first note to end", || stored(directory.path()) == left);
    wait_until("its series to go", || !engine.has_series(&key("mem")));
    let_it_run(&engine);
    assert_eq!(stored(directory.path()), left);
    assert_eq!(engine.status().gaps, 2);

    write(&engine, "cpu", [40 * DAY]);
    let left = [(None, i64::MIN, i64::MAX)];
    wait_until("the second note to end", || {
        stored(directory.path()) == left
    });
    let_it_run(&engine);
    assert_eq!(engine.status().gaps, 1);
    assert!(engine.lacks_series(times((40 * DAY, 41 * DAY))));
    drop(engine);
    let engine = setup.open(directory.path());
    let_it_run(&engine);
    assert_eq!(stored(directory.path()), left);
    assert_eq!(engine.status().gaps, 1);
}

/// Nobody misses points that were deleted. A note learns of each deletion before that is forgotten, so several of them
/// can end it together, also with a restart in between.
#[test]
fn notes_end_once_all_of_their_time_was_deleted() {
    let setup = setup();
    let directory = tempdir().unwrap();
    drop(setup.open(directory.path()));
    let series = r#"mem{host="a"}"#;
    let notes = [note(Some(series), (100, 200)), note(None, (100, 200))];
    store_gaps(directory.path(), 1, &notes).unwrap();
    let left = |start, end| vec![(Some(series.to_owned()), start, end), (None, 100, 200)];
    // Its points are on disk, so that nothing but the note could still need the deletion.
    let forget = |engine: &Engine, time| {
        write(engine, "cpu", [time, time + 1, time + 2, time + 3]);
        wait_until("the deletion to be forgotten", || {
            engine.shared.deletions().is_empty()
        });
    };
    let engine = setup.open(directory.path());
    // One in the middle, and one of another series, change nothing.
    engine.delete_series(key(series), 150, 160).unwrap();
    engine
        .delete_series(key(r#"mem{host="b"}"#), 0, 500)
        .unwrap();
    forget(&engine, 1000);
    assert_eq!(stored(directory.path()), left(100, 200));
    engine.delete_series(key(series), 0, 149).unwrap();
    forget(&engine, 2000);
    assert_eq!(stored(directory.path()), left(150, 200));
    assert_eq!(
        range_lacks(&engine, series, (0, 120)),
        vec![(series.to_owned(), 100, 120, Some(7))],
        "from the other note"
    );
    drop(engine);

    let engine = setup.open(directory.path());
    assert!(engine.has_series(&key(series)));
    engine
        .delete_matching(key_selector("mem"), 150, 1000)
        .unwrap();
    forget(&engine, 3000);
    assert_eq!(stored(directory.path()), [(None, 100, 200)]);
    assert!(!engine.has_series(&key(series)));
    assert_eq!(engine.status().gaps, 1);
}

/// A deletion isn't forgotten while the notes can't be stored that have to learn of it.
#[test]
fn a_note_that_cant_be_stored_ends_later() {
    let setup = setup();
    let directory = tempdir().unwrap();
    drop(setup.open(directory.path()));
    store_gaps(directory.path(), 1, &[note(Some("mem"), (100, 200))]).unwrap();
    let engine = setup.open(directory.path());
    let path = directory.path().join("GAPS");
    fs::remove_file(&path).unwrap();
    fs::create_dir_all(path.join("in the way")).unwrap();
    engine.delete_series(key("mem"), 0, 500).unwrap();
    write(&engine, "cpu", [1, 2, 3, 4]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let_it_run(&engine);
    assert!(!engine.shared.deletions().is_empty());
    assert_eq!(engine.status().gaps, 1);
    fs::remove_dir_all(&path).unwrap();
    wait_until("the deletion to be forgotten", || {
        engine.shared.deletions().is_empty()
    });
    assert_eq!(engine.status().gaps, 0);
    assert_eq!(stored(directory.path()), []);
}

/// The index keeps a series that only a note names, or a query by metric would no longer say what is missing.
#[test]
fn a_series_stays_known_while_a_note_names_it() {
    let setup = Setup::default();
    // Reads leave out what has expired by the clock.
    setup.clock.jump(9 * DAY + 10 - START);
    let directory = tempdir().unwrap();
    drop(setup.open(directory.path()));
    let lost = (9 * DAY, 9 * DAY + 5);
    store_gaps(directory.path(), 1, &[note(Some("mem"), lost)]).unwrap();
    let engine = setup.open(directory.path());
    write(&engine, "mem", [DAY, DAY + 1, DAY + 2, DAY + 3]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(&engine, "cpu", [9 * DAY + 10]);
    wait_until("its points to expire", || engine.disk_segment_count() == 0);
    let_it_run(&engine);
    assert!(engine.has_series(&key("mem")));
    let expected = vec![("mem".to_owned(), lost.0, lost.1, Some(7))];
    assert_eq!(lacked(&engine, "mem", ALL), expected);

    setup.clock.advance(11 * DAY);
    write(&engine, "cpu", [20 * DAY]);
    wait_until("the note to end", || stored(directory.path()).is_empty());
    wait_until("its series to go", || !engine.has_series(&key("mem")));
    assert_eq!(lacked(&engine, "mem", ALL), []);
}
