use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    ops::Range,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nova_metrics::Counter;
use nova_query::{
    Aggregation, Cancellation, Execution, Function, Limits, Operation, Query, Selection,
    SystemClock, TimeRange,
};
use nova_storage::{WalFrame, WalRecord};
use nova_types::{
    LabelMatcher, LabelSet, Listed, MatchKind, NameKind, Point, Retention, Selector, SeriesKey,
};
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{
    DUE_AFTER_MS, DeleteRequest, Deletion, Deletions, Draft, Hidden, MAX_DELETIONS,
    MAX_LOADED_PATTERN_BYTES, MAX_PATTERNS, MAX_SELECTORS, MAX_TEXT_BYTES, MAX_WAITING_SEGMENTS,
    Target,
};
use crate::{
    Description, Engine, EngineError, EngineOptions, Hook, PreparedWrite, RepairOptions,
    checkpoint::{
        Stage,
        tests::{
            END_MARK_BYTES, copy_at_one_moment, damage_block, hook, is_long, keeps, limits,
            remove_both, write_both,
        },
    },
    logs, repair_logs,
    retention::tests::{
        DAY, HOUR, START, Setup, TestClock, files, key, key_selector, let_it_run, read, wait_until,
        write,
    },
    view::View,
};

fn target(text: &str) -> Arc<Target> {
    let selector = text.strip_prefix('*');
    Arc::new(match selector {
        Some(selector) => Target::matching(key_selector(selector)).unwrap(),
        None => Target::Series(key(text)),
    })
}

/// A deletion of some range. A selector is marked by an asterisk.
fn deletion(text: &str, start: i64, end: i64) -> Deletion {
    Deletion {
        id: 0,
        first_log: 5,
        first_segment: 5,
        time: 0,
        start,
        end,
        target: target(text),
        values: Vec::new(),
        of_values: Vec::new(),
    }
}

fn list(deletions: Vec<Deletion>) -> Deletions {
    let add = |list: Deletions, deletion| with(&list, deletion);
    deletions.into_iter().fold(Deletions::default(), add)
}

fn with(list: &Deletions, deletion: Deletion) -> Deletions {
    let mut draft = Draft::of(list);
    assert!(draft.add(deletion).unwrap());
    draft.finish()
}

