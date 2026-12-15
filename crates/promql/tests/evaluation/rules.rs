//! Each rule of `docs/rfcs/0018-promql.md`, with the values around the edge where it matters.

use nova_promql::{
    Answer, EvaluationError, InvalidSteps, LOOK_BACK_MS, Limits, Query, Side, Steps,
    WindowWithoutFunction, parse,
};

use crate::memory::{MARKER, StoredSeries, at, key, run};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

/// One series without labels, with times in seconds.
fn single(points: &[(i64, f64)]) -> Vec<StoredSeries> {
    let points = points.iter().map(|&(time, value)| (time * 1000, value));
    vec![(key("x", &[]), points.collect())]
}

/// Series of one point at time 0, with a name, the labels `a` and `b`, and a value.
fn instant(series: &[(&str, &str, &str, f64)]) -> Vec<StoredSeries> {
    let series = series.iter().map(|&(name, a, b, value)| {
        let labels: Vec<_> = [("a", a), ("b", b)]
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .collect();
        (key(name, &labels), vec![(0, value)])
    });
    series.collect()
}

fn value(text: &str, time: i64, stored: &[StoredSeries]) -> Option<f64> {
    let found = at(text, time, stored);
    assert!(found.len() <= 1, "{found:?}");
    found.first().map(|(_, value)| *value)
}

#[track_caller]
fn assert_close(found: Option<f64>, expected: f64) {
    let found = found.expect("there is a value");
    let difference = (found - expected).abs();
    assert!(
        difference <= expected.abs() * 1e-12,
        "{found} isn't {expected}"
    );
}

fn failure(text: &str, stored: &[StoredSeries]) -> EvaluationError<&'static str> {
    run(text, Steps::at(0), stored).expect_err(text)
}

#[test]
fn steps_are_not_aligned_and_include_the_end() {
    let steps = Steps::range(7, 30, 10).unwrap();
    assert_eq!(steps.times().collect::<Vec<_>>(), [7, 17, 27]);
    assert_eq!((steps.first(), steps.last(), steps.len()), (7, 27, 3));
    assert_eq!(Steps::range(7, 27, 10).unwrap(), steps);
    assert_eq!(Steps::range(5, 5, 1).unwrap(), Steps::at(5));

    assert_eq!(Steps::range(5, 4, 1), Err(InvalidSteps::Range));
    assert_eq!(Steps::range(5, 6, 0), Err(InvalidSteps::Length));
    assert_eq!(Steps::range(5, 6, -1), Err(InvalidSteps::Length));
    assert_eq!(Steps::range(0, 11_000, 1).unwrap().len(), 11_001);
    assert_eq!(Steps::range(0, 11_001, 1), Err(InvalidSteps::TooMany));
    assert_eq!(
        Steps::range(i64::MIN, i64::MAX, 1),
        Err(InvalidSteps::TooMany)
    );
    let widest = Steps::range(i64::MIN, i64::MAX, i64::MAX).unwrap();
    assert_eq!(
        widest.times().collect::<Vec<_>>(),
        [i64::MIN, -1, i64::MAX - 1]
    );
}

#[test]
fn a_value_counts_for_five_minutes() {
    let stored = single(&[(0, 1.0), (10, 2.0)]);
    for (time, expected) in [
        (-1, None),
        (0, Some(1.0)),
        (9_999, Some(1.0)),
        (10_000, Some(2.0)),
        (10_000 + 5 * MINUTE - 1, Some(2.0)),
        (10_000 + 5 * MINUTE, None),
    ] {
        assert_eq!(value("x", time, &stored), expected, "{time}");
        assert_eq!(
            value("x offset 1m", time + MINUTE, &stored),
            expected,
            "{time}"
        );
        assert_eq!(
            value("x offset -1m", time - MINUTE, &stored),
            expected,
            "{time}"
        );
    }
}

