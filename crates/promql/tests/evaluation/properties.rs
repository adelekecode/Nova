//! Random queries on random data, compared with the slow calculation.

use std::collections::{BTreeMap, BTreeSet};

use nova_promql::{Answer, EvaluationError, Limits, Steps, parse};
use proptest::{collection::vec, prelude::*, sample::select};

use crate::{
    memory::{Allowed, MARKER, StoredSeries, key, run_with},
    reference::{Names, Value, compute},
};

/// Points are up to this many seconds after the start.
const SECONDS: i64 = 120;

fn value() -> impl Strategy<Value = f64> {
    prop_oneof![
        30 => (-20_i32..60).prop_map(|quarters| f64::from(quarters) / 4.0),
        3 => Just(MARKER),
        1 => select(vec![f64::NAN, f64::INFINITY, -0.0]),
    ]
}

fn points() -> impl Strategy<Value = Vec<(i64, f64)>> {
    vec((0..SECONDS, 0..2_i64, value()), 0..40).prop_map(|points| {
        // Some points are exactly on a second, as edges of windows are, and others are just beside it.
        let points = points
            .into_iter()
            .map(|(time, beside, value)| (time * 1000 + beside, value));
        points.collect::<BTreeMap<_, _>>().into_iter().collect()
    })
}

fn stored() -> impl Strategy<Value = Vec<StoredSeries>> {
    let name = select(vec!["x", "y"]);
    let label = || select(vec!["", "1", "2"]);
    let kind = select(vec!["", "", "", "gauge"]);
    vec((name, label(), label(), kind, points()), 0..9).prop_map(|series| {
        let mut names = BTreeSet::new();
        let series = series.into_iter().map(|(name, a, b, kind, points)| {
            let labels = [("a", a), ("b", b), ("__type__", kind)];
            let labels: Vec<_> = labels
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .collect();
            (key(name, &labels), points)
        });
        series
            .filter(|(key, _)| names.insert(key.clone()))
            .collect()
    })
}

fn selector() -> impl Strategy<Value = String> {
    let offset = select(vec!["", "", "", " offset 10s", " offset -7s"]);
    let series = select(vec![
        "x",
        "y",
        "x",
        "y",
        r#"x{a="1"}"#,
        r#"y{b!="1"}"#,
        r#"x{a=""}"#,
        r#"x{b=~".+"}"#,
        r#"{__name__=~"x|y"}"#,
        r#"{__name__=~".", a!~"1|2"}"#,
        r#"{a="1"}"#,
    ]);
    (series, offset).prop_map(|(series, offset)| format!("{series}{offset}"))
}

fn labels() -> impl Strategy<Value = &'static str> {
    select(vec!["", "a", "b", "a, b", "__name__", "a, __type__", "c"])
}

fn arithmetic() -> impl Strategy<Value = &'static str> {
    select(vec![
        "+", "-", "*", "/", "%", "==", "!=", ">", "<", ">=", "<=",
    ])
}

fn with_bool(operator: &str, returns_bool: bool) -> String {
    let is_comparison = operator.contains(['=', '<', '>']);
    format!(
        "{operator}{}",
        if is_comparison && returns_bool {
            " bool"
        } else {
            ""
        }
    )
}

fn number() -> impl Strategy<Value = String> {
    select(vec![
        "1",
        "2.5",
        "-3",
        "0",
        "time()",
        "time() % 7",
        "(1 + time() / 60)",
        "-(2 ^ 2)",
        "(3 > bool time())",
    ])
    .prop_map(str::to_owned)
}

/// A query that results in series. Functions whose result is rounded in another way by the slow calculation are
/// not among them, because a comparison could turn a tiny difference into a large one.
fn query() -> impl Strategy<Value = String> {
    let window = select(vec!["1s", "5s", "30s", "90s", "1001ms"]);
    let function = select(vec![
        "rate",
        "increase",
        "irate",
        "delta",
        "avg_over_time",
        "min_over_time",
        "max_over_time",
        "sum_over_time",
        "count_over_time",
        "last_over_time",
        "present_over_time",
    ]);
    let over_time = (function, selector(), window).prop_map(|(function, selector, window)| {
        let (series, offset) = selector
            .split_once(" offset")
            .map_or((&*selector, ""), |(series, _)| {
                (series, &selector[series.len()..])
            });
        format!("{function}({series}[{window}]{offset})")
    });
    let leaf = prop_oneof![selector(), over_time];
    leaf.prop_recursive(4, 12, 2, |inner| {
        let grouping = select(vec!["by", "without"]);
        let aggregation = select(vec!["sum", "avg", "min", "max", "count"]);
        let matching = select(vec!["on", "ignoring", ""]);
        prop_oneof![
            inner.clone().prop_map(|inner| format!("-({inner})")),
            (aggregation, grouping, labels(), inner.clone()).prop_map(
                |(aggregation, grouping, labels, inner)| format!(
                    "{aggregation} {grouping} ({labels}) ({inner})"
                )
            ),
            (inner.clone(), arithmetic(), any::<bool>(), number()).prop_map(
                |(inner, operator, returns_bool, number)| {
                    format!("({inner}) {} {number}", with_bool(operator, returns_bool))
                }
            ),
            (number(), arithmetic(), any::<bool>(), inner.clone()).prop_map(
                |(number, operator, returns_bool, inner)| {
                    format!("{number} {} ({inner})", with_bool(operator, returns_bool))
                }
            ),
            (
                inner.clone(),
                arithmetic(),
                any::<bool>(),
                matching,
                labels(),
                inner
            )
                .prop_map(|(left, operator, returns_bool, matching, labels, right)| {
                    let matching = if matching.is_empty() {
                        String::new()
                    } else {
                        format!("{matching} ({labels})")
                    };
                    format!(
                        "({left}) {} {matching} ({right})",
                        with_bool(operator, returns_bool)
                    )
                }),
        ]
    })
}