#[test]
fn deletions_are_found_by_series_and_by_selector() {
    let all = list(vec![
        deletion("cpu", 1, 1),
        deletion(r#"cpu{host="a"}"#, 2, 2),
        deletion("*cpu", 3, 3),
        deletion(r#"*cpu{host=~"a|b"}"#, 4, 4),
        deletion("*mem", 5, 5),
    ]);
    let starts = |series: &str| -> Vec<_> {
        let mut starts: Vec<_> = all
            .of(&key(series))
            .iter()
            .map(|found| found.start)
            .collect();
        starts.sort_unstable();
        starts
    };
    assert_eq!(starts("cpu"), [1, 3]);
    assert_eq!(starts(r#"cpu{host="a"}"#), [2, 3, 4]);
    assert_eq!(starts(r#"cpu{host="b"}"#), [3, 4]);
    assert_eq!(starts(r#"mem{host="b"}"#), [5]);
    assert!(starts("disk").is_empty());

    // Only what a later version added.
    let mut more = with(&all, deletion("cpu", 6, 6));
    more = with(&more, deletion("mem", 7, 7));
    let since = |series: &str| {
        let mut found = Vec::new();
        more.add_since(&all, &key(series), &mut found);
        found.iter().map(|found| found.start).collect::<Vec<_>>()
    };
    assert_eq!((since("cpu"), since("mem")), (vec![6], vec![7]));
    assert!(since("disk").is_empty());
    // Numbers are not used again for others.
    let more = more.without(&HashSet::from([6, 7]));
    assert_eq!(with(&more, deletion("cpu", 8, 8)).last_id, 8);
}

#[test]
fn a_deletion_replaces_those_that_it_includes() {
    let left = |earlier: Deletion, later: Deletion| list(vec![earlier, later]).len();
    let cpu = |start, end| deletion("cpu", start, end);
    assert_eq!(left(cpu(1, 5), cpu(1, 5)), 1);
    assert_eq!(left(cpu(1, 5), cpu(0, 5)), 1);
    assert_eq!(left(cpu(1, 5), cpu(2, 5)), 2);
    assert_eq!(left(cpu(1, 5), cpu(1, 4)), 2);
    assert_eq!(left(cpu(1, 5), deletion("*cpu", 1, 5)), 1);
    assert_eq!(left(deletion("*cpu", 1, 5), cpu(1, 5)), 2);
    assert_eq!(left(cpu(1, 5), deletion("mem", 1, 5)), 2);
    let narrow = || deletion(r#"*cpu{host="a"}"#, 1, 5);
    assert_eq!(left(narrow(), narrow()), 1);
    assert_eq!(left(cpu(1, 5), narrow()), 2);
    // It would include all of these too, but that isn't obvious from the selectors.
    assert_eq!(left(narrow(), deletion("*cpu", 1, 5)), 2);

    // The points of the earlier one don't stay on disk for longer because of this.
    let later = Deletion {
        time: 9,
        ..cpu(0, 9)
    };
    assert_eq!(list(vec![cpu(1, 5), later]).oldest_time(), Some(0));
}

#[test]
fn deletions_are_due_after_some_time_or_if_the_clock_was_set_back() {
    let deletion = Deletion {
        time: START,
        ..deletion("cpu", 0, 0)
    };
    for (now, is_due) in [
        (START, false),
        (START + DUE_AFTER_MS - 1, false),
        (START + DUE_AFTER_MS, true),
        (START - 1, true),
        (i64::MIN, true),
        (i64::MAX, true),
    ] {
        assert_eq!(deletion.is_due(now), is_due, "{now}");
    }
    assert!(deletion.is_due(START + DAY - 1));
}

#[test]
fn waiting_deletions_are_limited() {
    let many = |count: usize, text: &dyn Fn(usize) -> String| {
        let deletions = (0..count).map(|index| Arc::new(deletion(&text(index), 0, 0)));
        Draft::of(&Deletions::new(deletions.collect(), 0))
    };
    let check = |limit: usize, text: &dyn Fn(usize) -> String| {
        let next = deletion(&text(limit), 0, 0);
        assert!(many(limit - 1, text).has_room_for(&next), "{limit}");
        assert!(!many(limit, text).has_room_for(&next), "{limit}");
        // This one takes the place of another.
        let repeated = deletion(&text(0), 0, 0);
        assert!(many(limit, text).has_room_for(&repeated), "{limit}");
    };
    check(MAX_DELETIONS, &|index| format!("m{index}"));
    check(MAX_SELECTORS, &|index| format!("*m{index}"));
    check(MAX_PATTERNS, &|index| format!(r#"*m{index}{{a=~"b"}}"#));
    check(MAX_TEXT_BYTES / (11 + 16 * 262), &|index| {
        // 16 labels of 255 characters each, and the index in one more.
        let labels = (0..16).map(|label| format!(r#",l{label:02}="{:-<255}""#, ""));
        let text = format!(r#"m{{a="{index:04}"{}}}"#, labels.collect::<String>());
        assert_eq!(text.len(), 11 + 16 * 262);
        text
    });
}

proptest! {
    #[test]
    fn hidden_ranges_are_the_same_as_a_set(
        ranges in prop::collection::vec((0_i64..40, 0_i64..12, any::<bool>()), 0..8),
        (start, length) in (-3_i64..45, 0_i64..40),
        offset in select(vec![0, i64::MIN + 5, i64::MAX - 100]),
    ) {
        let at = |time: i64| offset + time;
        let deletions: Vec<_> = ranges.iter().map(|&(start, length, is_concerned)| {
            let first_log = if is_concerned { 8 } else { 7 };
            Arc::new(Deletion { first_log, ..deletion("cpu", at(start), at(start + length)) })
        }).collect();
        let hidden = Hidden::in_memory(&deletions, 7);
        let is_hidden = |time: i64| ranges.iter().any(|&(start, length, is_concerned)| {
            is_concerned && (start..=start + length).contains(&time)
        });
        let end = start + length;
        for time in start..=end {
            prop_assert_eq!(hidden.contains(at(time)), is_hidden(time));
        }
        prop_assert_eq!(hidden.covers(at(start), at(end)), (start..=end).all(is_hidden));
        let within = hidden.within(at(start), at(end));
        let around = hidden.around(at(start), at(end));
        for time in start..=end {
            let times = |(first, last): (i64, i64)| (first..=last).contains(&at(time));
            let in_parts = within.iter().filter(|part| part.contains(at(time))).count();
            prop_assert_eq!(in_parts, usize::from(is_hidden(time)));
            let in_rest = around.iter().filter(|&&part| times(part)).count();
            prop_assert_eq!(in_rest, usize::from(!is_hidden(time)));
        }
        let is_inside = |first: i64, last: i64| at(start) <= first && first <= last && last <= at(end);
        prop_assert!(within.iter().all(|part| is_inside(part.start(), part.end())));
        prop_assert!(around.iter().all(|&(first, last)| is_inside(first, last)));
        prop_assert_eq!(hidden.is_empty(), !ranges.iter().any(|range| range.2));
    }
}

#[test]
fn everything_can_be_hidden() {
    let all = [Arc::new(deletion("cpu", i64::MIN, i64::MAX))];
    let hidden = Hidden::in_memory(&all, 0);
    assert!(hidden.covers(i64::MIN, i64::MAX));
    assert!(hidden.around(i64::MIN, i64::MAX).is_empty());
    assert!(Hidden::default().covers(0, 0).eq(&false));
    let around = Hidden::default().around(i64::MIN, i64::MAX);
    assert_eq!(around, [(i64::MIN, i64::MAX)]);
}

// How an engine uses them.

const ALL: (i64, i64) = (i64::MIN, i64::MAX);

fn setup() -> Setup {
    Setup {
        retention: "forever",
        ..Setup::default()
    }
}

/// Deletes from one series, or from many if the text starts with an asterisk.
fn delete(engine: &Engine, text: &str, (start, end): (i64, i64)) -> Result<(), EngineError> {
    match text.strip_prefix('*') {
        Some(selector) => engine.delete_matching(key_selector(selector), start, end),
        None => engine.delete_series(key(text), start, end),
    }
}

/// Deletes from several targets together. See [`delete`].
fn delete_many(engine: &Engine, deletions: &[(&str, (i64, i64))]) -> Vec<Result<(), EngineError>> {
    let request = |&(text, (start, end)): &(&str, (i64, i64))| match text.strip_prefix('*') {
        Some(selector) => DeleteRequest::Matching {
            selector: key_selector(selector),
            start,
            end,
        },
        None => DeleteRequest::Series {
            series: key(text),
            start,
            end,
        },
    };
    engine.delete_many(deletions.iter().map(request).collect())
}

/// Returns `OK` or the code of the error for each.
fn codes(results: &[Result<(), EngineError>]) -> Vec<&'static str> {
    let code = |result: &Result<(), EngineError>| {
        result.as_ref().map_or_else(EngineError::code, |()| "OK")
    };
    results.iter().map(code).collect()
}

fn values(engine: &Engine, series: &str) -> Vec<(i64, f64)> {
    let points = engine.range(&key(series), ALL.0, ALL.1).unwrap();
    points
        .iter()
        .map(|point| (point.timestamp, point.value))
        .collect()
}

fn write_value(engine: &Engine, series: &str, timestamp: i64, value: f64) {
    let point = Point::new(timestamp, value);
    engine.write(key(series), &point).unwrap();
}

/// Returns a value for every series that a selector finds.
fn aggregate(engine: &Engine, selector: &str, function: Function) -> Vec<f64> {
    let aggregation = Aggregation {
        function,
        bucket_width: None,
        group_by: None,
    };
    let range = TimeRange::new(ALL.0, ALL.1).unwrap();
    let operation = Operation::Aggregate(aggregation);
    let query = Query::new(key_selector(selector), range, operation).unwrap();
    let result = engine.query(&query, &Limits::default(), &Cancellation::default());
    let series = result.unwrap().series;
    series.iter().map(|series| series.points[0].value).collect()
}

/// Returns whether a text is in any file of a database. The engine can remove a file while it is searched, after a
/// merge, so the search starts again then.
fn is_in_files(directory: &Path, text: &str) -> bool {
    for _ in 0..100 {
        match search_files(directory, text) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => return result.unwrap(),
        }
    }
    panic!("files kept disappearing from {}", directory.display());
}

fn search_files(directory: &Path, text: &str) -> io::Result<bool> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let is_found = if path.is_dir() {
            search_files(&path, text)?
        } else {
            let bytes = fs::read(&path)?;
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        };
        if is_found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Waits until no file has any deleted points.
fn wait_until_erased(engine: &Engine) {
    wait_until("the deletions to be carried out", || {
        engine.status().waiting_deletions == 0
    });
}

#[test]
fn points_ranges_and_series_can_be_deleted() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    for series in ["cpu", r#"cpu{host="a"}"#, r#"cpu{host="b"}"#, "mem"] {
        write(&engine, series, 0..10);
    }
    delete(&engine, "cpu", (3, 3)).unwrap();
    delete(&engine, "cpu", (5, 7)).unwrap();
    delete(&engine, r#"*cpu{host=~"a|b"}"#, (0, 8)).unwrap();
    delete(&engine, "mem", ALL).unwrap();
    // There is nothing to delete.
    delete(&engine, "cpu", (3, 3)).unwrap();
    delete(&engine, "unknown", ALL).unwrap();
    delete(&engine, "*unknown", ALL).unwrap();
    let check = |engine: &Engine| {
        assert_eq!(read(engine, "cpu"), [0, 1, 2, 4, 8, 9]);
        assert_eq!(read(engine, r#"cpu{host="a"}"#), [9]);
        assert_eq!(read(engine, r#"cpu{host="b"}"#), [9]);
        assert!(read(engine, "mem").is_empty());
        assert_eq!(aggregate(engine, "cpu", Function::Count), [6.0, 1.0, 1.0]);
        assert_eq!(aggregate(engine, "cpu", Function::Max), [1.0; 3]);
        assert!(aggregate(engine, "mem", Function::Count).is_empty());
    };
    check(&engine);
    assert_eq!(engine.metrics().deletions.get(), 7);
    drop(engine);
    let engine = setup.open(directory.path());
    check(&engine);
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    check(&engine);
    assert_eq!((engine.series_count(), engine.point_count()), (3, 8));
    assert!(!is_in_files(directory.path(), "mem"));
    drop(engine);
    check(&setup.open(directory.path()));
}

/// Selects the series of `cpu` that have a label.
fn with_label(name: &str) -> Selector {
    Selector {
        matchers: vec![LabelMatcher {
            name: name.into(),
            kind: MatchKind::Exists,
            value: String::new(),
        }],
        ..key_selector("cpu")
    }
}

/// Names of labels can be any text, which is stored so that it means the same after a restart.
#[test]
fn any_name_of_a_label_means_itself_after_a_restart() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    let names = ["a=\"b\",c", "a}", "two\nlines", "a"];
    let series = names.map(|name| {
        let labels = LabelSet::new([(name, "b")]).unwrap();
        SeriesKey::new(key("cpu").metric, labels)
    });
    for series in &series {
        engine.write(series.clone(), &Point::new(1, 1.0)).unwrap();
    }
    for name in &names[..3] {
        engine
            .delete_matching(with_label(name), ALL.0, ALL.1)
            .unwrap();
    }
    let check = |engine: &Engine| {
        let left = series.each_ref().map(|series| {
            let points = engine.range(series, ALL.0, ALL.1).unwrap();
            points.len()
        });
        assert_eq!(left, [0, 0, 0, 1]);
    };
    check(&engine);
    drop(engine);
    check(&setup.open(directory.path()));
}

#[test]
fn deletions_that_make_no_sense_are_refused() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write(&engine, "cpu", 0..3);
    let code = |result: Result<(), EngineError>| result.unwrap_err().code();
    assert_eq!(code(delete(&engine, "cpu", (2, 1))), "INVALID_RANGE");
    assert_eq!(code(delete(&engine, "*cpu", (2, 1))), "INVALID_RANGE");
    let selector = r#"*cpu{a=~"("}"#;
    assert_eq!(code(delete(&engine, selector, ALL)), "INVALID_REGEX");
    // As text, it would mean nothing after a restart.
    let result = engine.delete_matching(with_label(""), ALL.0, ALL.1);
    assert_eq!(code(result), "INVALID_DELETION");
    // Nothing was changed, and the database can still be used by earlier versions.
    assert!(!directory.path().join("DELETIONS").exists());
    assert_eq!(engine.metrics().deletions.get(), 0);
    assert_eq!(read(&engine, "cpu"), [0, 1, 2]);
}

/// What can happen between a write and a deletion.
const INTERRUPTIONS: [&str; 5] = ["nothing", "disk", "restart", "crash", "merge"];

/// Writes a value, deletes it, and writes another one at the same time, with something else in between.
#[test]
fn a_deletion_applies_to_everything_before_it_and_to_nothing_after_it() {
    for first in INTERRUPTIONS {
        for second in INTERRUPTIONS {
            for third in INTERRUPTIONS {
                let context = format!("{first}, {second}, {third}");
                let mut directory = tempdir().unwrap();
                let setup = setup();
                let mut engine = setup.open(directory.path());
                let mut others = 0;
                let mut interrupt = |what: &str, engine: &mut Engine, directory: &mut TempDir| {
                    let mut fill = || {
                        others += 4;
                        write(engine, "other", others - 4..others);
                    };
                    match what {
                        "disk" => fill(),
                        "merge" => (0..4).for_each(|_| fill()),
                        "restart" | "crash" => {
                            if what == "crash" {
                                *directory = copy_at_one_moment(directory.path());
                            }
                            // The old one can only lock the directory until it is gone.
                            let unused = tempdir().unwrap();
                            drop(std::mem::replace(engine, setup.open(unused.path())));
                            *engine = setup.open(directory.path());
                        }
                        _ => return,
                    }
                    let_it_run(engine);
                };
                write_value(&engine, "cpu", 7, 1.0);
                write_value(&engine, "cpu", 8, 1.0);
                interrupt(first, &mut engine, &mut directory);
                delete(&engine, "cpu", (7, 7)).unwrap();
                assert_eq!(values(&engine, "cpu"), [(8, 1.0)], "{context}");
                interrupt(second, &mut engine, &mut directory);
                assert_eq!(values(&engine, "cpu"), [(8, 1.0)], "{context}");
                write_value(&engine, "cpu", 7, 2.0);
                interrupt(third, &mut engine, &mut directory);
                let expected = [(7, 2.0), (8, 1.0)];
                assert_eq!(values(&engine, "cpu"), expected, "{context}");
                setup.clock.advance(DUE_AFTER_MS);
                wait_until_erased(&engine);
                assert_eq!(values(&engine, "cpu"), expected, "{context}");
                drop(engine);
                let engine = setup.open(directory.path());
                assert_eq!(values(&engine, "cpu"), expected, "{context}");
            }
        }
    }
}

#[test]
fn deleted_points_are_gone_from_every_file_within_a_day() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    write(&engine, "secret", [1]);
    for start in [0, 250, 500, 750] {
        write(&engine, "cpu", start..start + 250);
    }
    let_it_run(&engine);
    assert!(is_in_files(directory.path(), "secret"));

    delete(&engine, "secret", ALL).unwrap();
    // Rewriting everything for a single point can wait.
    let_it_run(&engine);
    let status = engine.status();
    assert_eq!((status.waiting_deletions, status.points), (1, 1001));
    assert_eq!(status.oldest_deletion, Some(START));
    setup.clock.advance(DUE_AFTER_MS - 1);
    let_it_run(&engine);
    assert_eq!(engine.point_count(), 1001);
    // Doing it again gives nobody more time.
    delete(&engine, "secret", ALL).unwrap();
    assert_eq!(engine.status().waiting_deletions, 1);
    setup.clock.advance(1);
    wait_until_erased(&engine);
    assert_eq!((engine.point_count(), engine.series_count()), (1000, 1));
    assert!(!is_in_files(directory.path(), "secret"));
    let metrics = engine.metrics();
    assert_eq!(metrics.deleted_points.get(), 1);
    assert_eq!(metrics.deleted_series.get(), 1);
    assert_eq!(
        metrics.expired_points.get() + metrics.expired_series.get(),
        0
    );
    assert_eq!(engine.status().oldest_deletion, None);
}

#[test]
fn deleted_series_are_listed_until_their_points_are_removed() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    let (written, created) = (r#"cpu{host="a"}"#, r#"cpu{host="b"}"#);
    let description = Description {
        labels: vec![("room".to_owned(), "hall".to_owned())],
        ..Description::default()
    };
    engine.create_series(key(created), description).unwrap();
    for series in [written, created] {
        write(&engine, series, [1]);
    }
    for start in [0, 250, 500, 750] {
        write(&engine, "mem", start..start + 250);
    }
    let_it_run(&engine);

    let (limits, cancellation) = (Limits::default(), Cancellation::default());
    let check = |expected: &[&str], with_points| {
        let listed = Listed::Series(key_selector("cpu"));
        let found = engine.list(&listed, None, 10, &limits, &cancellation);
        assert_eq!(found.unwrap().names, expected);
        let largest = engine.largest(&NameKind::Metric, 10, &limits, &cancellation);
        let largest = largest.unwrap().into_iter();
        let cpu = largest.filter(|found| found.name == "cpu");
        assert_eq!(cpu.map(|found| found.series).sum::<usize>(), with_points);
        let selector = key_selector("cpu");
        let memory = engine.memory_use(Some(&selector), &limits, &cancellation);
        let memory = memory.unwrap();
        assert_eq!(memory.series, with_points);
        assert_eq!(memory.segment_index_bytes > 0, with_points > 0);
    };
    check(&[written, created], 2);
    delete(&engine, "*cpu", ALL).unwrap();
    assert!(aggregate(&engine, "cpu", Function::Count).is_empty());
    check(&[written, created], 2);
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    // What the series was created with stays.
    check(&[created], 0);
}

/// Until then, its old points could become visible with the new description.
#[test]
fn a_deleted_series_can_be_created_again_once_its_points_are_removed() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", [1]);
    write(&engine, "mem", 0..3);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    delete(&engine, "cpu", ALL).unwrap();
    let_it_run(&engine);
    let create = || engine.create_series(key("cpu"), Description::default());
    assert!(engine.has_series(&key("cpu")));
    assert!(matches!(create(), Err(EngineError::SeriesExists)));
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    assert!(!engine.has_series(&key("cpu")));
    create().unwrap();
}

#[test]
fn segments_that_are_mostly_deleted_are_cleaned_soon() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write(&engine, "cpu", 0..4);
    write(&engine, "mem", 0..4);
    wait_until("the segments", || engine.disk_segment_count() == 2);
    // As a whole, without reading it.
    delete(&engine, "cpu", (0, 3)).unwrap();
    wait_until_erased(&engine);
    assert_eq!((engine.disk_segment_count(), engine.series_count()), (1, 1));
    wait_until("the file to go", || files(directory.path()) == 1);

    // From memory, a segment is never written at all.
    write(&engine, "cpu", [1]);
    delete(&engine, "cpu", ALL).unwrap();
    wait_until_erased(&engine);
    assert_eq!((files(directory.path()), engine.series_count()), (1, 1));
    assert_eq!(engine.metrics().deleted_points.get(), 5);
    assert_eq!(engine.metrics().deleted_series.get(), 2);
}

/// The first and the last point of a series that single points between them are deleted from. All of these deletions
/// concern its segment, although few find a point, and most of it stays.
const AROUND: [i64; 2] = [0, 1_000_000];

/// Writes these and two points between them, and waits for their segment. It would be written without the points that
/// are deleted before that, and no deletion would have to wait.
fn write_around(engine: &Engine, series: &str) {
    write(engine, series, [AROUND[0], 1, 2, AROUND[1]]);
    wait_until("the segment", || {
        engine.disk_segment_count() == 1 && engine.status().sealed_segments == 0
    });
}

/// Checks that files are written again once deletions reach half of a limit, though each one deletes little and none is
/// due, and not before. `half` deletions reach it.
fn check_half(series: &str, target: &str, half: usize) {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write_around(&engine, series);
    let times = 1..=i64::try_from(half).unwrap();
    let deletions: Vec<_> = times.map(|time| (target, (time, time))).collect();
    let (last, others) = deletions.split_last().unwrap();
    assert!(delete_many(&engine, others).iter().all(Result::is_ok));
    let_it_run(&engine);
    assert_eq!(engine.status().waiting_deletions, half - 1);
    assert_eq!(engine.metrics().deleted_points.get(), 0);
    delete(&engine, last.0, last.1).unwrap();
    wait_until_erased(&engine);
    assert_eq!(engine.metrics().deleted_points.get(), 2);
    assert_eq!(read(&engine, series), AROUND);
}

#[test]
fn files_are_written_again_at_half_of_the_deletions() {
    check_half("cpu", "cpu", MAX_DELETIONS / 2);
}

#[test]
fn files_are_written_again_at_half_of_the_selectors() {
    check_half("cpu", "*cpu", MAX_SELECTORS / 2);
}

#[test]
fn files_are_written_again_at_half_of_the_patterns() {
    let target = r#"*cpu{host=~"a.*"}"#;
    check_half(r#"cpu{host="ab"}"#, target, MAX_PATTERNS / 2);
}

#[test]
fn files_are_written_again_at_half_of_the_text() {
    let labels = (0..12).map(|label| format!(r#"l{label:02}="{:-<255}""#, ""));
    let series = format!("cpu{{{}}}", labels.collect::<Vec<_>>().join(","));
    let half = (MAX_TEXT_BYTES / 2).div_ceil(key(&series).to_string().len());
    assert!(half < MAX_DELETIONS / 2);
    check_half(&series, &series, half);
}

const HOUR_LONG: Duration = Duration::from_secs(60 * 60);

/// Opens an engine that only looks for points to remove when something asks for it, except for the first time and after
/// each `period`.
fn open_that_waits(
    directory: &Path,
    period: Duration,
    call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
) -> Engine {
    let hook = Hook {
        removal_period: Some(period),
        ..hook(call)
    };
    let options = EngineOptions {
        limits: limits(4),
        ..EngineOptions::default()
    };
    Engine::open_with_hook(directory, options, hook).unwrap()
}

/// Deletes single points of `cpu`, each with a selector.
fn delete_points(engine: &Engine, times: Range<i64>) -> Vec<&'static str> {
    let deletions: Vec<_> = times.map(|time| ("*cpu", (time, time))).collect();
    let mut codes = codes(&delete_many(engine, &deletions));
    codes.dedup();
    codes
}

/// Deletes a point of `cpu` while there is no room for that, and returns how many seconds the answer says to wait.
fn refused_for(engine: &Engine, time: i64) -> u64 {
    let error = delete(engine, "*cpu", (time, time)).unwrap_err();
    assert_eq!(error.code(), "DELETION_LIMIT");
    let text = error.to_string();
    let (_, seconds) = text.split_once("try again in about ").unwrap();
    seconds.strip_suffix(" s").unwrap().parse().unwrap()
}

#[test]
fn deletions_get_room_at_once_while_writes_go_on() {
    let directory = tempdir().unwrap();
    let (started, has_started) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let is_armed = Arc::new(AtomicBool::new(false));
    let armed = Arc::clone(&is_armed);
    let engine = open_that_waits(directory.path(), HOUR_LONG, move |stage| {
        if stage == Stage::MergeWritten && armed.swap(false, Ordering::SeqCst) {
            started.send(()).unwrap();
            is_resumed.lock().unwrap().recv().unwrap();
        }
        Ok(())
    });
    write_around(&engine, "cpu");
    // The first look finds nothing worthwhile, and the next one is an hour away.
    assert_eq!(delete_points(&engine, 1..2), ["OK"]);
    let signals = &engine.shared.signals;
    wait_until("the first look", || {
        signals.sweeps() == 1 && signals.is_waiting()
    });

    is_armed.store(true, Ordering::SeqCst);
    assert_eq!(delete_points(&engine, 2..501), ["OK"]);
    has_started.recv_timeout(Duration::from_secs(120)).unwrap();
    // The file is being written. Until that is over, others only have the other half.
    assert_eq!(delete_points(&engine, 501..1_001), ["OK"]);
    assert!(refused_for(&engine, 1_001) <= 120);
    write(&engine, "mem", 0..3);
    assert_eq!(read(&engine, "mem"), [0, 1, 2]);
    assert_eq!(read(&engine, "cpu"), AROUND);
    assert_eq!(signals.sweeps(), 2);

    resume.send(()).unwrap();
    wait_until("room", || delete_points(&engine, 1_001..1_002) == ["OK"]);
    // The other half needs no request of its own.
    wait_until("the others", || engine.status().waiting_deletions <= 1);
    assert_eq!(read(&engine, "cpu"), AROUND);
}

/// The list also gets shorter while files are still being written. A crash at any step of that loses no deletion.
#[test]
fn room_is_made_before_all_files_are_written() {
    const NAMES: [&str; 2] = ["cpu", "mem"];
    let directory = tempdir().unwrap();
    let images = Arc::new(Mutex::new(Vec::new()));
    let is_armed = Arc::new(AtomicBool::new(false));
    let engine = {
        let (images, armed) = (Arc::clone(&images), Arc::clone(&is_armed));
        let path = directory.path().to_owned();
        open_that_waits(directory.path(), HOUR_LONG, move |stage| {
            // The rest is before the deletions are in effect, or a copy of what was there before.
            if armed.load(Ordering::SeqCst)
                && !matches!(
                    stage,
                    Stage::Append | Stage::SpaceNeeded | Stage::MergeChosen
                )
            {
                let image = copy_at_one_moment(&path);
                images.lock().unwrap().push((stage, image));
            }
            Ok(())
        })
    };
    for name in NAMES {
        write(&engine, name, [AROUND[0], 1, 2, AROUND[1]]);
    }
    wait_until("the segments", || {
        engine.disk_segment_count() == 2 && engine.status().sealed_segments == 0
    });
    // Those that find points come before the images.
    let first = [("*cpu", (1, 2)), ("*mem", (1, 2))];
    assert_eq!(codes(&delete_many(&engine, &first)), ["OK"; 2]);
    let signals = &engine.shared.signals;
    wait_until("the first look", || {
        signals.sweeps() == 1 && signals.is_waiting()
    });
    is_armed.store(true, Ordering::SeqCst);
    let others: Vec<_> = (3..252)
        .flat_map(|time| ["*cpu", "*mem"].map(|target| (target, (time, time))))
        .collect();
    assert!(delete_many(&engine, &others).iter().all(Result::is_ok));
    wait_until_erased(&engine);
    drop(engine);

    let images = std::mem::take(&mut *images.lock().unwrap());
    let stages: Vec<_> = images.iter().map(|(stage, _)| *stage).collect();
    // All 13 of them: storing the group, and writing each of the two segments again with a shorter list after it. The
    // log can be synchronized at any time, so that only counts as one more image.
    let of_segment = [
        Stage::Merging,
        Stage::MergeWritten,
        Stage::MergePublished,
        Stage::MergeCommitted,
        Stage::MergedFilesRemoved,
        Stage::DeletionsRetired,
    ];
    let expected = [&[Stage::DeletionStored][..], &of_segment, &of_segment].concat();
    assert_eq!(expected.len(), 13);
    let steps = stages.iter().filter(|stage| **stage != Stage::LogSync);
    assert!(steps.eq(&expected), "{stages:?}");
    for (stage, image) in images {
        let setup = setup();
        let engine = setup.open(image.path());
        for name in NAMES {
            assert_eq!(read(&engine, name), AROUND, "{stage:?}");
        }
        setup.clock.advance(DUE_AFTER_MS);
        wait_until_erased(&engine);
        for name in NAMES {
            assert_eq!(read(&engine, name), AROUND, "{stage:?}");
        }
    }
}

/// Otherwise a client that goes on deleting would keep the disk busy.
#[test]
fn a_look_that_makes_no_room_is_not_repeated_at_once() {
    let directory = tempdir().unwrap();
    let engine = open_that_waits(directory.path(), HOUR_LONG, |_| Ok(()));
    write_around(&engine, "cpu");
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&path, 0);

    let signals = &engine.shared.signals;
    let looks = |count| signals.sweeps() == count && signals.is_waiting();
    assert_eq!(delete_points(&engine, 1..501), ["OK"]);
    wait_until("the only look", || looks(1));
    for start in (501..1_001).step_by(100) {
        assert_eq!(delete_points(&engine, start..start + 100), ["OK"]);
    }
    for _ in 0..10 {
        // The next look is an hour away, but a client is never told to wait that long.
        assert_eq!(refused_for(&engine, 1_001), 5 * 60);
    }
    wait_until("the background thread", || signals.is_waiting());
    assert_eq!(signals.sweeps(), 1);
    assert_eq!(engine.status().waiting_deletions, 1_000);
}

/// A refused client is told when the next look comes, also while a merge goes on after one that made no room.
#[test]
fn a_refused_deletion_is_told_when_the_next_look_comes() {
    const PERIOD: Duration = Duration::from_secs(6);
    let directory = tempdir().unwrap();
    let (started, has_started) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let is_armed = Arc::new(AtomicBool::new(false));
    let armed = Arc::clone(&is_armed);
    let engine = open_that_waits(directory.path(), PERIOD, move |stage| {
        if stage == Stage::MergeWritten && armed.swap(false, Ordering::SeqCst) {
            started.send(()).unwrap();
            is_resumed.lock().unwrap().recv().unwrap();
        }
        Ok(())
    });
    write_around(&engine, "cpu");
    let path = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&path, 0);
    // The third segment starts a merge, which finds the damage. The other two are too few for one.
    write(&engine, "mem", 0..4);
    write(&engine, "mem", 4..8);
    let signals = &engine.shared.signals;
    wait_until("the damage", || {
        engine.status().merge_failure.is_some() && signals.is_waiting()
    });
    // These get a segment of their own from the deletions, so there is a merge after the look.
    write(&engine, "mem", 8..11);
    is_armed.store(true, Ordering::SeqCst);
    let begun = Instant::now();
    assert_eq!(delete_points(&engine, 1..1_001), ["OK"]);
    has_started.recv_timeout(Duration::from_secs(120)).unwrap();
    assert_eq!(signals.sweeps(), 1);

    let asked = Instant::now();
    let seconds = refused_for(&engine, 1_001);
    let told = Duration::from_secs(seconds);
    // The answer counts whole seconds, and includes how long the last look took.
    let since_begun = asked.duration_since(begun);
    assert!(told + since_begun >= PERIOD, "{told:?}, {since_begun:?}");
    resume.send(()).unwrap();
    wait_until("the next look", || signals.sweeps() == 2);
    let waited = asked.elapsed();
    let slack = since_begun + Duration::from_secs(1);
    assert!(waited + slack >= told, "{waited:?}, {told:?}");
    assert!(
        waited <= told + Duration::from_secs(5),
        "{waited:?}, {told:?}"
    );
}

/// A log that is larger than the limit for memory is split when it is replayed. Its first part is written at once,
/// but only becomes part of the database together with the rest.
#[test]
fn a_deletion_stays_until_segments_that_become_live_meanwhile_are_clean() {
    let directory = tempdir().unwrap();
    let small = setup();
    let without_merges = |stage| match stage {
        Stage::Merging => Err(io::Error::other("not now")),
        _ => Ok(()),
    };
    // Segments that the last engine merges.
    let engine = small.open_with(directory.path(), without_merges);
    for series in ["a", "b", "c"] {
        write(&engine, series, 0..4);
    }
    wait_until("the segments", || engine.disk_segment_count() == 3);
    drop(engine);
    let large = Setup {
        segment_points: 100,
        ..setup()
    };
    let engine = large.open_with(directory.path(), without_merges);
    for time in 0..6 {
        write(&engine, "cpu", [time]);
    }
    drop(engine);

    let (arrived, has_arrived) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let reached = Mutex::new(HashSet::new());
    let engine = small.open_with(directory.path(), move |stage| {
        let is_first = reached.lock().unwrap().insert(format!("{stage:?}"));
        match stage {
            // So the first part of the log has to wait.
            Stage::LogCreated if is_first => return Err(io::Error::other("no space")),
            Stage::Merging | Stage::MergedFilesRemoved if is_first => {
                arrived.send(stage).unwrap();
                is_resumed.lock().unwrap().recv().unwrap();
            }
            _ => {}
        }
        Ok(())
    });
    let next_step = || has_arrived.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(next_step(), Stage::Merging);
    resume.send(()).unwrap();
    assert_eq!(next_step(), Stage::MergedFilesRemoved);
    let committed = engine.shared.lock_files().store.segments().len();
    assert!(engine.disk_segment_count() > committed);
    delete(&engine, "cpu", (0, 1)).unwrap();
    assert_eq!(read(&engine, "cpu"), [2, 3, 4, 5]);
    resume.send(()).unwrap();
    let_it_run(&engine);
    assert_eq!(read(&engine, "cpu"), [2, 3, 4, 5]);
    small.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    assert_eq!(read(&engine, "cpu"), [2, 3, 4, 5]);
    drop(engine);
    assert_eq!(read(&small.open(directory.path()), "cpu"), [2, 3, 4, 5]);
}

/// A deletion of one value must not bring back the one that it had replaced.
#[test]
fn replaced_values_stay_away() {
    for is_merged in [false, true] {
        let directory = tempdir().unwrap();
        let setup = setup();
        let engine = setup.open(directory.path());
        for value in [1.0, 2.0] {
            let records = (0..4).map(|time| (key("cpu"), Point::new(time, value)));
            engine.write_batch(records.collect::<Vec<_>>()).unwrap();
        }
        wait_until("both segments", || engine.disk_segment_count() == 2);
        delete(&engine, "cpu", (1, 2)).unwrap();
        if is_merged {
            write(&engine, "mem", 0..4);
            wait_until("a merge", || engine.metrics().merge_bytes.get() > 0);
        }
        assert_eq!(values(&engine, "cpu"), [(0, 2.0), (3, 2.0)]);
        assert_eq!(aggregate(&engine, "cpu", Function::Min), [2.0]);
        setup.clock.advance(DUE_AFTER_MS);
        wait_until_erased(&engine);
        assert_eq!(values(&engine, "cpu"), [(0, 2.0), (3, 2.0)]);
    }
}

/// Statistics of a block include its deleted points, so they must not be used.
#[test]
fn statistics_do_not_count_deleted_points() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    let records = (0..100_i32).map(|time| (key("cpu"), Point::new(time.into(), time.into())));
    engine.write_batch(records.collect::<Vec<_>>()).unwrap();
    wait_until("a segment", || engine.disk_segment_count() == 1);
    assert_eq!(aggregate(&engine, "cpu", Function::Max), [99.0]);
    delete(&engine, "cpu", (90, 200)).unwrap();
    delete(&engine, "*cpu", (0, 4)).unwrap();
    delete(&engine, "cpu", (50, 50)).unwrap();
    assert_eq!(aggregate(&engine, "cpu", Function::Max), [89.0]);
    assert_eq!(aggregate(&engine, "cpu", Function::Min), [5.0]);
    assert_eq!(aggregate(&engine, "cpu", Function::Count), [84.0]);
}

/// Returns the answers to queries that can use what segments store about their blocks, and how many blocks
/// they didn't have to read for that.
fn answers(engine: &Engine) -> (Vec<String>, u64) {
    let functions = [
        Function::Min,
        Function::Max,
        Function::Sum,
        Function::Count,
        Function::Avg,
        Function::Rate,
    ];
    let aggregates = functions.into_iter().flat_map(|function| {
        [None, Some(6_000)].map(|bucket_width| {
            Operation::Aggregate(Aggregation {
                function,
                bucket_width,
                group_by: None,
            })
        })
    });
    let range = TimeRange::new(0, 1_000_000).unwrap();
    let mut from_statistics = 0;
    let operations = [Operation::First(1), Operation::Last(1)];
    let answers = operations.into_iter().chain(aggregates).map(|operation| {
        let name = format!("{operation:?}");
        let query = Query::new(key_selector("cpu"), range, operation).unwrap();
        let result = engine.query(&query, &Limits::default(), &Cancellation::default());
        let result = result.unwrap();
        from_statistics += result.explain.chunks_from_statistics;
        format!("{name}: {:?}", result.series)
    });
    (answers.collect(), from_statistics)
}

/// What a segment stores about a block must never include deleted points, whether they were deleted before
/// or after it was written by a merge.
#[test]
fn no_aggregate_includes_deleted_points() {
    // Whole numbers, so the order of additions doesn't matter. The smallest and the largest are deleted.
    let value = |time: i64| match time {
        5_000 => -5_000.0,
        5_001 => 5_000.0,
        _ => f64::from(i32::try_from(time * 7_919 % 1_009).unwrap()),
    };
    let segment =
        |number: i64| (number * 5_000..(number + 1) * 5_000).map(move |time| (time, value(time)));
    for is_deleted_first in [true, false] {
        let directory = tempdir().unwrap();
        let setup = Setup {
            segment_points: 5_000,
            ..setup()
        };
        let engine = setup.open(directory.path());
        let mut model = BTreeMap::new();
        // Ten batches fill a segment of the first engine.
        let add = |engine: &Engine, points: Vec<(i64, f64)>| {
            for points in points.chunks(500) {
                let records = points
                    .iter()
                    .map(|(time, value)| (key("cpu"), Point::new(*time, *value)));
                engine.write_batch(records.collect::<Vec<_>>()).unwrap();
            }
        };
        // An engine that never had the deleted points has to give the same answers.
        let check = |engine: &Engine, model: &BTreeMap<i64, f64>| {
            let directory = tempdir().unwrap();
            let other = Setup {
                segment_points: 1_000_000,
                ..self::setup()
            };
            let other = other.open(directory.path());
            add(
                &other,
                model.iter().map(|(time, value)| (*time, *value)).collect(),
            );
            let (found, from_statistics) = answers(engine);
            assert_eq!(
                found,
                answers(&other).0,
                "deleted first: {is_deleted_first}"
            );
            from_statistics
        };
        let delete_some = |model: &mut BTreeMap<i64, f64>| {
            // A whole block, parts of two, the end of a segment, and the newest points.
            for (start, end) in [(0, 4_095), (4_990, 5_009), (9_990, 9_999), (14_990, 20_000)] {
                delete(&engine, "cpu", (start, end)).unwrap();
                model.retain(|time, _| !(start..=end).contains(time));
            }
        };

        for number in 0..2 {
            add(&engine, segment(number).collect());
            model.extend(segment(number));
        }
        wait_until("both segments", || engine.disk_segment_count() == 2);
        assert!(check(&engine, &model) > 0);
        if is_deleted_first {
            delete_some(&mut model);
            check(&engine, &model);
        }
        add(&engine, segment(2).collect());
        model.extend(segment(2));
        wait_until("a merge", || {
            engine.metrics().merge_bytes.get() > 0 && engine.disk_segment_count() == 1
        });
        assert!(check(&engine, &model) > 0);
        if !is_deleted_first {
            delete_some(&mut model);
            check(&engine, &model);
        }
        setup.clock.advance(DUE_AFTER_MS);
        wait_until_erased(&engine);
        assert!(check(&engine, &model) > 0);
        drop(engine);
        assert!(check(&setup.open(directory.path()), &model) > 0);
    }
}

#[test]
fn reads_that_started_before_a_deletion_do_not_see_it() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write(&engine, "cpu", 0..4);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(&engine, "cpu", 4..6);
    let before = engine.start_range(&key("cpu"), ALL.0, ALL.1).unwrap();
    delete(&engine, "cpu", ALL).unwrap();
    let after = engine.start_range(&key("cpu"), ALL.0, ALL.1).unwrap();
    assert!(!after.needs_disk());
    wait_until_erased(&engine);
    assert_eq!(before.finish().unwrap().len(), 6);
    assert!(after.finish().unwrap().is_empty());
}

#[test]
fn a_deletion_applies_to_reads_that_start_at_the_same_time() {
    for series in ["cpu", "*cpu"] {
        for is_on_disk in [false, true] {
            let directory = tempdir().unwrap();
            let engine = setup().open(directory.path());
            write(&engine, "cpu", 0..if is_on_disk { 4 } else { 3 });
            let segments = usize::from(is_on_disk);
            wait_until("the points to move", || {
                engine.disk_segment_count() == segments
            });

            // The reads already looked for deletions before this one, but not yet for segments.
            let earlier = engine.shared.deletions();
            delete(&engine, series, (0, 0)).unwrap();
            let left: Vec<i64> = (1..if is_on_disk { 4 } else { 3 }).collect();
            let range = engine.start_range_after(&earlier, &key("cpu"), ALL.0, ALL.1);
            let range = range.unwrap().finish().unwrap();
            assert!(range.iter().map(|point| point.timestamp).eq(left.clone()));

            let range = TimeRange::new(ALL.0, ALL.1).unwrap();
            let selection = Selection::Matching(key_selector("cpu"));
            let query = Query::new(selection, range, Operation::Points).unwrap();
            let (limits, cancellation) = (Limits::default(), Cancellation::new());
            let mut execution = Execution::new(&limits, &SystemClock, &cancellation);
            let view = View::open(
                &query,
                &mut execution,
                &engine.shared.visible(),
                &earlier,
                || engine.shared.read_memory(),
            );
            let view = view.unwrap();
            let result = execution.run(&query, &view.reader(&Counter::default()));
            let points = &result.unwrap().series[0].points;
            assert!(points.iter().map(|point| point.timestamp).eq(left));
        }
    }
}

#[test]
fn the_next_segment_after_a_deletion_is_visible() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write(&engine, "cpu", 0..4);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    // Too little to write the segment again now, so the deletion waits.
    delete(&engine, "cpu", (0, 0)).unwrap();
    assert_eq!(read(&engine, "cpu"), [1, 2, 3]);
    write(&engine, "cpu", 0..4);
    assert_eq!(read(&engine, "cpu"), [0, 1, 2, 3]);
    wait_until("another segment", || engine.disk_segment_count() == 2);
    assert_eq!(engine.status().waiting_deletions, 1);
    assert_eq!(read(&engine, "cpu"), [0, 1, 2, 3]);
}

#[test]
fn everything_of_a_deletion_is_seen_or_nothing() {
    let directory = tempdir().unwrap();
    let engine = Setup {
        segment_points: 64,
        ..setup()
    }
    .open(directory.path());
    let hosts: Vec<_> = (0..4)
        .map(|host| format!(r#"cpu{{host="{host}"}}"#))
        .collect();
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        for reader in 0..2 {
            let (engine, hosts, is_done) = (&engine, &hosts, &is_done);
            scope.spawn(move || {
                let selector = key_selector(r#"cpu{host=~".*"}"#);
                let selection = if reader == 0 {
                    Selection::Matching(selector)
                } else {
                    Selection::Series(hosts.iter().map(|host| key(host)).collect())
                };
                let range = TimeRange::new(ALL.0, ALL.1).unwrap();
                let query = Query::new(selection, range, Operation::Points).unwrap();
                while !is_done.load(Ordering::Relaxed) {
                    let result = engine
                        .query(&query, &Limits::default(), &Cancellation::default())
                        .unwrap();
                    let points: Vec<_> = result
                        .series
                        .iter()
                        .flat_map(|series| &series.points)
                        .collect();
                    // Every batch has the same value for all of its points, and replaces the one before.
                    assert!(points.len() == 40 || points.is_empty(), "{}", points.len());
                    assert!(
                        points
                            .windows(2)
                            .all(|pair| pair[0].value.to_bits() == pair[1].value.to_bits())
                    );
                }
            });
        }
        for round in 0..300_i32 {
            let records = hosts.iter().flat_map(|host| {
                (0..10).map(move |time| (key(host), Point::new(time, round.into())))
            });
            engine.write_batch(records.collect::<Vec<_>>()).unwrap();
            if round % 3 == 0 {
                delete(&engine, "*cpu", ALL).unwrap();
            }
        }
        is_done.store(true, Ordering::Relaxed);
    });
}

#[test]
fn a_deletion_during_a_merge_applies_to_its_result() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let (started, has_started) = mpsc::channel();
    let (resume, is_resumed) = mpsc::channel::<()>();
    let is_resumed = Mutex::new(is_resumed);
    let engine = setup.open_with(directory.path(), move |stage| {
        if stage == Stage::Merging {
            let _ = started.send(());
            // Returns at once when the other end is gone.
            let _ = is_resumed.lock().unwrap().recv();
        }
        Ok(())
    });
    for series in ["a", "b", "c"] {
        write(&engine, series, 0..4);
    }
    has_started.recv().unwrap();
    // The first series is written already.
    delete(&engine, "a", (1, 1)).unwrap();
    delete(&engine, "*c", (2, 3)).unwrap();
    drop(resume);
    let check = |engine: &Engine| {
        assert_eq!(read(engine, "a"), [0, 2, 3]);
        assert_eq!(read(engine, "b"), [0, 1, 2, 3]);
        assert_eq!(read(engine, "c"), [0, 1]);
    };
    check(&engine);
    wait_until("the merge", || engine.disk_segment_count() == 1);
    let_it_run(&engine);
    check(&engine);
    assert_eq!(engine.point_count(), 12);
    drop(engine);
    let engine = setup.open(directory.path());
    check(&engine);
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    check(&engine);
    assert_eq!(engine.point_count(), 9);
}

/// The points of each series in [`NAMES`].
type Visible = Vec<Vec<(i64, f64)>>;

/// A copy of a database as a crash would leave it, with what may be visible then. Before a client has the answer to a
/// deletion, its points may be visible or not, but nothing in between.
struct Image {
    context: String,
    directory: TempDir,
    visible: Vec<Visible>,
}

const NAMES: [&str; 3] = ["cpu", r#"cpu{host="a"}"#, "mem"];

fn state(engine: &Engine) -> Vec<Vec<(i64, f64)>> {
    NAMES.iter().map(|name| values(engine, name)).collect()
}

/// A series or a target, with the times to write or the range to delete.
type Change<'a> = (&'a str, &'a [i64], Option<(i64, i64)>);

/// The steps that have to be among those at which the database is copied.
const COVERED: [Stage; 13] = [
    Stage::LogCreated,
    Stage::SegmentWritten,
    Stage::SegmentPublished,
    Stage::ManifestCommitted,
    Stage::LogRemoved,
    Stage::Merging,
    Stage::MergeWritten,
    Stage::MergePublished,
    Stage::MergeCommitted,
    Stage::MergedFilesRemoved,
    Stage::DeletionsRequired,
    Stage::DeletionStored,
    Stage::DeletionsRetired,
];

/// Such series can't be created anymore, but earlier versions did.
#[test]
fn series_with_a_reserved_label_can_be_deleted() {
    let name = r#"cpu{__name__="a",host="b"}"#;
    for text in [name, r#"*cpu{__name__="a"}"#, r#"*cpu{host="b"}"#] {
        let directory = tempdir().unwrap();
        let setup = setup();
        let mut engine = setup.open(directory.path());
        write_value(&engine, "cpu", 1, 1.0);
        let records = vec![WalRecord {
            series: key(name),
            point: Point::new(1, 1.0),
        }];
        let frame = WalFrame::batch(&records).unwrap();
        let written = engine.commit(vec![PreparedWrite {
            records,
            frame,
            hints: Vec::new(),
        }]);
        assert!(written.unwrap().iter().all(Result::is_ok));
        assert_eq!(read(&engine, name), [1]);

        delete(&engine, text, ALL).unwrap();
        for _ in 0..2 {
            assert_eq!(read(&engine, name), [], "{text}");
            assert_eq!(read(&engine, "cpu"), [1]);
            drop(engine);
            engine = setup.open(directory.path());
        }
        wait_until_erased(&engine);
        assert!(!engine.has_series(&key(name)));
    }
}

/// Waits until the background thread won't store anything anymore before something else happens. [`let_it_run`] returns
/// when it has begun to look for points again, and it could still find something then.
fn let_it_finish(engine: &Engine) {
    let stored = || {
        let generation = engine.shared.lock_files().store.generation();
        (generation, engine.shared.deletions().len())
    };
    loop {
        let before = stored();
        let_it_run(engine);
        wait_until("a pause", || engine.shared.signals.is_waiting());
        if stored() == before {
            return;
        }
    }
}

/// Copies the database at every step of some work, and opens each copy twice. The steps of that recovery are
/// covered in the same way.
#[test]
fn a_crash_at_any_step_neither_loses_a_deletion_nor_anything_else() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let images = Arc::new(Mutex::new(Vec::new()));
    // What is visible before and after the current operation, and whether a deletion has yet to be stored.
    let expected = Arc::new(Mutex::new((Vec::new(), Vec::new(), false)));
    let engine = {
        let (images, expected) = (Arc::clone(&images), Arc::clone(&expected));
        let path = directory.path().to_owned();
        setup.open_with(directory.path(), move |stage| {
            let (before, after, is_open) = {
                let mut expected = expected.lock().unwrap();
                if stage == Stage::DeletionStored {
                    expected.2 = false;
                }
                expected.clone()
            };
            let visible = match stage {
                // The second is right before other steps, and nothing is different yet.
                Stage::Append | Stage::SpaceNeeded => return Ok(()),
                // The client has no answer yet, and the deletion isn't stored.
                Stage::LogCreated | Stage::DeletionsRequired => vec![before],
                // A deletion starts a new log, so a checkpoint can write the points before it is stored. A crash then
                // shows them, and one right after storing it doesn't.
                _ if is_open && before != after => vec![before, after],
                _ => vec![after],
            };
            // Before the lock, so that a copy that fails doesn't hide its message behind that of a poisoned lock.
            let directory = copy_at_one_moment(&path);
            images.lock().unwrap().push((
                stage,
                Image {
                    context: format!("{stage:?}"),
                    directory,
                    visible,
                },
            ));
            Ok(())
        })
    };
    let empty = vec![Vec::new(); NAMES.len()];
    *expected.lock().unwrap() = (empty.clone(), empty.clone(), false);
    let mut model = empty;
    let mut value = 0.0;
    let changes: [Change; 12] = [
        ("cpu", &[1, 2, 3, 4], None),
        ("mem", &[1, 2], None),
        ("cpu", &[], Some((2, 3))),
        (NAMES[1], &[2, 3, 4, 5], None),
        ("cpu", &[3, 9, 10, 11], None),
        ("*cpu", &[], Some((3, 4))),
        ("*cpu", &[], Some((5, 5))),
        ("mem", &[], Some(ALL)),
        ("mem", &[5, 6, 7, 8], None),
        ("cpu", &[4, 12, 13, 14], None),
        ("cpu", &[], Some((9, 13))),
        (NAMES[1], &[7], None),
    ];
    for (number, (name, times, deleted)) in changes.into_iter().enumerate() {
        // Errors of the engine here come from the system, such as a full disk, and not from a lost change.
        let failed = |error: EngineError| -> ! {
            panic!("change {number} ({name}, {times:?}, {deleted:?}) failed: {error:?}")
        };
        let before = model.clone();
        if let Some((start, end)) = deleted {
            for (index, series) in NAMES.iter().enumerate() {
                if target(name).includes(&key(series)) {
                    model[index].retain(|&(time, _)| time < start || time > end);
                }
            }
            *expected.lock().unwrap() = (before, model.clone(), true);
            delete(&engine, name, (start, end)).unwrap_or_else(|error| failed(error));
        } else {
            let index = NAMES.iter().position(|other| *other == name).unwrap();
            value += 1.0;
            for &time in times {
                model[index].retain(|&(other, _)| other != time);
                model[index].push((time, value));
                model[index].sort_by_key(|&(time, _)| time);
            }
            // A write is in the log before anything else happens.
            *expected.lock().unwrap() = (model.clone(), model.clone(), false);
            let records = times
                .iter()
                .map(|&time| (key(name), Point::new(time, value)));
            engine
                .write_batch(records.collect::<Vec<_>>())
                .unwrap_or_else(|error| failed(error));
        }
        // So that each image has one exact state.
        let_it_finish(&engine);
        assert_eq!(
            state(&engine),
            model,
            "the running engine shows something else after change {number}"
        );
        *expected.lock().unwrap() = (model.clone(), model.clone(), false);
    }
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    let_it_run(&engine);
    drop(engine);

    let images = std::mem::take(&mut *images.lock().unwrap());
    check_images(&setup, images);
}

/// Checks that every step was copied, and opens each image, with images of crashes during that.
fn check_images(setup: &Setup, images: Vec<(Stage, Image)>) {
    let stages: HashSet<_> = images.iter().map(|(stage, _)| *stage).collect();
    for stage in COVERED {
        assert!(
            stages.contains(&stage),
            "no image was taken at {stage:?}, only at {stages:?}"
        );
    }
    let (mut seen, mut kinds) = (HashSet::new(), HashSet::new());
    for (stage, image) in images {
        // While a deletion isn't stored, two states are right, and those are a kind of their own.
        if !keeps(&mut kinds, (stage, image.visible.len())) {
            continue;
        }
        for nested in recover(setup, &image) {
            // Once for each pair of steps, since there are many, or else once for each step during a recovery.
            let (_, during) = nested.context.rsplit_once(", then ").unwrap();
            let kind = if is_long() { &nested.context } else { during };
            if seen.insert(kind.to_owned()) {
                recover(setup, &nested);
            }
        }
    }
}

/// Says how a state differs from each of those that are right: which points of which series it lacks, and which it has
/// that it shouldn't.
fn differences(found: &Visible, right: &[Visible]) -> String {
    let describe = |expected: &Visible| {
        let series = NAMES.iter().zip(found).zip(expected);
        let different = series.filter(|((_, found), expected)| found != expected);
        let described: Vec<_> = different
            .map(|((name, found), expected)| {
                let lacks: Vec<_> = expected
                    .iter()
                    .filter(|point| !found.contains(point))
                    .collect();
                let has: Vec<_> = found
                    .iter()
                    .filter(|point| !expected.contains(point))
                    .collect();
                match (lacks.is_empty(), has.is_empty()) {
                    (false, true) => format!("{name} lacks {lacks:?}"),
                    (true, false) => format!("{name} has {has:?} too"),
                    _ => format!("{name} lacks {lacks:?} and has {has:?} too"),
                }
            })
            .collect();
        described.join(", ")
    };
    let described: Vec<_> = right
        .iter()
        .map(|expected| format!("[{}]", describe(expected)))
        .collect();
    format!(
        "{found:?}, which differs from each state that is right: {}",
        described.join(" or ")
    )
}

/// Opens an image and checks it, with images of crashes during that.
fn recover(setup: &Setup, image: &Image) -> Vec<Image> {
    let Image {
        context,
        directory,
        visible,
    } = image;
    let images = Arc::new(Mutex::new(Vec::new()));
    let engine = {
        let (images, context) = (Arc::clone(&images), context.clone());
        let (path, visible) = (directory.path().to_owned(), visible.clone());
        setup.open_with(directory.path(), move |stage| {
            let directory = copy_at_one_moment(&path);
            images.lock().unwrap().push(Image {
                context: format!("{context}, then {stage:?}"),
                directory,
                visible: visible.clone(),
            });
            Ok(())
        })
    };
    let found = state(&engine);
    assert!(
        visible.contains(&found),
        "after a crash at {context}, with the default durability (group), the engine shows {}",
        differences(&found, visible)
    );
    wait_until_erased(&engine);
    let erased = state(&engine);
    assert!(
        erased == found,
        "after a crash at {context}, carrying out deletions changed what the engine shows: {}",
        differences(&erased, std::slice::from_ref(&found))
    );
    drop(engine);
    // What the first start found is decided, and crashes during it must keep it.
    let mut images = std::mem::take(&mut *images.lock().unwrap());
    for image in &mut images {
        image.visible = vec![found.clone()];
    }

    // New points are newer than every deletion, whatever is left of it.
    let engine = setup.open(directory.path());
    let mut visible = found;
    for (points, name) in visible.iter_mut().zip(NAMES) {
        write_value(&engine, name, 3, 99.0);
        points.retain(|&(time, _)| time != 3);
        points.push((3, 99.0));
        points.sort_by_key(|&(time, _)| time);
    }
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(state(&engine), visible, "{context}");
    images
}

#[test]
fn a_deletion_that_fails_changes_nothing() {
    for failing in [
        Stage::LogCreated,
        Stage::DeletionsRequired,
        Stage::DeletionStored,
    ] {
        let directory = tempdir().unwrap();
        let setup = setup();
        let is_armed = Arc::new(AtomicBool::new(false));
        let armed = Arc::clone(&is_armed);
        let engine = setup.open_with(directory.path(), move |stage| {
            if stage == failing && armed.swap(false, Ordering::SeqCst) {
                return Err(io::Error::other("planned"));
            }
            Ok(())
        });
        write(&engine, "cpu", 0..4);
        write(&engine, "cpu", 4..6);
        is_armed.store(true, Ordering::SeqCst);
        assert_eq!(delete(&engine, "cpu", ALL).unwrap_err().code(), "IO");
        assert_eq!(read(&engine, "cpu").len(), 6, "{failing:?}");
        assert_eq!(engine.metrics().deletions.get(), 0);
        // As after a crash.
        let copy = copy_at_one_moment(directory.path());
        assert_eq!(read(&setup.open(copy.path()), "cpu").len(), 6);

        write(&engine, "cpu", 6..8);
        delete(&engine, "cpu", (0, 0)).unwrap();
        assert_eq!(read(&engine, "cpu"), [1, 2, 3, 4, 5, 6, 7], "{failing:?}");
        drop(engine);
        assert_eq!(read(&setup.open(directory.path()), "cpu").len(), 7);
    }
}

/// While it isn't certain whether a deletion that failed is stored, nothing may be written that relies on either.
#[test]
fn a_failed_deletion_that_may_be_stored_never_applies_to_a_part_of_its_points() {
    for is_crash in [false, true] {
        let directory = tempdir().unwrap();
        let setup = setup();
        let blocker = directory.path().join("DELETIONS.tmp");
        let (path, is_armed) = (blocker.clone(), Arc::new(AtomicBool::new(false)));
        let armed = Arc::clone(&is_armed);
        let engine = setup.open_with(directory.path(), move |stage| {
            if stage == Stage::DeletionStored && armed.swap(false, Ordering::SeqCst) {
                // It is in place, and can't be replaced.
                fs::create_dir(&path)?;
                return Err(io::Error::other("planned"));
            }
            Ok(())
        });
        delete(&engine, "unused", ALL).unwrap();
        // One segment on disk, and points in memory.
        write(&engine, "cpu", 0..4);
        write(&engine, "mem", 0..4);
        wait_until("the segments", || engine.disk_segment_count() == 2);
        let_it_run(&engine);
        write(&engine, "cpu", 4..6);

        is_armed.store(true, Ordering::SeqCst);
        assert_eq!(delete(&engine, "cpu", ALL).unwrap_err().code(), "IO");
        let expected: Vec<_> = (0..6).collect();
        assert_eq!(read(&engine, "cpu"), expected);
        // Segments that were started later must not count as clean.
        write(&engine, "cpu", 10..14);
        write(&engine, "mem", 4..8);
        wait_until("a failure", || engine.status().checkpoint_failure.is_some());
        assert_eq!(delete(&engine, "mem", ALL).unwrap_err().code(), "IO");
        assert_eq!(read(&engine, "cpu").len(), 10);
        if is_crash {
            let copy = copy_at_one_moment(directory.path());
            fs::remove_dir(copy.path().join("DELETIONS.tmp")).unwrap_or_default();
            let engine = setup.open(copy.path());
            for _ in 0..2 {
                // It took effect after all, but on nothing that was written since.
                assert_eq!(read(&engine, "cpu"), [10, 11, 12, 13]);
                assert_eq!(read(&engine, "mem").len(), 8);
                wait_until_erased(&engine);
            }
        }
        fs::remove_dir(&blocker).unwrap();
        wait_until("it to work again", || {
            let status = engine.status();
            status.checkpoint_failure.is_none() && status.sealed_segments == 0
        });
        assert_eq!(read(&engine, "cpu").len(), 10);
        drop(engine);
        let engine = setup.open(directory.path());
        assert_eq!(read(&engine, "cpu").len(), 10);
        assert_eq!(read(&engine, "mem").len(), 8);
    }
}

/// Segments that are gone can have had higher numbers than any that is left. New ones must not count as older than
/// the deletion.
#[test]
fn numbers_of_lost_segments_are_not_used_again() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open_with(directory.path(), |stage| match stage {
        // Every attempt takes another number.
        Stage::SegmentWritten => Err(io::Error::other("planned")),
        _ => Ok(()),
    });
    write(&engine, "cpu", 0..4);
    wait_until("some attempts", || {
        engine.metrics().checkpoint_failures.get() > 4
    });
    delete(&engine, "cpu", (1, 1)).unwrap();
    let first_segment = engine.shared.deletions().list[0].first_segment;
    assert!(first_segment > 4);
    drop(engine);
    let engine = setup.open(directory.path());
    assert!(engine.shared.lock_files().store.next_segment() >= first_segment);
    write(&engine, "cpu", [1, 5, 6, 7]);
    wait_until("the segments", || engine.status().sealed_segments == 0);
    assert_eq!(read(&engine, "cpu"), [0, 1, 2, 3, 5, 6, 7]);
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, "cpu"), [0, 1, 2, 3, 5, 6, 7]);
}

#[test]
fn a_database_is_not_opened_without_its_deletions() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let manifest = directory.path().join("segments/MANIFEST");
    let version = || fs::read(&manifest).unwrap()[4];
    let engine = setup.open(directory.path());
    write(&engine, "cpu", 0..2);
    drop(engine);
    // Nothing changes for databases without deletions.
    assert_eq!(version(), 1);
    assert!(!directory.path().join("DELETIONS").exists());

    let engine = setup.open(directory.path());
    delete(&engine, "cpu", (0, 0)).unwrap();
    // If the point was on disk already, its segment isn't written again before that.
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    write(&engine, "cpu", [2]);
    delete(&engine, "cpu", (2, 2)).unwrap();
    drop(engine);
    assert_eq!(version(), 2);

    let open = || Engine::open_with_options(directory.path(), EngineOptions::default());
    let path = directory.path().join("DELETIONS");
    let intact = fs::read(&path).unwrap();
    remove_both(&path);
    let error = open().err().unwrap();
    assert_eq!(error.code(), "MISSING_DELETIONS");
    assert!(error.to_string().contains("DELETIONS"), "{error}");
    let mut damaged = intact.clone();
    // The second deletion can be finished already, and the file is short then.
    *damaged.last_mut().unwrap() ^= 1;
    write_both(&path, &damaged);
    assert_eq!(open().err().unwrap().code(), "CORRUPT");
    fs::write(&path, intact).unwrap();
    drop(open().unwrap());

    // Writes to a new log with a lower number would count as older than the deletion.
    let number = setup.open(directory.path()).shared.lock_log().number;
    let file = nova_storage::load_deletions(directory.path())
        .unwrap()
        .unwrap();
    if let Some(last) = file.last() {
        assert!(last.first_log <= number);
    }
    let mut later = file;
    later.push(nova_storage::StoredDeletion {
        first_log: number + 1,
        first_segment: 100,
        time: 0,
        start: 0,
        end: 0,
        target: nova_storage::StoredTarget::Series("cpu".into()),
        rollups: Vec::new(),
    });
    nova_storage::store_deletions(directory.path(), &later).unwrap();
    // The log of the deletion is missing. The start notes that, and new writes go to a later one.
    let engine = open().unwrap();
    assert_eq!(engine.shared.lock_log().number, number + 2);
    let missing = engine.status().damaged_logs;
    assert_eq!(missing.len(), 1);
    assert_eq!(
        missing[0].log,
        logs::path(directory.path(), number + 1)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
    );
    drop(engine);
    later.last_mut().unwrap().first_log = number;
    later.last_mut().unwrap().target = nova_storage::StoredTarget::Series("cpu{".into());
    nova_storage::store_deletions(directory.path(), &later).unwrap();
    assert_eq!(open().err().unwrap().code(), "CORRUPT");
}

#[test]
fn deletions_survive_the_repair_of_a_log() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open_with(directory.path(), |stage| match stage {
        // Everything stays in the logs.
        Stage::SegmentWritten => Err(io::Error::other("planned")),
        _ => Ok(()),
    });
    write(&engine, "cpu", [1]);
    write(&engine, "cpu", [2]);
    write(&engine, "cpu", [3]);
    delete(&engine, "cpu", (1, 2)).unwrap();
    write(&engine, "cpu", [2]);
    drop(engine);
    // The third point, before the mark that says the log is complete.
    let path = logs::path(directory.path(), 0);
    let log = fs::read(&path).unwrap();
    fs::write(&path, &log[..log.len() - END_MARK_BYTES - 1]).unwrap();
    repair_logs(directory.path(), RepairOptions::default()).unwrap();
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, "cpu"), [2]);
}

#[test]
fn damage_delays_a_deletion_but_never_undoes_it() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", 0..4);
    write(&engine, "mem", 0..4);
    wait_until("the segments", || engine.disk_segment_count() == 2);
    let first = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&first, 0);

    delete(&engine, "*cpu", (1, 1)).unwrap();
    delete(&engine, "*mem", (1, 1)).unwrap();
    setup.clock.advance(DUE_AFTER_MS);
    wait_until("the other one", || engine.status().waiting_deletions == 1);
    let_it_run(&engine);
    assert_eq!(engine.status().waiting_deletions, 1);
    assert!(engine.status().merge_failure.is_some());
    assert_eq!(read(&engine, "mem"), [0, 2, 3]);
    // Reads go on without the damaged block.
    assert!(engine.range(&key("cpu"), 0, 3).is_ok());
    // All of it is deleted now, so nothing has to be read.
    delete(&engine, "cpu", ALL).unwrap();
    assert!(read(&engine, "cpu").is_empty());
    wait_until_erased(&engine);
    assert!(!first.exists());
}

