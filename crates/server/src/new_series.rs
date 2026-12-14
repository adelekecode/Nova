//! Limits how fast each address can create series, so that one client can't use up the memory for them before
//! anyone notices.
//!
//! Nothing is refused. A write that creates series waits, and TCP then slows the client down. Writes to series that
//! exist don't wait, not even if they come from the same address, unless they follow such a write on its connection.
//!
//! A series that takes much memory counts as several. [`nova_engine::Engine::counted`] says how many.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use nova_engine::{Engine, PreparedWrite, most_counted};
use tokio::time::Instant;
use tracing::warn;

use crate::logins::Origin;

/// How many series an address can create at once. It gets them back over time, at the rate of the limit.
const AT_ONCE: usize = if cfg!(test) { 1_000 } else { 100_000 };
/// For how many addresses new series are counted. All others share a budget.
const MAX_ORIGINS: usize = if cfg!(test) { 3 } else { 10_000 };
/// How often addresses with a full budget are forgotten, if there are too many.
const CLEANING_PERIOD: Duration = Duration::from_secs(1);
/// How often there is a message about one address.
const LOG_PERIOD: Duration = Duration::from_secs(60);

/// Counts the series that each address creates.
#[derive(Debug)]
pub struct NewSeries {
    /// How many an address gets each second. There is no limit if this is 0.
    per_second: u32,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    origins: HashMap<Origin, Budget>,
    /// Of all addresses for which there was no place.
    others: Option<Budget>,
    cleaned: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Budget {
    /// When the whole budget is available again. Each new series moves this.
    full_at: Instant,
    /// When there was a message about this address.
    logged: Option<Instant>,
}

impl Budget {
    const fn new(now: Instant) -> Self {
        Self {
            full_at: now,
            logged: None,
        }
    }

    fn can_be_forgotten(&self, now: Instant) -> bool {
        let is_old = |logged| now.duration_since(logged) >= LOG_PERIOD;
        self.full_at <= now && self.logged.is_none_or(is_old)
    }
}

impl NewSeries {
    pub fn new(per_second: usize) -> Self {
        Self {
            per_second: u32::try_from(per_second).unwrap_or(u32::MAX),
            state: Mutex::default(),
        }
    }

    /// Takes the series that a write could create from the budget of an address. Returns how many it took, where
    /// large ones count several times, and how long the write has to wait if there are too many.
    pub fn pay_for(
        &self,
        engine: &Engine,
        origin: Origin,
        write: &PreparedWrite,
    ) -> (usize, Option<Instant>) {
        // Usually, nobody has to look whether the series exist.
        let most = write.most_counted();
        if self.reserve(origin, most) {
            return (most, None);
        }
        let series: HashSet<_> = write.series().collect();
        let new = series.into_iter().filter(|key| !engine.has_series(key));
        let new = new.map(|series| most_counted(series, &[])).sum();
        (new, self.pay_later(origin, new))
    }

    /// Takes series like [`Self::pay`]. Returns when they can be created, unless that is now.
    pub fn pay_later(&self, origin: Origin, series: usize) -> Option<Instant> {
        let due = self.pay(origin, series);
        (due > Instant::now()).then_some(due)
    }

    /// Takes as many series from the budget of an address as a write could create, without looking for them.
    /// [`settle`](Self::settle) corrects this once the write is stored. Returns false, and takes nothing, if
    /// there isn't enough left.
    fn reserve(&self, origin: Origin, series: usize) -> bool {
        if self.per_second == 0 {
            return true;
        }
        let now = Instant::now();
        self.with_budget(origin, now, |budget| {
            let full_at = budget.full_at.max(now) + self.cost(series);
            let has_enough = full_at.duration_since(now) <= self.all();
            if has_enough {
                budget.full_at = full_at;
            }
            has_enough
        })
    }

    /// Takes series from the budget of an address, even if there isn't enough left. Returns when they can be
    /// created. Whoever comes later has to wait longer, so the rate doesn't depend on the number of connections.
    fn pay(&self, origin: Origin, series: usize) -> Instant {
        let now = Instant::now();
        if self.per_second == 0 || series == 0 {
            return now;
        }
        let (due, is_unsaid) = self.with_budget(origin, now, |budget| {
            let full_at = budget.full_at.max(now);
            budget.full_at = full_at + self.cost(series);
            let wait = full_at.duration_since(now).saturating_sub(self.all());
            let is_old = |logged| now.duration_since(logged) >= LOG_PERIOD;
            let is_unsaid = !wait.is_zero() && budget.logged.is_none_or(is_old);
            if is_unsaid {
                budget.logged = Some(now);
            }
            (now + wait, is_unsaid)
        });
        if is_unsaid {
            warn!(
                %origin,
                max_new_series_per_second = self.per_second,
                "writes that create series have to wait, because this address creates many"
            );
        }
        due
    }

