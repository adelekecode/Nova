//! What a query may use.

use nova_promql::{Answer, EvaluationError, Steps};

use crate::memory::{Allowed, StoredSeries, key, run_with};

/// 100 series with a point every second for ten minutes.
fn stored() -> Vec<StoredSeries> {
    let points: Vec<(i64, f64)> = (0..600_i32)
        .map(|time| (i64::from(time) * 1000, f64::from(time)))
        .collect();
    let series = (0..100).map(|host| {
        let host = format!("{host:03}");
        (
            key("x", &[("host", &host), ("rack", &host[2..])]),
            points.clone(),
        )
    });
    series.collect()
}

const QUERIES: &[&str] = &[
    "x",
    "-x",
    "sum by (rack) (rate(x[1m]))",
    "avg(x) / on () count(x)",
    "x / x > 0.5",
    "quantile_over_time(0.9, x[30s])",
    "1 + 2 * time()",
    "sum by (__name__) (x) + on (__name__) sum by (__name__) (x)",
    r#"-{__name__=~"x|y"}"#,
];

fn steps() -> Steps {
    Steps::range(0, 600_000, 10_000).unwrap()
}

#[test]
fn memory_is_asked_for_before_it_is_used() {
    let stored = stored();
    for text in QUERIES {
        let allowed = Allowed::EVERYTHING;
        let (found, peak) = run_with(text, steps(), &stored, true, allowed);
        found.unwrap();
        let enough = Allowed {
            memory: peak,
            ..allowed
        };
        run_with(text, steps(), &stored, true, enough).0.unwrap();
        for share in [0, peak / 4, peak / 2, peak - 1] {
            let less = Allowed {
                memory: share,
                ..allowed
            };
            let (found, _) = run_with(text, steps(), &stored, true, less);
            assert!(
                matches!(found, Err(EvaluationError::Data("memory"))),
                "{text}"
            );
        }
    }
}

#[test]
fn memory_does_not_grow_with_the_series_of_an_aggregation() {
    let stored = stored();
    let peak = |count: usize| {
        let (found, peak) = run_with(
            "sum(rate(x[1m]))",
            steps(),
            &stored[..count],
            true,
            Allowed::EVERYTHING,
        );
        found.unwrap();
        peak
    };
    assert_eq!(peak(1), peak(100));
    // One row for the series, one for the group, the totals, and a window.
    assert!(
        peak(100) < 61 * (8 + 8 + 24) + 2 * 64 * 16 + 1_000,
        "{}",
        peak(100)
    );
}

#[test]
fn long_queries_can_be_stopped() {
    let stored = stored();
    for text in QUERIES {
        for work in [0, 50, 1_000] {
            let allowed = Allowed {
                work,
                ..Allowed::EVERYTHING
            };
            let (found, _) = run_with(text, steps(), &stored, true, allowed);
            if work == 0 || !text.contains("time") {
                assert!(
                    matches!(found, Err(EvaluationError::Data("time"))),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn the_answer_has_a_limit() {
    let stored = stored();
    for (text, values) in [
        ("x", 6_100),
        ("sum(x)", 61),
        ("time()", 61),
        ("x > 300", 3_000),
    ] {
        let allowed = |answer| Allowed {
            answer,
            ..Allowed::EVERYTHING
        };
        let (found, _) = run_with(text, steps(), &stored, true, allowed(values));
        match found.unwrap() {
            Answer::Numbers(numbers) => assert_eq!(numbers.len() as u64, values),
            Answer::Series(series) => {
                let count: usize = series.iter().map(|series| series.values().count()).sum();
                assert_eq!(count as u64, values, "{text}");
            }
        }
        let (found, _) = run_with(text, steps(), &stored, true, allowed(values - 1));
        assert!(
            matches!(found, Err(EvaluationError::Data("answer"))),
            "{text}"
        );
    }
}
