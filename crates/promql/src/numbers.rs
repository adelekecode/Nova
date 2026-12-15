//! Calculations with numbers that don't know where they come from.
//!
//! The order of the single steps is that of Prometheus, because it decides how results are rounded.

use nova_types::Point;

use crate::{Aggregation, Function, Operator};

/// Adds a value to a sum, and what rounding lost of it to a correction. This is the method of Kahan with the
/// improvement of Neumaier.
fn add(value: f64, sum: f64, correction: f64) -> (f64, f64) {
    let total = sum + value;
    let correction = if total.is_infinite() {
        0.0
    } else if sum.abs() >= value.abs() {
        correction + ((sum - total) + value)
    } else {
        correction + ((value - total) + sum)
    };
    (total, correction)
}

/// What an aggregation has seen so far.
#[derive(Clone, Copy, Debug, Default)]
pub struct Total {
    value: f64,
    correction: f64,
    count: u32,
    /// Whether `value` is already the average, because the sum was too large for a number.
    is_average: bool,
}

impl Total {
    pub fn add(&mut self, aggregation: Aggregation, value: f64) {
        // Points and series are limited to far less than this.
        self.count = self.count.saturating_add(1);
        if self.count == 1 {
            self.value = value;
            return;
        }
        match aggregation {
            Aggregation::Sum => {
                (self.value, self.correction) = add(value, self.value, self.correction);
            }
            Aggregation::Avg => self.add_to_average(value),
            Aggregation::Min => {
                if value < self.value || self.value.is_nan() {
                    self.value = value;
                }
            }
            Aggregation::Max => {
                if value > self.value || self.value.is_nan() {
                    self.value = value;
                }
            }
            Aggregation::Count => (),
        }
    }

    fn add_to_average(&mut self, value: f64) {
        let count = f64::from(self.count);
        if !self.is_average {
            let (sum, correction) = add(value, self.value, self.correction);
            if !sum.is_infinite() {
                (self.value, self.correction) = (sum, correction);
                return;
            }
            self.is_average = true;
            self.value /= count - 1.0;
            self.correction /= count - 1.0;
        }
        let share = (count - 1.0) / count;
        let (average, correction) = (share * self.value, share * self.correction);
        (self.value, self.correction) = add(value / count, average, correction);
    }

    /// The result, or nothing if no value was added.
    pub fn result(&self, aggregation: Aggregation) -> Option<f64> {
        let count = f64::from(self.count);
        (self.count > 0).then(|| match aggregation {
            Aggregation::Avg if !self.is_average => self.value / count + self.correction / count,
            Aggregation::Sum | Aggregation::Avg => self.value + self.correction,
            Aggregation::Min | Aggregation::Max => self.value,
            Aggregation::Count => count,
        })
    }
}

/// The points of a series in the time before a step.
#[derive(Clone, Copy, Debug)]
pub struct Window<'a> {
    /// There is at least one, and none is a stale marker.
    pub points: &'a [Point],
    /// The time of the step in milliseconds, moved by the offset. It can be beyond what a point can have.
    pub end: i128,
    /// Its length. A point exactly at the start isn't in it.
    pub milliseconds: i64,
}

impl Window<'_> {
    /// Computes a function, which can be one that needs more points than there are. `quantile` is only for
    /// [`Function::QuantileOverTime`].
    pub fn compute(&self, function: Function, quantile: f64) -> Option<f64> {
        let points = self.points;
        Some(match function {
            Function::Rate => self.extrapolate(true, seconds(i128::from(self.milliseconds)))?,
            Function::Increase => self.extrapolate(true, 1.0)?,
            Function::Delta => self.extrapolate(false, 1.0)?,
            Function::Irate => rate_of_last_two(points)?,
            Function::AvgOverTime => total(Aggregation::Avg, points)?,
            Function::MinOverTime => total(Aggregation::Min, points)?,
            Function::MaxOverTime => total(Aggregation::Max, points)?,
            Function::SumOverTime => total(Aggregation::Sum, points)?,
            Function::CountOverTime => total(Aggregation::Count, points)?,
            Function::LastOverTime => points.last()?.value,
            Function::PresentOverTime => 1.0,
            Function::StddevOverTime => variance(points).sqrt(),
            Function::StdvarOverTime => variance(points),
            Function::QuantileOverTime => {
                quantile_of(quantile, points.iter().map(|point| point.value).collect())
            }
            Function::Time => unreachable!("it has no window"),
        })
    }

    /// The difference between the last and the first point, extended to the edges of the window if they are near, and
    /// divided by a number. The last digit depends on dividing before the multiplication.
    fn extrapolate(&self, is_counter: bool, divisor: f64) -> Option<f64> {
        let (first, last) = (self.points.first()?, self.points.last()?);
        let between = self.points.len() - 1;
        if between == 0 {
            return None;
        }
        let mut difference = last.value - first.value;
        if is_counter {
            for pair in self.points.windows(2) {
                if pair[1].value < pair[0].value {
                    // The counter started again from zero.
                    difference += pair[0].value;
                }
            }
        }

        let (first_time, last_time) = (i128::from(first.timestamp), i128::from(last.timestamp));
        let start = self.end - i128::from(self.milliseconds);
        let mut to_start = seconds(first_time - start);
        let mut to_end = seconds(self.end - last_time);
        let sampled = seconds(last_time - first_time);
        let average = sampled / to_float(between);
        // Beyond this, the series probably started or ended within the window.
        let is_far = |distance: f64| distance >= average * 1.1;
        if is_far(to_start) {
            to_start = average / 2.0;
        }
        if is_counter && difference > 0.0 && first.value >= 0.0 {
            // A counter is never below zero, so it can't have started before it was zero.
            let to_zero = sampled * (first.value / difference);
            if to_zero < to_start {
                to_start = to_zero;
            }
        }
        if is_far(to_end) {
            to_end = average / 2.0;
        }
        Some(difference * ((sampled + to_start + to_end) / sampled / divisor))
    }
}

