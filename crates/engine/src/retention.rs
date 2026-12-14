//! Which points have expired.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock},
    time::Duration,
};

use nova_index::Matcher;
use nova_storage::{StoredRule, StoredRules, load_rules};
use nova_types::{MatchKind, MetricName, Retention, Selector, SeriesKey, is_valid_label_name};

use crate::{AppliedLimit, EngineError, descriptions::Descriptions};

/// Most rules in one database, since each can be compared with every series of its metric.
pub const MAX_RETENTION_RULES: usize = 1000;
/// Most regular expressions in all rules together. Each can take up to 256 KiB of memory.
const MAX_RULE_PATTERNS: usize = 100;

/// How long to keep the points of some series, instead of the limit for the whole database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetentionRule {
    /// The series that the rule is for.
    pub selector: Selector,
    /// How long to keep their points.
    pub retention: Retention,
}

/// The limits for all series.
#[derive(Clone, Debug)]
pub struct Rules {
    /// For series that no rule matches.
    default: Retention,
    /// The first rule that matches a series applies.
    by_metric: Arc<HashMap<MetricName, Vec<(Matcher, Retention)>>>,
    /// The shortest of these limits.
    shortest: Retention,
    /// Limits that clients gave when they created series. These are added without new rules, because there are
    /// usually no points yet that they could apply to. Otherwise, see [`SharedRules::renew`].
    descriptions: Arc<Descriptions>,
}

impl Rules {
    /// Prepares rules for use.
    ///
    /// If several match a series, the one with the most conditions applies, since it was made for fewer
    /// series. Of those with as many, the one that keeps points for longer applies.
    fn new(
        default: Retention,
        mut rules: Vec<RetentionRule>,
        descriptions: Arc<Descriptions>,
    ) -> Result<Self, EngineError> {
        let matchers = || rules.iter().flat_map(|rule| &rule.selector.matchers);
        if let Some(matcher) = matchers().find(|matcher| !is_valid_label_name(&matcher.name)) {
            let reason = format!("`{}` is not a valid label name", matcher.name);
            return Err(EngineError::InvalidRule(reason));
        }
        let is_pattern = |kind| matches!(kind, MatchKind::Regex | MatchKind::NotRegex);
        let patterns = matchers().filter(|matcher| is_pattern(matcher.kind));
        if rules.len() > MAX_RETENTION_RULES || patterns.count() > MAX_RULE_PATTERNS {
            return Err(EngineError::RuleLimit);
        }

        rules.sort_by_key(|rule| {
            let RetentionRule {
                selector,
                retention,
            } = rule;
            std::cmp::Reverse((selector.matchers.len(), *retention))
        });
        let limits = rules.iter().map(|rule| rule.retention);
        let shortest = limits.min().map_or(default, |limit| limit.min(default));
        let mut by_metric: HashMap<_, Vec<_>> = HashMap::new();
        for RetentionRule {
            selector,
            retention,
        } in rules
        {
            let metric = selector.metric.clone();
            let rule = (Matcher::compile(selector)?, retention);
            by_metric.entry(metric).or_default().push(rule);
        }
        Ok(Self {
            default,
            by_metric: Arc::new(by_metric),
            shortest,
            descriptions,
        })
    }

    /// Returns whether finding the limits of many series of a metric can take long.
    fn has_conditions(&self, metric: &MetricName) -> bool {
        let rules = self.by_metric.get(metric).into_iter().flatten();
        let mut conditions = rules.map(|(matcher, _)| &matcher.selector().matchers);
        conditions.any(|matchers| !matchers.is_empty())
    }

    /// Returns how long the points of a series are kept.
    fn of(&self, key: &SeriesKey) -> Retention {
        let described = self.descriptions.retention(key);
        described.unwrap_or_else(|| self.rule_for(key).map_or(self.default, |rule| rule.1))
    }

    /// Returns the rule that applies to a series without a limit of its own.
    fn rule_for(&self, key: &SeriesKey) -> Option<&(Matcher, Retention)> {
        let rules = self.by_metric.get(&key.metric).into_iter().flatten();
        let mut matching = rules.filter(|(matcher, _)| matcher.matches(key));
        matching.next()
    }

    /// Returns where the limit of a series comes from.
    pub fn applied_to(&self, key: &SeriesKey) -> AppliedLimit {
        if self.descriptions.retention(key).is_some() {
            return AppliedLimit::Series;
        }
        let rule = self.rule_for(key);
        rule.map_or(AppliedLimit::Default, |(matcher, _)| {
            AppliedLimit::Rule(matcher.selector().clone())
        })
    }

    pub const fn default_retention(&self) -> Retention {
        self.default
    }

    /// Returns whether the points of any series can expire.
    pub fn can_expire(&self) -> bool {
        self.shortest() != Retention::FOREVER
    }

    fn shortest(&self) -> Retention {
        self.shortest.min(self.descriptions.shortest())
    }

    /// Returns the rules in a fixed order.
    pub fn list(&self) -> Vec<RetentionRule> {
        let rules = self.by_metric.values().flatten();
        let mut rules: Vec<_> = rules
            .map(|(matcher, retention)| RetentionRule {
                selector: matcher.selector().clone(),
                retention: *retention,
            })
            .collect();
        rules.sort_by_cached_key(|rule| rule.selector.to_string());
        rules
    }
}

/// The rules in use, and the file they are kept in.
#[derive(Debug)]
pub struct SharedRules {
    current: RwLock<Arc<Rules>>,
    /// The default limit in the file, which stays there although the setting can be another.
    stored_default: Option<u64>,
    /// Locked while the rules change.
    change: Mutex<()>,
}

