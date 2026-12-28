//! Rounds that the log says are finished, so that a replica knows which points the values of its rollups have.
//!
//! The values of a round come to a replica as writes. Which points they were calculated from only the primary knows, so
//! it writes a record after them: every change up to a position is in the values. Both servers have the same changes at
//! the same positions, but not the same segments. So the replica notes where each of its own segments ends, and is done
//! with those that end at or before that position. From then on, it reads like its primary: values that are complete are
//! read as they are, and what came later is calculated from the points.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use nova_storage::{Change, RollupProgress, Segment, WalFrame, read_changes};
use tracing::{debug, warn};

use super::{RollupRule, needs::first_waiting, round::Halt};
use crate::{
    ActiveLog, EngineError, Shared, commands::Command, deletions::Files, last_change::Place, logs,
    retention::Cutoffs,
};

/// How far a rollup is on the server that calculates it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinishedRound {
    pub name: String,
    /// See [`StoredRollup::set_at`](nova_storage::StoredRollup::set_at): another rollup can have had the same name.
    pub set_at: u64,
    /// The values have every change up to this position. Zero if the primary doesn't know, as right after its start.
    pub covered: u64,
    /// Every point that arrived before this time on the primary's clock is in the values.
    pub complete: i64,
    /// Values of periods that start before this time can't change anymore.
    pub frozen: i64,
    /// Whether the values were calculated again that every deletion so far had removed.
    pub is_settled: bool,
}

/// What the log said about a rollup.
#[derive(Clone, Copy, Debug)]
struct Told {
    covered: u64,
    complete: i64,
    frozen: i64,
    /// The number of the log in which the last record was that said that no deletion waits. A deletion begins a log, so
    /// those of this log and of earlier ones came before the record.
    settled: Option<u64>,
    /// Whether the manifest knows what the record said.
    is_in_use: bool,
    /// When the last record came, on the clock that never jumps.
    at: Duration,
}

/// What the log said about the rollups, by their numbers.
#[derive(Debug)]
pub struct Rounds {
    /// Held only briefly, and no other lock is taken meanwhile.
    told: Mutex<HashMap<u64, Told>>,
    /// The end of the log when it got its position. Every point that the server had then came before that.
    opened_at: AtomicU64,
}

impl Default for Rounds {
    fn default() -> Self {
        Self {
            told: Mutex::default(),
            opened_at: AtomicU64::new(UNKNOWN),
        }
    }
}

/// What [`Rounds::opened_at`] holds while the log has no position.
const UNKNOWN: u64 = u64::MAX;

impl Rounds {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Told>> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes where the log ends, before anything is written with positions.
    pub fn open_at(&self, position: u64) {
        self.opened_at.store(position, Relaxed);
    }

    /// Returns the end of the log when it got its position, if it has one.
    fn opened_at(&self) -> Option<u64> {
        Some(self.opened_at.load(Relaxed)).filter(|&position| position != UNKNOWN)
    }

    /// Returns the numbers of the rollups of which records say how far they are.
    pub fn in_use(&self) -> HashSet<u64> {
        let told = self.lock();
        let in_use = told.iter().filter(|(_, told)| told.is_in_use);
        in_use.map(|(&number, _)| number).collect()
    }
}

/// Returns how far a rollup is, and the position that its values cover, or zero if nobody knows it.
fn covered_by(files: &Files, number: u64) -> Option<(RollupProgress, u64)> {
    let mut progress = files.store.rollups().iter();
    let progress = progress.find(|progress| progress.number == number)?;
    let done = files.store.readable_before(progress.done_segments);
    let last = files.store.segments()[..done].last();
    let end = last.and_then(|segment| files.notes.end(segment));
    Some((*progress, end.unwrap_or(0)))
}

impl FinishedRound {
    /// Returns whether this is about a rollup of this server that has the same name. `at` is the position before the
    /// record.
    const fn is_of(&self, rule: &RollupRule, at: u64) -> bool {
        match (self.set_at, rule.set_at) {
            // The primary had it before it noted positions. Then it is this one if it was here before the record: had
            // it been removed since, this server would have removed it too.
            (0, here) => here <= at,
            (there, here) => there == here,
        }
    }
}

