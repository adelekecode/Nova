//! Points stored as runs, which can be added up without unpacking them.

/// Timestamps at a regular interval: `first`, `first + step`, and so on, `len` of them. With one timestamp, `step`
/// means nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimeRun {
    pub first: i64,
    pub step: i64,
    pub len: u32,
}

impl TimeRun {
    /// Returns the last timestamp, or `None` if the run is empty or the timestamp doesn't fit.
    #[must_use]
    pub fn last(&self) -> Option<i64> {
        let more = i64::from(self.len.checked_sub(1)?);
        if more == 0 {
            return Some(self.first);
        }
        self.step.checked_mul(more)?.checked_add(self.first)
    }
}

/// A value that repeats `len` times, with the same bits each time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ValueRun {
    pub value: f64,
    pub len: u32,
}
