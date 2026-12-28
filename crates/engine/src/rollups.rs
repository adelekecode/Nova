//! Rules that keep values for each period, such as the maximum of every minute, for longer than the points.
//!
//! `docs/rfcs/0019-rollups.md` describes what they mean. Their values are ordinary series, whose metric is the name of the
//! rollup and a function, such as `cpu:1m:max`.

mod destination;
mod late;
mod needs;
pub use destination::{SeriesRule, SeriesRules};
mod read;
mod roller;
mod round;
mod series;
mod told;
pub use told::{FinishedRound, Rounds, WaitingRound};

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering::Relaxed},
    },
};

pub use needs::{Frozen, Lacking, Needs, Notes, divisions};
use nova_index::{IndexError, IndexLimits, Matcher, Patterns};
use nova_storage::{DeletedValues, RollupProgress, SegmentStore, StoredRollup, rules_path};
pub use nova_storage::{RollupFunctions, RollupOutput};
use nova_types::{
    ADDED_SERIES_BYTES, LabelMatcher, LabelSet, MatchKind, MetricName, Retention, Selector,
    SeriesId, SeriesKey, is_valid_label_name,
};
pub use roller::{Roller, RollupSignals};
use tracing::info;

use crate::{
    ActiveLog, Engine, EngineError, RetentionRule, Shared,
    commands::{Command, Record},
    deletions::Target,
};

/// Most rollups in one database.
pub const MAX_ROLLUPS: usize = 100;
/// The shortest period, one second.
const MIN_WIDTH_MS: i64 = 1000;
/// The longest period, 31 days.
const MAX_WIDTH_MS: i64 = 31 * 24 * 60 * 60 * 1000;
/// Series to look at while writes have to wait.
const SERIES_PER_LOCK: usize = 1024;
/// What the names of the values end with.
const FUNCTIONS: [(RollupFunctions, &str); 4] = [
    (RollupFunctions::MIN, "min"),
    (RollupFunctions::MAX, "max"),
    (RollupFunctions::SUM, "sum"),
    (RollupFunctions::COUNT, "count"),
];

/// Which values to keep for each period, and of which series.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rollup {
    /// What the metric of each value starts with.
    pub name: String,
    /// Which series have values.
    pub selector: Selector,
    /// The length of a period in milliseconds. Periods are aligned to timestamp zero.
    pub width_ms: i64,
    /// What is kept for each period.
    pub functions: RollupFunctions,
    /// How long the values are kept. Neither [`EngineOptions::retention`](crate::EngineOptions::retention) nor a
    /// [`RetentionRule`] applies to them.
    pub retention: Retention,
    /// What the values are. With [`RollupOutput::Series`], the selector is the key of one series, the name the key of
    /// the series of the values, and there is one function.
    pub output: RollupOutput,
}

impl Rollup {
    /// Returns a rollup from one series into another, with one function, as `TS.CREATERULE` makes it.
    #[must_use]
    pub fn into_series(
        source: &SeriesKey,
        destination: &SeriesKey,
        function: RollupFunctions,
        width_ms: i64,
        retention: Retention,
    ) -> Self {
        let labels = source.labels.iter();
        let matchers = labels.map(|(name, value)| LabelMatcher {
            name: name.to_owned(),
            kind: MatchKind::Equal,
            value: value.to_owned(),
        });
        Self {
            name: destination.to_string(),
            selector: Selector {
                metric: source.metric.clone(),
                matchers: matchers.collect(),
            },
            width_ms,
            functions: function,
            retention,
            output: RollupOutput::Series,
        }
    }

    /// Returns the name that a rollup has if none is given, such as `cpu:1m`.
    #[must_use]
    pub fn default_name(metric: &MetricName, width_ms: i64) -> String {
        let width = Retention::from_millis(width_ms.unsigned_abs());
        format!("{metric}:{width}")
    }
}

/// How far a rollup is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RollupStatus {
    pub rollup: Rollup,
    /// Every point that arrived before this time is in the rollup, in Unix milliseconds. Not set while a new rollup
    /// catches up.
    pub complete: Option<i64>,
    /// Values of periods that start before this time can't change anymore. Not set if all of them can.
    pub frozen: Option<i64>,
    /// How many segments on disk have points that aren't in the rollup, or may have some.
    pub waiting_segments: usize,
}

/// What reads have to know about the values of a rollup.
#[derive(Debug)]
pub struct Times {
    last_visible: AtomicI64,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            last_visible: AtomicI64::new(i64::MIN),
        }
    }
}

impl Times {
    /// Returns the last timestamp whose period is complete, or [`i64::MIN`].
    pub fn last_visible(&self) -> i64 {
        self.last_visible.load(Relaxed)
    }

    /// Shows values up to a timestamp. Those that could be seen before stay visible.
    pub fn show_until(&self, last: i64) {
        self.last_visible.fetch_max(last, Relaxed);
    }
}