impl ActiveLog {
    /// Returns the position after the last change, if the log has one.
    pub fn end_position(&self) -> Option<u64> {
        self.position.map(|position| position + self.changes)
    }
}

/// What the last record of a rollup said, on the server that writes them.
#[derive(Clone, Copy, Debug)]
pub struct LastRound {
    covered: u64,
    complete: i64,
    /// The newest point of the database when the values last got new points. None of them is of a later period.
    newest: i64,
}

impl Default for LastRound {
    fn default() -> Self {
        Self {
            covered: 0,
            complete: i64::MIN,
            newest: i64::MIN,
        }
    }
}

impl LastRound {
    /// Returns whether a later complete time shows values on replicas that were hidden until now, because their period
    /// hadn't ended.
    fn hides_until(&self, rule: &RollupRule, complete: i64) -> bool {
        let hidden = rule.period(self.complete);
        self.complete > i64::MIN
            && hidden <= rule.period(self.newest)
            && hidden < rule.period(complete)
    }
}

/// What the records of a rollup said so far, on the server that writes them.
#[derive(Debug, Default)]
pub struct Said {
    /// What the last one in the log said.
    logged: LastRound,
    /// What the one says that waits for the next points, and whether it is in the log by now.
    waiting: Option<(LastRound, Arc<AtomicBool>)>,
}

impl Said {
    /// Finds out what became of the record that waited. It can have gone without getting into the log, with a command or
    /// a new log, or because the write failed that took it along. Then the last one in the log counts again, so that
    /// another record is made.
    fn settle(&mut self) {
        if let Some((last, is_logged)) = &mut self.waiting
            // Otherwise the record still waits, or a write has it right now.
            && let Some(is_logged) = Arc::get_mut(is_logged)
        {
            if *is_logged.get_mut() {
                self.logged = *last;
            }
            self.waiting = None;
        }
    }

    /// Returns what replicas know, or will know with the next points.
    fn last(&self) -> LastRound {
        self.waiting.as_ref().map_or(self.logged, |(last, _)| *last)
    }
}

/// A record that goes into the log with the next points.
pub struct WaitingRound {
    number: u64,
    frame: WalFrame,
    is_logged: Arc<AtomicBool>,
}

/// Records that a write takes along.
#[must_use = "they count as said only once they are in the log"]
pub struct TakenRounds(Vec<Arc<AtomicBool>>);

impl TakenRounds {
    /// Notes that the write is in the log, with the records. The caller still holds the log.
    pub fn note_logged(self) {
        for is_logged in self.0 {
            is_logged.store(true, Relaxed);
        }
    }
}

/// A rollup that may need a record.
pub struct Unsaid<'a> {
    pub rule: &'a RollupRule,
    pub said: Said,
    /// Whether a deletion waited for this rollup and doesn't anymore, which is worth a record too.
    pub is_settled: bool,
}

/// While its series are quiet, a rollup gets no new values, but its complete time goes on. Replicas get that once its
/// last period has ended, since they hide the values of that one until then. After that, they get it at most this
/// often, or once for each period if that is longer, since expired points wait for it there.
const COMPLETE_EVERY_MS: i64 = 60 * 60 * 1000;
/// After how long without a record a replica says that its expired points wait, or after two periods if that is longer.
const OVERDUE_MS: i64 = 24 * 60 * 60 * 1000;

impl Shared {
    /// Returns the numbers of the rollups of which the primary says how far they are, or `None` if this is no follower.
    pub fn rollups_told(&self) -> Option<HashSet<u64>> {
        let is_following = self.is_following();
        is_following.then(|| self.following.rounds.in_use())
    }

