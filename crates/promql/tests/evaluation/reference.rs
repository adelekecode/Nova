//! Computes a query in the simplest way: each step by itself, with all points at hand.
//!
//! It follows `docs/rfcs/0018-promql.md` rule by rule and shares no code with what it is compared with.

use std::collections::BTreeMap;

use nova_promql::{
    Aggregation, Expression, Function, Grouping, LOOK_BACK_MS, Matching, Node, Operator,
};

use crate::memory::{MARKER, StoredSeries, fits};

pub type Names = BTreeMap<String, String>;
type Vector = Vec<(Names, f64)>;

#[derive(Debug)]
pub enum Value {
    Number(f64),
    Vector(Vector),
}

/// The query fails, and this says why.
pub type Failure = &'static str;

#[expect(
    clippy::too_many_lines,
    reason = "there is one part for each kind of expression"
)]
pub fn compute(
    expression: &Expression,
    time: i64,
    stored: &[StoredSeries],
) -> Result<Value, Failure> {
    let vector = |inner: &Expression| -> Result<Vector, Failure> {
        match compute(inner, time, stored)? {
            Value::Vector(vector) => Ok(vector),
            Value::Number(_) => unreachable!("the types fit"),
        }
    };
    Ok(match &expression.node {
        Node::Number(number) => Value::Number(*number),
        Node::Call(Function::Time, _) => Value::Number(to_float(time) / 1000.0),
        Node::Selector(selector) => {
            let end = time - selector.offset_milliseconds;
            let fitting = stored.iter().filter(|(key, _)| fits(selector, key));
            let newest = fitting.filter_map(|(key, points)| {
                let in_time = |(time, _): &&(i64, f64)| end - LOOK_BACK_MS < *time && *time <= end;
                let (_, value) = points.iter().rfind(in_time)?;
                (value.to_bits() != MARKER.to_bits()).then(|| (names(key), *value))
            });
            Value::Vector(newest.collect())
        }
        Node::Call(function, arguments) => {
            let Node::Window {
                selector,
                milliseconds,
            } = &arguments.last().unwrap().node
            else {
                unreachable!("the types fit")
            };
            let quantile = match arguments.as_slice() {
                [quantile, _] => match compute(quantile, time, stored)? {
                    Value::Number(number) => number,
                    Value::Vector(_) => unreachable!("the types fit"),
                },
                _ => f64::NAN,
            };
            let end = time - selector.offset_milliseconds;
            let start = end - milliseconds;
            let mut found = Vec::new();
            for (key, points) in stored.iter().filter(|(key, _)| fits(selector, key)) {
                let points = points.iter().copied();
                let points = points.filter(|(time, value)| {
                    start < *time && *time <= end && value.to_bits() != MARKER.to_bits()
                });
                let points: Vec<_> = points.collect();
                let Some(value) = over_time(*function, quantile, &points, start, end) else {
                    continue;
                };
                let mut names = names(key);
                if *function != Function::LastOverTime {
                    drop_metric(&mut names);
                }
                found.push((names, value));
            }
            Value::Vector(unique(found)?)
        }
        Node::Negate(inner) => match compute(inner, time, stored)? {
            Value::Number(number) => Value::Number(-number),
            Value::Vector(mut vector) => {
                for (names, value) in &mut vector {
                    *value = -*value;
                    drop_metric(names);
                }
                Value::Vector(unique(vector)?)
            }
        },
        Node::Aggregate {
            aggregation,
            grouping,
            argument,
        } => {
            let mut groups: BTreeMap<Names, Vec<f64>> = BTreeMap::new();
            for (mut names, value) in vector(argument)? {
                match grouping {
                    Grouping::By(kept) => names.retain(|name, _| kept.contains(name)),
                    Grouping::Without(dropped) => {
                        drop_metric(&mut names);
                        names.retain(|name, _| !dropped.contains(name));
                    }
                }
                groups.entry(names).or_default().push(value);
            }
            let groups = groups.into_iter();
            Value::Vector(
                groups
                    .map(|(names, values)| (names, aggregate(*aggregation, &values)))
                    .collect(),
            )
        }
        Node::Binary {
            operator,
            returns_bool,
            matching,
            left,
            right,
        } => {
            let drops = !operator.is_comparison() || *returns_bool;
            let with = |vector: Vector, sides: &dyn Fn(f64) -> (f64, f64)| {
                let results = vector.into_iter().filter_map(|(mut names, value)| {
                    if drops {
                        drop_metric(&mut names);
                    }
                    Some((
                        names,
                        operate(*operator, *returns_bool, sides(value), value)?,
                    ))
                });
                unique(results.collect())
            };
            match (compute(left, time, stored)?, compute(right, time, stored)?) {
                (Value::Number(left), Value::Number(right)) => {
                    Value::Number(operate(*operator, true, (left, right), left).unwrap())
                }
                (Value::Number(left), Value::Vector(right)) => {
                    Value::Vector(with(right, &|right| (left, right))?)
                }
                (Value::Vector(left), Value::Number(right)) => {
                    Value::Vector(with(left, &|left| (left, right))?)
                }
                (Value::Vector(left), Value::Vector(right)) => {
                    Value::Vector(pairs(left, right, matching, drops, |sides| {
                        operate(*operator, *returns_bool, sides, sides.0)
                    })?)
                }
            }
        }
        Node::Window { .. } => unreachable!("only functions have windows"),
    })
}