/// If memory can't be moved to disk, every deletion would need another segment there.
#[test]
fn deletions_are_refused_while_too_many_segments_wait() {
    let directory = tempdir().unwrap();
    let is_failing = Arc::new(AtomicBool::new(true));
    let failing = Arc::clone(&is_failing);
    let engine = setup().open_with(directory.path(), move |stage| match stage {
        Stage::SegmentWritten if failing.load(Ordering::SeqCst) => Err(io::Error::other("planned")),
        _ => Ok(()),
    });
    let mut accepted = 0;
    for time in 0.. {
        write(&engine, "cpu", [time, 100 + time]);
        // Nothing is certain to fail before the first attempt did.
        wait_until("a failure", || {
            engine.status().checkpoint_failure.is_some() || time == 0
        });
        match delete(&engine, "cpu", (time, time)) {
            Ok(()) => accepted += 1,
            Err(error) => {
                assert_eq!(error.code(), "CHECKPOINT_FAILED");
                break;
            }
        }
    }
    assert_eq!(accepted, MAX_WAITING_SEGMENTS);
    let mut expected: Vec<i64> = vec![8];
    expected.extend(100..=108);
    assert_eq!(read(&engine, "cpu"), expected);
    is_failing.store(false, Ordering::SeqCst);
    wait_until("the disk", || engine.status().sealed_segments == 0);
    delete(&engine, "cpu", (8, 8)).unwrap();
    assert_eq!(read(&engine, "cpu"), expected[1..]);
}