    /// Returns the rollups whose rounds expired points of a follower wait for, or `None` if this isn't one, so that they
    /// wait for all.
    ///
    /// Nobody would ever say that a rollup doesn't need a point anymore if the primary doesn't say how far it is. And a
    /// follower can't make its primary calculate values sooner, as a primary does itself on a disk that is almost full.
    /// The values come from there anyway, so room goes first then.
    pub fn rollups_waited_for(&self) -> Option<HashSet<u64>> {
        let told = self.rollups_told()?;
        let is_short = self.disk_shortage().is_some();
        Some(if is_short { HashSet::new() } else { told })
    }

    /// Makes a follower whose disk is almost full stop waiting for the values of periods that a deletion cut, if their
    /// points have expired and only wait for that. It stores this before any of the points go: otherwise, it would
    /// calculate a wrong value from those that are left if it became the primary. The values still come from its primary.
    /// Returns whether there were any.
    pub fn give_up_waiting_values(&self, expired: &Cutoffs) -> Result<bool, EngineError> {
        if !self.is_following()
            || self.disk_shortage().is_none()
            || self.deletions().waiting().next().is_none()
        {
            return Ok(false);
        }
        let mut files = self.settled_files()?;
        if files.notes.is_backup_starting {
            return Ok(false);
        }
        let mut found = Vec::new();
        for deletion in self.deletions().waiting() {
            for values in deletion.waiting_values() {
                let mut rules = expired.rollups().active();
                let Some(rule) = rules.find(|rule| rule.rollup.name == values.name) else {
                    continue;
                };
                let first = first_waiting(rule, values);
                let mut series = files
                    .store
                    .segments()
                    .iter()
                    .flat_map(|segment| segment.series());
                let is_kept = series.any(|series| {
                    let last = expired.of(series.key()).saturating_sub(1);
                    first <= last
                        && deletion.target().includes(series.key())
                        && series.blocks(first, last).len() > 0
                });
                if is_kept {
                    found.push((deletion.id(), values.name.clone(), rule.number));
                }
            }
        }
        for (id, name, number) in &found {
            self.finish_recalculation(&mut files, *id, (name, Some(*number)))?;
            warn!(
                rollup = name,
                "the disk is almost full, so expired points go before the rollup has calculated the periods again that a \
                 deletion cut; until the primary sends their values, these periods have none"
            );
        }
        Ok(!found.is_empty())
    }

