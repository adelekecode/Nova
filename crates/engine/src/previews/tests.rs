use std::{collections::BTreeMap, time::Duration};

use nova_query::{Cancellation, Limits};
use nova_types::Retention;
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::tempdir;

use super::{Preview, PreviewError};
use crate::{
    Engine, EngineError, Rollup, RollupFunctions, RollupOutput,
    retention::tests::{
        DAY, HOUR, START, Setup, files, key, key_selector, let_it_run, read, wait_until, write,
    },
};

const SERIES: [&str; 4] = [
    "cpu",
    r#"cpu{host="a"}"#,
    r#"cpu{host="b",env="dev"}"#,
    "mem",
];

/// Everything that can be read.
fn readable(engine: &Engine) -> BTreeMap<&'static str, Vec<i64>> {
    SERIES.map(|series| (series, read(engine, series))).into()
}

/// Compares what a preview said with what could be read before and after the command.
fn check(
    preview: &Preview,
    before: &BTreeMap<&str, Vec<i64>>,
    after: &BTreeMap<&str, Vec<i64>>,
    command: &str,
) {
    let count = |from: &BTreeMap<&str, Vec<i64>>, without: &BTreeMap<&str, Vec<i64>>| {
        let missing = from.iter().map(|(series, points)| {
            let is_missing = |point: &&i64| without[series].binary_search(point).is_err();
            points.iter().filter(is_missing).count() as u64
        });
        let missing: Vec<_> = missing.filter(|&count| count > 0).collect();
        (missing.len() as u64, missing.iter().sum::<u64>())
    };
    assert_eq!(
        (preview.series, preview.points),
        count(before, after),
        "{command}"
    );
    assert_eq!(
        preview.returning_points,
        count(after, before).1,
        "{command}"
    );
    assert_eq!(preview.blocks_lost, 0);
}