/// A deletion that finds too many segments waiting once it has the log lets go of it while it waits for the disk, so
/// that the writes of others go on. Its own client still gets the answer only once its points are deleted.
#[test]
fn a_deletion_waits_for_the_disk_without_the_log() {
    let directory = tempdir().unwrap();
    let is_held = Arc::new(AtomicBool::new(true));
    let held = Arc::clone(&is_held);
    let engine = setup().open_with(directory.path(), move |stage| {
        while stage == Stage::SegmentWritten && held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    });
    // One fewer than make deletions wait, and none of them can reach the disk.
    for time in 0..MAX_WAITING_SEGMENTS - 1 {
        write(&engine, "cpu", [i64::try_from(time).unwrap()]);
        engine.shared.write_memory().seal(None, None, None);
        engine.shared.signals.request();
    }
    let engine = &engine;
    thread::scope(|scope| {
        // The deletion finds room before it gets the log, and too little once it has it.
        let log = engine.shared.lock_log();
        let deleting = scope.spawn(move || delete(engine, "cpu", (0, 0)));
        thread::sleep(Duration::from_millis(100));
        engine.shared.write_memory().seal(None, None, None);
        engine.shared.signals.request();
        drop(log);
        thread::sleep(Duration::from_millis(100));

        let (wrote, written) = mpsc::channel();
        scope.spawn(move || {
            write(engine, "mem", [1]);
            let _ = wrote.send(());
        });
        let has_written = written.recv_timeout(Duration::from_secs(5)).is_ok();
        let was_waiting = !deleting.is_finished();
        is_held.store(false, Ordering::SeqCst);
        assert!(has_written, "the write waited for the deletion");
        assert!(was_waiting, "the deletion didn't wait");
        deleting.join().unwrap().unwrap();
    });
    assert_eq!(read(engine, "cpu"), [1, 2, 3, 4, 5, 6]);
    assert_eq!(read(engine, "mem"), [1]);
}

