//! Which points have expired.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nova_index::Matcher;
use nova_storage::{Gap, Segment, StoredRule, StoredRules, load_rules};
use nova_types::{LabelSet, MetricName, Retention, Selector, SeriesKey, is_valid_label_name};

use crate::{
    AppliedLimit, EngineError,
    descriptions::Descriptions,
    rollups::{self, MAX_ROLLUPS, Needs, Rollups},
};

/// Most rules in one database, since each can be compared with every series of its metric.
pub const MAX_RETENTION_RULES: usize = 1000;
/// Most regular expressions in all rules together, also those for rollups. Each can take up to 256 KiB of memory.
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
    /// Which values are kept for each period. They have limits of their own.
    rollups: Arc<Rollups>,
}

impl Rules {
    /// Prepares rules for use.
    ///
    /// If several match a series, the one with the most conditions applies, since it was made for fewer
    /// series. Of those with as many, the one that keeps points for longer applies.
    fn new(
        default: Retention,
        mut rules: Vec<RetentionRule>,
        rollups: Arc<Rollups>,
        descriptions: Arc<Descriptions>,
    ) -> Result<Self, EngineError> {
        let matchers = || rules.iter().flat_map(|rule| &rule.selector.matchers);
        if let Some(matcher) = matchers().find(|matcher| !is_valid_label_name(&matcher.name)) {
            let reason = format!("`{}` is not a valid label name", matcher.name);
            return Err(EngineError::InvalidRule(reason));
        }
        let patterns = rules.iter().map(|rule| rollups::patterns(&rule.selector));
        if rules.len() > MAX_RETENTION_RULES
            || rollups.len() > MAX_ROLLUPS
            || patterns.sum::<usize>() + rollups.patterns() > MAX_RULE_PATTERNS
        {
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
            rollups,
        })
    }

    pub const fn rollups(&self) -> &Arc<Rollups> {
        &self.rollups
    }

    /// Returns whether finding the limits of many series of a metric can take long.
    fn has_conditions(&self, metric: &MetricName) -> bool {
        let rules = self.by_metric.get(metric).into_iter().flatten();
        let mut conditions = rules.map(|(matcher, _)| &matcher.selector().matchers);
        conditions.any(|matchers| !matchers.is_empty())
    }

    /// Returns how long the points of a series are kept.
    pub fn of(&self, key: &SeriesKey) -> Retention {
        if let Some(rule) = self.rollups.output_of(key) {
            return rule.rollup.retention;
        }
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
        if let Some(rule) = self.rollups.output_of(key) {
            return AppliedLimit::Rollup(rule.rollup.name.clone());
        }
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
        let own = self.shortest.min(self.descriptions.shortest());
        own.min(self.rollups.shortest())
    }

    /// Returns the longest limit that any series can have.
    fn longest(&self) -> Retention {
        let rules = self.by_metric.values().flatten();
        let own = rules.map(|(_, retention)| *retention).max();
        let other = self.descriptions.longest().max(self.rollups.longest());
        own.max(other)
            .map_or(self.default, |limit| limit.max(self.default))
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
    /// Rises with each change, after the new rules are in place.
    changes: AtomicU64,
}

