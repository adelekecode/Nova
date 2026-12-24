//! Counters, gauges, and histograms that many threads can update at once, and the text format in which
//! monitoring systems read them.
//!
//! Updates are single atomic operations without locks, so they can be used on every command.

mod exposition;

use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};

pub use exposition::{Exposition, Labels};

/// A number that only grows.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    /// Adds one.
    pub fn increment(&self) {
        self.add(1);
    }

    /// Adds a number.
    pub fn add(&self, number: u64) {
        self.0.fetch_add(number, Relaxed);
    }

    /// Returns the sum of everything that was added.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// The number of things that exist at the moment.
#[derive(Debug, Default)]
pub struct Gauge(AtomicU64);

impl Gauge {
    /// Counts something until the returned guard is dropped.
    pub fn enter(&self) -> Entered<'_> {
        self.raise(1);
        Entered { gauge: self }
    }

    /// Counts more, for something that knows itself how much it is. It must call [`Gauge::lower`] with the same number.
    pub fn raise(&self, count: u64) {
        self.0.fetch_add(count, Relaxed);
    }

    /// Counts less again, by what was counted before.
    pub fn lower(&self, count: u64) {
        self.0.fetch_sub(count, Relaxed);
    }

    /// Returns the current number.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// Something that a [`Gauge`] counts.
#[derive(Debug)]
#[must_use = "dropping it ends the count"]
pub struct Entered<'a> {
    gauge: &'a Gauge,
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.gauge.lower(1);
    }
}

/// Total time spent on something.
#[derive(Debug, Default)]
pub struct Stopwatch(Counter);

impl Stopwatch {
    /// Adds some time.
    pub fn add(&self, duration: Duration) {
        self.0.add(nanoseconds(duration));
    }

    /// Returns the sum of all times.
    #[must_use]
    pub fn total(&self) -> Duration {
        Duration::from_nanos(self.0.get())
    }
}

/// How often values of different sizes occurred.
///
/// Values are counted in buckets with fixed bounds, so that percentiles can be estimated without
/// keeping the values.
#[derive(Debug)]
pub struct Histogram<const BUCKETS: usize> {
    /// The largest value in each bucket. A value beyond the last is only in the total.
    bounds: &'static [u64; BUCKETS],
    buckets: [AtomicU64; BUCKETS],
    beyond: AtomicU64,
    sum: AtomicU64,
    /// How many of the stored unit make up one of the unit that is shown.
    scale: f64,
}

/// A histogram of durations from 100 microseconds to a minute.
#[derive(Debug)]
pub struct Durations(Histogram<18>);

/// A histogram of numbers from 1 to 1,000.
#[derive(Debug)]
pub struct Sizes(Histogram<10>);

const NANOSECONDS_PER_SECOND: f64 = 1e9;
const MICROSECOND: u64 = 1_000;
const MILLISECOND: u64 = 1_000 * MICROSECOND;
const SECOND: u64 = 1_000 * MILLISECOND;
const DURATIONS: [u64; 18] = [
    100 * MICROSECOND,
    250 * MICROSECOND,
    500 * MICROSECOND,
    MILLISECOND,
    2_500 * MICROSECOND,
    5 * MILLISECOND,
    10 * MILLISECOND,
    25 * MILLISECOND,
    50 * MILLISECOND,
    100 * MILLISECOND,
    250 * MILLISECOND,
    500 * MILLISECOND,
    SECOND,
    2_500 * MILLISECOND,
    5 * SECOND,
    10 * SECOND,
    30 * SECOND,
    60 * SECOND,
];
const SIZES: [u64; 10] = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1_000];

impl Default for Durations {
    fn default() -> Self {
        Self(Histogram::new(&DURATIONS, NANOSECONDS_PER_SECOND))
    }
}

impl Durations {
    /// Counts a duration.
    pub fn record(&self, duration: Duration) {
        self.0.record(nanoseconds(duration));
    }

    /// Returns how many durations were counted.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.0.count()
    }
}

impl Default for Sizes {
    fn default() -> Self {
        Self(Histogram::new(&SIZES, 1.0))
    }
}

impl Sizes {
    /// Counts a number.
    pub fn record(&self, number: usize) {
        self.0.record(number as u64);
    }

    /// Returns how many numbers were counted.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.0.count()
    }
}