/// Any number of deletions can wait for the disk, and a rule that makes room there is still stored at once.
#[test]
fn a_rule_is_stored_while_deletions_wait_for_the_disk() {
    let directory = tempdir().unwrap();
    let is_held = Arc::new(AtomicBool::new(true));
    let held = Arc::clone(&is_held);
    let engine = setup().open_with(directory.path(), move |stage| {
        while stage == Stage::SegmentWritten && held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    });
    for time in 0..MAX_WAITING_SEGMENTS {
        write(&engine, "cpu", [i64::try_from(time).unwrap()]);
        engine.shared.write_memory().seal(None, None, None);
        engine.shared.signals.request();
    }
    let engine = &engine;
    thread::scope(|scope| {
        let deleting: Vec<_> = (0..4)
            .map(|time| scope.spawn(move || delete(engine, "cpu", (time, time))))
            .collect();
        thread::sleep(Duration::from_millis(100));
        let (stored, is_stored) = mpsc::channel();
        scope.spawn(move || {
            let limit = Retention::from_millis(1);
            let _ = stored.send(engine.set_retention("mem".parse().unwrap(), limit));
        });
        let result = is_stored.recv_timeout(Duration::from_secs(5));
        let were_waiting = deleting.iter().all(|deletion| !deletion.is_finished());
        is_held.store(false, Ordering::SeqCst);
        result.expect("the rule waited for the deletions").unwrap();
        assert!(were_waiting, "the deletions didn't wait");
        for deletion in deleting {
            deletion.join().unwrap().unwrap();
        }
    });
    assert_eq!(read(engine, "cpu"), [4, 5, 6, 7]);
}