fn pairs(
    left: Vector,
    right: Vector,
    matching: &Matching,
    drops: bool,
    operate: impl Fn((f64, f64)) -> Option<f64>,
) -> Result<Vector, Failure> {
    if left.is_empty() || right.is_empty() {
        return Ok(Vec::new());
    }
    let compared = |names: &Names| {
        let mut names = names.clone();
        match matching {
            Matching::AllLabels => drop_metric(&mut names),
            Matching::On(kept) => names.retain(|name, _| kept.contains(name)),
            Matching::Ignoring(ignored) => {
                drop_metric(&mut names);
                names.retain(|name, _| !ignored.contains(name));
            }
        }
        names
    };
    let mut partners = BTreeMap::new();
    for (names, value) in right {
        if partners.insert(compared(&names), (value, false)).is_some() {
            return Err("several on the right");
        }
    }
    let mut results = Vec::new();
    for (mut names, value) in left {
        let Some((partner, is_taken)) = partners.get_mut(&compared(&names)) else {
            continue;
        };
        if *is_taken {
            return Err("several on the left");
        }
        *is_taken = true;
        if drops {
            drop_metric(&mut names);
        }
        match matching {
            Matching::AllLabels => (),
            Matching::On(kept) => names.retain(|name, _| kept.contains(name)),
            Matching::Ignoring(ignored) => names.retain(|name, _| !ignored.contains(name)),
        }
        if let Some(value) = operate((value, *partner)) {
            results.push((names, value));
        }
    }
    unique(results)
}

fn unique(vector: Vector) -> Result<Vector, Failure> {
    let mut seen = std::collections::BTreeSet::new();
    if vector.iter().all(|(names, _)| seen.insert(names)) {
        Ok(vector)
    } else {
        Err("same labels")
    }
}

pub fn names(key: &nova_types::SeriesKey) -> Names {
    let labels = key.labels.iter();
    let mut names: Names = labels
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    names.insert("__name__".to_owned(), key.metric.as_str().to_owned());
    names
}

fn drop_metric(names: &mut Names) {
    for name in ["__name__", "__type__", "__unit__"] {
        names.remove(name);
    }
}

/// Returns the sum and what rounding lost.
fn sum(values: &[f64]) -> (f64, f64) {
    let (mut sum, mut lost) = (0.0_f64, 0.0);
    for &value in values {
        let next = sum + value;
        let (large, small) = if sum.abs() >= value.abs() {
            (sum, value)
        } else {
            (value, sum)
        };
        lost += (large - next) + small;
        sum = next;
        if sum.is_infinite() {
            lost = 0.0;
        }
    }
    (sum, lost)
}

fn aggregate(aggregation: Aggregation, values: &[f64]) -> f64 {
    let count = count(values.len());
    let numbers = values.iter().copied().filter(|value| !value.is_nan());
    match aggregation {
        Aggregation::Sum => {
            let (sum, lost) = sum(values);
            sum + lost
        }
        Aggregation::Avg => {
            let (sum, lost) = sum(values);
            sum / count + lost / count
        }
        Aggregation::Min => numbers
            .reduce(|a, b| if b < a { b } else { a })
            .unwrap_or(f64::NAN),
        Aggregation::Max => numbers
            .reduce(|a, b| if b > a { b } else { a })
            .unwrap_or(f64::NAN),
        Aggregation::Count => count,
    }
}