    /// Writes a record of how far each of these rollups is, for replicas, and notes what it said. Those of which nobody
    /// needs one get none. All go into the log at once, so that they take one synchronization together.
    ///
    /// If only the complete time of a rollup has moved, its record waits for the next points, since nothing can expire
    /// before those come. So a quiet server synchronizes nothing for these records.
    pub fn log_rounds(&self, rollups: &mut [Unsaid<'_>]) -> Result<(), EngineError> {
        if self.replication.get().is_none() || self.is_following() {
            return Ok(());
        }
        let newest = self.newest();
        // Nothing expires later than the newest point, so without new ones, nothing waits for a later time.
        let shown = |complete: i64| newest.map_or(i64::MIN, |newest| newest.min(complete));
        let is_later = |files: &Files, unsaid: &Unsaid<'_>| {
            let (rule, last) = (unsaid.rule, unsaid.said.last());
            let every = rule.rollup.width_ms.max(COMPLETE_EVERY_MS);
            covered_by(files, rule.number).is_some_and(|(progress, covered)| {
                let complete = shown(progress.complete);
                covered > last.covered
                    || complete > last.complete.saturating_add(every)
                    || last.hides_until(rule, complete)
            })
        };
        for unsaid in &mut *rollups {
            unsaid.said.settle();
        }
        {
            let files = self.lock_files();
            let mut rollups = rollups.iter();
            if !rollups.any(|unsaid| unsaid.is_settled || is_later(&files, unsaid)) {
                return Ok(());
            }
        }
        // From here on, no change can come in between, so this holds for everything before the records.
        let mut log = self.lock_log();
        if log.is_closed {
            return Err(EngineError::Closed);
        }
        // Another server can have become the primary meanwhile, and a record would take the place of one of its changes.
        if self.is_following() {
            return Ok(());
        }
        self.leave_suspect_log(&mut log)?;
        let rules = self.rules.get();
        let (mut frames, mut said) = (Vec::new(), Vec::new());
        let files = self.lock_files();
        for unsaid in rollups {
            let number = unsaid.rule.number;
            let current = rules.rollups().get(number);
            let Some(current) = current.filter(|current| !current.is_removed) else {
                continue;
            };
            // A write or a command can have come first.
            unsaid.said.settle();
            let is_later = is_later(&files, unsaid);
            let before = unsaid.said.last();
            let Some((progress, covered)) = covered_by(&files, number) else {
                continue;
            };
            let is_settled = !self.has_waiting_values(&current.rollup.name, u64::MAX);
            let is_urgent = covered > before.covered || (unsaid.is_settled && is_settled);
            if !is_urgent && !is_later {
                continue;
            }
            let round = FinishedRound {
                name: current.rollup.name.clone(),
                set_at: current.set_at,
                // Merges and removed segments can hide where the last one ended.
                covered: covered.max(before.covered),
                complete: progress.complete,
                frozen: progress.frozen,
                // A deletion may come before one that waits.
                is_settled: is_settled && is_urgent,
            };
            // The first record can't say yet what the values have, since nobody knows where earlier segments ended.
            let has_new_values = covered > before.covered || before.complete == i64::MIN;
            let last = LastRound {
                covered: round.covered,
                complete: shown(round.complete),
                newest: newest.filter(|_| has_new_values).unwrap_or(before.newest),
            };
            let frame = WalFrame::with_command(&Command::FinishRound(round).encode()?)?;
            log.waiting_rounds
                .retain(|waiting| waiting.number != number);
            if is_urgent {
                frames.push(frame);
                said.push((unsaid, last));
            } else {
                let is_logged = Arc::new(AtomicBool::new(false));
                unsaid.said.waiting = Some((last, Arc::clone(&is_logged)));
                log.waiting_rounds.push(WaitingRound {
                    number,
                    frame,
                    is_logged,
                });
            }
        }
        drop(files);
        // No file follows them, so in the fast mode they wait for the next synchronization, as writes do.
        self.append(&mut log, &frames)?;
        for (unsaid, last) in said {
            unsaid.said = Said {
                logged: last,
                waiting: None,
            };
            unsaid.is_settled = false;
        }
        Ok(())
    }

    /// Adds the records that wait for the next points to those. The caller says once they are in the log.
    pub fn add_waiting_rounds(
        &self,
        log: &mut ActiveLog,
        points: &mut Vec<WalFrame>,
    ) -> TakenRounds {
        let mut taken = Vec::new();
        if points.is_empty() {
            return TakenRounds(taken);
        }
        let waiting = std::mem::take(&mut log.waiting_rounds);
        // A replica has only what its primary wrote.
        if !self.is_following() {
            for round in waiting {
                points.push(round.frame);
                taken.push(round.is_logged);
            }
        }
        TakenRounds(taken)
    }

    /// Returns whether a deletion of a log up to `last_log` removed values of a rollup that nobody has calculated again.
    fn has_waiting_values(&self, name: &str, last_log: u64) -> bool {
        self.deletions().waiting().any(|deletion| {
            !deletion.concerns_logs_from(last_log)
                && deletion.waiting_values().any(|values| values.name == name)
        })
    }

    /// Notes what a record says about a rollup of this server. The thread that calculates rollups on a primary uses it.
    /// One about a rollup that this server doesn't have, or that isn't the same, changes nothing.
    pub fn note_round(&self, round: &FinishedRound, at: u64, log: u64) {
        let rules = self.rules.get();
        let mut active = rules.rollups().active();
        let rule = active.find(|rule| rule.rollup.name == round.name);
        // No primary writes one about changes that come after it.
        let rule = rule.filter(|_| round.covered <= at);
        let Some(rule) = rule.filter(|rule| round.is_of(rule, at)) else {
            debug!(rollup = round.name, "a finished round is of another rollup");
            return;
        };
        let settled = round.is_settled.then_some(log);
        let now = self.now();
        let mut told = self.following.rounds.lock();
        let told = told.entry(rule.number).or_insert(Told {
            covered: 0,
            complete: i64::MIN,
            frozen: i64::MIN,
            settled: None,
            is_in_use: false,
            at: Duration::ZERO,
        });
        told.at = now.steady;
        told.covered = told.covered.max(round.covered);
        told.complete = told.complete.max(round.complete);
        told.frozen = told.frozen.max(round.frozen);
        told.settled = told.settled.max(settled);
        self.rollup_signals.request();
    }