fn total(aggregation: Aggregation, points: &[Point]) -> Option<f64> {
    let mut total = Total::default();
    for point in points {
        total.add(aggregation, point.value);
    }
    total.result(aggregation)
}

fn rate_of_last_two(points: &[Point]) -> Option<f64> {
    let [.., before, last] = points else {
        return None;
    };
    let increase = if last.value < before.value {
        last.value
    } else {
        last.value - before.value
    };
    let distance = i128::from(last.timestamp) - i128::from(before.timestamp);
    Some(increase / seconds(distance))
}

/// The variance of all values, as if they were everything there is.
fn variance(points: &[Point]) -> f64 {
    let (mut count, mut mean, mut mean_correction) = (0.0, 0.0, 0.0);
    let (mut squares, mut squares_correction) = (0.0, 0.0);
    for point in points {
        count += 1.0;
        let difference = point.value - (mean + mean_correction);
        (mean, mean_correction) = add(difference / count, mean, mean_correction);
        let square = difference * (point.value - (mean + mean_correction));
        (squares, squares_correction) = add(square, squares, squares_correction);
    }
    (squares + squares_correction) / count
}

/// The value that a share of all values is at most, between the two nearest if there is none exactly.
fn quantile_of(quantile: f64, mut values: Vec<f64>) -> f64 {
    if quantile.is_nan() || values.is_empty() {
        return f64::NAN;
    }
    if quantile < 0.0 {
        return f64::NEG_INFINITY;
    }
    if quantile > 1.0 {
        return f64::INFINITY;
    }
    // NaN comes before all others.
    values.sort_unstable_by(|a, b| {
        let by_value = a.partial_cmp(b);
        by_value.unwrap_or_else(|| b.is_nan().cmp(&a.is_nan()))
    });
    let rank = quantile * to_float(values.len() - 1);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "it is between 0 and the number of values"
    )]
    let lower = rank.floor() as usize;
    let weight = rank - rank.floor();
    let upper = (lower + 1).min(values.len() - 1);
    let (lower, upper) = (values[lower], values[upper]);
    if weight == 0.0 || lower.to_bits() == upper.to_bits() {
        return lower;
    }
    lower * (1.0 - weight) + upper * weight
}

/// Combines the values on both sides of an operator. Nothing is the result of a comparison that isn't true,
/// and `kept` of one that is, unless it returns 0 or 1.
pub fn operate(
    operator: Operator,
    returns_bool: bool,
    (left, right): (f64, f64),
    kept: f64,
) -> Option<f64> {
    #[expect(clippy::float_cmp, reason = "it is what the query asks for")]
    let is_true = match operator {
        Operator::Add => return Some(left + right),
        Operator::Subtract => return Some(left - right),
        Operator::Multiply => return Some(left * right),
        Operator::Divide => return Some(left / right),
        Operator::Remainder => return Some(left % right),
        Operator::Power => return Some(left.powf(right)),
        Operator::Equal => left == right,
        Operator::NotEqual => left != right,
        Operator::Greater => left > right,
        Operator::Less => left < right,
        Operator::GreaterOrEqual => left >= right,
        Operator::LessOrEqual => left <= right,
    };
    if returns_bool {
        Some(f64::from(u8::from(is_true)))
    } else {
        is_true.then_some(kept)
    }
}

/// Turns milliseconds into seconds.
#[expect(
    clippy::cast_precision_loss,
    reason = "times and distances are far below 2^53 milliseconds"
)]
pub fn seconds(milliseconds: i128) -> f64 {
    milliseconds as f64 / 1000.0
}

#[expect(clippy::cast_precision_loss, reason = "counts are far below 2^53")]
const fn to_float(count: usize) -> f64 {
    count as f64
}