fn over_time(
    function: Function,
    quantile: f64,
    points: &[(i64, f64)],
    start: i64,
    end: i64,
) -> Option<f64> {
    let values: Vec<f64> = points.iter().map(|(_, value)| *value).collect();
    let (&(first_time, first), &(last_time, last)) = (points.first()?, points.last()?);
    let seconds = |milliseconds: i64| to_float(milliseconds) / 1000.0;
    Some(match function {
        Function::AvgOverTime => aggregate(Aggregation::Avg, &values),
        Function::MinOverTime => aggregate(Aggregation::Min, &values),
        Function::MaxOverTime => aggregate(Aggregation::Max, &values),
        Function::SumOverTime => aggregate(Aggregation::Sum, &values),
        Function::CountOverTime => aggregate(Aggregation::Count, &values),
        Function::LastOverTime => last,
        Function::PresentOverTime => 1.0,
        Function::StdvarOverTime | Function::StddevOverTime => {
            let mean = values.iter().sum::<f64>() / count(values.len());
            let squares = values.iter().map(|value| (value - mean) * (value - mean));
            let variance = squares.sum::<f64>() / count(values.len());
            if function == Function::StddevOverTime {
                variance.sqrt()
            } else {
                variance
            }
        }
        Function::QuantileOverTime => {
            let mut sorted: Vec<f64> = values
                .iter()
                .copied()
                .filter(|value| !value.is_nan())
                .collect();
            sorted.sort_by(f64::total_cmp);
            // NaN is below everything else.
            let mut all = vec![f64::NAN; values.len() - sorted.len()];
            all.extend(sorted);
            match quantile {
                _ if quantile.is_nan() => f64::NAN,
                _ if quantile < 0.0 => f64::NEG_INFINITY,
                _ if quantile > 1.0 => f64::INFINITY,
                _ => {
                    let rank = quantile * count(all.len() - 1);
                    let below = (0..all.len()).rfind(|&index| count(index) <= rank).unwrap();
                    let share = rank - count(below);
                    if share == 0.0 || all[below].to_bits() == all[below + 1].to_bits() {
                        all[below]
                    } else {
                        all[below] * (1.0 - share) + all[below + 1] * share
                    }
                }
            }
        }
        Function::Irate => {
            let [.., (before_time, before), _] = points else {
                return None;
            };
            let increase = if last < *before { last } else { last - before };
            increase / seconds(last_time - before_time)
        }
        Function::Rate | Function::Increase | Function::Delta => {
            if points.len() < 2 {
                return None;
            }
            let is_counter = function != Function::Delta;
            let mut increase = last - first;
            for pair in values.windows(2) {
                if is_counter && pair[1] < pair[0] {
                    increase += pair[0];
                }
            }
            let sampled = seconds(last_time - first_time);
            let average = sampled / count(points.len() - 1);
            let shorten = |distance: f64| {
                if distance >= 1.1 * average {
                    average / 2.0
                } else {
                    distance
                }
            };
            let mut to_start = shorten(seconds(first_time - start));
            let to_end = shorten(seconds(end - last_time));
            if is_counter && increase > 0.0 && first >= 0.0 {
                to_start = to_start.min(sampled * (first / increase));
            }
            let mut factor = (sampled + to_start + to_end) / sampled;
            if function == Function::Rate {
                // Prometheus divides before it multiplies, which decides the last digit.
                factor /= seconds(end - start);
            }
            increase * factor
        }
        Function::Time => unreachable!("it has no window"),
    })
}

#[expect(clippy::float_cmp, reason = "it is what the query asks for")]
fn operate(operator: Operator, returns_bool: bool, (a, b): (f64, f64), kept: f64) -> Option<f64> {
    let is_true = match operator {
        Operator::Add => return Some(a + b),
        Operator::Subtract => return Some(a - b),
        Operator::Multiply => return Some(a * b),
        Operator::Divide => return Some(a / b),
        Operator::Remainder => return Some(a % b),
        Operator::Power => return Some(a.powf(b)),
        Operator::Equal => a == b,
        Operator::NotEqual => a != b,
        Operator::Greater => a > b,
        Operator::Less => a < b,
        Operator::GreaterOrEqual => a >= b,
        Operator::LessOrEqual => a <= b,
    };
    match (returns_bool, is_true) {
        (true, true) => Some(1.0),
        (true, false) => Some(0.0),
        (false, true) => Some(kept),
        (false, false) => None,
    }
}

#[expect(clippy::cast_precision_loss, reason = "tests use small numbers")]
fn count(count: usize) -> f64 {
    count as f64
}

#[expect(clippy::cast_precision_loss, reason = "tests use small numbers")]
fn to_float(number: i64) -> f64 {
    number as f64
}