/// Something that happens to a database.
#[derive(Clone, Debug)]
enum Step {
    Write(&'static str, i64, i64),
    DeleteSeries(&'static str, i64, i64),
    DeleteMatching(&'static str, i64, i64),
    SetRetention(&'static str, &'static str),
    RemoveRetention(&'static str),
    /// Moves points to disk, and lets the background thread do what it wants to.
    Settle,
    Wait(i64),
}

fn step() -> impl Strategy<Value = Step> {
    let series = || select(&SERIES[..]);
    let selector = || {
        select(
            &[
                "cpu",
                r#"cpu{host="a"}"#,
                r#"cpu{host=~"a|b"}"#,
                "cpu{!env}",
                "mem",
                "disk",
            ][..],
        )
    };
    let hours = || -40_i64..5;
    let limit = select(&["1h", "12h", "1d", "3d", "forever"][..]);
    prop_oneof![
        6 => (series(), hours(), 1_i64..12).prop_map(|(series, from, count)| Step::Write(series, from, count)),
        2 => (series(), hours(), 0_i64..20).prop_map(|(series, from, length)| Step::DeleteSeries(series, from, length)),
        2 => (selector(), hours(), 0_i64..20).prop_map(|(selector, from, length)| Step::DeleteMatching(selector, from, length)),
        3 => (selector(), limit).prop_map(|(selector, limit)| Step::SetRetention(selector, limit)),
        2 => selector().prop_map(Step::RemoveRetention),
        2 => Just(Step::Settle),
        1 => (1_i64..10).prop_map(Step::Wait),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_preview_says_what_the_command_then_does(steps in vec(step(), 1..24)) {
        let directory = tempdir().unwrap();
        let setup = Setup { segment_points: 8, retention: "2d", ..Setup::default() };
        let engine = setup.open(directory.path());
        let (limits, cancellation) = (Limits::default(), Cancellation::new());
        let time = |hour: i64| START + hour * HOUR;
        for step in steps {
            let command = format!("{step:?}");
            if matches!(step, Step::SetRetention(..) | Step::RemoveRetention(_)) {
                // Points that have expired can come back until the background thread deletes them, which it could do
                // between the preview and the command.
                let_it_run(&engine);
            }
            let before = readable(&engine);
            let preview = match step {
                Step::Write(series, from, count) => {
                    write(&engine, series, (from..from + count).map(time));
                    continue;
                }
                Step::Settle => {
                    engine.seal_now();
                    let_it_run(&engine);
                    continue;
                }
                Step::Wait(hours) => {
                    setup.clock.advance(hours * HOUR);
                    continue;
                }
                Step::DeleteSeries(series, from, length) => {
                    let (series, start, end) = (key(series), time(from), time(from + length));
                    let preview = engine
                        .preview_delete_series(series.clone(), start, end, &limits, &cancellation);
                    prop_assert_eq!(&readable(&engine), &before);
                    engine.delete_series(series, start, end).unwrap();
                    preview.unwrap()
                }
                Step::DeleteMatching(selector, from, length) => {
                    let (selector, start, end) =
                        (key_selector(selector), time(from), time(from + length));
                    let preview = engine
                        .preview_delete_matching(selector.clone(), start, end, &limits, &cancellation);
                    prop_assert_eq!(&readable(&engine), &before);
                    engine.delete_matching(selector, start, end).unwrap();
                    preview.unwrap()
                }
                Step::SetRetention(selector, limit) => {
                    let (selector, limit) = (key_selector(selector), limit.parse::<Retention>().unwrap());
                    let preview = engine
                        .preview_set_retention(selector.clone(), limit, &limits, &cancellation);
                    prop_assert_eq!(&readable(&engine), &before);
                    engine.set_retention(selector, limit).unwrap();
                    preview.unwrap()
                }
                Step::RemoveRetention(selector) => {
                    let selector = key_selector(selector);
                    let preview = engine
                        .preview_remove_retention(selector.clone(), &limits, &cancellation)
                        .unwrap();
                    prop_assert_eq!(&readable(&engine), &before);
                    prop_assert_eq!(engine.remove_retention(selector).unwrap(), preview.is_some());
                    preview.unwrap_or_default()
                }
            };
            check(&preview, &before, &readable(&engine), &command);
        }
    }
}

#[test]
fn files_count_with_the_blocks_that_have_nothing_else() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 10,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..10).map(|hour| START + hour));
    write(&engine, "mem", (0..10).map(|hour| START + hour));
    engine.seal_now();
    wait_until("both segments", || files(directory.path()) == 2);
    let_it_run(&engine);
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let preview = |start, end| {
        let preview = engine.preview_delete_series(key("cpu"), start, end, &limits, &cancellation);
        preview.unwrap()
    };

    let all = preview(i64::MIN, i64::MAX);
    assert_eq!((all.series, all.points, all.segments), (1, 10, 1));
    assert!(all.bytes > 0);
    // The rest of the block stays, so it has to be written again.
    let some = preview(START, START + 4);
    assert_eq!(
        (some.series, some.points, some.segments, some.bytes),
        (1, 5, 1, 0)
    );
    assert_eq!(preview(START + 10, START + 20), Preview::default());

    // Points in memory aren't in any file, and those that were deleted aren't counted again.
    write(&engine, "cpu", [START + 11]);
    assert_eq!(preview(START + 11, START + 11).segments, 0);
    engine.delete_series(key("cpu"), START, START + 9).unwrap();
    // A deletion begins a new log, so the background thread moves what is in memory to a file of its own.
    wait_until("the last point on disk", || {
        preview(START + 11, START + 11).segments == 1
    });
    let last = preview(START + 11, START + 11);
    assert!(last.points == 1 && last.bytes > 0);
    assert_eq!(preview(i64::MIN, i64::MAX), last);
}

#[test]
fn what_would_be_refused_has_no_preview() {
    let directory = tempdir().unwrap();
    let engine = Setup::default().open(directory.path());
    write(&engine, "cpu", [START - DAY, START]);
    let (limits, cancellation) = (Limits::default(), Cancellation::new());
    let refused = |result: Result<Preview, PreviewError>| result.unwrap_err().code();
    let delete = |series, start, end| {
        engine.preview_delete_series(key(series), start, end, &limits, &cancellation)
    };
    assert_eq!(refused(delete("cpu", 2, 1)), "INVALID_RANGE");

    let rollup = Rollup {
        name: "cpu:1h".into(),
        selector: key_selector("cpu"),
        width_ms: HOUR,
        functions: RollupFunctions::MAX,
        retention: Retention::FOREVER,
        output: RollupOutput::Named,
    };
    engine.set_rollup(rollup).unwrap();
    let is_output = |result| {
        matches!(
            result,
            Err(PreviewError::Refused(EngineError::RollupOutput(_)))
        )
    };
    assert!(is_output(delete("cpu:1h:max", 0, 1)));
    assert!(is_output(engine.preview_set_retention(
        key_selector("cpu:1h:max"),
        Retention::FOREVER,
        &limits,
        &cancellation,
    )));
}

#[test]
fn a_preview_keeps_to_the_limits_of_a_query() {
    let directory = tempdir().unwrap();
    let engine = Setup::default().open(directory.path());
    write(&engine, "cpu", (0..100).map(|hour| START + hour));
    let preview = |limits: &Limits, cancellation: &Cancellation| {
        engine.preview_delete_series(key("cpu"), START, START + 50, limits, cancellation)
    };
    let few = Limits {
        max_points_scanned: 10,
        ..Limits::default()
    };
    let code = |result: Result<Preview, PreviewError>| result.unwrap_err().code();
    assert_eq!(code(preview(&few, &Cancellation::new())), "SCAN_LIMIT");
    let short = Limits {
        timeout: Duration::ZERO,
        ..Limits::default()
    };
    let error = preview(&short, &Cancellation::new()).unwrap_err();
    assert!(error.to_string().ends_with("0ns"), "{error}");
    let cancelled = Cancellation::new();
    cancelled.cancel();
    assert_eq!(code(preview(&Limits::default(), &cancelled)), "CANCELLED");
    // More series than a query may have are no reason to refuse.
    let one = Limits {
        max_series: 1,
        ..Limits::default()
    };
    write(&engine, r#"cpu{host="a"}"#, [START]);
    let both = engine.preview_delete_matching(
        key_selector("cpu"),
        START,
        START,
        &one,
        &Cancellation::new(),
    );
    assert_eq!(both.unwrap().points, 2);
}