fn steps() -> impl Strategy<Value = Steps> {
    let range = (-10..SECONDS, 0..SECONDS, 1..20_i64, 0..2_i64);
    prop_oneof![
        3 => range.prop_map(|(start, length, step, beside)| {
            Steps::range(start * 1000 + beside, (start + length) * 1000 + beside, step * 1000).unwrap()
        }),
        1 => (-10..SECONDS).prop_map(|time| Steps::at(time * 1000)),
    ]
}

#[expect(
    clippy::float_cmp,
    reason = "infinite values are only close to themselves"
)]
fn is_close(a: f64, b: f64) -> bool {
    a == b || a.is_nan() && b.is_nan() || (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}

fn compare(
    text: &str,
    steps: Steps,
    stored: &[StoredSeries],
    skips: bool,
) -> Result<(), TestCaseError> {
    let expression = parse(text, &Limits::default()).unwrap();
    let mut expected: BTreeMap<Names, BTreeMap<usize, f64>> = BTreeMap::new();
    let mut failures = BTreeSet::new();
    for (step, time) in steps.times().enumerate() {
        match compute(&expression, time, stored) {
            Ok(Value::Vector(vector)) => {
                for (names, value) in vector {
                    prop_assert!(
                        expected
                            .entry(names)
                            .or_default()
                            .insert(step, value)
                            .is_none()
                    );
                }
            }
            Ok(Value::Number(_)) => unreachable!("it results in series"),
            Err(failure) => {
                failures.insert(failure);
            }
        }
    }

    let (found, _) = run_with(text, steps, stored, skips, Allowed::EVERYTHING);
    let found = match found {
        Ok(Answer::Series(series)) => series,
        Ok(Answer::Numbers(_)) => unreachable!("it results in series"),
        Err(error) => {
            prop_assert!(!failures.is_empty(), "{text} failed: {error}");
            prop_assert!(!matches!(error, EvaluationError::Data(_)));
            return Ok(());
        }
    };
    prop_assert!(failures.is_empty(), "{text} should fail: {failures:?}");
    prop_assert_eq!(found.len(), expected.len(), "{}", text);
    for (found, (names, values)) in found.iter().zip(&expected) {
        let labels = found.labels.iter();
        prop_assert!(
            labels.eq(names
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())))
        );
        let found: Vec<_> = found.values().collect();
        let is_same = found.len() == values.len()
            && found
                .iter()
                .zip(values)
                .all(|(found, (step, value))| found.0 == *step && is_close(found.1, *value));
        prop_assert!(is_same, "{text}: {found:?} isn't {values:?}");
    }
    Ok(())
}

/// The number of random cases: all in the scheduled checks, with `NOVA_LONG_TESTS` set, and an eighth otherwise.
fn cases(all: u32) -> u32 {
    if std::env::var_os("NOVA_LONG_TESTS").is_some() {
        all
    } else {
        all / 8
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases(4_000)))]

    #[test]
    fn answers_are_those_of_the_slow_calculation(
        text in query(), steps in steps(), stored in stored(), skips in any::<bool>(),
    ) {
        compare(&text, steps, &stored, skips)?;
    }

    #[test]
    fn spreads_are_those_of_the_slow_calculation(
        function in select(vec!["stddev_over_time(", "stdvar_over_time(", "quantile_over_time(0.3, ", "quantile_over_time(time() / 100, "]),
        window in select(vec!["5s", "30s", "90s"]), steps in steps(), stored in stored(),
    ) {
        // Squares of differences lose digits, so only values without special ones are close enough.
        let mut stored = stored;
        for (_, points) in &mut stored {
            points.retain(|(_, value)| value.is_finite());
        }
        compare(&format!("{function}x[{window}])"), steps, &stored, true)?;
    }
}

/// A remainder makes a difference in the last digit of a rate much larger, so the slow calculation has to round rates as
/// Nova and Prometheus do.
#[test]
fn a_remainder_of_a_rate_can_depend_on_its_last_digit() {
    let points = vec![
        (12_000, 3.25),
        (15_000, 4.25),
        (15_001, -0.75),
        (26_000, -1.75),
    ];
    let steps = Steps::range(0, 35_000, 7_000).unwrap();
    compare(
        "-(1 % (rate(y[30s])))",
        steps,
        &[(key("y", &[]), points)],
        false,
    )
    .unwrap();
}