/// A rollup that is ready to be used.
#[derive(Debug)]
pub struct RollupRule {
    /// The number by which the manifest knows it.
    pub number: u64,
    /// It doesn't calculate anything anymore, and is only left until the manifest doesn't have it either.
    pub is_removed: bool,
    /// When it was created. Points that had expired by then don't count, because some may have been removed before.
    pub created: i64,
    /// See [`StoredRollup::set_at`].
    pub set_at: u64,
    pub rollup: Rollup,
    pub times: Arc<Times>,
    matcher: Matcher,
    /// The metrics of the values, with their functions.
    outputs: Vec<(RollupFunctions, MetricName)>,
    /// With [`RollupOutput::Series`], the one series that it selects, and the one with its values.
    series: Option<(SeriesKey, SeriesKey)>,
}

impl RollupRule {
    fn new(rollup: Rollup, created: i64) -> Result<Self, EngineError> {
        let refuse = |reason: String| Err(EngineError::InvalidRollup(reason));
        if !(MIN_WIDTH_MS..=MAX_WIDTH_MS).contains(&rollup.width_ms) {
            return refuse("a period must be from 1s to 31d long".to_owned());
        }
        if rollup.functions.is_empty() {
            return refuse("there is no function".to_owned());
        }
        let mut matchers = rollup.selector.matchers.iter();
        if let Some(matcher) = matchers.find(|matcher| !is_valid_label_name(&matcher.name)) {
            return refuse(format!("`{}` is not a valid label name", matcher.name));
        }
        let (outputs, series) = match rollup.output {
            RollupOutput::Named => {
                if rollup.functions.contains(RollupFunctions::AVG) {
                    return refuse("only a rollup into one series keeps averages".to_owned());
                }
                let outputs = output_metrics(&rollup.name, rollup.functions)?;
                // Values have the labels of their series. Together with a longer name, readers would take them for
                // damage. The destination of a rule into one series exists already, so its own length is checked
                // when it is written.
                let most = rollup.selector.metric.as_str().len() + ADDED_SERIES_BYTES;
                if outputs
                    .iter()
                    .any(|(_, metric)| metric.as_str().len() > most)
                {
                    return Err(invalid_name(&rollup.name));
                }
                (outputs, None)
            }
            RollupOutput::Series => {
                if rollup.functions.len() != 1 {
                    return refuse("a rollup into one series has one function".to_owned());
                }
                let (source, destination) = series_of(&rollup)?;
                let outputs = vec![(rollup.functions, destination.metric.clone())];
                (outputs, Some((source, destination)))
            }
        };
        Ok(Self {
            outputs,
            series,
            matcher: Matcher::compile(rollup.selector.clone())?,
            number: 0,
            is_removed: false,
            created,
            set_at: 0,
            times: Arc::default(),
            rollup,
        })
    }

    /// Returns whether a series has values.
    pub fn selects(&self, key: &SeriesKey) -> bool {
        match &self.series {
            Some((source, _)) => source == key,
            None => self.matcher.matches(key),
        }
    }

    /// Returns the series with the values of a rollup into one series.
    pub fn destination(&self) -> Option<&SeriesKey> {
        self.series.as_ref().map(|(_, destination)| destination)
    }

    /// Returns the one series that a rollup into one series selects.
    pub fn source(&self) -> Option<&SeriesKey> {
        self.series.as_ref().map(|(source, _)| source)
    }

    /// Returns the series for the values of a series, each with its function.
    pub fn outputs(&self, labels: &LabelSet) -> Vec<(RollupFunctions, SeriesKey)> {
        if let Some((_, destination)) = &self.series {
            return vec![(self.rollup.functions, destination.clone())];
        }
        let outputs = self.outputs.iter();
        let output = outputs
            .map(|(function, metric)| (*function, SeriesKey::new(metric.clone(), labels.clone())));
        output.collect()
    }

    /// Returns the start of the period that has a timestamp. For the earliest timestamps, that can't be represented, so
    /// it is the first one that can be.
    pub const fn period(&self, timestamp: i64) -> i64 {
        timestamp.saturating_sub(timestamp.rem_euclid(self.rollup.width_ms))
    }

    /// Returns the last timestamp of the period that has a timestamp, which can't be represented for the last ones.
    pub const fn period_end(&self, timestamp: i64) -> i64 {
        let offset = timestamp.rem_euclid(self.rollup.width_ms);
        timestamp.saturating_add(self.rollup.width_ms - 1 - offset)
    }

    /// Returns the start of the first period that lies entirely at or after a timestamp.
    pub const fn first_whole_period(&self, timestamp: i64) -> i64 {
        let start = self.period(timestamp);
        if start == timestamp {
            start
        } else {
            start.saturating_add(self.rollup.width_ms)
        }
    }

    fn patterns(&self) -> usize {
        patterns(&self.rollup.selector)
    }

    /// Returns the metric of the values of a function, if it is kept.
    pub fn output(&self, function: RollupFunctions) -> Option<&MetricName> {
        let mut outputs = self.outputs.iter();
        let output = outputs.find(|(kept, _)| *kept == function);
        output.map(|(_, metric)| metric)
    }

    fn metrics(&self) -> impl Iterator<Item = &MetricName> {
        self.outputs.iter().map(|(_, metric)| metric)
    }

    /// Returns whether a metric has the name of the rollup or of one of its values. Only a rollup into one series is
    /// for more than a metric.
    fn owns(&self, metric: &str) -> bool {
        if self.series.is_some() {
            return false;
        }
        metric == self.rollup.name || self.metrics().any(|output| output.as_str() == metric)
    }
}

