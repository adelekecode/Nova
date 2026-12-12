//! Arithmetic of the aggregate functions.

use nova_types::Point;

use crate::{Function, QueryError, merge::Piece};

/// A sum that also tracks the rounding errors of its additions (Neumaier's algorithm).
#[derive(Clone, Copy, Default)]
pub struct Sum {
    total: f64,
    correction: f64,
}

impl Sum {
    const fn of(value: f64) -> Self {
        Self {
            total: value,
            correction: 0.0,
        }
    }

    fn merge(&mut self, other: Self) {
        let total = self.total + other.total;
        let error = if self.total.abs() >= other.total.abs() {
            (self.total - total) + other.total
        } else {
            (other.total - total) + self.total
        };
        self.total = total;
        self.correction += error + other.correction;
    }

    pub fn value(self) -> f64 {
        // Once the total is infinite or NaN, the correction is meaningless.
        if self.total.is_finite() {
            self.total + self.correction
        } else {
            self.total
        }
    }
}

/// Everything needed to compute any function except a rate.
#[derive(Clone, Copy)]
pub struct Summary {
    count: u64,
    pub min: f64,
    pub max: f64,
    pub sum: Sum,
}

impl Default for Summary {
    fn default() -> Self {
        Self {
            count: 0,
            min: f64::NAN,
            max: f64::NAN,
            sum: Sum::default(),
        }
    }
}

impl Summary {
    pub const fn of_value(value: f64) -> Self {
        Self {
            count: 1,
            min: value,
            max: value,
            sum: Sum::of(value),
        }
    }

    pub fn merge(&mut self, other: &Self) -> Result<(), QueryError> {
        self.count = self
            .count
            .checked_add(other.count)
            .ok_or(QueryError::CountOverflow)?;
        self.min = smaller(self.min, other.min);
        self.max = -smaller(-self.max, -other.max);
        self.sum.merge(other.sum);
        Ok(())
    }

    /// Computes the result of a function over one or more merged summaries.
    pub fn value(&self, function: Function) -> f64 {
        let value = match function {
            Function::Min => self.min,
            Function::Max => self.max,
            // Each series adds its own rate, see `Partial::finish`.
            Function::Sum | Function::Rate => self.sum.value(),
            Function::Count => to_f64(self.count),
            Function::Avg => self.sum.value() / to_f64(self.count),
        };
        // Which NaN an operation returns depends on the platform.
        if value.is_nan() { f64::NAN } else { value }
    }
}

/// Returns the smaller number, ordering -0 before +0. NaN is returned only if both are NaN.
fn smaller(a: f64, b: f64) -> f64 {
    if a.is_nan() || (!b.is_nan() && b.total_cmp(&a).is_lt()) {
        b
    } else {
        a
    }
}

/// Rounds to the nearest representable value, which is exact up to 2^53.
#[expect(
    clippy::cast_precision_loss,
    reason = "documented in the query semantics"
)]
const fn to_f64(number: u64) -> f64 {
    number as f64
}

/// The aggregate of one series within one bucket, built from its points in ascending order.
pub enum Partial {
    Summary(Summary),
    Rate(Option<Counter>),
}

impl Partial {
    pub fn new(function: Function) -> Self {
        match function {
            Function::Rate => Self::Rate(None),
            _ => Self::Summary(Summary::default()),
        }
    }

    pub fn add(&mut self, piece: &Piece) -> Result<(), QueryError> {
        match (self, piece) {
            (Self::Summary(summary), Piece::Point(point)) => {
                summary.merge(&Summary::of_value(point.value))
            }
            (
                Self::Summary(summary),
                Piece::Statistics {
                    count, statistics, ..
                },
            ) => summary.merge(&Summary {
                count: *count,
                min: statistics.min,
                max: statistics.max,
                // A missing sum is planned only for functions that do not use it.
                sum: Sum::of(statistics.sum.unwrap_or(f64::NAN)),
            }),
            (Self::Rate(counter), Piece::Point(point)) => {
                match counter {
                    Some(counter) => counter.add(point),
                    None => *counter = Some(Counter::starting_at(point)),
                }
                Ok(())
            }
            (Self::Rate(_), Piece::Statistics { .. }) => {
                unreachable!("planning never uses statistics for a rate")
            }
        }
    }

    /// Returns what the series contributes to its group, or `None` if a rate is undefined.
    pub fn finish(self) -> Option<Summary> {
        match self {
            Self::Summary(summary) => Some(summary),
            Self::Rate(counter) => counter?.rate().map(Summary::of_value),
        }
    }
}

/// Tracks how much a counter has increased.
pub struct Counter {
    first_timestamp: i64,
    last: Point,
    increase: Sum,
}

impl Counter {
    fn starting_at(point: &Point) -> Self {
        Self {
            first_timestamp: point.timestamp,
            last: point.clone(),
            increase: Sum::default(),
        }
    }

    fn add(&mut self, point: &Point) {
        let increase = if point.value < self.last.value {
            point.value
        } else {
            point.value - self.last.value
        };
        self.increase.merge(Sum::of(increase));
        self.last = point.clone();
    }

    /// Returns the increase per second, or `None` if there was only one point.
    fn rate(&self) -> Option<f64> {
        let milliseconds = self.last.timestamp.abs_diff(self.first_timestamp);
        (milliseconds > 0).then(|| self.increase.value() / (to_f64(milliseconds) / 1000.0))
    }
}