impl<const BUCKETS: usize> Histogram<BUCKETS> {
    fn new(bounds: &'static [u64; BUCKETS], scale: f64) -> Self {
        Self {
            bounds,
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            beyond: AtomicU64::new(0),
            sum: AtomicU64::new(0),
            scale,
        }
    }

    fn record(&self, value: u64) {
        let bucket = self.bounds.partition_point(|&bound| bound < value);
        let bucket = self.buckets.get(bucket).unwrap_or(&self.beyond);
        bucket.fetch_add(1, Relaxed);
        self.sum.fetch_add(value, Relaxed);
    }

    fn count(&self) -> u64 {
        let buckets = self.buckets.iter().chain([&self.beyond]);
        buckets.map(|bucket| bucket.load(Relaxed)).sum()
    }
}

/// A histogram in the form that [`Exposition`] needs.
pub trait Distribution {
    /// Returns the upper bound of each bucket with the number of values up to that bound, the number of
    /// all values, and their sum.
    fn cumulative(&self) -> (Vec<(f64, u64)>, u64, f64);
}

impl<const BUCKETS: usize> Distribution for Histogram<BUCKETS> {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a monitoring system reads all numbers as f64"
    )]
    fn cumulative(&self) -> (Vec<(f64, u64)>, u64, f64) {
        let mut count = 0;
        let buckets = self.bounds.iter().zip(&self.buckets);
        let buckets = buckets
            .map(|(&bound, bucket)| {
                count += bucket.load(Relaxed);
                (bound as f64 / self.scale, count)
            })
            .collect();
        // Derived from the buckets, so that it can't disagree with them while others are recorded.
        count += self.beyond.load(Relaxed);
        (buckets, count, self.sum.load(Relaxed) as f64 / self.scale)
    }
}

impl Distribution for Durations {
    fn cumulative(&self) -> (Vec<(f64, u64)>, u64, f64) {
        self.0.cumulative()
    }
}

impl Distribution for Sizes {
    fn cumulative(&self) -> (Vec<(f64, u64)>, u64, f64) {
        self.0.cumulative()
    }
}

/// This is enough for 584 years.
fn nanoseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use super::{Distribution, Durations, Gauge, SIZES, Sizes, Stopwatch};

    #[test]
    fn values_are_counted_up_to_and_including_each_bound() {
        let sizes = Sizes::default();
        for size in [0, 1, 2, 3, 5, 6, 1_000, 1_001, 5_000] {
            sizes.record(size);
        }
        let (buckets, count, sum) = sizes.cumulative();
        let counts: Vec<_> = buckets.iter().map(|&(_, count)| count).collect();
        assert_eq!(counts, [2, 3, 5, 6, 6, 6, 6, 6, 6, 7]);
        assert_eq!((count, sizes.count()), (9, 9));
        assert!((sum - 7_018.0).abs() < f64::EPSILON);
        assert_eq!(buckets.len(), SIZES.len());
    }

    #[test]
    fn durations_are_shown_in_seconds() {
        let durations = Durations::default();
        durations.record(Duration::from_micros(100));
        durations.record(Duration::from_millis(1_500));
        durations.record(Duration::from_secs(3_600));
        let (buckets, count, sum) = durations.cumulative();
        assert_eq!(buckets.first(), Some(&(0.0001, 1)));
        assert!(buckets.contains(&(1.0, 1)) && buckets.contains(&(2.5, 2)));
        assert_eq!(buckets.last(), Some(&(60.0, 2)));
        assert_eq!(count, 3);
        assert!((sum - 3_601.500_1).abs() < 1e-9);
    }

    #[test]
    fn bounds_ascend() {
        assert!(super::DURATIONS.is_sorted() && SIZES.is_sorted());
    }

    #[test]
    fn nothing_is_lost_when_threads_record_at_once() {
        let (gauge, sizes, time) = (Gauge::default(), Sizes::default(), Stopwatch::default());
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let _running = gauge.enter();
                    for _ in 0..10_000 {
                        sizes.record(3);
                        time.add(Duration::from_millis(1));
                    }
                });
            }
        });
        let (_, count, sum) = sizes.cumulative();
        assert_eq!(count, 40_000);
        assert!((sum - 120_000.0).abs() < f64::EPSILON);
        assert_eq!(time.total(), Duration::from_secs(40));
        assert_eq!(gauge.get(), 0);
        let entered = [gauge.enter(), gauge.enter()];
        assert_eq!(gauge.get(), 2);
        drop(entered);
        assert_eq!(gauge.get(), 0);
    }
}