/// Returns the series that a rollup into one series selects, and the one with its values.
pub(crate) fn series_of(rollup: &Rollup) -> Result<(SeriesKey, SeriesKey), EngineError> {
    let invalid = |reason: &str| EngineError::InvalidRollup(reason.to_owned());
    let matchers = rollup.selector.matchers.iter();
    let labels = matchers.map(|matcher| match matcher.kind {
        MatchKind::Equal if !matcher.value.is_empty() => {
            Ok((matcher.name.clone(), matcher.value.clone()))
        }
        _ => Err(invalid(
            "a rollup into one series selects exactly one series",
        )),
    });
    let labels = LabelSet::new(labels.collect::<Result<Vec<_>, _>>()?);
    let labels = labels.map_err(|_| invalid("the labels of the series aren't valid"))?;
    let source = SeriesKey::new(rollup.selector.metric.clone(), labels);
    let destination = rollup.name.parse();
    let destination = destination.map_err(|_| invalid("the name isn't the key of a series"))?;
    Ok((source, destination))
}

/// Counts the regular expressions in a selector.
pub fn patterns(selector: &Selector) -> usize {
    let is_pattern = |kind| matches!(kind, MatchKind::Regex | MatchKind::NotRegex);
    let matchers = selector.matchers.iter();
    matchers.filter(|matcher| is_pattern(matcher.kind)).count()
}

/// Returns the metrics of the values of a rollup, with their functions.
pub fn output_metrics(
    name: &str,
    functions: RollupFunctions,
) -> Result<Vec<(RollupFunctions, MetricName)>, EngineError> {
    let kept = FUNCTIONS.into_iter();
    let kept = kept.filter(|(function, _)| functions.contains(*function));
    let metrics = kept.map(|(function, suffix)| {
        let metric = MetricName::new(format!("{name}:{suffix}"));
        Ok((function, metric.map_err(|_| invalid_name(name))?))
    });
    metrics.collect()
}

fn invalid_name(name: &str) -> EngineError {
    EngineError::RollupName(format!(
        "`{name}` can't be the name of a rollup. With `:count` at its end, it must be a valid metric name that is at \
         most {ADDED_SERIES_BYTES} bytes longer than the metric of its series"
    ))
}

/// All rollups. This never changes, so that a query can keep it.
#[derive(Clone, Debug, Default)]
pub struct Rollups {
    /// In the order of their numbers.
    list: Vec<Arc<RollupRule>>,
    /// The names of all that aren't removed, and the metrics of their values.
    by_output: HashMap<String, Arc<RollupRule>>,
    /// Those that aren't removed, by the metric of their series.
    by_metric: HashMap<MetricName, Vec<Arc<RollupRule>>>,
    /// Whether one that isn't removed has a name without a colon. The names of all values have one.
    has_plain_names: bool,
    /// Those into one series that aren't removed, by that series.
    by_destination: HashMap<SeriesKey, Arc<RollupRule>>,
    /// The number for the next one. As long as the server runs, no other gets the same, since the threads and what a
    /// primary said know rollups by their numbers.
    next: u64,
}

impl Rollups {
    fn new(list: Vec<Arc<RollupRule>>, next: u64) -> Self {
        let mut by_output = HashMap::new();
        let mut by_metric: HashMap<_, Vec<_>> = HashMap::new();
        let mut by_destination = HashMap::new();
        for rule in list.iter().filter(|rule| !rule.is_removed) {
            let metric = rule.rollup.selector.metric.clone();
            by_metric.entry(metric).or_default().push(Arc::clone(rule));
            if let Some(destination) = rule.destination() {
                by_destination.insert(destination.clone(), Arc::clone(rule));
                continue;
            }
            by_output.insert(rule.rollup.name.clone(), Arc::clone(rule));
            for metric in rule.metrics() {
                by_output.insert(metric.as_str().to_owned(), Arc::clone(rule));
            }
        }
        let has_plain_names = by_output.keys().any(|name| !name.contains(':'));
        Self {
            list,
            by_output,
            by_metric,
            has_plain_names,
            by_destination,
            next,
        }
    }

    /// Reads the rollups in the file of rules.
    pub fn load(stored: Vec<StoredRollup>, next: u64) -> Result<Self, EngineError> {
        let list = stored.into_iter().map(|stored| {
            let invalid = |reason: &dyn std::fmt::Display| {
                EngineError::InvalidRollup(format!("`{}` was stored, but {reason}", stored.name))
            };
            let rollup = Rollup {
                selector: stored.selector.parse().map_err(|error| invalid(&error))?,
                width_ms: i64::try_from(stored.width_ms).map_err(|error| invalid(&error))?,
                retention: Retention::from_millis(stored.retention_ms),
                functions: stored.functions,
                output: stored.output,
                name: stored.name,
            };
            Ok(Arc::new(RollupRule {
                number: stored.number,
                is_removed: stored.is_removed,
                set_at: stored.set_at,
                ..RollupRule::new(rollup, stored.created)?
            }))
        });
        Ok(Self::new(list.collect::<Result<_, EngineError>>()?, next))
    }

