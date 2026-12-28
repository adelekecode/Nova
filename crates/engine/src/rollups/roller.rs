//! The thread that keeps the values of rollups up to date.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nova_query::Cancellation;
use nova_storage::{RollupProgress, Segment, WalError};
use nova_types::{Selector, SeriesKey};
use tracing::{debug, warn};

use super::{
    RollupRule, SERIES_PER_LOCK,
    round::Halt,
    round::Round,
    told::{Said, Unsaid},
};
use crate::{
    Engine, EngineError, Shared,
    checkpoint::Stage,
    deletions::Deletion,
    durability::{BackgroundWatch, Waiter},
};

/// How often to look whether there is something to do, if there are rollups.
const PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(10)
};
/// How long to wait before trying again to create series for which there was no room.
const REFUSED_PERIOD: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(60)
};
/// How often [`Engine::finish_deleted_values`] looks again.
const DELETED_VALUES_LOOK: Duration = Duration::from_millis(5);
/// Most segments whose points are calculated together.
pub const SEGMENTS_PER_ROUND: usize = if cfg!(test) { 3 } else { 16 };

/// Wakes and stops the thread.
#[derive(Default)]
pub struct RollupSignals {
    state: Mutex<State>,
    changed: Condvar,
    /// Ends calculations that are running.
    pub stop: Cancellation,
}

#[derive(Default)]
struct State {
    requested: bool,
    stopping: bool,
    /// How often the thread found nothing to do since the last request.
    #[cfg(test)]
    quiet: u64,
}

impl RollupSignals {
    /// Asks the thread to look for something to do now.
    pub fn request(&self) {
        let mut state = self.lock();
        state.requested = true;
        #[cfg(test)]
        {
            state.quiet = 0;
        }
        self.changed.notify_all();
    }

    pub fn stop(&self) {
        self.stop.cancel();
        self.lock().stopping = true;
        self.changed.notify_all();
    }

    /// Waits for a request, or for some time if there is one. Returns false when the engine closes.
    fn wait(&self, time: Option<Duration>) -> bool {
        let is_quiet = |state: &mut State| !state.stopping && !state.requested;
        let state = self.lock();
        let mut state = if let Some(time) = time {
            let waited = self.changed.wait_timeout_while(state, time, is_quiet);
            waited.unwrap_or_else(PoisonError::into_inner).0
        } else {
            let waited = self.changed.wait_while(state, is_quiet);
            waited.unwrap_or_else(PoisonError::into_inner)
        };
        state.requested = false;
        !state.stopping
    }

    /// Waits for some time, unless the engine closes.
    pub fn rest(&self, time: Duration) {
        let is_running = |state: &mut State| !state.stopping;
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), time, is_running);
    }

    /// Notes that the thread found nothing to do, for tests that wait for that.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "only tests count this")
    )]
    fn note_quiet(&self) {
        #[cfg(test)]
        {
            self.lock().quiet += 1;
        }
    }

    /// Returns whether the thread has looked at everything since the last request, and found nothing to do.
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        let state = self.lock();
        !state.requested && state.quiet >= 2
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the thread knows about a rollup.
struct Work {
    /// Like [`RollupProgress::complete`](nova_storage::RollupProgress::complete), but without the series for which
    /// there is no room.
    complete: i64,
    /// Up to when points had arrived at the last look, by the clock at that time. Unlike `complete`, this goes back with
    /// the clock, so a period ends as soon as ever once a clock that was ahead is right again.
    arrived: i64,
    /// Series whose values could not be created, because a limit is reached.
    refused: BTreeSet<SeriesKey>,
    /// When they were last tried.
    refused_at: Instant,
    /// Whether there are new values that the manifest doesn't know yet.
    is_unrecorded: bool,
    /// When the last round started, on the clock that never jumps.
    last_round: Duration,
}

/// The segments that a rollup isn't done with, at one moment.
struct Left {
    segments: Vec<LeftSegment>,
    /// Every point that arrived before this time is in a segment on disk. Not set if nobody knows.
    arrived: Option<i64>,
}

struct LeftSegment {
    segment: Arc<Segment>,
    closed: Option<i64>,
    is_covered: bool,
    is_in_merge: bool,
}