#[test]
fn how_long_a_value_counts_can_be_changed() {
    let stored = single(&[(0, 1.0)]);
    let expression = parse("x", &Limits::default()).unwrap();
    for (look_back, start) in [(1, 0), (1_000, -999)] {
        let query = Query::new(&expression, Steps::at(0), look_back).unwrap();
        assert_eq!((query.wanted()[0].start, query.wanted()[0].end), (start, 0));
    }
    assert_eq!(value("x", LOOK_BACK_MS - 1, &stored), Some(1.0));
}

#[test]
fn a_marker_ends_a_series_until_its_next_point() {
    let stored = single(&[(0, 1.0), (10, MARKER), (20, 3.0), (30, f64::NAN)]);
    let steps = Steps::range(0, 30_000, 5_000).unwrap();
    let Ok(Answer::Series(series)) = run("x", steps, &stored) else {
        panic!()
    };
    let found: Vec<_> = (0..7).map(|step| series[0].get(step)).collect();
    assert_eq!(
        found[..6],
        [Some(1.0), Some(1.0), None, None, Some(3.0), Some(3.0)]
    );
    // Any other NaN is a value.
    assert!(found[6].unwrap().is_nan());

    // In a window, it is as if it didn't exist.
    assert_eq!(value("count_over_time(x[1m])", 30_000, &stored), Some(3.0));
    assert_eq!(value("last_over_time(x[10s])", 15_000, &stored), None);
    assert!(at("x", 10_000, &stored).is_empty());
}

#[test]
fn changing_the_sign_of_a_nan_does_not_end_a_series() {
    let stored = single(&[(0, f64::from_bits(MARKER.to_bits() | 1 << 63))]);
    assert!(value("-x", 0, &stored).unwrap().is_nan());
}

#[test]
fn a_window_excludes_its_start() {
    let stored = single(&[(0, 1.0), (30, 2.0), (60, 4.0)]);
    assert_eq!(value("sum_over_time(x[1m])", MINUTE, &stored), Some(6.0));
    assert_eq!(
        value("sum_over_time(x[60001ms])", MINUTE, &stored),
        Some(7.0)
    );
    assert_eq!(
        value("sum_over_time(x[1m])", MINUTE - 1, &stored),
        Some(3.0)
    );
    assert_eq!(
        value("sum_over_time(x[1m] offset 1m)", 2 * MINUTE, &stored),
        Some(6.0)
    );
    assert_eq!(value("sum_over_time(x[1ms])", MINUTE, &stored), Some(4.0));
    assert_eq!(value("sum_over_time(x[1m])", 2 * MINUTE, &stored), None);
}

#[test]
fn increases_are_extended_to_the_edges() {
    // The examples of the RFC.
    for (points, increase) in [
        (
            &[(10, 100.0), (25, 115.0), (40, 130.0), (55, 145.0)][..],
            60.0,
        ),
        (&[(40, 130.0), (55, 145.0)], 27.5),
        (&[(40, 2.0), (55, 17.0)], 22.0),
        (
            &[(10, 100.0), (25, 115.0), (40, 5.0), (55, 20.0)],
            35.0 * 60.0 / 45.0,
        ),
    ] {
        let stored = single(points);
        assert_close(value("increase(x[1m])", MINUTE, &stored), increase);
        assert_close(value("rate(x[1m])", MINUTE, &stored), increase / 60.0);
        // The window moves together with its offset.
        assert_close(
            value("rate(x[1m] offset 1h)", 61 * MINUTE, &stored),
            increase / 60.0,
        );
    }
    // Prometheus divides by the seconds first. In the other order, the last digit would be another one.
    let stored = single(&[(10, 100.0), (50, 107.0)]);
    let rate = value("rate(x[1m])", MINUTE, &stored);
    assert_eq!(rate, Some(7.0 * (1.5 / 60.0)));
    assert_ne!(rate, Some(7.0 * 1.5 / 60.0));
    // For a difference, nothing restarts, and it can have started below zero.
    let stored = single(&[(40, 2.0), (55, 17.0)]);
    assert_close(value("delta(x[1m])", MINUTE, &stored), 27.5);
    let stored = single(&[(10, 100.0), (25, 115.0), (40, 5.0), (55, 20.0)]);
    assert_close(value("delta(x[1m])", MINUTE, &stored), -80.0 * 60.0 / 45.0);

    assert_eq!(value("rate(x[1m])", MINUTE, &single(&[(40, 2.0)])), None);
    assert_eq!(
        value("rate(x[1m])", MINUTE, &single(&[(20, 2.0), (40, 2.0)])),
        Some(0.0)
    );
}