    /// Returns what the file of rules holds for these, and the next number.
    pub fn to_stored(&self) -> (Vec<StoredRollup>, u64) {
        let stored = self.list.iter().map(|rule| StoredRollup {
            number: rule.number,
            is_removed: rule.is_removed,
            width_ms: rule.rollup.width_ms.unsigned_abs(),
            retention_ms: rule.rollup.retention.millis().map_or(0, u64::from),
            created: rule.created,
            set_at: rule.set_at,
            functions: rule.rollup.functions,
            output: rule.rollup.output,
            selector: rule.rollup.selector.to_string(),
            name: rule.rollup.name.clone(),
        });
        // Nothing in the files refers to the earlier ones then, so numbers start again with the next start.
        let next = if self.list.is_empty() { 0 } else { self.next };
        (stored.collect(), next)
    }

    /// Returns whether there are none that aren't removed, so that nothing else has to be asked.
    pub fn is_empty(&self) -> bool {
        self.by_output.is_empty() && self.by_destination.is_empty()
    }

    /// Returns all that aren't removed, in the order in which they were created.
    pub fn active(&self) -> impl Iterator<Item = &Arc<RollupRule>> {
        self.list.iter().filter(|rule| !rule.is_removed)
    }

    /// Returns the numbers of those that are removed, but may still be in the manifest.
    pub fn removed(&self) -> impl Iterator<Item = u64> {
        let removed = self.list.iter().filter(|rule| rule.is_removed);
        removed.map(|rule| rule.number)
    }

    /// Returns the rollup with a number, also if it is removed.
    pub fn get(&self, number: u64) -> Option<&Arc<RollupRule>> {
        let position = self.list.binary_search_by_key(&number, |rule| rule.number);
        self.list.get(position.ok()?)
    }

    /// Returns those that aren't removed and select a series.
    pub fn of<'a>(&'a self, key: &'a SeriesKey) -> impl Iterator<Item = &'a Arc<RollupRule>> {
        let candidates = self.by_metric.get(&key.metric).into_iter().flatten();
        candidates.filter(|rule| rule.selects(key))
    }

    /// Returns the rollup whose name or values a metric belongs to.
    pub fn with_output(&self, metric: &MetricName) -> Option<&Arc<RollupRule>> {
        // The names of values have a colon, so that most metrics need no search.
        if self.is_empty() || !(self.has_plain_names || metric.as_str().contains(':')) {
            return None;
        }
        self.by_output.get(metric.as_str())
    }

    /// Returns the rollup whose values a series is, whether the rollup names its values or has one series.
    pub fn output_of(&self, key: &SeriesKey) -> Option<&Arc<RollupRule>> {
        let named = self.with_output(&key.metric);
        named.or_else(|| self.by_destination.get(key))
    }

    /// Returns each metric whose values are calculated from points of another metric, with that one: the name and
    /// the values of each rollup, and the metric of each series into which a rollup calculates.
    pub fn derived(&self) -> impl Iterator<Item = (&str, &MetricName)> {
        let named = self.by_output.iter();
        let named = named.map(|(name, rule)| (name.as_str(), &rule.matcher.selector().metric));
        let into_series = self.by_destination.iter();
        let into_series = into_series.filter_map(|(destination, rule)| {
            Some((destination.metric.as_str(), &rule.source()?.metric))
        });
        named.chain(into_series)
    }

    /// Returns a rollup with values in a series that a selector can select.
    pub fn output_selected(&self, selector: &Selector) -> Option<&Arc<RollupRule>> {
        if let Some(rule) = self.with_output(&selector.metric) {
            return Some(rule);
        }
        let mut rules = self.by_destination.iter();
        let found = rules.find(|(destination, _)| {
            destination.metric == selector.metric
                && Matcher::compile(selector.clone())
                    .is_ok_and(|matcher| matcher.matches(destination))
        });
        found.map(|(_, rule)| rule)
    }

    /// Returns the rollup into one series that has a series as its source or its values.
    pub fn with_series(&self, key: &SeriesKey) -> Option<&Arc<RollupRule>> {
        let mut rules = self.by_destination.values();
        rules.find(|rule| rule.source() == Some(key) || rule.destination() == Some(key))
    }

    /// Returns the rollup that has a name, unless it is removed.
    pub fn named(&self, name: &MetricName) -> Option<&Arc<RollupRule>> {
        let rule = self.by_output.get(name.as_str())?;
        (rule.rollup.name == name.as_str()).then_some(rule)
    }

    /// Returns the shortest limit for values.
    pub fn shortest(&self) -> Retention {
        let limits = self.active().map(|rule| rule.rollup.retention);
        limits.min().unwrap_or(Retention::FOREVER)
    }

    /// Returns the longest limit for values, if there are any rollups.
    pub fn longest(&self) -> Option<Retention> {
        self.active().map(|rule| rule.rollup.retention).max()
    }

    /// Counts the regular expressions in all of them.
    pub fn patterns(&self) -> usize {
        self.list.iter().map(|rule| rule.patterns()).sum()
    }

    pub const fn len(&self) -> usize {
        self.list.len()
    }

    /// Returns whether there are any, also removed ones that may still be in the manifest.
    pub const fn has_any(&self) -> bool {
        !self.list.is_empty()
    }