/// The thread's state.
pub struct Roller {
    shared: Arc<Shared>,
    work: HashMap<u64, Work>,
    /// The rollup with values that a deletion removed, and for which there was no room afterwards.
    missing: Option<String>,
    /// The last deletion when values were calculated again.
    recalculated: u64,
    /// What the records of each rollup said. See [`Shared::log_rounds`].
    told: HashMap<u64, Said>,
    /// The rollups with values that were calculated again after a deletion, which replicas don't know yet.
    settled: BTreeSet<u64>,
}

impl Roller {
    /// Makes sure that the store knows every rollup, shows the values that are there already, and starts to calculate.
    pub fn start(shared: Arc<Shared>) -> Result<JoinHandle<()>, EngineError> {
        shared.add_rollups_to_store()?;
        shared.update_rollup_places();
        shared.show_stored_values();
        let roller = Self {
            shared,
            work: HashMap::new(),
            missing: None,
            recalculated: 0,
            told: HashMap::new(),
            settled: BTreeSet::new(),
        };
        thread::Builder::new()
            .name("nova-rollup".into())
            .spawn(move || roller.run())
            .map_err(|error| WalError::from(error).into())
    }

    fn run(mut self) {
        let shared = Arc::clone(&self.shared);
        let waiter = Waiter::Rollup;
        nova_storage::watch_thread(Arc::new(BackgroundWatch {
            shared: Arc::clone(&shared),
            waiter,
        }));
        loop {
            // Everything the thread does in one turn: calculating and storing values, recording rounds, telling
            // replicas, and calculating again after deletions.
            let started = Instant::now();
            let result = self.work();
            debug!(
                busy = matches!(result, Ok(true)),
                took = ?started.elapsed(),
                "the rollup thread worked"
            );
            let failure = match result {
                Ok(is_busy) if is_busy => None,
                Ok(_) => {
                    shared.rollup_signals.note_quiet();
                    self.refusal()
                }
                Err(Halt::Stopped) => return,
                // Its rule was changed in between.
                Err(Halt::Changed) => {
                    shared.rollup_signals.request();
                    None
                }
                Err(Halt::Failed(failure)) => {
                    // Nothing else can be done before the next attempt.
                    shared.rollup_signals.note_quiet();
                    Some(failure)
                }
            };
            let mut failures = shared.lock_failures();
            if failure.is_some() && failure != failures.rollup {
                warn!(failure, "failed to calculate a rollup");
            }
            failures.rollup = failure;
            drop(failures);
            let has_rollups = shared.rules.get().rollups().has_any();
            if !has_rollups {
                // Nothing happens before the next request.
                shared.rollup_signals.note_quiet();
                shared.rollup_signals.note_quiet();
            }
            if !shared.rollup_signals.wait(has_rollups.then_some(PERIOD)) {
                return;
            }
        }
    }

    /// Returns what is wrong if there is no room for some values.
    fn refusal(&self) -> Option<String> {
        if self.shared.is_following() {
            return self.shared.overdue_round();
        }
        if let Some(name) = &self.missing {
            return Some(format!(
                "a limit on series leaves no room for values of the rollup `{name}` that have to be calculated again \
                 after a deletion. Raise the limit"
            ));
        }
        let rules = self.shared.rules.get();
        rules.rollups().active().find_map(|rule| {
            let refused = &self.work.get(&rule.number)?.refused;
            (!refused.is_empty()).then(|| {
                format!(
                    "a limit on series leaves no room for the values of {} series in the rollup `{}`, so their points \
                     can't expire. Raise the limit, let values expire with KEEP, or use ROLLUP REMOVE",
                    refused.len(),
                    rule.rollup.name
                )
            })
        })
    }