#[test]
fn an_edge_is_far_from_eleven_tenths_of_the_distance() {
    // Points every 10 seconds. The window starts 11 seconds before the first, which is too far, or one
    // millisecond less.
    let stored = single(&[(11, 100.0), (21, 110.0), (31, 120.0)]);
    assert_close(value("increase(x[31s])", 31_000, &stored), 25.0);
    assert_close(
        value("increase(x[30999ms])", 31_000, &stored),
        20.0 * 30.999 / 20.0,
    );
    // The same at the end.
    assert_close(value("increase(x[31s])", 42_000, &stored), 25.0);
    assert_close(
        value("increase(x[30999ms])", 41_999, &stored),
        20.0 * 30.999 / 20.0,
    );
}

#[test]
fn a_counter_below_zero_is_extended_like_any_other() {
    let stored = single(&[(40, -2.0), (55, 13.0)]);
    assert_close(value("increase(x[1m])", MINUTE, &stored), 27.5);
    // Starting at zero, nothing is added before the first point.
    let stored = single(&[(40, 0.0), (55, 15.0)]);
    assert_close(value("increase(x[1m])", MINUTE, &stored), 20.0);
}

#[test]
fn irate_uses_the_last_two_points() {
    let stored = single(&[(10, 50.0), (20, 100.0), (25, 110.0)]);
    assert_eq!(value("irate(x[1m])", MINUTE, &stored), Some(2.0));
    assert_eq!(value("irate(x[1m])", 20_000, &stored), Some(5.0));
    assert_eq!(value("irate(x[1m])", 10_000, &stored), None);
    let restarted = single(&[(10, 50.0), (20, 30.0)]);
    assert_eq!(value("irate(x[1m])", MINUTE, &restarted), Some(3.0));
}

#[test]
#[expect(clippy::float_cmp, reason = "these are exact")]
fn functions_over_windows() {
    let stored = single(&[(1, 2.0), (2, 8.0), (3, f64::NAN), (4, 5.0)]);
    let found = |function: &str| value(&format!("{function}(x[1m])"), 4_000, &stored).unwrap();
    assert_eq!(found("min_over_time"), 2.0);
    assert_eq!(found("max_over_time"), 8.0);
    assert!(found("sum_over_time").is_nan() && found("avg_over_time").is_nan());
    assert_eq!(found("count_over_time"), 4.0);
    assert_eq!(found("last_over_time"), 5.0);
    assert_eq!(found("present_over_time"), 1.0);

    let nothing_else = single(&[(1, f64::NAN), (2, f64::NAN)]);
    assert!(
        value("min_over_time(x[1m])", 4_000, &nothing_else)
            .unwrap()
            .is_nan()
    );

    let stored = single(&[
        (1, 2.0),
        (2, 4.0),
        (3, 4.0),
        (4, 4.0),
        (5, 5.0),
        (6, 5.0),
        (7, 7.0),
        (8, 9.0),
    ]);
    assert_eq!(value("stdvar_over_time(x[1m])", 8_000, &stored), Some(4.0));
    assert_eq!(value("stddev_over_time(x[1m])", 8_000, &stored), Some(2.0));
}