    /// Adds one, or gives the one that has the same name another limit.
    fn set(&mut self, mut rule: RollupRule) {
        let mut list = self.list.clone();
        let is_same = |earlier: &&mut Arc<RollupRule>| {
            !earlier.is_removed && earlier.rollup.name == rule.rollup.name
        };
        let mut next = self.next;
        if let Some(earlier) = list.iter_mut().find(is_same) {
            rule.number = earlier.number;
            rule.created = earlier.created;
            rule.set_at = earlier.set_at;
            rule.times = Arc::clone(&earlier.times);
            *earlier = Arc::new(rule);
        } else {
            rule.number = next;
            next += 1;
            list.push(Arc::new(rule));
        }
        *self = Self::new(list, next);
    }

    /// Marks one as removed.
    fn start_removing(&mut self, number: u64) -> Result<(), EngineError> {
        let list = self.list.iter().map(|rule| {
            if rule.number != number {
                return Ok(Arc::clone(rule));
            }
            Ok(Arc::new(RollupRule {
                number,
                is_removed: true,
                set_at: rule.set_at,
                ..RollupRule::new(rule.rollup.clone(), rule.created)?
            }))
        });
        *self = Self::new(list.collect::<Result<_, EngineError>>()?, self.next);
        Ok(())
    }

    /// Fails if the manifest knows a rollup that the file of rules lacks. Both are from different times then.
    pub fn check_progress(
        &self,
        directory: &Path,
        store: &SegmentStore,
    ) -> Result<(), EngineError> {
        let mut known = store.rollups().iter();
        if known.all(|progress| self.get(progress.number).is_some()) {
            return Ok(());
        }
        Err(EngineError::MissingRules(rules_path(directory)))
    }

    /// Forgets those that were removed, once the manifest doesn't have them anymore.
    pub fn forget_removed(&mut self, numbers: &[u64]) {
        let mut list = self.list.clone();
        list.retain(|rule| !(rule.is_removed && numbers.contains(&rule.number)));
        *self = Self::new(list, self.next);
    }
}

impl Engine {
    /// Returns the rollups and how far they are, in the order in which they were created.
    #[must_use]
    pub fn rollups(&self) -> Vec<RollupStatus> {
        let rules = self.shared.rules.get();
        let files = self.shared.lock_files();
        let (store, notes) = (&files.store, &files.notes);
        let status = |rule: &Arc<RollupRule>| {
            let mut progress = store.rollups().iter();
            let progress = progress.find(|progress| progress.number == rule.number);
            let progress = progress.copied();
            let progress = progress.unwrap_or_else(|| RollupProgress::new(rule.number));
            let done = store.readable_before(progress.done_segments);
            let segments = store.segments()[done..].iter();
            let waiting = segments.filter(|segment| !notes.is_covered(segment, rule.number));
            let is_set = |time: &i64| *time > i64::MIN;
            RollupStatus {
                rollup: rule.rollup.clone(),
                complete: Some(progress.complete).filter(is_set),
                frozen: Some(progress.frozen).filter(is_set),
                waiting_segments: waiting.count(),
            }
        };
        rules.rollups().active().map(status).collect()
    }

    /// Adds a rollup, or changes how long the values of one are kept. It is durable and in effect when this returns.
    ///
    /// Its values cover the points that are there already. They can't be read before all of those are in them.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::RollupExists`] if there is another one with this name that isn't the same except for the
    /// limit, [`EngineError::RollupName`] if series have such a name already or the name is not valid,
    /// [`EngineError::InvalidRollup`] if the rest of it makes no sense, or the error of the limit that its values would
    /// exceed. Nothing changes then, and neither if the rollup can't be stored.
    pub fn set_rollup(&self, rollup: Rollup) -> Result<(), EngineError> {
        let created = |shared: &Shared| {
            let newest = shared.newest();
            newest.map_or(i64::MIN, |newest| newest.min(shared.now().wall))
        };
        self.set_rollup_with(rollup, created)
    }

    /// Adds a rollup that was made at a time that is given.
    fn set_rollup_created(&self, rollup: Rollup, created: i64) -> Result<(), EngineError> {
        self.set_rollup_with(rollup, |_| created)
    }

    fn set_rollup_with(
        &self,
        mut rollup: Rollup,
        created: impl FnOnce(&Shared) -> i64,
    ) -> Result<(), EngineError> {
        rollup.selector = rollup.selector.normalized();
        let shared = &self.shared;
        // No write can create a series with one of its names in the meantime, and no other rollup can be added.
        let mut log = shared.lock_log();
        shared.finish_command(&mut log)?;
        let created = created(shared);
        let command = Command::SetRollup { rollup, created };
        shared.carry_out(&mut log, &command, Record::New)?;
        Ok(())
    }

    /// Removes a rollup. Its values become ordinary series, and rules are added that keep them for as long as before.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::UnknownRollup`] if there is none with this name, [`EngineError::RuleLimit`] if there are too
    /// many rules, or another error if the change can't be stored.
    pub fn remove_rollup(&self, name: &str) -> Result<(), EngineError> {
        let command = Command::RemoveRollup {
            name: name.to_owned(),
        };
        self.shared.run(&command, Record::New)?;
        Ok(())
    }
}