    /// Does everything that can be done now. Returns whether there was something.
    fn work(&mut self) -> Result<bool, Halt> {
        let shared = Arc::clone(&self.shared);
        let rules = shared.rules.get();
        if !rules.rollups().has_any() && shared.deletions().waiting().next().is_none() {
            return Ok(false);
        }
        shared.finish_removing_rollups()?;
        shared.add_rollups_to_store()?;
        shared.update_rollup_places();
        // Also one that isn't a replica anymore can have some left, and its own rounds go on from there.
        shared.use_told_rounds()?;
        if shared.is_following() {
            // The values come from the primary, as writes, and only once it has calculated them.
            shared.show_complete_values();
            return Ok(false);
        }
        self.recalculate()?;
        let rules = shared.rules.get();
        self.work.retain(|&number, _| {
            let rule = rules.rollups().get(number);
            rule.is_some_and(|rule| !rule.is_removed)
        });
        let work = &self.work;
        self.told.retain(|number, _| work.contains_key(number));
        let mut was_busy = false;
        loop {
            let mut is_busy = false;
            let mut failure = None;
            let mut advanced = Vec::new();
            // One that fails must not keep the others from going on.
            for rule in rules.rollups().active() {
                // Until then, a deletion leaves periods without a value, and rounds of many rollups take long.
                if shared.deletions().last_id() > self.recalculated {
                    self.recalculate()?;
                }
                match self.advance(rule) {
                    Ok(has_worked) => {
                        is_busy |= has_worked;
                        advanced.push(&**rule);
                    }
                    Err(halt @ Halt::Failed(_)) => failure = failure.or(Some(halt)),
                    Err(halt) => return Err(halt),
                }
            }
            self.tell(&advanced);
            if let Some(failure) = failure {
                return Err(failure);
            }
            if !is_busy {
                return Ok(was_busy);
            }
            was_busy = true;
            self.recalculate()?;
        }
    }

    /// Lets replicas know how far the rollups are, where that is new. If it fails, the next round tries again.
    fn tell(&mut self, rules: &[&RollupRule]) {
        let unsaid = rules.iter().map(|rule| Unsaid {
            rule,
            said: self.told.remove(&rule.number).unwrap_or_default(),
            is_settled: self.settled.contains(&rule.number),
        });
        let mut unsaid: Vec<_> = unsaid.collect();
        if let Err(error) = self.shared.log_rounds(&mut unsaid) {
            debug!(%error, "couldn't log the finished rounds");
        }
        for Unsaid {
            rule,
            said,
            is_settled,
        } in unsaid
        {
            self.told.insert(rule.number, said);
            if !is_settled {
                self.settled.remove(&rule.number);
            }
        }
    }

    /// Calculates the values from some more segments if it is time for that. Returns whether there may be more to do.
    fn advance(&mut self, rule: &Arc<RollupRule>) -> Result<bool, Halt> {
        let shared = Arc::clone(&self.shared);
        let Some(left) = shared.segments_left(rule) else {
            return Ok(false);
        };
        let now = shared.now();
        let work = self.work.entry(rule.number).or_insert_with(|| {
            let complete = shared.complete_time(rule.number);
            Work {
                complete,
                arrived: complete,
                refused: BTreeSet::new(),
                refused_at: Instant::now(),
                is_unrecorded: false,
                last_round: now.steady,
            }
        });
        let is_open = |left: &LeftSegment| !left.is_covered;
        let Some(first) = left.segments.iter().position(is_open) else {
            if !work.refused.is_empty() && work.refused_at.elapsed() >= REFUSED_PERIOD {
                let segments = left.segments.iter().map(|left| Arc::clone(&left.segment));
                let refused = std::mem::take(&mut work.refused);
                let mut round = Round::new(&shared, rule, work.complete == i64::MIN);
                let result = round.calculate(&segments.collect::<Vec<_>>(), Some(&refused));
                work.refused = if result.is_ok() {
                    std::mem::take(&mut round.refused)
                } else {
                    refused
                };
                work.refused_at = Instant::now();
                work.is_unrecorded = true;
                result?;
            }
            work.arrived = work.arrived.max(left.arrived.unwrap_or(i64::MIN));
            work.finish(&shared, rule, left.arrived)?;
            return Ok(false);
        };

        let is_catching_up = work.complete == i64::MIN;
        // An earlier one is there only after the clock was set back.
        let is_another = |time| rule.period(time) != rule.period(work.arrived);
        let width = Duration::from_millis(rule.rollup.width_ms.unsigned_abs());
        let is_low = shared.disk_shortage().is_some();
        let is_due = is_catching_up
            || is_low
            || left.arrived.is_none_or(is_another)
            // In case that the clock was set back within a period.
            || now.steady.saturating_sub(work.last_round) >= width;
        // Moving points to disk needs the same space, and frees memory.
        let has_to_wait = is_low && shared.read_memory().sealed_count() > 0;
        let next = left.segments[first..].iter();
        let next = next.take_while(|left| is_open(left) && !left.is_in_merge);
        let next: Vec<_> = next
            .take(SEGMENTS_PER_ROUND)
            .map(|left| Arc::clone(&left.segment))
            .collect();
        if !is_due || has_to_wait || next.is_empty() || !shared.claim(&next) {
            return Ok(false);
        }

        work.last_round = now.steady;
        let started = Instant::now();
        let mut round = Round::new(&shared, rule, is_catching_up);
        let result = round.calculate(&next, None);
        work.refused.append(&mut round.refused);
        let mut files = shared.lock_files();
        files.notes.start_round(&[]);
        if result.is_ok() {
            for segment in &next {
                files.notes.cover(segment, rule.number);
            }
            work.is_unrecorded = true;
        }
        drop(files);
        // A merge may have waited for it.
        shared.signals.request();
        result?;
        debug!(
            rollup = rule.rollup.name,
            segments = next.len(),
            took = ?started.elapsed(),
            "calculated the values of a rollup"
        );
        let rest = &left.segments[first + next.len()..];
        let complete = match rest.iter().find(|left| is_open(left)) {
            None => left.arrived,
            // Nothing is shown before there is everything.
            Some(_) if is_catching_up => None,
            Some(_) => left.segments[first + next.len() - 1].closed,
        };
        work.arrived = complete.unwrap_or(work.arrived);
        work.finish(&shared, rule, complete)?;
        Ok(true)
    }

