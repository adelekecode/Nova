//! Rollups from one series into another, with one function, as `TS.CREATERULE` makes them.
//!
//! `docs/rfcs/0019-rollups.md` describes them in its part 3. The values are written into a series that exists already,
//! under its own key, and kept as long as the limit that applied to that series when the rule was made.

use nova_query::{Cancellation, Limits, Operation, Query, QueryError, Selection, TimeRange};
use nova_types::SeriesKey;

use super::{Rollup, RollupFunctions, RollupRule, Rollups};
use crate::{Engine, EngineError, Shared};

impl RollupRule {
    /// Returns the first period that a rule into one series has a value for: the first that starts after the newest
    /// point that its source had when the rule was made, which is stored as the time when it was made. If the source
    /// had no points, all periods count.
    ///
    /// Points from before the rule stay out, as in Redis, but points that are written after it count whatever their
    /// timestamps, as in Redis, where examples and imports create both series and the rule before they write. Decided
    /// on 24 December 2026, see `docs/rfcs/0019-rollups.md`.
    pub(crate) const fn first_series_period(&self) -> i64 {
        if self.created == i64::MIN {
            i64::MIN
        } else {
            self.first_whole_period(self.created.saturating_add(1))
        }
    }
}

impl Engine {
    /// Adds a rollup from one series into another. Its first value is that of the first period that starts after the
    /// newest point of the source, or of the first period if the source is empty. It is durable and in effect when
    /// this returns.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRollup`] if a series doesn't exist, both are the same, the source has the values
    /// of a rule, the destination is part of a rule or has a point that isn't older than the first value, or the
    /// function or width isn't possible. Otherwise the errors of [`Engine::set_rollup`].
    pub fn create_rule(
        &self,
        source: &SeriesKey,
        destination: &SeriesKey,
        function: RollupFunctions,
        width_ms: i64,
    ) -> Result<(), EngineError> {
        let retention = self.shared.rules.get().of(destination);
        let rollup = Rollup::into_series(source, destination, function, width_ms, retention);
        let unreadable = |error: QueryError| {
            EngineError::InvalidRollup(format!("the series can't be read: {error}"))
        };
        let (limits, cancellation) = (Limits::default(), Cancellation::new());
        let newest = self
            .latest(source, &limits, &cancellation)
            .map_err(unreadable)?;
        let created = newest.latest.map_or(i64::MIN, |point| point.timestamp);
        // Points that arrive meanwhile in a later period count, as those after the rule do.
        let rule = RollupRule::new(rollup.clone(), created)?;
        if self.has_series(source) && self.has_series(destination) {
            let first = rule.first_series_period();
            let range = TimeRange::new(first, i64::MAX).map_err(unreadable)?;
            let selection = Selection::Series(vec![destination.clone()]);
            let query = Query::new(selection, range, Operation::First(1)).map_err(unreadable)?;
            let found = self
                .query(&query, &limits, &cancellation)
                .map_err(unreadable)?;
            if let Some(point) = found
                .series
                .first()
                .and_then(|series| series.points.first())
            {
                return Err(in_the_way(point.timestamp, first));
            }
        }
        self.set_rollup_created(rollup, created)
    }

    /// Removes the rollup from one series into another. The values stay in the destination, which can be written
    /// again.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::UnknownRollup`] if there is no such rollup, or an error if the change can't be stored.
    pub fn delete_rule(
        &self,
        source: &SeriesKey,
        destination: &SeriesKey,
    ) -> Result<(), EngineError> {
        let name = {
            let rules = self.shared.rules.get();
            let rule = rules.rollups().with_series(destination);
            let rule = rule.filter(|rule| {
                rule.source() == Some(source) && rule.destination() == Some(destination)
            });
            let rule = rule.ok_or_else(|| {
                EngineError::UnknownRollup(format!("{source} into {destination}"))
            })?;
            rule.rollup.name.clone()
        };
        self.remove_rollup(&name)
    }
}

/// Refuses a destination with a point that a value of the rule could replace. Older points stay, so a rule can be
/// deleted and created again, which is how Redis changes one. Decided on 24 December 2026, see
/// `docs/rfcs/0019-rollups.md`.
fn in_the_way(timestamp: i64, first: i64) -> EngineError {
    EngineError::InvalidRollup(if first == i64::MIN {
        format!(
            "the destination has a point at {timestamp}, and the source has none, so the rule would have values for \
             all times"
        )
    } else {
        format!(
            "the destination has a point at {timestamp}, and only points before the first value of the rule, at \
             {first}, can stay"
        )
    })
}

impl Shared {
    /// Returns an error unless a rollup from one series into another can be added. Nothing can be written meanwhile.
    pub(super) fn check_new_series_rollup(
        &self,
        existing: &Rollups,
        source: &SeriesKey,
        destination: &SeriesKey,
    ) -> Result<(), EngineError> {
        // The same reasons, in the same order and words, as in Redis.
        let refuse = |reason: &str| Err(EngineError::InvalidRollup(reason.to_owned()));
        let exists = |key: &SeriesKey| {
            self.descriptions.get(key).is_some() || self.read_memory().index.id(key).is_some()
        };
        if !exists(source) || !exists(destination) {
            return refuse("the key does not exist");
        }
        if source == destination {
            return refuse("the source key and destination key should be different");
        }
        if existing.output_of(source).is_some() {
            return refuse("the source key already has a source rule");
        }
        if existing.output_of(destination).is_some() {
            return refuse("the destination key already has a src rule");
        }
        if existing.with_series(destination).is_some() {
            return refuse("the destination key already has a dst rule");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
