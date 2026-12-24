//! Rollups from one series into another, with one function, as `TS.CREATERULE` makes them.
//!
//! `docs/rfcs/0019-rollups.md` describes them in its part 3. The values are written into a series that exists already,
//! under its own key, and kept as long as the limit that applied to that series when the rule was made.

use nova_types::SeriesKey;

use super::{Rollup, RollupFunctions, Rollups};
use crate::{Engine, EngineError, Shared};

impl Engine {
    /// Adds a rollup from one series into another. Its first value is that of the first period that starts after it
    /// was added. It is durable and in effect when this returns.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRollup`] if a series doesn't exist, both are the same, the source has the values
    /// of a rule, the destination is part of a rule or has points already, or the function or width isn't possible.
    /// Otherwise the errors of [`Engine::set_rollup`].
    pub fn create_rule(
        &self,
        source: &SeriesKey,
        destination: &SeriesKey,
        function: RollupFunctions,
        width_ms: i64,
    ) -> Result<(), EngineError> {
        let retention = self.shared.rules.get().of(destination);
        let rollup = Rollup::into_series(source, destination, function, width_ms, retention);
        self.set_rollup(rollup)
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

impl Shared {
    /// Returns an error unless a rollup from one series into another can be added. Nothing can be written meanwhile.
    pub(super) fn check_new_series_rollup(
        &self,
        existing: &Rollups,
        source: &SeriesKey,
        destination: &SeriesKey,
    ) -> Result<(), EngineError> {
        let refuse = |reason: &str| Err(EngineError::InvalidRollup(reason.to_owned()));
        if source == destination {
            return refuse("the source and the destination are the same series");
        }
        let exists = |key: &SeriesKey| {
            self.descriptions.get(key).is_some() || self.read_memory().index.id(key).is_some()
        };
        if !exists(source) {
            return refuse("the source doesn't exist");
        }
        if !exists(destination) {
            return refuse("the destination doesn't exist");
        }
        if existing.output_of(source).is_some() {
            return refuse("the source has the values of a rule");
        }
        if existing.output_of(destination).is_some() || existing.with_series(destination).is_some()
        {
            return refuse("the destination is already the source or the destination of a rule");
        }
        // Its points would be mixed with values that can't be told apart from them, and never written over.
        if self.read_memory().index.id(destination).is_some() {
            return refuse("the destination has points");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