    /// Calculates values again that a deletion has removed although some of their points are left.
    fn recalculate(&mut self) -> Result<(), Halt> {
        self.missing = None;
        let shared = &self.shared;
        let deletions = shared.deletions();
        self.recalculated = deletions.last_id();
        let waiting = deletions.waiting().flat_map(|deletion| {
            let values = deletion.waiting_values();
            values.map(move |values| (deletion, values))
        });
        for (deletion, values) in waiting {
            let rules = shared.rules.get();
            let mut rollups = rules.rollups().active();
            // If it was removed, its values are ordinary series, and stay as they are.
            let rule = rollups.find(|rule| rule.rollup.name == values.name);
            if let Some(rule) = rule {
                #[cfg(test)]
                shared.reach(Stage::RollupRecalculation)?;
                let mut periods = Vec::new();
                if values.recalculate_first {
                    periods.push((values.start, values.start));
                }
                if values.recalculate_last {
                    periods.push((values.end, values.end));
                }
                let mut round = Round::new(shared, rule, false);
                round.calculate_again(&shared.selected(rule, deletion), &periods)?;
                if !round.refused.is_empty() {
                    self.missing = Some(values.name.clone());
                    continue;
                }
                shared.sync_values()?;
            }
            let mut files = shared.settled_files()?;
            if files.notes.is_backup_starting {
                return Ok(());
            }
            let number = rule.map(|rule| rule.number);
            shared.finish_recalculation(&mut files, deletion.id(), (&values.name, number))?;
            drop(files);
            let mut rollups = rules.rollups().active();
            if let Some(rule) = rollups.find(|rule| rule.rollup.name == values.name) {
                self.settled.insert(rule.number);
            }
            // Points may have waited for this before they can expire.
            shared.signals.request();
        }
        Ok(())
    }
}

impl Engine {
    /// Waits until the values of rollups are calculated again that the deletions so far have removed although some of
    /// their points are left, but no longer than `limit`. Returns whether they are.
    ///
    /// A primary does this before it hands over to a replica. That can have removed the expired points among them already,
    /// and then it can't calculate these values itself.
    #[must_use]
    pub fn finish_deleted_values(&self, limit: Duration) -> bool {
        let shared = &self.shared;
        let last = shared.deletions().last_id();
        let is_waiting = || {
            let deletions = shared.deletions();
            let mut waiting = deletions.waiting();
            waiting.any(|deletion| deletion.id() <= last)
        };
        let until = Instant::now() + limit;
        while is_waiting() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            shared.rollup_signals.request();
            thread::sleep(left.min(DELETED_VALUES_LOOK));
        }
        true
    }
}

impl Work {
    /// Records that the rollup is done with more segments, if it is, and that it is complete up to some time.
    fn finish(
        &mut self,
        shared: &Shared,
        rule: &RollupRule,
        complete: Option<i64>,
    ) -> Result<(), Halt> {
        if self.refused.is_empty() && shared.record_round(rule.number, self.is_unrecorded)? {
            self.is_unrecorded = false;
        }
        let Some(complete) = complete else {
            return Ok(());
        };
        self.complete = self.complete.max(complete);
        if let Some(newest) = shared.newest() {
            rule.show_complete(self.complete, newest);
        }
        if self.refused.is_empty() && !self.is_unrecorded {
            let store = &mut shared.lock_files().store;
            // If there is no such rollup anymore, this doesn't matter.
            let _ = store.note_rollup_times(rule.number, self.complete, i64::MIN);
        }
        Ok(())
    }
}