/// Several deletions without a write in between need only one new log.
#[test]
fn deletions_in_a_row_share_a_log() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    let number = || engine.shared.lock_log().number;
    delete(&engine, "cpu", ALL).unwrap();
    assert_eq!(number(), 0);
    write(&engine, "cpu", 0..3);
    for time in 0..3 {
        delete(&engine, "cpu", (time, time)).unwrap();
        assert_eq!(number(), 1);
    }
    assert!(read(&engine, "cpu").is_empty());
    write(&engine, "cpu", [1]);
    delete(&engine, "cpu", (0, 0)).unwrap();
    assert_eq!((number(), read(&engine, "cpu")), (2, vec![1]));
}

#[test]
fn deletions_that_come_together_are_stored_once() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let stages = Arc::new(Mutex::new(Vec::new()));
    let engine = {
        let stages = Arc::clone(&stages);
        setup.open_with(directory.path(), move |stage| {
            stages.lock().unwrap().push(stage);
            Ok(())
        })
    };
    for series in ["cpu", r#"cpu{host="a"}"#, "mem", "disk"] {
        write(&engine, series, 0..10);
    }
    // The active log has a write, so a deletion has to start another one.
    write(&engine, "other", [0]);
    stages.lock().unwrap().clear();
    assert!(delete_many(&engine, &[]).is_empty());
    let deletions = [
        ("cpu", (3, 4)),
        (r#"*cpu{host=~"a|b"}"#, (0, 7)),
        ("mem", ALL),
        // The same again, one that includes an earlier one, and one of nothing.
        ("cpu", (3, 4)),
        ("cpu", (2, 5)),
        ("unknown", ALL),
    ];
    assert_eq!(codes(&delete_many(&engine, &deletions)), ["OK"; 6]);
    let count = |stage| {
        let stages = stages.lock().unwrap();
        stages.iter().filter(|&&other| other == stage).count()
    };
    assert_eq!(count(Stage::DeletionStored), 1);
    assert_eq!(count(Stage::LogCreated), 1);
    assert_eq!(engine.metrics().deletions.get(), 6);
    let check = |engine: &Engine| {
        assert_eq!(read(engine, "cpu"), [0, 1, 6, 7, 8, 9]);
        assert_eq!(read(engine, r#"cpu{host="a"}"#), [8, 9]);
        assert!(read(engine, "mem").is_empty());
        assert_eq!(read(engine, "disk").len(), 10);
    };
    check(&engine);
    // What is written afterwards is newer than all of them.
    write(&engine, "mem", 0..2);
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, "mem"), [0, 1]);
    delete(&engine, "mem", ALL).unwrap();
    check(&engine);
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    check(&engine);
}

