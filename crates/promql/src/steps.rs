use std::{error::Error, fmt};

/// The most steps between the start and the end of a query, as in Prometheus.
pub const MAX_STEPS: u64 = 11_000;

/// The times at which a query is computed, in milliseconds since 1970.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steps {
    start: i64,
    milliseconds: i64,
    count: usize,
}

/// Why a query can't be computed at some times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidSteps {
    /// The end is before the start.
    Range,
    /// A step is shorter than one millisecond.
    Length,
    /// There are more than [`MAX_STEPS`] between the start and the end.
    TooMany,
}

impl Steps {
    /// A single time.
    #[must_use]
    pub const fn at(time: i64) -> Self {
        Self {
            start: time,
            milliseconds: 1,
            count: 1,
        }
    }

    /// The time `start`, and from there one every `milliseconds`, up to and including `end`.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no such time, or there are too many.
    pub fn range(start: i64, end: i64, milliseconds: i64) -> Result<Self, InvalidSteps> {
        if end < start {
            return Err(InvalidSteps::Range);
        }
        if milliseconds < 1 {
            return Err(InvalidSteps::Length);
        }
        let between = end.abs_diff(start) / milliseconds.unsigned_abs();
        if between > MAX_STEPS {
            return Err(InvalidSteps::TooMany);
        }
        #[expect(clippy::cast_possible_truncation, reason = "at most MAX_STEPS")]
        let between = between as usize;
        Ok(Self {
            start,
            milliseconds,
            count: between + 1,
        })
    }

    /// How many there are, which is at least one.
    #[expect(clippy::len_without_is_empty, reason = "it is never empty")]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// The first time.
    #[must_use]
    pub const fn first(&self) -> i64 {
        self.start
    }

    /// The last time, which can be before the end that was asked for.
    #[must_use]
    pub fn last(&self) -> i64 {
        self.time(self.count - 1)
    }

    /// The time of a step, counted from 0.
    ///
    /// # Panics
    ///
    /// If there is no such step.
    #[must_use]
    pub fn time(&self, step: usize) -> i64 {
        assert!(step < self.count, "there is no such step");
        #[expect(clippy::cast_possible_wrap, reason = "there are few steps")]
        let step = step as i64;
        // None is later than the end, so the result always fits, even if the product alone doesn't.
        self.start
            .wrapping_add(step.wrapping_mul(self.milliseconds))
    }

    /// All times in order.
    #[must_use]
    pub fn times(&self) -> impl ExactSizeIterator<Item = i64> {
        let steps = *self;
        (0..self.count).map(move |step| steps.time(step))
    }
}

impl fmt::Display for InvalidSteps {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range => formatter.write_str("the end is before the start"),
            Self::Length => formatter.write_str("a step must be at least one millisecond long"),
            Self::TooMany => write!(
                formatter,
                "there are more than {MAX_STEPS} steps between the start and the end, so use longer ones"
            ),
        }
    }
}

impl Error for InvalidSteps {}