impl Shared {
    /// Adds or changes a rollup while the log is locked. With a new record, it is checked as a client's request is.
    pub fn set_rollup_locked(
        &self,
        log: &mut ActiveLog,
        rollup: &Rollup,
        created: i64,
        (command, record): (&Command, Record<'_>),
        in_log: &mut bool,
    ) -> Result<(), EngineError> {
        let rule = RollupRule {
            set_at: self.position_after(log, record)?,
            ..RollupRule::new(rollup.clone(), created)?
        };
        let name = rule.rollup.name.clone();
        let rules = self.rules.get();
        let mut existing = rules.rollups().active();
        if let Some(existing) = existing.find(|existing| existing.rollup.name == name) {
            // A destination has one rule, as in Redis, which refuses to make it twice too.
            if rule.series.is_some() && matches!(record, Record::New) {
                self.check_new_rollup(rules.rollups(), &rule)?;
            }
            let is_same = Rollup {
                retention: rule.rollup.retention,
                ..existing.rollup.clone()
            } == rule.rollup;
            if !is_same {
                return Err(EngineError::RollupExists(name));
            }
        } else {
            if matches!(record, Record::New)
                && let Some(free) = self.disk_shortage()
            {
                return Err(EngineError::DiskFull(free));
            }
            self.check_new_rollup(rules.rollups(), &rule)?;
        }
        self.change_rules(
            |_, rollups| {
                rollups.set(rule);
                Ok(true)
            },
            || {
                *in_log = self.log_command(log, command, record)?;
                Ok(())
            },
        )?;
        self.add_rollups_to_store()?;
        self.rollup_signals.request();
        info!(name, "set a rollup");
        Ok(())
    }

    /// Removes a rollup while the log is locked, which keeps its values from being written once clients can write to
    /// the same series.
    pub fn remove_rollup_locked(
        &self,
        log: &mut ActiveLog,
        name: &str,
        (command, record): (&Command, Record<'_>),
        in_log: &mut bool,
    ) -> Result<(), EngineError> {
        let rules = self.rules.get();
        let mut active = rules.rollups().active();
        let Some(rule) = active.find(|rule| rule.rollup.name == name) else {
            if matches!(record, Record::New) {
                return Err(EngineError::UnknownRollup(name.to_owned()));
            }
            // A log has it, and it is done already: at a start after a stop, or on a replica whose copy has it.
            return Ok(());
        };
        self.change_rules(
            |limits, rollups| {
                // One into one series leaves it with the limit that it has as a series.
                let metrics = rule.metrics().filter(|_| rule.destination().is_none());
                for metric in metrics {
                    let selector = Selector {
                        metric: metric.clone(),
                        matchers: Vec::new(),
                    };
                    limits.retain(|limit| limit.selector != selector);
                    limits.push(RetentionRule {
                        selector,
                        retention: rule.rollup.retention,
                    });
                }
                rollups.start_removing(rule.number)?;
                Ok(true)
            },
            || {
                *in_log = self.log_command(log, command, record)?;
                Ok(())
            },
        )?;
        info!(name, "removed a rollup");
        // If this fails, the thread tries it again.
        let _ = self.finish_removing_rollups();
        Ok(())
    }
}

impl Shared {
    /// Returns an error if a series has the values of a rollup, which only Nova itself can change.
    pub fn check_no_output(&self, key: &SeriesKey) -> Result<(), EngineError> {
        let rules = self.rules.get();
        match rules.rollups().output_of(key) {
            Some(rule) => Err(EngineError::RollupOutput(rule.rollup.name.clone())),
            None => Ok(()),
        }
    }

    /// Returns an error if a selector can select the values of a rollup.
    pub fn check_selects_no_output(&self, selector: &Selector) -> Result<(), EngineError> {
        let rules = self.rules.get();
        match rules.rollups().output_selected(selector) {
            Some(rule) => Err(EngineError::RollupOutput(rule.rollup.name.clone())),
            None => Ok(()),
        }
    }

    /// Returns an error unless a rollup with a new name can be added. Nothing can be written meanwhile.
    fn check_new_rollup(&self, existing: &Rollups, rule: &RollupRule) -> Result<(), EngineError> {
        if let Some((source, destination)) = &rule.series {
            return self.check_new_series_rollup(existing, source, destination);
        }
        let Rollup { name, selector, .. } = &rule.rollup;
        if let Some(other) = existing.output_selected(selector) {
            return Err(EngineError::InvalidRollup(format!(
                "the series are values of the rollup `{}`. Use the series that those come from",
                other.rollup.name
            )));
        }
        let mut sources = existing.active().map(|other| &other.rollup.selector.metric);
        if rule.owns(selector.metric.as_str()) || sources.any(|metric| rule.owns(metric.as_str())) {
            return Err(EngineError::InvalidRollup(format!(
                "`{name}` is the name of series that a rollup is for"
            )));
        }
        // One that is still being removed has series with its names.
        let names = || {
            rule.metrics()
                .map(MetricName::as_str)
                .chain([name.as_str()])
        };
        let mut others = existing.list.iter();
        if others.any(|other| names().any(|name| other.owns(name))) {
            return Err(name_in_use(name));
        }
        for name in names() {
            let metric = MetricName::new(name).map_err(|_| invalid_name(name))?;
            let selector = Selector {
                metric,
                matchers: Vec::new(),
            };
            let has_points = !self
                .read_memory()
                .index
                .select_without_patterns(&selector)
                .is_empty();
            if has_points || self.descriptions.has_metric(&selector.metric) {
                return Err(name_in_use(name));
            }
        }
        self.check_room_for_values(rule)
    }

    /// Returns an error if the values of all series that a rollup selects now don't fit into the limits.
    fn check_room_for_values(&self, rule: &RollupRule) -> Result<(), EngineError> {
        let patterns = Patterns::compile(&rule.rollup.selector)?;
        let selector = &rule.rollup.selector;
        let ids = self.read_memory().index.select_without_patterns(selector);
        let (mut count, mut bytes) = (0, 0);
        for ids in ids.chunks(SERIES_PER_LOCK) {
            let memory = self.read_memory();
            let found = ids.iter().filter_map(|&id| {
                let key = memory.index.shared_key(id)?;
                // The values have the same labels, so they take about as much.
                let bytes = memory.index.series_bytes(&key)?;
                Some((key, bytes))
            });
            let found: Vec<_> = found.collect();
            drop(memory);
            for (_, series_bytes) in found.iter().filter(|(key, _)| patterns.matches(key)) {
                count += 1;
                bytes += series_bytes * rule.outputs.len();
            }
        }
        let IndexLimits {
            series,
            series_per_metric,
            ..
        } = self.limits.series;
        if count > series_per_metric {
            return Err(EngineError::Index(IndexError::MetricSeriesLimit {
                metric: rule.outputs[0].1.clone(),
                limit: series_per_metric,
            }));
        }
        let memory = self.read_memory();
        if memory.index.len() + count * rule.outputs.len() > series {
            return Err(EngineError::Index(IndexError::SeriesLimit {
                limit: series,
            }));
        }
        match memory.check_room_with(memory.description_bytes + 2 * bytes) {
            Err(EngineError::SeriesMemoryLimit { .. }) => {
                drop(memory);
                let mut memory = self.write_memory();
                let description_bytes = memory.description_bytes;
                memory.make_room_with(description_bytes + 2 * bytes)
            }
            checked => checked,
        }
    }

    /// Returns whether points of a series that a rollup selects aren't on disk yet.
    pub fn has_points_in_memory(&self, rule: &RollupRule) -> bool {
        let selector = &rule.rollup.selector;
        let ids = self.read_memory().index.select_without_patterns(selector);
        ids.chunks(SERIES_PER_LOCK).any(|ids| {
            let memory = self.read_memory();
            // Regular expressions can be slow, so they are only compared with the few that have points.
            let mut with_points = ids.iter().filter(|&&id| memory.has_points(&[id]));
            with_points
                .any(|&id: &SeriesId| memory.index.key(id).is_some_and(|key| rule.selects(key)))
        })
    }

    /// Returns the values that have to be deleted with some points. Nothing can be written while this is used.
    pub fn values_of(&self, target: &Target, start: i64, end: i64) -> ValuesToDelete {
        let rules = self.rules.get();
        let rollups = rules.rollups().active();
        let concerned = rollups.filter(|rule| match rule.source() {
            // Points of the destination from before the rule are no values of it.
            Some(source) => {
                target.includes(source) && rule.period(end) >= rule.first_series_period()
            }
            None => {
                rule.rollup.selector.metric == *target.metric() && self.has_values(rule, target)
            }
        });
        ValuesToDelete {
            range: (start, end),
            rules: concerned.cloned().collect(),
        }
    }

    /// Returns whether a rollup has values for a series that a deletion includes.
    fn has_values(&self, rule: &RollupRule, target: &Target) -> bool {
        // Every series has the values of all functions.
        let metric = rule.outputs[0].1.clone();
        if let Target::Series(series) = target {
            let output = SeriesKey::new(metric, series.labels.clone());
            return self.read_memory().index.id(&output).is_some();
        }
        let selector = Selector {
            metric,
            matchers: Vec::new(),
        };
        let ids = self.read_memory().index.select_without_patterns(&selector);
        ids.chunks(SERIES_PER_LOCK).any(|ids| {
            let memory = self.read_memory();
            let keys = ids.iter().filter_map(|&id| memory.index.shared_key(id));
            let keys: Vec<_> = keys.collect();
            drop(memory);
            keys.iter().any(|key| target.includes_labels(&key.labels))
        })
    }

    /// Makes sure that the store knows every rollup. The rules must be durable already.
    pub fn add_rollups_to_store(&self) -> Result<(), EngineError> {
        let rules = self.rules.get();
        let store = &mut self.lock_files().store;
        for rule in rules.rollups().active() {
            let mut known = store.rollups().iter();
            if !known.any(|known| known.number == rule.number) {
                store.add_rollup(rule.number)?;
            }
        }
        Ok(())
    }

    /// Goes on with rollups that were marked as removed: first, the manifest forgets them, and then the file of rules.
    /// In the other order, a rollup in the manifest could lack its rule.
    pub fn finish_removing_rollups(&self) -> Result<(), EngineError> {
        let rules = self.rules.get();
        let removed: Vec<_> = rules.rollups().removed().collect();
        if removed.is_empty() {
            return Ok(());
        }
        for &number in &removed {
            let mut files = self.settled_files()?;
            self.with_reserve(|| {
                let _waiting = self.busy.on_disk();
                Ok(files.store.remove_rollup(number)?)
            })?;
        }
        self.change_rules(
            |_, rollups| {
                rollups.forget_removed(&removed);
                Ok(true)
            },
            || Ok(()),
        )?;
        Ok(())
    }
}

/// The values of rollups that come from deleted points.
pub struct ValuesToDelete {
    range: (i64, i64),
    rules: Vec<Arc<RollupRule>>,
}

impl ValuesToDelete {
    /// Returns how many rollups have such values.
    pub const fn rollups(&self) -> usize {
        self.rules.len()
    }

    /// Returns how many periods would lose their values, because the deletion covers them whole, and how many would be
    /// calculated again from the points that are left in them, counted once for each rollup. Only periods between the
    /// earliest and the latest point that the database has, in `span`, count, but not all of them need to have values,
    /// so these are the most there can be.
    pub fn periods(&self, span: Option<(i64, i64)>) -> (u64, u64) {
        let Some((oldest, newest)) = span else {
            return (0, 0);
        };
        let (mut removed, mut again) = (0, 0);
        for (rule, values) in self.rules.iter().zip(self.to_stored()) {
            let first = values.start.max(rule.period(oldest));
            let last = values.end.min(rule.period(newest));
            if first > last {
                continue;
            }
            let width = i128::from(rule.rollup.width_ms);
            let count = (i128::from(last) - i128::from(first)) / width + 1;
            let count = u64::try_from(count).unwrap_or(u64::MAX);
            // A period that is left out at either end lies in the deletion whole. Two are never the same one.
            let partial = u64::from(values.recalculate_first && first == values.start)
                + u64::from(values.recalculate_last && last == values.end);
            removed += count - partial;
            again += partial;
        }
        (removed, again)
    }

    /// Returns what the file of deletions holds for them.
    pub fn to_stored(&self) -> Vec<DeletedValues> {
        let (start, end) = self.range;
        let stored = |rule: &Arc<RollupRule>| {
            let mut first = rule.period(start);
            if rule.source().is_some() {
                first = first.max(rule.first_series_period());
            }
            let last = rule.period(end);
            DeletedValues {
                name: rule.rollup.name.clone(),
                functions: rule.rollup.functions,
                start: first,
                end: last,
                recalculate_first: first < start || (first == last && end < rule.period_end(end)),
                recalculate_last: first < last && end < rule.period_end(end),
                output: rule.rollup.output,
            }
        };
        self.rules.iter().map(stored).collect()
    }

    /// Returns what the file of deletions holds on a server that doesn't decide whether to carry the deletion out, since
    /// its primary did, or its log has it. If points are gone here that a period would have to be calculated again from,
    /// that isn't asked for: whatever is left would give a wrong value. The values of the period go all the same, and
    /// the primary sends new ones. Returns the names of the rollups with such periods as well.
    pub fn to_stored_if_known(
        &self,
        progress: &[RollupProgress],
    ) -> (Vec<DeletedValues>, Vec<String>) {
        let mut stored = self.to_stored();
        let mut unknown = Vec::new();
        for (rule, values) in self.rules.iter().zip(&mut stored) {
            let mut progress = progress.iter();
            let progress = progress.find(|progress| progress.number == rule.number);
            let frozen = progress.map_or(i64::MIN, |progress| progress.frozen);
            let (first, last) = (values.recalculate_first, values.recalculate_last);
            values.recalculate_first &= values.start >= frozen;
            values.recalculate_last &= values.end >= frozen;
            if (first, last) != (values.recalculate_first, values.recalculate_last) {
                unknown.push(values.name.clone());
            }
        }
        (stored, unknown)
    }

    /// Fails if a value would have to be calculated again whose points are gone.
    pub fn check_frozen(&self, progress: &[RollupProgress]) -> Result<(), EngineError> {
        for (rule, values) in self.rules.iter().zip(self.to_stored()) {
            let mut progress = progress.iter();
            let progress = progress.find(|progress| progress.number == rule.number);
            let Some(RollupProgress { frozen, .. }) = progress else {
                continue;
            };
            if (values.recalculate_first && values.start < *frozen)
                || (values.recalculate_last && values.end < *frozen)
            {
                return Err(EngineError::RollupFrozen {
                    name: rule.rollup.name.clone(),
                    range: self.whole_periods(),
                });
            }
        }
        Ok(())
    }

    /// Returns the smallest larger range that has only whole periods of every rollup.
    fn whole_periods(&self) -> Option<(i64, i64)> {
        let (mut start, mut end) = self.range;
        // The widths can be such that only a very long range has that.
        for _ in 0..1000 {
            let starts = self.rules.iter().map(|rule| rule.period(start));
            let ends = self.rules.iter().map(|rule| rule.period_end(end));
            let next = (starts.min()?, ends.max()?);
            if next == (start, end) {
                return (start > i64::MIN && end < i64::MAX).then_some(next);
            }
            (start, end) = next;
        }
        None
    }
}

fn name_in_use(name: &str) -> EngineError {
    EngineError::RollupName(format!(
        "there are series with the name `{name}` already. Give the rollup another one with AS"
    ))
}

#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod tests;