    /// Returns why expired points of a follower are still there, if its primary hasn't said for long that a rollup has
    /// them. The primary says in its own status what keeps it from calculating the values.
    pub fn overdue_round(&self) -> Option<String> {
        let rules = self.rules.get();
        let now = self.now();
        let told: Vec<(u64, Told)> = {
            let told = self.following.rounds.lock();
            let in_use = told.iter().filter(|(_, told)| told.is_in_use);
            in_use.map(|(&number, &told)| (number, told)).collect()
        };
        let time = now.wall.min(self.newest()?).min(self.removal_time()?);
        let cutoffs = Cutoffs::new(Arc::clone(&rules), time);
        told.into_iter().find_map(|(number, told)| {
            let rule = rules.rollups().get(number).filter(|rule| !rule.is_removed)?;
            let quiet = now.steady.saturating_sub(told.at);
            // Records can wait for the next points, so it takes longer on a primary that rarely gets any.
            let every = 2 * rule.rollup.width_ms.max(OVERDUE_MS / 2).unsigned_abs();
            if quiet <= Duration::from_millis(every) {
                return None;
            }
            let files = self.lock_files();
            let (progress, _) = covered_by(&files, number)?;
            let waiting = files.store.readable_after(progress.done_segments).to_vec();
            drop(files);
            let mut series = waiting.iter().flat_map(|segment| segment.series());
            let has_expired = series.any(|series| {
                let last = cutoffs.of(series.key()).saturating_sub(1);
                rule.selects(series.key()) && series.blocks(i64::MIN, last).len() > 0
            });
            has_expired.then(|| {
                format!(
                    "the primary hasn't said for {} minutes that the values of the rollup `{}` have all points, so \
                     points of its series that have expired are still there. The status of the primary says what keeps \
                     it from calculating them",
                    quiet.as_secs() / 60,
                    rule.rollup.name
                )
            })
        })
    }

    /// Finds the records in the logs that a start replays, since what they said is lost otherwise until the next ones.
    /// Returns how many changes the last log has, and where the last one is.
    ///
    /// The last log must belong to a stream. In others, positions mean something else.
    pub fn note_logged_rounds(
        &self,
        last_log: u64,
        stream: [u8; 16],
    ) -> Result<(u64, Option<Place>), EngineError> {
        let has_rollups = self.rules.get().rollups().has_any();
        let first = if has_rollups {
            self.lock_files().store.first_log()
        } else {
            last_log
        };
        let (mut changes, mut last_change) = (0, None);
        for number in first..=last_log {
            let path = logs::path(&self.directory, number);
            if number < last_log && !path.exists() {
                continue;
            }
            let (mut position, mut rounds) = (None, Vec::new());
            (changes, last_change) = (0, None);
            let mut offset = 0;
            let read = read_changes(&path, 0, u64::MAX, |after, change| {
                match change {
                    Change::Position(at) => {
                        position = Some(at.position).filter(|_| at.stream == stream);
                    }
                    Change::Write(_) => {
                        let command = change.command().filter(|_| has_rollups);
                        let command = command.filter(|command| Command::is_round(command));
                        if let Some(Ok(Command::FinishRound(round))) = command.map(Command::decode)
                        {
                            rounds.push((round, changes));
                        }
                        changes += 1;
                        last_change = Some(Place { offset, changes: 1 });
                    }
                }
                offset = after;
                true
            });
            match read {
                Ok(_) => {}
                // The replay has dealt with it.
                Err(error) if number < last_log => warn!(%error, log = number, "a log has damage"),
                Err(error) => return Err(error.into()),
            }
            for (round, before) in rounds {
                if let Some(position) = position {
                    self.note_round(&round, position + before, number);
                }
            }
        }
        Ok((changes, last_change))
    }