impl SharedRules {
    /// Returns a number that is higher after each change of the rules. Rules read after it are at least as new.
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }

    fn put(&self, rules: Arc<Rules>) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = rules;
        self.changes.fetch_add(1, Ordering::Release);
    }

    /// Returns what the file holds if these are the rules.
    pub fn to_stored(&self, rules: &[RetentionRule], rollups: &Rollups) -> StoredRules {
        let (rollups, next_rollup) = rollups.to_stored();
        StoredRules {
            limits: to_stored(rules),
            rollups,
            next_rollup,
            default_ms: self.stored_default,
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
        let rollups = Rollups::load(stored.rollups, stored.next_rollup)?;
        let rules = Rules::new(default, rules, Arc::new(rollups), descriptions)?;
        Ok(Self {
            current: RwLock::new(Arc::new(rules)),
            stored_default,
            change: Mutex::new(()),
            changes: AtomicU64::new(0),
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
        self.put(Arc::new(Rules::clone(&self.get())));
    }

    /// Returns what the rules would be after a change, and what the file would hold then, or `None` if `change` returns
    /// false.
    pub fn changed(
        &self,
        before: &Rules,
        change: impl FnOnce(&mut Vec<RetentionRule>, &mut Rollups) -> Result<bool, EngineError>,
    ) -> Result<Option<(Arc<Rules>, StoredRules)>, EngineError> {
        let mut rules = before.list();
        let mut rollups = Rollups::clone(&before.rollups);
        if !change(&mut rules, &mut rollups)? {
            return Ok(None);
        }
        let stored = self.to_stored(&rules, &rollups);
        let descriptions = Arc::clone(&before.descriptions);
        let rules = Rules::new(before.default, rules, Arc::new(rollups), descriptions)?;
        Ok(Some((Arc::new(rules), stored)))
    }

    /// Changes the rules, on disk first, which `store` does. Nothing changes if `change` returns false or an error.
    ///
    /// `log` runs once the new rules are known to be valid, and before they are stored, so that the log never has a
    /// change that is refused.
    pub fn change(
        &self,
        store: impl Fn(&StoredRules) -> Result<(), EngineError>,
        change: impl FnOnce(&mut Vec<RetentionRule>, &mut Rollups) -> Result<bool, EngineError>,
        log: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<bool, EngineError> {
        let _changing = self.hold();
        let before = self.get();
        let Some((rules, stored)) = self.changed(&before, change)? else {
            return Ok(false);
        };
        log()?;
        if let Err(error) = store(&stored) {
            // The new file can be in place although it isn't certain to stay. Without this, rules that
            // were refused could apply after a restart.
            let _ = store(&self.to_stored(&before.list(), &before.rollups));
            return Err(error);
        }
        self.put(rules);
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
    /// Not set where points are only hidden or counted, and not removed.
    needs: Option<Arc<Needs>>,
}

impl Cutoffs {
    pub const fn new(rules: Arc<Rules>, now: i64) -> Self {
        Self {
            rules,
            now,
            needs: None,
        }
    }

    /// Returns these for removing points, which rollups may still need.
    pub fn with_needs(self, needs: Needs) -> Self {
        let needs = Some(Arc::new(needs));
        Self { needs, ..self }
    }

    /// Notes that a segment was written again, so that rollups need as little of the new one.
    pub fn note_rewritten(&mut self, segment: &Segment, replacement: &Segment) {
        if let Some(needs) = &mut self.needs {
            Arc::make_mut(needs).note_rewritten(segment, replacement);
        }
    }

    /// Returns limits under which nothing has expired.
    pub const fn none(rules: Arc<Rules>) -> Self {
        Self::new(rules, i64::MIN)
    }

    pub fn rollups(&self) -> &Rollups {
        &self.rules.rollups
    }

    pub fn needs(&self) -> Option<&Needs> {
        self.needs.as_deref()
    }

    /// Returns the first timestamp of a series that has not expired.
    pub fn of(&self, key: &SeriesKey) -> i64 {
        self.rules.of(key).cutoff(self.now)
    }

    /// Returns the first timestamp of a series to keep in a segment. That can be earlier, if a rollup needs some points
    /// that have expired. It is never later, whatever the needs say: a rollup can keep points for longer, but never let
    /// some go that haven't expired.
    pub fn of_in(&self, key: &SeriesKey, segment: &Segment) -> i64 {
        let limit = self.rules.of(key);
        let cutoff = limit.cutoff(self.now);
        self.needs.as_ref().map_or(cutoff, |needs| {
            let mut rollups = self.rollups().of(key).peekable();
            if cutoff == i64::MIN || rollups.peek().is_none() {
                return cutoff;
            }
            let needed = needs.first_needed(rollups, key, segment, |complete| {
                limit.cutoff(self.now.min(complete))
            });
            needed.min(cutoff)
        })
    }

    /// Returns the last timestamp of a series that reads can see. Values of rollups are hidden until their period is
    /// complete. The points of a destination from before its rule are always visible, also while the rule catches up.
    pub fn last_visible(&self, key: &SeriesKey) -> i64 {
        let rule = self.rollups().output_of(key);
        rule.map_or(i64::MAX, |rule| {
            let last = rule.times.last_visible();
            if rule.destination().is_some() {
                last.max(rule.first_series_period().saturating_sub(1))
            } else {
                last
            }
        })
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

    /// Returns a timestamp before which all points of a metric have expired, whatever the labels of their series are, or
    /// `i64::MIN` if that depends on the series.
    pub fn of_all(&self, metric: &MetricName) -> i64 {
        if self.rules.has_conditions(metric) || self.rules.descriptions.len() > 0 {
            return i64::MIN;
        }
        self.of(&SeriesKey::new(metric.clone(), LabelSet::default()))
    }

    /// Returns a timestamp before which every point of every series has expired, whatever the series is.
    pub fn earliest(&self) -> i64 {
        self.rules.longest().cutoff(self.now)
    }

    /// Returns whether every point that a note is about has expired, of whatever series it can be.
    pub fn include(&self, note: &Gap) -> bool {
        let key = note.series.as_ref();
        note.end < key.map_or_else(|| self.earliest(), |key| self.of(key))
    }

    /// Returns a timestamp from which no point of any series has expired. Nothing from then on is ever removed.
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

/// Tells for how long the wall clock, the rules and the term have been the same.
#[derive(Debug)]
pub struct Settling {
    rules: Arc<Rules>,
    /// How many terms this engine began: a promotion makes its clock and limits count for deleting.
    terms: u64,
    last: Moment,
    since: Duration,
}

impl Settling {
    pub const fn start(rules: Arc<Rules>, now: Moment) -> Self {
        Self {
            rules,
            terms: 0,
            last: now,
            since: now.steady,
        }
    }

    /// Returns for how long neither the rules nor the wall clock were changed, and no term began. `terms` counts the
    /// terms that began.
    pub fn check(&mut self, rules: &Arc<Rules>, terms: u64, now: Moment) -> Duration {
        let steady = now.steady.saturating_sub(self.last.steady);
        let steady = i64::try_from(steady.as_millis()).unwrap_or(i64::MAX);
        let expected = self.last.wall.saturating_add(steady);
        if now.wall.abs_diff(expected) > MAX_DRIFT_MS
            || !Arc::ptr_eq(rules, &self.rules)
            || terms != self.terms
        {
            self.rules = Arc::clone(rules);
            self.terms = terms;
            self.since = now.steady;
        }
        self.last = now;
        now.steady.saturating_sub(self.since)
    }
}

#[cfg(test)]
pub mod tests;