impl RollupRule {
    /// Shows the values of periods that ended before a rollup was complete, given the newest point of the database.
    fn show_complete(&self, complete: i64, newest: i64) {
        // The clock can be ahead.
        let last = self.period(complete.min(newest)).saturating_sub(1);
        self.times.show_until(last);
    }
}

impl Shared {
    /// Shows the values that earlier starts have stored, before anything can be read. The thread finds out how far each
    /// rollup is only once all points that it lacks are on disk, which can take until the next segment is written.
    /// Until then, values whose points have expired would be missing, since they can't be calculated.
    fn show_stored_values(&self) {
        self.show_frozen_values(self.lock_files().store.rollups());
        self.show_complete_values();
    }

    /// Shows the values of the periods that ended before each rollup was complete, as the manifest has it. On a replica,
    /// that is what its primary said last. Later periods can have values too, but maybe only of a part of their points,
    /// since a round also stores the period that hasn't ended.
    fn show_complete_values(&self) {
        let Some(newest) = self.newest() else {
            return;
        };
        let rules = self.rules.get();
        for progress in self.lock_files().store.rollups() {
            // A new rollup has caught up with nothing yet.
            if progress.complete > i64::MIN
                && let Some(rule) = rules.rollups().get(progress.number)
            {
                rule.show_complete(progress.complete, newest);
            }
        }
    }

    /// Shows the values that can't change anymore because points of their periods are gone. The last of these periods
    /// can still be hidden if nothing was written until its points had expired: the first new point lets them go, and
    /// the next round may only come minutes later.
    pub fn show_frozen_values(&self, rollups: &[RollupProgress]) {
        let newest = self.newest().unwrap_or(i64::MIN);
        let rules = self.rules.get();
        for progress in rollups {
            let (Some(rule), Some(last)) = (
                rules.rollups().get(progress.number),
                progress.frozen.checked_sub(1),
            ) else {
                continue;
            };
            // A replica removes points without its rollups, also of a period that hasn't ended.
            let ended = rule.period(progress.complete.max(newest)).saturating_sub(1);
            rule.times.show_until(rule.period_end(last).min(ended));
        }
    }

    /// Returns the segments that a rollup isn't done with, oldest first, or `None` if it was removed.
    fn segments_left(&self, rule: &RollupRule) -> Option<Left> {
        // In this order. Whatever isn't in memory afterwards, but arrived before, is on disk.
        let now = self.now().wall;
        let is_in_memory = self.has_points_in_memory(rule);
        let files = self.lock_files();
        let (store, notes) = (&files.store, &files.notes);
        let mut progress = store.rollups().iter();
        let progress = progress.find(|progress| progress.number == rule.number)?;
        let (live, last) = (store.segments(), self.read_memory().disk().last().cloned());
        // One that was just written can be missing.
        let is_listed =
            live.last().map(|last| last.path()) == last.as_ref().map(|last| last.path());
        let arrived = if is_listed && !is_in_memory {
            Some(now)
        } else {
            live.last().and_then(|last| notes.closed(last))
        };
        // Live segments that can't be read count among those that it is done with, but they aren't in `live`.
        let done = store.readable_before(progress.done_segments);
        let mut segments: Vec<_> = live[done..]
            .iter()
            .map(|segment| LeftSegment {
                closed: notes.closed(segment),
                is_covered: notes.is_covered(segment, rule.number),
                is_in_merge: notes.is_in_merge(segment),
                segment: Arc::clone(segment),
            })
            .collect();
        drop(files);
        // Those that have no points for it are done already. Looking at all series can take long.
        for left in segments.iter_mut().filter(|left| !left.is_covered) {
            let mut series = left.segment.series();
            if !series.any(|series| rule.selects(series.key())) {
                left.is_covered = true;
                let notes = &mut self.lock_files().notes;
                notes.note_unconcerned(&left.segment, rule.number);
            }
        }
        Some(Left { segments, arrived })
    }