#[test]
fn quantiles() {
    let stored = single(&[(1, 30.0), (2, 10.0), (3, 20.0)]);
    for (quantile, expected) in [
        ("0", 10.0),
        ("0.25", 15.0),
        ("0.5", 20.0),
        ("1", 30.0),
        ("-0.1", f64::NEG_INFINITY),
        ("1.1", f64::INFINITY),
        // One that changes with time: 4 seconds are 0.5 here.
        ("time() / 8", 20.0),
    ] {
        let text = format!("quantile_over_time({quantile}, x[1m])");
        assert_eq!(value(&text, 4_000, &stored), Some(expected), "{text}");
    }
    assert!(
        value("quantile_over_time(NaN, x[1m])", 4_000, &stored)
            .unwrap()
            .is_nan()
    );
    // NaN is below all others.
    let stored = single(&[(1, 30.0), (2, f64::NAN), (3, 20.0)]);
    assert!(
        value("quantile_over_time(0, x[1m])", 4_000, &stored)
            .unwrap()
            .is_nan()
    );
    assert_eq!(
        value("quantile_over_time(0.5, x[1m])", 4_000, &stored),
        Some(20.0)
    );
    // Nothing is calculated between two equal values, which would not be a number here.
    let infinite = single(&[(1, f64::INFINITY), (2, f64::INFINITY)]);
    assert_eq!(
        value("quantile_over_time(0.5, x[1m])", 4_000, &infinite),
        Some(f64::INFINITY)
    );
}

#[test]
fn sums_correct_what_rounding_loses() {
    let points: Vec<_> = [1.0, 1e100, 1.0, -1e100]
        .into_iter()
        .zip(1..)
        .map(|(value, time)| (time, value))
        .collect();
    assert_eq!(
        value("sum_over_time(x[1m])", 4_000, &single(&points)),
        Some(2.0)
    );
    assert_eq!(
        value("avg_over_time(x[1m])", 4_000, &single(&points)),
        Some(0.5)
    );
    let stored = instant(&[
        ("x", "1", "", 1.0),
        ("x", "2", "", 1e100),
        ("x", "3", "", 1.0),
        ("x", "4", "", -1e100),
    ]);
    assert_eq!(value("sum(x)", 0, &stored), Some(2.0));
    assert_eq!(value("avg(x)", 0, &stored), Some(0.5));
}

#[test]
fn an_average_can_be_found_if_the_sum_is_too_large() {
    let points = [
        (1, f64::MAX),
        (2, f64::MAX),
        (3, f64::MAX),
        (4, f64::MAX / 2.0),
    ];
    let stored = single(&points);
    assert_eq!(
        value("sum_over_time(x[1m])", 4_000, &stored),
        Some(f64::INFINITY)
    );
    assert_close(
        value("avg_over_time(x[1m])", 4_000, &stored),
        f64::MAX / 8.0 * 7.0,
    );
    let stored = instant(&[
        ("x", "1", "", f64::MAX),
        ("x", "2", "", f64::MAX),
        ("x", "3", "", -f64::MAX),
    ]);
    assert_close(value("avg(x)", 0, &stored), f64::MAX / 3.0);
    let infinite = single(&[(1, f64::INFINITY), (2, 1.0)]);
    assert_eq!(
        value("avg_over_time(x[1m])", 4_000, &infinite),
        Some(f64::INFINITY)
    );
}