    /// Corrects the budget of an address once it is known how many series a write created, and not only how many
    /// it was expected to.
    pub fn settle(&self, origin: Origin, expected: usize, created: usize) {
        if self.per_second == 0 || expected == created {
            return;
        }
        let now = Instant::now();
        self.with_budget(origin, now, |budget| {
            if created > expected {
                budget.full_at = budget.full_at.max(now) + self.cost(created - expected);
            } else {
                let full_at = budget.full_at.checked_sub(self.cost(expected - created));
                budget.full_at = full_at.unwrap_or(now);
            }
        });
    }

    /// How long it takes to get the whole budget back.
    fn all(&self) -> Duration {
        self.cost(AT_ONCE)
    }

    /// How long it takes to get some series back.
    fn cost(&self, series: usize) -> Duration {
        let series = u32::try_from(series).unwrap_or(u32::MAX);
        Duration::from_secs(1) / self.per_second * series
    }

    fn with_budget<T>(
        &self,
        origin: Origin,
        now: Instant,
        change: impl FnOnce(&mut Budget) -> T,
    ) -> T {
        let mut state = self.lock();
        let State {
            origins,
            others,
            cleaned,
        } = &mut *state;
        let is_due = |cleaned| now.duration_since(cleaned) >= CLEANING_PERIOD;
        if origins.len() >= MAX_ORIGINS
            && !origins.contains_key(&origin)
            && cleaned.is_none_or(is_due)
        {
            *cleaned = Some(now);
            origins.retain(|_, budget| !budget.can_be_forgotten(now));
        }
        if origins.len() >= MAX_ORIGINS && !origins.contains_key(&origin) {
            return change(others.get_or_insert_with(|| Budget::new(now)));
        }
        change(origins.entry(origin).or_insert_with(|| Budget::new(now)))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "10.0.0.1";
    const OTHER: &str = "10.0.0.2";

    fn origin(address: &str) -> Origin {
        Origin::new(address.parse().unwrap())
    }

    /// Returns how long one address has to wait before it can create series.
    fn wait(new_series: &NewSeries, address: &str, series: usize) -> Duration {
        new_series.pay(origin(address), series) - Instant::now()
    }

    #[tokio::test(start_paused = true)]
    async fn many_series_can_be_created_at_once_and_then_some_each_second() {
        let new_series = NewSeries::new(100);
        assert!(new_series.reserve(origin(ONE), 999));
        assert!(!new_series.reserve(origin(ONE), 2));
        assert_eq!(wait(&new_series, ONE, 1), Duration::ZERO);
        assert!(!new_series.reserve(origin(ONE), 1));
        // Each waits for those before it, however many connections they come from.
        assert_eq!(wait(&new_series, ONE, 50), Duration::ZERO);
        assert_eq!(wait(&new_series, ONE, 200), Duration::from_millis(500));
        assert_eq!(wait(&new_series, ONE, 1), Duration::from_millis(2_500));
        // Others don't wait.
        assert!(new_series.reserve(origin(OTHER), 1_000));

        tokio::time::advance(Duration::from_millis(3_510)).await;
        assert!(new_series.reserve(origin(ONE), 100));
        assert!(!new_series.reserve(origin(ONE), 1));
        // It never gets more than the whole budget back.
        tokio::time::advance(Duration::from_secs(1_000)).await;
        assert!(!new_series.reserve(origin(ONE), 1_001));
        assert!(new_series.reserve(origin(ONE), 1_000));
    }

    #[tokio::test(start_paused = true)]
    async fn only_series_that_were_created_count_in_the_end() {
        let new_series = NewSeries::new(3);
        for _ in 0..10 {
            assert!(new_series.reserve(origin(ONE), 1_000));
            new_series.settle(origin(ONE), 1_000, 0);
        }
        assert!(new_series.reserve(origin(ONE), 500));
        new_series.settle(origin(ONE), 500, 700);
        assert!(!new_series.reserve(origin(ONE), 301));
        assert!(new_series.reserve(origin(ONE), 300));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_waits_without_a_limit() {
        let new_series = NewSeries::new(0);
        assert!(new_series.reserve(origin(ONE), usize::MAX));
        assert_eq!(wait(&new_series, ONE, usize::MAX), Duration::ZERO);
        assert!(new_series.lock().origins.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_number_of_addresses_is_limited() {
        let new_series = NewSeries::new(100);
        for address in ["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"] {
            assert!(new_series.reserve(origin(address), 1_000));
        }
        // The fourth has no place, and neither has anyone after it.
        assert_eq!(new_series.lock().origins.len(), MAX_ORIGINS);
        assert!(!new_series.reserve(origin("10.0.0.9"), 1));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(new_series.reserve(origin("10.0.0.9"), 1));
        assert_eq!(new_series.lock().origins.len(), 1);
    }
}
