//! A query executor that is as simple as possible: it builds each series point by point, and
//! computes every result from complete lists of values.

use std::{collections::BTreeMap, time::Duration};

use nova_query::{Aggregation, Function, Operation, Query, SeriesResult};
use nova_types::{LabelSet, Point, STALE_MARKER, SeriesKey};

use crate::support::TestSeries;

type Points = Vec<(i64, f64)>;

pub fn run(query: &Query, series: &[TestSeries]) -> Vec<SeriesResult> {
    let mut selected: BTreeMap<SeriesKey, Points> = BTreeMap::new();
    for (key, chunks) in series {
        let mut points = BTreeMap::new();
        for chunk in chunks {
            for (&timestamp, &value) in chunk.timestamps.iter().zip(&chunk.values) {
                if query.range().contains(timestamp) {
                    points.insert(timestamp, value);
                }
            }
        }
        // These only say that the series ended.
        points.retain(|_, value| value.to_bits() != STALE_MARKER);
        selected.insert(key.clone(), points.into_iter().collect());
    }

    let results = match query.operation() {
        Operation::Points => selected,
        Operation::First(count) => selected
            .into_iter()
            .map(|(key, points)| (key, points.into_iter().take(*count).collect()))
            .collect(),
        Operation::Last(count) => selected
            .into_iter()
            .map(|(key, points)| {
                let skipped = points.len().saturating_sub(*count);
                (key, points[skipped..].to_vec())
            })
            .collect(),
        Operation::Aggregate(aggregation) => aggregate(query, aggregation, &selected),
    };
    results
        .into_iter()
        .filter(|(_, points)| !points.is_empty())
        .map(|(key, points)| SeriesResult {
            key,
            points: points
                .into_iter()
                .map(|(timestamp, value)| Point::new(timestamp, value))
                .collect(),
        })
        .collect()
}

fn aggregate(
    query: &Query,
    aggregation: &Aggregation,
    selected: &BTreeMap<SeriesKey, Points>,
) -> BTreeMap<SeriesKey, Points> {
    // The points of each series in each bucket of each group.
    let mut groups: BTreeMap<SeriesKey, BTreeMap<i64, Vec<Points>>> = BTreeMap::new();
    for (key, points) in selected {
        let mut buckets: BTreeMap<i64, Points> = BTreeMap::new();
        for &(timestamp, value) in points {
            let start = aggregation
                .bucket_width
                .map_or(query.range().start(), |width| bucket(timestamp, width));
            buckets.entry(start).or_default().push((timestamp, value));
        }
        let group = groups.entry(group(key, aggregation)).or_default();
        for (start, points) in buckets {
            group.entry(start).or_default().push(points);
        }
    }

    groups
        .into_iter()
        .map(|(key, buckets)| {
            let values = buckets.into_iter().filter_map(|(start, series)| {
                Some((start, compute(aggregation.function, &series)?))
            });
            (key, values.collect())
        })
        .collect()
}

fn bucket(timestamp: i64, width: i64) -> i64 {
    let (timestamp, width) = (i128::from(timestamp), i128::from(width));
    let mut start = timestamp / width * width;
    if start > timestamp {
        start -= width;
    }
    i64::try_from(start).unwrap_or(i64::MIN)
}

fn group(key: &SeriesKey, aggregation: &Aggregation) -> SeriesKey {
    let Some(names) = &aggregation.group_by else {
        return key.clone();
    };
    let labels = names
        .iter()
        .filter_map(|name| Some((name.as_str(), key.labels.get(name)?)));
    SeriesKey::new(key.metric.clone(), LabelSet::new(labels).unwrap())
}

fn compute(function: Function, series: &[Points]) -> Option<f64> {
    let values: Vec<f64> = series.iter().flatten().map(|&(_, value)| value).collect();
    let mut numbers = values.clone();
    numbers.retain(|value| !value.is_nan());
    numbers.sort_by(f64::total_cmp);
    let count = f64::from(u32::try_from(values.len()).unwrap());
    Some(match function {
        Function::Min => numbers.first().copied().unwrap_or(f64::NAN),
        Function::Max => numbers.last().copied().unwrap_or(f64::NAN),
        Function::Sum => sum(&values),
        Function::Count => count,
        Function::Avg => sum(&values) / count,
        Function::Rate => {
            let rates: Vec<f64> = series.iter().filter_map(|points| rate(points)).collect();
            if rates.is_empty() {
                return None;
            }
            sum(&rates)
        }
    })
}

fn sum(values: &[f64]) -> f64 {
    values.iter().fold(0.0, |total, value| total + value)
}

fn rate(points: &[(i64, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let increases: Vec<f64> = points
        .windows(2)
        .map(|pair| {
            let (before, after) = (pair[0].1, pair[1].1);
            if after < before {
                after
            } else {
                after - before
            }
        })
        .collect();
    let milliseconds = points[points.len() - 1].0.abs_diff(points[0].0);
    let seconds = Duration::from_millis(milliseconds).as_secs_f64();
    Some(sum(&increases) / seconds)
}