#[test]
fn a_deletion_that_is_refused_does_not_affect_those_with_it() {
    let directory = tempdir().unwrap();
    let engine = setup().open(directory.path());
    write(&engine, "cpu", 0..4);
    write(&engine, "mem", 0..4);
    // The active log has a write, so a deletion has to start another one.
    write(&engine, "disk", [0]);
    let number = || engine.shared.lock_log().number;
    let before = number();
    // Without a valid one, nothing is stored and no log starts.
    let invalid = [("cpu", (2, 1)), (r#"*cpu{a=~"("}"#, ALL)];
    let refused = codes(&delete_many(&engine, &invalid));
    assert_eq!(refused, ["INVALID_RANGE", "INVALID_REGEX"]);
    assert_eq!(number(), before);
    assert!(!directory.path().join("DELETIONS").exists());

    let deletions = [
        ("cpu", (0, 0)),
        ("cpu", (2, 1)),
        ("mem", (1, 1)),
        (r#"*cpu{a=~"("}"#, ALL),
        ("cpu", (3, 3)),
    ];
    let results = codes(&delete_many(&engine, &deletions));
    assert_eq!(
        results,
        ["OK", "INVALID_RANGE", "OK", "INVALID_REGEX", "OK"]
    );
    assert_eq!(read(&engine, "cpu"), [1, 2]);
    assert_eq!(read(&engine, "mem"), [0, 2, 3]);
    assert_eq!(engine.metrics().deletions.get(), 3);
    assert_eq!(number(), before + 1);

    // Those before one in the same group count towards the limits, and one that replaces another doesn't.
    let names: Vec<_> = (0..=MAX_PATTERNS)
        .map(|index| format!(r#"*m{index}{{a=~"b"}}"#))
        .collect();
    let mut many: Vec<_> = names.iter().map(|name| (name.as_str(), (0, 0))).collect();
    many.push((&names[0], (0, 1)));
    many.push(("mem", (0, 0)));
    let results = codes(&delete_many(&engine, &many));
    let mut expected = vec!["OK"; many.len()];
    expected[MAX_PATTERNS] = "DELETION_LIMIT";
    assert_eq!(results, expected);
    assert_eq!(read(&engine, "mem"), [2, 3]);
}

/// Copies the database at every step of deletions that are carried out together. A start finds all of them or none.
#[test]
fn a_crash_at_any_step_keeps_all_deletions_of_a_group_or_none() {
    crash_with_a_group(true);
}

/// The first deletions of a database also store that it has some.
#[test]
fn a_crash_at_any_step_keeps_all_of_the_first_deletions_or_none() {
    crash_with_a_group(false);
}

fn crash_with_a_group(has_deletions: bool) {
    let directory = tempdir().unwrap();
    let setup = setup();
    let images = Arc::new(Mutex::new(Vec::new()));
    let engine = {
        let (images, path) = (Arc::clone(&images), directory.path().to_owned());
        setup.open_with(directory.path(), move |stage| {
            images
                .lock()
                .unwrap()
                .push((stage, copy_at_one_moment(&path)));
            Ok(())
        })
    };
    if has_deletions {
        delete(&engine, "unused", ALL).unwrap();
    }
    // One by one, so that some are in a segment, and the last are only in memory and in the log.
    for name in NAMES {
        for time in 0..6 {
            write_value(&engine, name, time, 1.0);
        }
    }
    let_it_finish(&engine);
    let before = state(&engine);
    images.lock().unwrap().clear();
    let deletions = [("cpu", (1, 2)), ("*cpu", (4, 4)), ("mem", (0, 3))];
    assert_eq!(codes(&delete_many(&engine, &deletions)), ["OK"; 3]);
    let after = state(&engine);
    assert_eq!(after.iter().map(Vec::len).collect::<Vec<_>>(), [3, 5, 2]);
    let_it_finish(&engine);
    drop(engine);
    // So that the points are removed from the files soon after each start.
    setup.clock.advance(DUE_AFTER_MS);

    let images = std::mem::take(&mut *images.lock().unwrap());
    let stages: HashSet<_> = images.iter().map(|(stage, _)| *stage).collect();
    assert!(stages.contains(&Stage::LogCreated) && stages.contains(&Stage::DeletionStored));
    assert_eq!(stages.contains(&Stage::DeletionsRequired), !has_deletions);
    let (mut is_stored, mut kinds) = (false, HashSet::new());
    for (stage, directory) in images {
        is_stored |= stage == Stage::DeletionStored;
        // The background thread can take a step at the same time, right after the deletions were stored.
        let is_certain = matches!(
            stage,
            Stage::LogCreated | Stage::DeletionsRequired | Stage::DeletionStored
        );
        let visible = match (is_stored, is_certain) {
            (true, _) => vec![after.clone()],
            (false, true) => vec![before.clone()],
            (false, false) => vec![before.clone(), after.clone()],
        };
        // Steps after the deletions repeat, and a start finds the same after each of a kind.
        if !keeps(&mut kinds, (stage, is_stored)) {
            continue;
        }
        let image = Image {
            context: format!("{stage:?} with deletions before: {has_deletions}"),
            directory,
            visible,
        };
        recover(&setup, &image);
    }
}

#[test]
fn deletions_that_fail_together_change_nothing() {
    for failing in [
        Stage::LogCreated,
        Stage::DeletionsRequired,
        Stage::DeletionStored,
    ] {
        let directory = tempdir().unwrap();
        let setup = setup();
        let is_armed = Arc::new(AtomicBool::new(false));
        let armed = Arc::clone(&is_armed);
        let engine = setup.open_with(directory.path(), move |stage| {
            if stage == failing && armed.swap(false, Ordering::SeqCst) {
                return Err(io::Error::other("planned"));
            }
            Ok(())
        });
        write(&engine, "cpu", 0..4);
        write(&engine, "mem", 0..4);
        write(&engine, "cpu", 4..6);
        is_armed.store(true, Ordering::SeqCst);
        let deletions = [("cpu", (0, 1)), ("mem", (2, 1)), ("mem", (0, 1))];
        let results = delete_many(&engine, &deletions);
        // The one that was refused anyway says so.
        assert_eq!(
            codes(&results),
            ["IO", "INVALID_RANGE", "IO"],
            "{failing:?}"
        );
        for index in [0, 2] {
            let message = results[index].as_ref().unwrap_err().to_string();
            assert!(message.contains("planned"), "{message}");
        }
        let check = |engine: &Engine| {
            assert_eq!(read(engine, "cpu").len(), 6, "{failing:?}");
            assert_eq!(read(engine, "mem").len(), 4, "{failing:?}");
        };
        check(&engine);
        assert_eq!(engine.metrics().deletions.get(), 0);
        // As after a crash.
        let copy = copy_at_one_moment(directory.path());
        check(&setup.open(copy.path()));

        let results = codes(&delete_many(&engine, &deletions));
        assert_eq!(results, ["OK", "INVALID_RANGE", "OK"], "{failing:?}");
        drop(engine);
        let engine = setup.open(directory.path());
        assert_eq!(read(&engine, "cpu"), [2, 3, 4, 5]);
        assert_eq!(read(&engine, "mem"), [2, 3]);
    }
}

/// Both remove points, in the same step or one after the other.
#[test]
fn deleting_works_together_with_expiry() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    let old = START - DAY;
    // Half of the first segment is deleted, and the rest expires.
    write(&engine, "cpu", (0..4).map(|time| old + time));
    write(&engine, "mem", [old + 1, START, START + 1, START + 2]);
    wait_until("the segments", || engine.disk_segment_count() == 2);
    delete(&engine, "cpu", (old, old + 1)).unwrap();
    assert_eq!(read(&engine, "cpu"), [old + 2, old + 3]);
    setup.clock.advance(HOUR);
    write(&engine, "cpu", [START + HOUR]);
    wait_until_erased(&engine);
    wait_until("the segment to go", || engine.disk_segment_count() == 1);
    let metrics = engine.metrics();
    assert_eq!(
        metrics.deleted_points.get() + metrics.expired_points.get(),
        4
    );
    // A higher limit brings back what expired, but never what was deleted.
    delete(&engine, "mem", (old, START)).unwrap();
    engine
        .set_retention(key_selector("mem"), "30d".parse().unwrap())
        .unwrap();
    assert_eq!(read(&engine, "mem"), [START + 1, START + 2]);
}

/// The newer value of a point expires and is removed. The older one in another segment must stay away, although a
/// deletion is the reason to rewrite the newer segment.
#[test]
fn a_rewrite_for_a_deletion_keeps_expired_points_that_hide_older_values() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    let old = START - 2 * DAY;
    write(&engine, "cpu", [old, START - 1, START - 2, START - 3]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let first = engine.shared.read_memory().disk()[0].path().to_owned();
    let intact = fs::read(&first).unwrap();
    damage_block(&first, 0);
    let records = [
        (old, 2.0),
        (START + 1, 2.0),
        (START + 2, 2.0),
        (START + 3, 2.0),
    ];
    let records = records.map(|(time, value)| (key("cpu"), Point::new(time, value)));
    engine.write_batch(records).unwrap();
    wait_until("two segments", || engine.disk_segment_count() == 2);
    delete(&engine, "cpu", (START + 1, START + 3)).unwrap();
    setup.clock.advance(DUE_AFTER_MS);
    write(&engine, "mem", [START + DAY]);
    wait_until("the rewrite", || engine.metrics().deleted_points.get() == 3);
    wait_until_erased(&engine);
    fs::write(&first, intact).unwrap();
    let limit = "30d".parse().unwrap();
    engine.set_retention(key_selector("cpu"), limit).unwrap();
    let found = values(&engine, "cpu");
    assert!(
        found
            .iter()
            .all(|&(time, value)| time != old || value > 1.5),
        "{found:?}"
    );
}

#[test]
fn closing_does_not_wait_for_deletions() {
    let directory = tempdir().unwrap();
    let setup = setup();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", 0..250);
    delete(&engine, "cpu", (5, 5)).unwrap();
    let started = Instant::now();
    drop(engine);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(read(&setup.open(directory.path()), "cpu").len(), 249);
}

#[derive(Clone, Debug)]
enum Step {
    Write(Vec<(usize, i64)>),
    Delete(Vec<(&'static str, i64, i64)>),
    Advance(i64),
    Restart,
    Crash,
}

const TARGETS: [&str; 7] = [
    "cpu",
    NAMES[1],
    "mem",
    "*cpu",
    "*mem",
    r#"*cpu{host=~"a|b"}"#,
    "*cpu{!host}",
];

/// A target, and how many hours ago the range to delete ends and starts.
fn deletion_step() -> impl Strategy<Value = (&'static str, i64, i64)> {
    let length = prop_oneof![Just(0), 0_i64..60];
    (select(TARGETS.to_vec()), -20_i64..40, length)
        .prop_map(|(target, start, length)| (target, start, start + length))
}

fn step() -> impl Strategy<Value = Step> {
    let point = (0..NAMES.len(), 0_i64..40);
    prop_oneof![
        8 => prop::collection::vec(point, 1..8).prop_map(Step::Write),
        // Mostly one, and sometimes several together.
        4 => deletion_step().prop_map(|deletion| Step::Delete(vec![deletion])),
        2 => prop::collection::vec(deletion_step(), 2..5).prop_map(Step::Delete),
        2 => (1_i64..30).prop_map(Step::Advance),
        1 => Just(Step::Restart),
        1 => Just(Step::Crash),
    ]
}

proptest! {
    // A quarter of them, unless it is a long run.
    #![proptest_config(ProptestConfig::with_cases(if is_long() { 96 } else { 24 }))]

    /// Whatever happens, and even if every few steps fail:
    ///
    /// - No deleted point is visible, whether by itself or in an aggregate.
    /// - Every other point is, with the value that was written last, unless it has expired.
    /// - In the end, no deleted value is left in any segment.
    #[test]
    fn agrees_with_a_model(
        steps in prop::collection::vec(step(), 1..40),
        failures in prop_oneof![Just(usize::MAX), 2_usize..12],
        retention in select(vec!["forever", "forever", "1d"]),
    ) {
        let mut directory = tempdir().unwrap();
        let setup = Setup { retention, segment_points: 5, ..Setup::default() };
        let open = |directory: &Path, failures: usize| {
            let calls = AtomicUsize::new(0);
            setup.open_with(directory, move |stage| {
                // An engine can't be opened while its log can't be synchronized. Space is needed several times in a row
                // without any progress, so if every second time failed, a deletion would never succeed. The same goes
                // for the moment before a new log is created, which `LogCreated` stands for here.
                let is_failing = !matches!(stage, Stage::LogSync | Stage::PreviousLogSync | Stage::Append | Stage::SpaceNeeded | Stage::LogCreating)
                    && calls.fetch_add(1, Ordering::Relaxed) % failures == failures - 1;
                if is_failing { Err(io::Error::other("planned")) } else { Ok(()) }
            })
        };
        let mut engine = open(directory.path(), failures);
        // What nobody deleted.
        let mut model: BTreeMap<(usize, i64), f64> = BTreeMap::new();
        let mut deleted: HashSet<u64> = HashSet::new();
        let mut floor = i64::MIN;
        let mut value = 0.0;
        for step in steps {
            match step {
                Step::Write(points) => {
                    let now = setup.clock.now().wall;
                    let mut records = Vec::new();
                    for (series, hours) in points {
                        value += 1.0;
                        let timestamp = now - hours * HOUR;
                        model.insert((series, timestamp), value);
                        records.push((key(NAMES[series]), Point::new(timestamp, value)));
                    }
                    engine.write_batch(records).unwrap();
                }
                Step::Delete(deletions) => {
                    let now = setup.clock.now().wall;
                    let deletions = deletions.into_iter();
                    let mut left: Vec<_> = deletions
                        .map(|(text, start, end)| (text, (now - end * HOUR, now - start * HOUR)))
                        .collect();
                    // Nothing changes until one succeeds, and it can be repeated. It is refused while many
                    // segments wait for the disk, which can take long if that fails again and again.
                    let mut attempts = 0;
                    while !left.is_empty() {
                        let results = match left[..] {
                            [(text, range)] => vec![delete(&engine, text, range)],
                            _ => delete_many(&engine, &left),
                        };
                        attempts += 1;
                        let mut is_refused = false;
                        for (index, result) in results.into_iter().enumerate().rev() {
                            let Err(error) = result else {
                                let (text, range) = left.remove(index);
                                let target = target(text);
                                model.retain(|&(series, timestamp), value| {
                                    let is_deleted = target.includes(&key(NAMES[series]))
                                        && (range.0..=range.1).contains(&timestamp);
                                    if is_deleted {
                                        deleted.insert(value.to_bits());
                                    }
                                    !is_deleted
                                });
                                continue;
                            };
                            match error.code() {
                                "CHECKPOINT_FAILED" if attempts >= 20 => is_refused = true,
                                "IO" | "CHECKPOINT_FAILED" => prop_assert!(attempts < 1000),
                                _ => prop_assert!(false, "{}", error),
                            }
                        }
                        check(&engine, &model, floor)?;
                        if is_refused {
                            break;
                        }
                        if !left.is_empty() {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
                Step::Advance(hours) => setup.clock.advance(hours * HOUR),
                Step::Restart => {
                    drop(engine);
                    engine = open(directory.path(), failures);
                }
                Step::Crash => {
                    let copy = copy_at_one_moment(directory.path());
                    drop(engine);
                    directory = copy;
                    engine = open(directory.path(), failures);
                }
            }
            // Sometimes there is time to remove something in between, and sometimes there isn't.
            if value.rem_euclid(3.0) == 0.0 {
                thread::sleep(Duration::from_millis(8));
            }
            let cutoff = match retention {
                "1d" => setup.clock.now().wall - DAY,
                _ => i64::MIN,
            };
            floor = floor.max(cutoff);
            check(&engine, &model, floor)?;
        }

        drop(engine);
        let engine = open(directory.path(), usize::MAX);
        setup.clock.advance(DUE_AFTER_MS);
        wait_until_erased(&engine);
        for segment in engine.shared.read_memory().disk().iter() {
            for series in segment.series() {
                for point in series.read_range(ALL.0, ALL.1).unwrap() {
                    prop_assert!(!deleted.contains(&point.value.to_bits()), "{point:?}");
                }
            }
        }
    }
}

fn check(
    engine: &Engine,
    model: &BTreeMap<(usize, i64), f64>,
    floor: i64,
) -> Result<(), TestCaseError> {
    for (index, name) in NAMES.iter().enumerate() {
        let expected: Vec<_> = model
            .range((index, floor)..=(index, i64::MAX))
            .map(|(&(_, timestamp), &value)| (timestamp, value))
            .collect();
        prop_assert_eq!(&values(engine, name), &expected, "{}", name);
        // Exactly this series.
        let selector = match index {
            0 => "cpu{!host}",
            1 => r#"cpu{host="a"}"#,
            _ => "mem{!host}",
        };
        let reduce = |function: fn(f64, f64) -> f64| {
            let values = expected.iter().map(|&(_, value)| value);
            values.reduce(function).into_iter().collect::<Vec<_>>()
        };
        prop_assert_eq!(aggregate(engine, selector, Function::Max), reduce(f64::max));
        prop_assert_eq!(aggregate(engine, selector, Function::Min), reduce(f64::min));
        prop_assert_eq!(
            aggregate(engine, selector, Function::Sum),
            reduce(|a, b| a + b)
        );
    }
    Ok(())
}

proptest! {
    // Each takes seconds. A failure depends on timing, so a smaller one would mean nothing.
    #![proptest_config(ProptestConfig {
        max_shrink_iters: 0,
        ..ProptestConfig::with_cases(2)
    })]

    /// Every thread has a series of its own, so that it always knows exactly what must be there.
    #[test]
    fn writes_and_deletions_at_the_same_time_agree_with_a_model(
        runs in vec((select(&[2, 5, 40][..]), select(&[3, 7, 15, usize::MAX][..]), any::<bool>()), 3),
        steps in vec(vec(concurrent_step(), 60), 4),
    ) {
        let mut directory = tempdir().unwrap();
        let clock = setup().clock;
        let mut models = vec![BTreeMap::new(); steps.len()];
        for (run, (segment_points, failures, is_crash)) in runs.into_iter().enumerate() {
            let setup = Setup {
                clock: clock.clone(),
                segment_points,
                ..setup()
            };
            let calls = AtomicUsize::new(0);
            let engine = setup.open_with(directory.path(), move |stage| {
                let is_failing = !matches!(stage, Stage::LogSync | Stage::PreviousLogSync | Stage::Append | Stage::SpaceNeeded | Stage::LogCreating)
                    && calls.fetch_add(1, Ordering::Relaxed) % failures == failures - 1;
                if is_failing {
                    return Err(io::Error::other("planned"));
                }
                Ok(())
            });
            thread::scope(|scope| {
                for (number, model) in models.iter_mut().enumerate() {
                    let steps = &steps[number][run * 20..][..20];
                    let (engine, clock) = (&engine, &clock);
                    scope.spawn(move || run_steps(engine, clock, number, steps, model));
                }
            });
            if is_crash {
                directory = copy_at_one_moment(directory.path());
            }
        }
        let engine = setup().open(directory.path());
        for (number, model) in models.iter().enumerate() {
            prop_assert_eq!(&stored(&engine, number), model);
        }
    }
}

#[derive(Clone, Debug)]
enum ConcurrentStep {
    Write(i64, i64, u32),
    Delete(i64, i64, &'static str),
    Advance,
}

fn concurrent_step() -> impl Strategy<Value = ConcurrentStep> {
    // The series itself, the same as a selector, and one that is compared with every series.
    let targets = &[
        r#"cpu{host="HOST"}"#,
        r#"*cpu{host="HOST"}"#,
        r#"*cpu{host=~"HOST|x"}"#,
    ][..];
    prop_oneof![
        5 => (0_i64..30, 0_i64..6, any::<u32>())
            .prop_map(|(start, length, value)| ConcurrentStep::Write(start, start + length, value)),
        3 => (0_i64..30, 0_i64..12, select(targets))
            .prop_map(|(start, length, target)| ConcurrentStep::Delete(start, start + length, target)),
        1 => Just(ConcurrentStep::Advance),
    ]
}

/// What a series holds, in the same form as a model.
fn stored(engine: &Engine, number: usize) -> BTreeMap<i64, f64> {
    let series = format!(r#"cpu{{host="{number}"}}"#);
    values(engine, &series).into_iter().collect()
}

fn run_steps(
    engine: &Engine,
    clock: &TestClock,
    number: usize,
    steps: &[ConcurrentStep],
    model: &mut BTreeMap<i64, f64>,
) {
    assert_eq!(&stored(engine, number), model, "after opening");
    let series = format!(r#"cpu{{host="{number}"}}"#);
    for step in steps {
        match *step {
            ConcurrentStep::Write(start, end, value) => {
                let points = (start..=end).map(|time| (time, f64::from(value)));
                let records = points
                    .clone()
                    .map(|(time, value)| (key(&series), Point::new(time, value)));
                engine.write_batch(records.collect::<Vec<_>>()).unwrap();
                model.extend(points);
            }
            ConcurrentStep::Delete(start, end, target) => {
                let target = target.replace("HOST", &number.to_string());
                if delete(engine, &target, (start, end)).is_ok() {
                    model.retain(|time, _| !(start..=end).contains(time));
                }
            }
            ConcurrentStep::Advance => clock.advance(DUE_AFTER_MS / 2),
        }
        assert_eq!(&stored(engine, number), model, "{series} after {step:?}");
        let count = aggregate(engine, &series, Function::Count);
        let expected = f64::from(u32::try_from(model.len()).unwrap());
        assert_eq!(count, vec![expected; usize::from(!model.is_empty())]);
    }
}

/// `DELETE MATCHING` of earlier builds took names of labels that aren't plain without quotes, and stored them so.
#[test]
fn a_deletion_stored_with_a_name_without_quotes_still_applies() {
    let setup = setup();
    let directory = tempdir().unwrap();
    let engine = setup.open(directory.path());
    write_value(&engine, r#"cpu{host="a"}"#, 1, 1.0);
    write_value(&engine, r#"cpu{"my-host"="x"}"#, 1, 2.0);
    delete(&engine, r#"*cpu{!"my-host"}"#, ALL).unwrap();
    drop(engine);
    let mut stored = nova_storage::load_deletions(directory.path())
        .unwrap()
        .unwrap();
    let quoted = nova_storage::StoredTarget::Matching(r#"cpu{!"my-host"}"#.into());
    assert_eq!(stored[0].target, quoted);
    stored[0].target = nova_storage::StoredTarget::Matching("cpu{!my-host}".into());
    nova_storage::store_deletions(directory.path(), &stored).unwrap();

    let engine = setup.open(directory.path());
    assert!(values(&engine, r#"cpu{host="a"}"#).is_empty());
    assert_eq!(values(&engine, r#"cpu{"my-host"="x"}"#), [(1, 2.0)]);
    setup.clock.advance(DUE_AFTER_MS);
    wait_until_erased(&engine);
    assert!(values(&engine, r#"cpu{host="a"}"#).is_empty());
    assert_eq!(values(&engine, r#"cpu{"my-host"="x"}"#), [(1, 2.0)]);
    drop(engine);
    // The next time that the deletions are stored, the name is in quotes.
    let engine = setup.open(directory.path());
    delete(&engine, r#"cpu{host="b"}"#, ALL).unwrap();
    drop(engine);
    let stored = nova_storage::load_deletions(directory.path())
        .unwrap()
        .unwrap();
    assert!(
        stored.iter().all(|deletion| deletion.target
            != nova_storage::StoredTarget::Matching("cpu{!my-host}".into()))
    );
}

/// Deletions that are stored are read again whatever the limits are now, but their regular expressions can't take
/// more than a limit of memory, which no file that Nova wrote comes near.
#[test]
fn stored_regular_expressions_have_a_limit_of_memory() {
    let most = MAX_LOADED_PATTERN_BYTES / nova_index::MAX_COMPILED_PATTERN_BYTES;
    assert!(most >= 10 * MAX_PATTERNS);
    let directory = tempdir().unwrap();
    for (count, is_read) in [(most, true), (most + 1, false)] {
        let deletion = |number: usize| nova_storage::StoredDeletion {
            first_log: 1,
            first_segment: 1,
            time: 1,
            start: 0,
            end: 1,
            target: nova_storage::StoredTarget::Matching(format!("m{number}{{a=~\"b.*\"}}")),
            rollups: Vec::new(),
        };
        let stored: Vec<_> = (0..count).map(deletion).collect();
        nova_storage::store_deletions(directory.path(), &stored).unwrap();
        let read = Deletions::load(directory.path());
        assert_eq!(
            read.map(|deletions| deletions.len()).ok(),
            is_read.then_some(count)
        );
    }
}