impl SharedRules {
    /// Returns what the file holds if these are the rules.
    pub fn to_stored(&self, rules: &[RetentionRule]) -> StoredRules {
        StoredRules {
            limits: to_stored(rules),
            default_ms: self.stored_default,
            ..StoredRules::default()
        }
    }

    /// Reads the rules of a database. The one for all other series is in the file if the database was restored from a
    /// backup, but `default` comes before it if it is set.
    pub fn load(
        directory: &Path,
        default: Option<Retention>,
        descriptions: Arc<Descriptions>,
    ) -> Result<Self, EngineError> {
        let stored = load_rules(directory)?;
        let stored_default = stored.default_ms;
        let default = default.or_else(|| stored_default.map(Retention::from_millis));
        let default = default.unwrap_or(Retention::FOREVER);
        let rules = stored.limits.into_iter().map(|rule| {
            let selector = rule.selector.parse().map_err(|error| {
                EngineError::InvalidRule(format!("`{}` was stored, but {error}", rule.selector))
            })?;
            Ok(RetentionRule {
                selector,
                retention: Retention::from_millis(rule.retention_ms),
            })
        });
        let rules = rules.collect::<Result<_, EngineError>>()?;
        let rules = Rules::new(default, rules, descriptions)?;
        Ok(Self {
            current: RwLock::new(Arc::new(rules)),
            stored_default,
            change: Mutex::new(()),
        })
    }

    pub fn get(&self) -> Arc<Rules> {
        let current = self.current.read();
        Arc::clone(&current.unwrap_or_else(PoisonError::into_inner))
    }

    /// Prevents any change of the rules while the result is kept.
    pub fn hold(&self) -> MutexGuard<'_, ()> {
        self.change.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes the rules count as changed, although they are the same. A removal that is running is then given
    /// up, and the next one waits as after any other change.
    pub fn renew(&self) {
        let _changing = self.hold();
        let rules = Arc::new(Rules::clone(&self.get()));
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = rules;
    }

    /// Changes the list of rules, on disk first, which `store` does. Nothing changes if `change` returns
    /// false.
    pub fn change(
        &self,
        store: impl Fn(&StoredRules) -> Result<(), EngineError>,
        change: impl FnOnce(&mut Vec<RetentionRule>) -> bool,
    ) -> Result<bool, EngineError> {
        let _changing = self.hold();
        let before = self.get();
        let mut rules = before.list();
        if !change(&mut rules) {
            return Ok(false);
        }
        let stored = self.to_stored(&rules);
        let descriptions = Arc::clone(&before.descriptions);
        let rules = Arc::new(Rules::new(before.default, rules, descriptions)?);
        if let Err(error) = store(&stored) {
            // The new file can be in place although it isn't certain to stay. Without this, rules that
            // were refused could apply after a restart.
            let _ = store(&self.to_stored(&before.list()));
            return Err(error);
        }
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = rules;
        Ok(true)
    }
}

fn to_stored(rules: &[RetentionRule]) -> Vec<StoredRule> {
    let stored = |rule: &RetentionRule| StoredRule {
        selector: rule.selector.to_string(),
        retention_ms: rule.retention.millis().map_or(0, std::num::NonZero::get),
    };
    rules.iter().map(stored).collect()
}

/// Where the points to keep start for every series, at one moment.
#[derive(Clone, Debug)]
pub struct Cutoffs {
    rules: Arc<Rules>,
    now: i64,
}

impl Cutoffs {
    pub const fn new(rules: Arc<Rules>, now: i64) -> Self {
        Self { rules, now }
    }

    /// Returns the first timestamp of a series that has not expired.
    pub fn of(&self, key: &SeriesKey) -> i64 {
        self.rules.of(key).cutoff(self.now)
    }

    /// Returns whether calculating this for many series of a metric can take long.
    pub fn is_costly_for(&self, metric: &MetricName) -> bool {
        self.rules.has_conditions(metric)
    }

    /// Returns whether everything that has expired according to `earlier` still has, because neither the
    /// rules nor the clock were changed in between.
    pub fn confirm(&self, earlier: &Self) -> bool {
        Arc::ptr_eq(&self.rules, &earlier.rules) && self.now >= earlier.now
    }

    /// Returns a timestamp from which no point of any series has expired.
    pub fn latest(&self) -> i64 {
        self.rules.shortest().cutoff(self.now)
    }
}

/// A moment on two clocks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Moment {
    /// What time it is, in milliseconds since 1970. This clock can be wrong, and can be set.
    pub wall: i64,
    /// For how long the engine has been open. This clock never jumps, but may stand still while the
    /// machine sleeps.
    pub steady: Duration,
}

/// How far the clocks can drift apart between two checks before the wall clock counts as having been set.
const MAX_DRIFT_MS: u64 = 60_000;

/// Tells for how long the wall clock and the rules have been the same.
#[derive(Debug)]
pub struct Settling {
    rules: Arc<Rules>,
    last: Moment,
    since: Duration,
}

impl Settling {
    pub const fn start(rules: Arc<Rules>, now: Moment) -> Self {
        Self {
            rules,
            last: now,
            since: now.steady,
        }
    }

    /// Returns for how long neither the rules nor the wall clock were changed.
    pub fn check(&mut self, rules: &Arc<Rules>, now: Moment) -> Duration {
        let steady = now.steady.saturating_sub(self.last.steady);
        let steady = i64::try_from(steady.as_millis()).unwrap_or(i64::MAX);
        let expected = self.last.wall.saturating_add(steady);
        if now.wall.abs_diff(expected) > MAX_DRIFT_MS || !Arc::ptr_eq(rules, &self.rules) {
            self.rules = Arc::clone(rules);
            self.since = now.steady;
        }
        self.last = now;
        now.steady.saturating_sub(self.since)
    }
}

#[cfg(test)]
pub mod tests;