    pub(super) fn complete_time(&self, number: u64) -> i64 {
        let files = self.lock_files();
        let mut progress = files.store.rollups().iter();
        let progress = progress.find(|progress| progress.number == number);
        progress.map_or(i64::MIN, |progress| progress.complete)
    }

    /// Prevents that some segments are replaced. Returns false if that happens already.
    fn claim(&self, segments: &[Arc<Segment>]) -> bool {
        let mut files = self.lock_files();
        let live = files.store.segments();
        let is_free = |segment: &Arc<Segment>| {
            live.iter().any(|live| Arc::ptr_eq(live, segment)) && !files.notes.is_in_merge(segment)
        };
        let are_free = segments.iter().all(is_free);
        if are_free {
            files.notes.start_round(segments);
        }
        are_free
    }

    /// Makes the values durable that were written so far. Writes go on meanwhile.
    ///
    /// After a failure, a log can lack some of them although the system reports success later. Then they are durable
    /// only once the points of that log are in segments, and until then, this fails.
    pub(super) fn sync_values(&self) -> Result<(), Halt> {
        self.sync_beside_writes(true)?;
        let log = self.lock_log();
        let (is_suspect, doubted_before) = (log.is_suspect, log.doubted_before);
        drop(log);
        if is_suspect || self.lock_files().store.first_log() < doubted_before {
            self.signals.request();
            return Err(Halt::Failed(
                "a failure may have cost the log some values, so the round is recorded only once they are in segments"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Records with which segments a rollup is done. Returns false if that isn't possible now, or not worthwhile because
    /// there are no new values. It isn't possible while a merge holds some of them, so that they are recorded once the
    /// merge is over, even if there are few of them.
    fn record_round(&self, number: u64, has_values: bool) -> Result<bool, Halt> {
        let covered = |files: &crate::deletions::Files| {
            let mut progress = files.store.rollups().iter();
            let Some(done) = progress.find(|progress| progress.number == number) else {
                return (Vec::new(), false);
            };
            // It can't be done with a segment that can't be read, nor with any after it.
            let mut next = files
                .store
                .readable_after(done.done_segments)
                .iter()
                .peekable();
            let is_covered = |segment: &Arc<Segment>| files.notes.is_covered(segment, number);
            let is_in_merge = |segment: &Arc<Segment>| files.notes.is_in_merge(segment);
            let mut segments = Vec::new();
            while let Some(segment) =
                next.next_if(|segment| is_covered(segment) && !is_in_merge(segment))
            {
                segments.push(Arc::clone(segment));
            }
            let is_held = next
                .peek()
                .is_some_and(|segment| is_covered(segment) && is_in_merge(segment));
            (segments, is_held)
        };
        let (found, is_held) = covered(&self.lock_files());
        if (!has_values && found.len() < SEGMENTS_PER_ROUND) || (found.is_empty() && is_held) {
            return Ok(false);
        }
        // First, since the manifest must not know about values that could still be lost.
        self.sync_values()?;
        self.reach(Stage::RollupWritten)?;
        let mut files = self.settled_files()?;
        if files.notes.is_backup_starting {
            return Ok(false);
        }
        let (segments, is_held) = covered(&files);
        if !segments.is_empty() {
            let files = &mut *files;
            self.with_reserve(|| Ok(files.store.finish_rollup_round(number, &segments)?))?;
            let places = Self::rollup_places(files, self.read_memory().disk_segments());
            // Not while a read that waits for no round finds the series with values.
            let recording = self
                .round_records
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.write_memory()
                .note_recorded_rounds(Some(number), places);
            drop(recording);
            self.reach(Stage::RollupRecorded)?;
        }
        Ok(!is_held)
    }

    /// Returns the series that a rollup selects and a deletion includes.
    fn selected(&self, rule: &RollupRule, deletion: &Deletion) -> Vec<Arc<SeriesKey>> {
        let selector: &Selector = &rule.rollup.selector;
        let ids = self.read_memory().index.select_without_patterns(selector);
        let mut selected = Vec::new();
        for ids in ids.chunks(SERIES_PER_LOCK) {
            let memory = self.read_memory();
            let keys = ids.iter().filter_map(|&id| memory.index.shared_key(id));
            let keys: Vec<_> = keys.collect();
            drop(memory);
            let includes =
                |key: &Arc<SeriesKey>| rule.selects(key) && deletion.target().includes(key);
            selected.extend(keys.into_iter().filter(includes));
        }
        selected
    }
}
