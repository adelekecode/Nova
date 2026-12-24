//! Arithmetic of the aggregate functions.

use nova_types::{Bounds, Point, Sum};

use crate::{Function, QueryError, Statistics, runs::Segment};

/// Everything needed to compute any function except a rate.
#[derive(Clone, Copy)]
pub struct Summary {
    pub count: u64,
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

    /// Adds values in their order. Only what `needs` asks for is correct afterwards, besides the count.
    fn add_values(&mut self, needs: Needs, values: &[f64]) -> Result<(), QueryError> {
        let count = self.count.checked_add(values.len() as u64);
        self.count = count.ok_or(QueryError::CountOverflow)?;
        if needs.bounds
            && let Some((min, max)) = Bounds::of(values).range
        {
            self.min = smaller(self.min, min);
            self.max = -smaller(-self.max, -max);
        }
        if needs.sum {
            self.sum.extend(values.iter().copied());
        }
        Ok(())
    }

    /// Adds a value that repeats, with the result of adding it that many times. Only what `needs` asks for is correct
    /// afterwards, besides the count.
    fn add_repeated(&mut self, needs: Needs, value: f64, times: u64) -> Result<(), QueryError> {
        self.count = self
            .count
            .checked_add(times)
            .ok_or(QueryError::CountOverflow)?;
        if needs.bounds && !value.is_nan() {
            self.min = smaller(self.min, value);
            self.max = -smaller(-self.max, -value);
        }
        if needs.sum {
            self.sum.add_repeated(value, times);
        }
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

/// Which parts of a [`Summary`] are kept as points are added. The count always is.
#[derive(Clone, Copy)]
pub struct Needs {
    /// The smallest and largest values.
    pub bounds: bool,
    pub sum: bool,
}

impl Needs {
    /// Everything, for summaries that are kept and combined later with any function.
    pub const ALL: Self = Self {
        bounds: true,
        sum: true,
    };

    /// Only what a function uses.
    pub const fn of(function: Function) -> Self {
        match function {
            Function::Min | Function::Max => Self {
                bounds: true,
                sum: false,
            },
            Function::Sum | Function::Avg | Function::Rate => Self {
                bounds: false,
                sum: true,
            },
            Function::Count => Self {
                bounds: false,
                sum: false,
            },
        }
    }
}

/// The aggregate of one series within one bucket, built from its points in ascending order.
pub enum Partial {
    Summary(Needs, Summary),
    Rate(Option<Counter>),
}

impl Partial {
    pub fn new(function: Function, needs: Needs) -> Self {
        match function {
            Function::Rate => Self::Rate(None),
            _ => Self::Summary(needs, Summary::default()),
        }
    }

    /// Adds points that follow those before.
    pub fn add_points(&mut self, timestamps: &[i64], values: &[f64]) -> Result<(), QueryError> {
        match self {
            Self::Summary(needs, summary) => summary.add_values(*needs, values),
            Self::Rate(counter) => {
                for (timestamp, value) in timestamps.iter().zip(values) {
                    let point = Point::new(*timestamp, *value);
                    match counter {
                        Some(counter) => counter.add(&point),
                        None => *counter = Some(Counter::starting_at(&point)),
                    }
                }
                Ok(())
            }
        }
    }

    /// Adds points that share a value, at a regular interval, and follow those before, with the result of adding them
    /// one after the other.
    pub fn add_segment(&mut self, segment: &Segment) -> Result<(), QueryError> {
        match self {
            Self::Summary(needs, summary) => {
                summary.add_repeated(*needs, segment.value, segment.len)
            }
            Self::Rate(counter) => {
                let point = Point::new(segment.first, segment.value);
                let counter = match counter {
                    Some(counter) => {
                        counter.add(&point);
                        counter
                    }
                    None => counter.insert(Counter::starting_at(&point)),
                };
                if segment.len > 1 {
                    counter.add_repeated(segment.last(), segment.value, segment.len - 1);
                }
                Ok(())
            }
        }
    }

    /// Adds a whole chunk that follows the points before.
    pub fn add_statistics(
        &mut self,
        count: u64,
        statistics: &Statistics,
    ) -> Result<(), QueryError> {
        let Self::Summary(_, summary) = self else {
            unreachable!("planning never uses statistics for a rate")
        };
        summary.merge(&Summary {
            // The planning makes sure that this is known.
            count: count.saturating_sub(statistics.ends.unwrap_or(0)),
            min: statistics.min,
            max: statistics.max,
            // A missing sum is planned only for functions that do not use it.
            sum: Sum::of(statistics.sum.unwrap_or(f64::NAN)),
        })
    }

    /// Returns what the series contributes to its group, or `None` if a rate is undefined.
    pub fn finish(self) -> Option<Summary> {
        match self {
            Self::Summary(_, summary) => Some(summary),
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

    /// Adds points with the value of the last one, the last of them at `timestamp`.
    fn add_repeated(&mut self, timestamp: i64, value: f64, times: u64) {
        debug_assert_eq!(value.to_bits(), self.last.value.to_bits());
        // What `add` adds for each, since the value doesn't decrease.
        let increase = value - self.last.value;
        self.increase.add_repeated(increase, times);
        self.last = Point::new(timestamp, value);
    }

    /// Returns the increase per second, or `None` if there was only one point.
    fn rate(&self) -> Option<f64> {
        let milliseconds = self.last.timestamp.abs_diff(self.first_timestamp);
        (milliseconds > 0).then(|| self.increase.value() / (to_f64(milliseconds) / 1000.0))
    }
}