#[test]
fn aggregations_take_one_value_for_each_series() {
    let stored = instant(&[
        ("x", "1", "p", 1.0),
        ("x", "1", "q", 3.0),
        ("x", "2", "p", f64::NAN),
        ("x", "2", "q", 5.0),
        ("x", "", "q", 7.0),
    ]);
    let found = |text: &str| -> Vec<String> {
        let found = at(text, 0, &stored).into_iter();
        found
            .map(|(labels, value)| format!("{labels} {value}"))
            .collect()
    };
    assert_eq!(found("sum(x)"), ["{} NaN"]);
    assert_eq!(found("count(x)"), ["{} 5"]);
    assert_eq!(
        found("sum by (a) (x)"),
        ["{} 7", r#"{a="1"} 4"#, r#"{a="2"} NaN"#]
    );
    assert_eq!(
        found("avg by (a) (x)"),
        ["{} 7", r#"{a="1"} 2"#, r#"{a="2"} NaN"#]
    );
    assert_eq!(
        found("min by (a) (x)"),
        ["{} 7", r#"{a="1"} 1"#, r#"{a="2"} 5"#]
    );
    assert_eq!(
        found("max without (b) (x)"),
        ["{} 7", r#"{a="1"} 3"#, r#"{a="2"} 5"#]
    );
    assert_eq!(
        found("count without (a) (x)"),
        [r#"{b="p"} 2"#, r#"{b="q"} 3"#]
    );
    assert_eq!(
        found("count without () (x{b=\"p\"})"),
        [r#"{a="1", b="p"} 1"#, r#"{a="2", b="p"} 1"#]
    );
    assert_eq!(found("count by (__name__, missing) (x)"), ["x{} 5"]);
    assert!(found("sum(nothing)").is_empty());
}

#[test]
fn calculations_drop_the_name_and_comparisons_keep_it() {
    let labels = [("a", "1"), ("__type__", "gauge"), ("__unit__", "s")];
    let stored = vec![
        (key("x", &labels), vec![(0, 2.0)]),
        (key("y", &[("a", "1")]), vec![(0, 2.0)]),
    ];
    let whole = r#"x{__type__="gauge", __unit__="s", a="1"}"#;
    for (text, expected) in [
        ("x", whole),
        ("last_over_time(x[1m])", whole),
        ("x > 1", whole),
        ("1 < x", whole),
        ("x == y", whole),
        ("x > bool 1", r#"{a="1"}"#),
        ("x == bool y", r#"{a="1"}"#),
        ("x + 0", r#"{a="1"}"#),
        ("-x", r#"{a="1"}"#),
        ("x + y", r#"{a="1"}"#),
        ("max_over_time(x[1m])", r#"{a="1"}"#),
        ("max without () (x)", r#"{a="1"}"#),
        ("x == on (a) y", r#"{a="1"}"#),
        (
            "x == ignoring (a) y",
            r#"x{__type__="gauge", __unit__="s"}"#,
        ),
        ("x + ignoring (a) y", "{}"),
        ("max by (__type__) (x)", r#"{__type__="gauge"}"#),
    ] {
        let found = at(text, 0, &stored);
        assert_eq!(found.len(), 1, "{text}");
        assert_eq!(found[0].0, expected, "{text}");
    }
}

#[test]
fn series_that_become_the_same_are_one_unless_they_overlap() {
    let stored = vec![
        (key("x", &[("a", "1")]), vec![(0, 1.0), (10_000, MARKER)]),
        (key("y", &[("a", "1")]), vec![(10_000, 2.0), (20_000, 3.0)]),
    ];
    let both = r#"{__name__=~"x|y"}"#;
    for text in [
        format!("-{both}"),
        format!("{both} * -1"),
        format!("-last_over_time({both}[1s])"),
        format!("-sum by (a) ({both})"),
        format!("0 - max_over_time({both}[1s])"),
    ] {
        let steps = Steps::range(0, 20_000, 10_000).unwrap();
        let Ok(Answer::Series(series)) = run(&text, steps, &stored) else {
            panic!("{text}")
        };
        assert_eq!(series.len(), 1, "{text}");
        assert_eq!(series[0].labels.to_string(), r#"{a="1"}"#);
        let values: Vec<_> = series[0].values().collect();
        assert_eq!(values, [(0, -1.0), (1, -2.0), (2, -3.0)], "{text}");
    }

    let stored = instant(&[
        ("x", "1", "", 1.0),
        ("y", "1", "", 2.0),
        ("y", "2", "", 2.0),
    ]);
    for text in [
        format!("-{both}"),
        format!("{both} ^ 2"),
        format!("{both} >= bool 2"),
        format!("rate({both}[1m]) + count_over_time({both}[1m])"),
        format!("sum(max_over_time({both}[1m]))"),
        format!("{both} + on (__name__, a) {both}"),
    ] {
        let EvaluationError::SameLabels(labels) = failure(&text, &stored) else {
            panic!("{text}")
        };
        assert_eq!(labels.to_string(), r#"{a="1"}"#, "{text}");
    }
    // A comparison leaves out one of them before they become the same.
    assert_eq!(at(&format!("-({both} > 1)"), 0, &stored).len(), 2);
    // The name stays.
    assert_eq!(at(&format!("{both} > 0"), 0, &stored).len(), 3);
    assert_eq!(
        at(&format!("sum({both})"), 0, &stored),
        [("{}".to_owned(), 5.0)]
    );
}

#[test]
fn a_renamed_metric_has_one_rate() {
    let counter = |from: i64, to: i64| -> Vec<(i64, f64)> {
        let times = (from..to).map(|index| index * 10_000);
        times.zip((1..).map(f64::from)).collect()
    };
    let labels = [("a", "1"), ("__type__", "counter")];
    let query = r#"rate({__name__=~"old|new"}[1m])"#;
    let steps = Steps::range(0, 300_000, 30_000).unwrap();

    // The new name starts when nothing of the old one is in the window any more.
    let stored = vec![
        (key("old", &labels), counter(0, 10)),
        (key("new", &labels[..1]), counter(20, 31)),
    ];
    let Ok(Answer::Series(series)) = run(query, steps, &stored) else {
        panic!()
    };
    assert_eq!(series.len(), 1);
    assert_eq!(series[0].labels.to_string(), r#"{a="1"}"#);
    let with_value: Vec<_> = series[0].values().map(|(step, _)| step).collect();
    assert_eq!(with_value, [1, 2, 3, 4, 7, 8, 9, 10]);

    // Here, both have points in some windows.
    let stored = vec![
        (key("old", &labels), counter(0, 10)),
        (key("new", &labels[..1]), counter(10, 31)),
    ];
    let error = run(query, steps, &stored).unwrap_err();
    assert!(
        matches!(error, EvaluationError::SameLabels(labels) if labels.to_string() == r#"{a="1"}"#)
    );
    // The sum fails too, and doesn't count both.
    assert!(run(&format!("sum({query})"), steps, &stored).is_err());
}

#[test]
fn operators_between_series_find_one_partner() {
    let stored = instant(&[
        ("l", "1", "p", 10.0),
        ("l", "2", "p", 20.0),
        ("l", "3", "p", 30.0),
        ("r", "1", "p", 2.0),
        ("r", "2", "p", 5.0),
        ("r", "4", "p", 7.0),
        ("s", "1", "q", 4.0),
        ("t", "", "p", 3.0),
    ]);
    let found = |text: &str| -> Vec<String> {
        let found = at(text, 0, &stored).into_iter();
        found
            .map(|(labels, value)| format!("{labels} {value}"))
            .collect()
    };
    assert_eq!(
        found("l / r"),
        [r#"{a="1", b="p"} 5"#, r#"{a="2", b="p"} 4"#]
    );
    assert_eq!(found("l > r * 4"), [r#"l{a="1", b="p"} 10"#]);
    assert_eq!(found("r < l / 4"), [r#"r{a="1", b="p"} 2"#]);
    assert_eq!(found("l / s"), [""; 0]);
    assert_eq!(found("l / on (a) s"), [r#"{a="1"} 2.5"#]);
    assert_eq!(found("l / ignoring (b) s"), [r#"{a="1"} 2.5"#]);
    assert_eq!(found("sum by (b) (l) / on (b) t"), [r#"{b="p"} 20"#]);

    let EvaluationError::SeveralPartners {
        operator,
        side,
        labels,
    } = failure("l / on (b) t", &stored)
    else {
        panic!()
    };
    assert_eq!(
        (operator, side, labels.to_string()),
        ("/", Side::Left, r#"{b="p"}"#.to_owned())
    );
    let error = failure("t * on (b) l", &stored);
    assert!(matches!(
        error,
        EvaluationError::SeveralPartners {
            side: Side::Right,
            ..
        }
    ));
    // It doesn't matter that the same labels are there twice if nothing is on the left.
    assert_eq!(found("nothing * on (b) l"), [""; 0]);
    // It does if the left has other labels, and also if the comparison isn't true.
    assert!(matches!(
        failure("s * on (b) l", &stored),
        EvaluationError::SeveralPartners { .. }
    ));
    assert!(matches!(
        failure("l < on (b) t", &stored),
        EvaluationError::SeveralPartners { .. }
    ));
}

#[test]
fn partners_can_change_from_step_to_step() {
    let stored = vec![
        (key("l", &[("a", "1")]), vec![(0, 10.0), (10_000, MARKER)]),
        (key("l", &[("a", "2")]), vec![(10_000, 20.0)]),
        (key("r", &[("b", "1")]), vec![(0, 1.0), (10_000, MARKER)]),
        (key("r", &[("b", "2")]), vec![(10_000, 2.0)]),
    ];
    let steps = Steps::range(0, 10_000, 10_000).unwrap();
    let Ok(Answer::Series(series)) = run("l / on () r", steps, &stored) else {
        panic!()
    };
    assert_eq!(series.len(), 1);
    assert_eq!(
        series[0].values().collect::<Vec<_>>(),
        [(0, 10.0), (1, 10.0)]
    );
}

#[test]
fn numbers_have_no_labels() {
    for (text, expected) in [
        ("1 + 2 * 3", 7.0),
        ("-2 ^ 2", -4.0),
        ("2 ^ 3 ^ 2", 512.0),
        ("-7 % 3", -1.0),
        ("1 < bool 2", 1.0),
        ("1 == bool 2", 0.0),
        ("2 >= bool 2", 1.0),
        ("2 <= bool 1", 0.0),
        ("1 != bool 2", 1.0),
        ("1 / 0", f64::INFINITY),
        ("time()", 4.5),
        ("-(time() * 2 - 1)", -8.0),
    ] {
        assert_eq!(at(text, 4_500, &[]), [(String::new(), expected)], "{text}");
    }
    let steps = Steps::range(0, 2_000, 1_000).unwrap();
    let Ok(Answer::Numbers(numbers)) = run("time() + 1", steps, &[]) else {
        panic!()
    };
    assert_eq!(numbers, [1.0, 2.0, 3.0]);
}

#[test]
fn comparisons_return_the_value_of_the_series() {
    let stored = instant(&[("x", "1", "", 3.0), ("x", "2", "", f64::NAN)]);
    for (text, expected) in [
        ("x > 2", vec![3.0]),
        ("2 < x", vec![3.0]),
        ("x > 3", vec![]),
        ("x >= 3", vec![3.0]),
        ("3 <= x", vec![3.0]),
        ("x < 3", vec![]),
        ("x == 3", vec![3.0]),
        ("x{a=\"1\"} != 3", vec![]),
        ("x > bool 2", vec![1.0, 0.0]),
        ("5 - x{a=\"1\"}", vec![2.0]),
    ] {
        let found: Vec<f64> = at(text, 0, &stored)
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        assert_eq!(found, expected, "{text}");
    }
    assert_eq!(at("x != 3", 0, &stored).len(), 1);
}

#[test]
fn long_chains_do_not_need_a_deep_stack() {
    let stored = instant(&[("x", "1", "", 1.0)]);
    let chain = |part: &str| vec![part; 400].join(" + ");
    // Threads of the server have less than this.
    let thread = std::thread::Builder::new().stack_size(512 * 1024);
    let found = move || {
        assert_eq!(
            value(&format!("x + {}", chain("1")), 0, &stored),
            Some(401.0)
        );
        assert_eq!(value(&chain("1"), 0, &stored), Some(400.0));
        let chain = vec!["x"; 400].join(" + ");
        assert_eq!(value(&chain, 0, &stored), Some(400.0));
        let nested = format!("{}x{}", "-(1 + sum(".repeat(15), "))".repeat(15));
        assert_eq!(value(&nested, 0, &stored), Some(-2.0));
    };
    thread.spawn(found).unwrap().join().unwrap();
}

#[test]
fn what_is_wanted_covers_all_steps() {
    let text = "rate(x[1m] offset 10s) / on (a) (y - sum(z offset -1s))";
    let expression = parse(text, &Limits::default()).unwrap();
    let steps = Steps::range(1_000_000, 1_090_000, 60_000).unwrap();
    let query = Query::new(&expression, steps, LOOK_BACK_MS).unwrap();
    let wanted: Vec<_> = query
        .wanted()
        .iter()
        .map(|one| (one.selector.metric().unwrap(), one.start, one.end))
        .collect();
    assert_eq!(
        wanted,
        [
            ("x", 930_001, 1_050_000),
            ("y", 700_001, 1_060_000),
            ("z", 701_001, 1_061_000),
        ]
    );
    assert_eq!(query.steps(), &steps);
}

#[test]
fn times_at_the_limit_of_what_can_be_stored() {
    let stored = vec![(
        key("x", &[]),
        vec![(i64::MIN, 1.0), (i64::MIN + 1, 2.0), (i64::MAX, 3.0)],
    )];
    assert_eq!(value("x", i64::MIN, &stored), Some(1.0));
    assert_eq!(value("x", i64::MAX, &stored), Some(3.0));
    assert_eq!(
        value("sum_over_time(x[1h])", i64::MIN + 1, &stored),
        Some(3.0)
    );
    assert_eq!(
        value("sum_over_time(x[1ms] offset 1h)", i64::MIN, &stored),
        None
    );
    assert_eq!(value("x offset 1h", i64::MIN, &stored), None);
    assert_eq!(value("x offset -1h", i64::MAX, &stored), None);
    assert_eq!(value("x offset -1m", i64::MAX, &stored), Some(3.0));
    let steps = Steps::range(i64::MIN, i64::MIN + 2 * HOUR, HOUR).unwrap();
    let Ok(Answer::Series(series)) = run("sum_over_time(x[1ms] offset 1h)", steps, &stored) else {
        panic!()
    };
    assert_eq!(series[0].values().collect::<Vec<_>>(), [(1, 1.0)]);
    assert!(value("rate(x[1h])", i64::MIN + 1, &stored).unwrap() > 0.0);
}

#[test]
fn a_window_needs_a_function() {
    let expression = parse("x[5m]", &Limits::default()).unwrap();
    let error = Query::new(&expression, Steps::at(0), LOOK_BACK_MS).unwrap_err();
    assert_eq!(error, WindowWithoutFunction);
    assert!(error.to_string().contains("last_over_time"));
}

#[test]
fn errors_say_what_is_wrong() {
    let stored = instant(&[
        ("x", "1", "p", 1.0),
        ("x", "1", "q", 2.0),
        ("a.b", "1", "p\"", 1.0),
    ]);
    for (text, expected) in [
        (
            r#"{__name__="a.b"} + on (a) x"#,
            "several series on the right of + have the same labels {a=\"1\"}. Use on(…) or ignoring(…) so that \
             each has one partner, or an aggregation",
        ),
        (
            "x - on (a) (x > 1)",
            "several series on the left of - have the same labels {a=\"1\"}. Use on(…) or ignoring(…) so that \
             each has one partner, or an aggregation",
        ),
    ] {
        assert_eq!(failure(text, &stored).to_string(), expected);
    }
    let labels = at("{b=~\"p.\"}", 0, &stored)[0].0.clone();
    assert_eq!(labels, r#"{__name__="a.b", a="1", b="p\""}"#);
    let same = instant(&[("x", "1", "", 1.0), ("y", "1", "", 2.0)]);
    let error = failure(r#"-{a="1"}"#, &same);
    let expected = r#"several series of the result have the same labels {a="1"}, because the name of the metric is dropped"#;
    assert_eq!(error.to_string(), expected);
    assert_eq!(
        EvaluationError::Data("the disk is gone").to_string(),
        "the disk is gone"
    );
    assert!(InvalidSteps::TooMany.to_string().contains("11000"));
}