    /// Does what the records said, as far as that is possible now: records which segments the rollups are done with, and
    /// which deletions don't wait for them anymore.
    pub fn use_told_rounds(&self) -> Result<(), Halt> {
        let rules = self.rules.get();
        let told: Vec<(u64, Told)> = {
            let mut told = self.following.rounds.lock();
            told.retain(|&number, _| {
                let rule = rules.rollups().get(number);
                rule.is_some_and(|rule| !rule.is_removed)
            });
            told.iter().map(|(&number, &told)| (number, told)).collect()
        };
        for (number, told) in told {
            let Some(rule) = rules.rollups().get(number) else {
                continue;
            };
            self.use_told_round(rule, told)?;
        }
        Ok(())
    }

    fn use_told_round(&self, rule: &RollupRule, told: Told) -> Result<(), Halt> {
        let (name, number) = (&rule.rollup.name, rule.number);
        let is_waiting = || {
            told.settled
                .is_some_and(|log| self.has_waiting_values(name, log))
        };
        let is_news = |files: &Files| {
            let is_later = covered_by(files, number).is_some_and(|(progress, _)| {
                told.complete > progress.complete || told.frozen > progress.frozen
            });
            told.covered > 0
                && (is_later
                    || !told.is_in_use
                    || !self.told_segments(files, number, told).is_empty())
        };
        let is_news = is_news(&self.lock_files());
        if !is_news && !is_waiting() {
            return Ok(());
        }
        // First, since the files must not know about values that could still be lost.
        self.sync_values()?;
        let mut files = self.settled_files()?;
        if files.notes.is_backup_starting {
            return Ok(());
        }
        if is_waiting() {
            let log = told.settled.unwrap_or(0);
            let deletions = self.deletions();
            for deletion in deletions.waiting() {
                if !deletion.concerns_logs_from(log)
                    && deletion.waiting_values().any(|values| &values.name == name)
                {
                    self.finish_recalculation(&mut files, deletion.id(), (name, Some(number)))?;
                }
            }
        }
        if told.covered == 0 {
            return Ok(());
        }
        // If there is no such rollup anymore, none of this matters.
        let store = &mut files.store;
        if store
            .note_rollup_times(number, told.complete, told.frozen)
            .is_err()
        {
            return Ok(());
        }
        let segments = self.told_segments(&files, number, told);
        if !segments.is_empty() {
            let files = &mut *files;
            self.with_reserve(|| Ok(files.store.finish_rollup_round(number, &segments)?))?;
        }
        let places = Self::rollup_places(&files, self.read_memory().disk_segments());
        // The values may be the first of some series. Not while a read that waits for no round finds the series with values.
        let recording = self
            .round_records
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        self.write_memory().note_recorded_rounds(None, places);
        drop(recording);
        drop(files);
        // Points may have waited for this before they can expire.
        self.signals.request();
        let mut rounds = self.following.rounds.lock();
        if let Some(told) = rounds.get_mut(&number) {
            told.is_in_use = true;
        }
        Ok(())
    }

    /// Returns the next segments of a rollup that end at or before the position that a record covers.
    fn told_segments(&self, files: &Files, number: u64, told: Told) -> Vec<Arc<Segment>> {
        let mut progress = files.store.rollups().iter();
        let Some(progress) = progress.find(|progress| progress.number == number) else {
            return Vec::new();
        };
        let opened_at = self.following.rounds.opened_at();
        let next = files.store.readable_after(progress.done_segments).iter();
        let next = next.take_while(|segment| {
            // Nobody knows more about those from before the start than that they ended by then.
            let end = files.notes.end(segment).or(opened_at);
            end.is_some_and(|end| end <= told.covered) && !files.notes.is_in_merge(segment)
        });
        next.cloned().collect()
    }
}

#[cfg(test)]
mod tests;
