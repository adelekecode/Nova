//! Moves sealed memory segments to disk in the background, then deletes the logs they came from.
//!
//! RFC 0001 describes why the order of steps loses nothing when a crash interrupts it.

use std::{
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::Duration,
};

use nova_storage::{Segment as DiskSegment, SegmentStore};
use tracing::{debug, warn};

use crate::{
    EngineError, Shared, logs,
    memory::{self, Segment},
};

/// How long to wait before repeating a failed checkpoint. It doubles up to the maximum.
const FIRST_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(1)
};
const MAX_RETRY: Duration = Duration::from_secs(60);
/// Series to look up at once, so that writes don't have to wait for long.
const KEYS_PER_LOCK: usize = 4096;

/// Points between two steps at which tests interrupt an engine.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Stage {
    /// A new log exists, but the old one is still in use.
    LogCreated,
    /// A segment is written under its temporary name.
    SegmentWritten,
    /// A segment has its final name, and reads use it instead of memory.
    SegmentPublished,
    /// The manifest lists the new segments.
    ManifestCommitted,
    /// One of the logs that are no longer needed is gone.
    LogRemoved,
}

/// What writers and the background thread tell each other.
#[derive(Default)]
pub struct Signals {
    state: Mutex<State>,
    work: Condvar,
    progress: Condvar,
}

#[derive(Default)]
struct State {
    /// There are sealed segments that the thread may not have seen.
    requested: bool,
    /// The last attempt failed or the thread ended, so waiting for memory to be released could take
    /// forever.
    failing: bool,
    /// The engine is closing.
    stopping: bool,
}

impl Signals {
    /// Asks for sealed segments to be moved to disk.
    pub fn request(&self) {
        self.lock().requested = true;
        self.work.notify_all();
    }

    pub fn stop(&self) {
        self.lock().stopping = true;
        self.work.notify_all();
        self.progress.notify_all();
    }

    /// Waits until `is_done` returns true. Gives up when checkpoints fail or the engine closes.
    pub fn wait_for_progress(&self, mut is_done: impl FnMut() -> bool) {
        let mut state = self.lock();
        while !(state.failing || state.stopping || is_done()) {
            state = self
                .progress
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn report(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.lock());
        self.progress.notify_all();
    }

    fn is_stopping(&self) -> bool {
        self.lock().stopping
    }

    /// Waits for a request, or for a delay if there is one. Returns false when the engine closes.
    fn wait_for_work(&self, delay: Option<Duration>) -> bool {
        let state = self.lock();
        let mut state = if let Some(delay) = delay {
            self.work
                .wait_timeout_while(state, delay, |state| !state.stopping)
                .unwrap_or_else(PoisonError::into_inner)
                .0
        } else {
            self.work
                .wait_while(state, |state| !state.stopping && !state.requested)
                .unwrap_or_else(PoisonError::into_inner)
        };
        state.requested = false;
        !state.stopping
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The background thread's state.
pub struct Checkpointer {
    shared: Arc<Shared>,
    store: SegmentStore,
    /// Segments that are complete but not yet in the manifest. Their points are still in the logs.
    uncommitted: Vec<Arc<DiskSegment>>,
    /// The first log to keep once the uncommitted segments are in the manifest.
    first_log: u64,
    /// The oldest log that was not removed yet.
    oldest_log: u64,
}

impl Checkpointer {
    /// Starts the thread. The logs before the store's first log must have been removed.
    pub fn start(shared: Arc<Shared>, store: SegmentStore) -> io::Result<JoinHandle<()>> {
        let first_log = store.first_log();
        let checkpointer = Self {
            shared,
            store,
            uncommitted: Vec::new(),
            first_log,
            oldest_log: first_log,
        };
        thread::Builder::new()
            .name("nova-checkpoint".into())
            .spawn(move || checkpointer.run())
    }

    fn run(mut self) {
        let shared = Arc::clone(&self.shared);
        // Also when a panic ends the thread, so that no write waits for it forever.
        let _stopped = ReportStopped(&shared.signals);
        let mut delay = None;
        while shared.signals.wait_for_work(delay) {
            match self.checkpoint() {
                Ok(()) => {
                    delay = None;
                    shared.signals.report(|state| state.failing = false);
                }
                Err(error) => {
                    let retry = delay.map_or(FIRST_RETRY, |delay| (delay * 2).min(MAX_RETRY));
                    warn!(%error, ?retry, "failed to move points from memory to disk");
                    delay = Some(retry);
                    shared.signals.report(|state| state.failing = true);
                }
            }
        }
    }

    /// Moves every sealed segment to disk, oldest first.
    fn checkpoint(&mut self) -> Result<(), EngineError> {
        // An earlier attempt may have stopped between these steps.
        self.commit()?;
        loop {
            let Some(sealed) = self.shared.read_memory().oldest_sealed() else {
                return Ok(());
            };
            let segment = if sealed.segment.is_empty() {
                None
            } else if let Some(segment) = self.write_segment(&sealed.segment)? {
                self.uncommitted.push(Arc::clone(&segment));
                Some(segment)
            } else {
                return Ok(());
            };
            // The points can leave memory before the commit, because the logs still have them.
            self.shared.write_memory().release_oldest(segment);
            self.shared.signals.report(|_| ());
            if let Some(next_log) = sealed.next_log {
                self.first_log = next_log;
            }
            self.shared.reach(Stage::SegmentPublished)?;
            self.commit()?;
        }
    }

    /// Writes a segment, or returns `None` if the engine closes in the meantime.
    fn write_segment(
        &mut self,
        segment: &Segment,
    ) -> Result<Option<Arc<DiskSegment>>, EngineError> {
        let ids: Vec<_> = segment.series().collect();
        let mut series = Vec::with_capacity(ids.len());
        for ids in ids.chunks(KEYS_PER_LOCK) {
            let memory = self.shared.read_memory();
            series.extend(ids.iter().map(|&id| {
                let key = memory.index.shared_key(id);
                (key.expect("a series with points is never removed"), id)
            }));
        }
        series.sort_unstable();

        let mut writer = self.store.create_segment()?;
        let mut points = Vec::new();
        for (key, id) in series {
            if self.shared.signals.is_stopping() {
                return Ok(None);
            }
            points.clear();
            segment.read(id, i64::MIN, i64::MAX, &mut points);
            memory::merge(&mut points);
            writer.add_series(&key, points.drain(..))?;
        }
        self.shared.reach(Stage::SegmentWritten)?;
        let written = writer.finish()?;
        debug!(path = %written.path().display(), points = written.points(), "wrote a segment");
        Ok(Some(Arc::new(written)))
    }

    /// Makes complete segments live, then removes the logs they replace.
    fn commit(&mut self) -> Result<(), EngineError> {
        if self.first_log > self.store.first_log() {
            self.store.commit(&self.uncommitted, self.first_log)?;
            self.uncommitted.clear();
            self.shared.reach(Stage::ManifestCommitted)?;
        }
        while self.oldest_log < self.store.first_log() {
            logs::remove(&self.shared.directory, self.oldest_log)?;
            self.oldest_log += 1;
            self.shared.reach(Stage::LogRemoved)?;
        }
        Ok(())
    }
}

struct ReportStopped<'a>(&'a Signals);

impl Drop for ReportStopped<'_> {
    fn drop(&mut self) {
        self.0.report(|state| state.failing = true);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashSet},
        fs,
        io::Error,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        thread,
        time::{Duration, SystemTime},
    };

    use nova_types::{Point, SeriesKey};
    use proptest::prelude::*;
    use tempfile::{TempDir, tempdir};

    use super::Stage;
    use crate::{
        Engine, EngineError, EngineLimits, Hook, MemoryLimits, PreparedWrite, inspect_logs, logs,
        repair_logs,
    };

    const STAGES: [Stage; 5] = [
        Stage::LogCreated,
        Stage::SegmentWritten,
        Stage::SegmentPublished,
        Stage::ManifestCommitted,
        Stage::LogRemoved,
    ];
    const SERIES: [&str; 3] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#];

    /// What an ordered map per series would hold.
    type Model = BTreeMap<(usize, i64), f64>;
    type Operation = Vec<(usize, i64, f64)>;

    fn series(index: usize) -> SeriesKey {
        SERIES[index].parse().unwrap()
    }

    fn limits(segment_points: usize) -> EngineLimits {
        EngineLimits {
            memory: MemoryLimits {
                segment_points,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        }
    }

    fn hook(call: impl Fn(Stage) -> std::io::Result<()> + Send + Sync + 'static) -> Hook {
        Hook {
            call: Some(Box::new(call)),
        }
    }

    fn apply(engine: &Engine, model: &mut Model, operation: &Operation) {
        for &(index, timestamp, value) in operation {
            model.insert((index, timestamp), value);
        }
        let records = operation
            .iter()
            .map(|&(index, timestamp, value)| (series(index), Point::new(timestamp, value)));
        engine.write_batch(records).unwrap();
    }

    fn check(engine: &Engine, model: &Model, context: &str) {
        for (index, name) in SERIES.iter().enumerate() {
            for (start, end) in [(i64::MIN, i64::MAX), (3, 12), (7, 7)] {
                let expected: Vec<_> = model
                    .range((index, start)..=(index, end))
                    .map(|(&(_, timestamp), &value)| Point::new(timestamp, value))
                    .collect();
                let found = engine.range(&series(index), start, end).unwrap();
                assert_eq!(found, expected, "{context}: {name} {start}..{end}");
            }
        }
    }

    /// Waits until only the active log is left, next to the marker for log 0.
    fn wait_until_idle(engine: &Engine) {
        let directory = &engine.shared.directory;
        let is_idle = || {
            let active = engine.shared.lock_log().number;
            engine.shared.read_memory().oldest_sealed().is_none()
                && (1..active).all(|number| !logs::path(directory, number).exists())
                && (active == 0 || nova_storage::Wal::is_moved(logs::path(directory, 0)).unwrap())
        };
        for _ in 0..5_000 {
            if is_idle() {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("checkpoints did not finish");
    }

    /// Every file below a directory, with what changes when it is written.
    fn list_files(directory: &Path) -> std::io::Result<BTreeMap<PathBuf, (u64, SystemTime)>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                files.append(&mut list_files(&entry.path())?);
            } else {
                files.insert(entry.path(), (metadata.len(), metadata.modified()?));
            }
        }
        Ok(files)
    }

    /// Copies a data directory as it is at one moment, even if another thread is changing it.
    fn copy_at_one_moment(from: &Path) -> TempDir {
        for _ in 0..1_000 {
            let copy = tempdir().unwrap();
            fs::create_dir(copy.path().join("segments")).unwrap();
            let attempt = list_files(from).and_then(|files| {
                for path in files.keys() {
                    fs::copy(path, copy.path().join(path.strip_prefix(from).unwrap()))?;
                }
                Ok(files == list_files(from)?)
            });
            // A file that disappears during the attempt is an error, and also leads to another.
            if matches!(attempt, Ok(true)) {
                return copy;
            }
        }
        panic!("the directory never stopped changing");
    }

    /// A copy of a data directory as a crash at some stage would leave it.
    struct Image {
        stage: Stage,
        operation: usize,
        directory: TempDir,
    }

    /// Operations with overwrites, late points, and several series, enough for several segments.
    fn operations() -> Vec<Operation> {
        vec![
            vec![(0, 1, 1.0), (1, 5, 1.0)],
            vec![(0, 9, 2.0), (2, 7, 2.0), (0, 3, 2.0)],
            vec![(0, 1, 3.0), (0, 7, 3.0)],
            vec![
                (2, 7, 4.0),
                (1, 2, 4.0),
                (1, 5, 4.0),
                (2, 1, 4.0),
                (0, 12, 4.0),
            ],
            vec![(0, 2, 5.0)],
            vec![(0, 9, 6.0), (0, 13, 6.0), (2, 8, 6.0)],
            vec![(1, 7, 7.0), (0, 7, 7.0)],
        ]
    }

    /// Opens an image and checks it, capturing further images of crashes during that recovery.
    fn recover(image: &Image, model: &Model) -> Vec<Image> {
        let context = format!("{:?} in operation {}", image.stage, image.operation);
        let path = image.directory.path().to_owned();
        let images = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&images);
        let capture = hook(move |stage| {
            let copy = copy_at_one_moment(&path);
            captured.lock().unwrap().push((stage, copy));
            Ok(())
        });
        let engine = Engine::open_with_hook(image.directory.path(), limits(4), capture)
            .unwrap_or_else(|error| panic!("{context}: {error}"));
        check(&engine, model, &context);
        wait_until_idle(&engine);
        check(&engine, model, &context);
        drop(engine);

        // The recovered database must take writes that survive the next restart too.
        let mut model = model.clone();
        let engine = Engine::open_with_limits(image.directory.path(), limits(4)).unwrap();
        apply(&engine, &mut model, &vec![(0, 7, 99.0), (1, 99, 99.0)]);
        drop(engine);
        let engine = Engine::open_with_limits(image.directory.path(), limits(4)).unwrap();
        check(&engine, &model, &context);

        let images = std::mem::take(&mut *images.lock().unwrap());
        images
            .into_iter()
            .map(|(stage, directory)| Image {
                stage,
                operation: image.operation,
                directory,
            })
            .collect()
    }

    #[test]
    fn a_crash_at_any_stage_loses_nothing_even_if_recovery_crashes_again() {
        let directory = tempdir().unwrap();
        let images = Arc::new(Mutex::new(Vec::new()));
        let current = Arc::new(Mutex::new(0));
        let capture = {
            let (images, current) = (Arc::clone(&images), Arc::clone(&current));
            let path = directory.path().to_owned();
            hook(move |stage| {
                let operation = *current.lock().unwrap();
                let directory = copy_at_one_moment(&path);
                images.lock().unwrap().push(Image {
                    stage,
                    operation,
                    directory,
                });
                Ok(())
            })
        };

        let engine = Engine::open_with_hook(directory.path(), limits(4), capture).unwrap();
        let mut model = Model::new();
        let mut models = Vec::new();
        for (number, operation) in operations().iter().enumerate() {
            *current.lock().unwrap() = number;
            apply(&engine, &mut model, operation);
            models.push(model.clone());
            // Nothing may be written before the last image is taken, so that each image has one exact
            // expected state. Every log but the active one leads to an image of its removal.
            let logs = engine.shared.lock_log().number;
            let removed = || {
                let images = images.lock().unwrap();
                let removals = images
                    .iter()
                    .filter(|image| image.stage == Stage::LogRemoved);
                removals.count() as u64
            };
            while removed() < logs {
                thread::sleep(Duration::from_millis(1));
            }
            check(&engine, &model, "before any crash");
        }
        assert!(engine.disk_segment_count() >= 3);
        drop(engine);

        let images = std::mem::take(&mut *images.lock().unwrap());
        let stages: HashSet<_> = images.iter().map(|image| image.stage).collect();
        assert_eq!(stages.len(), STAGES.len());
        let mut nested_stages = HashSet::new();
        for image in images {
            let model = &models[image.operation];
            for nested in recover(&image, model) {
                nested_stages.insert(nested.stage);
                recover(&nested, model);
            }
        }
        // Recovery itself does all of these, so crashes during each were covered as well.
        assert!(nested_stages.len() >= STAGES.len() - 1, "{nested_stages:?}");
    }

    #[test]
    fn a_failure_at_any_stage_is_retried_and_loses_nothing() {
        for failing in STAGES {
            let directory = tempdir().unwrap();
            let failures = Mutex::new(3);
            let fail = hook(move |stage| {
                let mut failures = failures.lock().unwrap();
                if stage == failing && *failures > 0 {
                    *failures -= 1;
                    return Err(Error::other("injected failure"));
                }
                Ok(())
            });
            let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
            let mut model = Model::new();
            for operation in operations() {
                apply(&engine, &mut model, &operation);
                check(&engine, &model, &format!("{failing:?} fails"));
            }
            wait_until_idle(&engine);
            check(&engine, &model, &format!("{failing:?} failed"));
            assert!(engine.disk_segment_count() > 0);
            drop(engine);
            let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
            check(
                &engine,
                &model,
                &format!("{failing:?} failed before a restart"),
            );
        }
    }

    fn batch(start: i64, points: i64) -> PreparedWrite {
        let points = start..start + points;
        let records = points.map(|timestamp| (series(0), Point::new(timestamp, 1.0)));
        PreparedWrite::batch(records).unwrap()
    }

    const SMALL: EngineLimits = EngineLimits {
        series: crate::IndexLimits::NONE,
        memory: MemoryLimits {
            total_bytes: 256 * 1024,
            segment_points: 10_000,
            segment_bytes: 64 * 1024,
        },
    };

    fn assert_complete(engine: &Engine, written: i64) {
        let points = engine.range(&series(0), 0, i64::MAX).unwrap();
        assert!(points.iter().map(|point| point.timestamp).eq(0..written));
    }

    #[test]
    fn far_more_points_than_fit_in_memory_can_be_written_and_recovered() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        let bound = SMALL.memory.total_bytes + SMALL.memory.segment_bytes;
        let mut written = 0;
        while written < 200_000 {
            let writes = (0..8).map(|index| batch(written + index * 500, 500));
            for result in engine.commit(writes.collect()).unwrap() {
                result.unwrap();
            }
            written += 4_000;
            assert!(engine.memory_bytes() <= bound, "{}", engine.memory_bytes());
        }
        assert_complete(&engine, written);
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        assert!(engine.memory_bytes() <= bound);
        assert_complete(&engine, written);
    }

    #[test]
    fn a_log_larger_than_memory_is_replayed_once_and_then_moved_to_disk() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        for start in (0..60_000).step_by(500) {
            engine.commit_one(batch(start, 500)).unwrap();
        }
        assert_eq!(engine.disk_segment_count(), 0);
        drop(engine);

        // As when upgrading a database that only ever had one log.
        fs::remove_dir_all(directory.path().join("segments")).unwrap();
        let engine = Engine::open_with_limits(directory.path(), SMALL).unwrap();
        assert!(engine.memory_bytes() <= SMALL.memory.total_bytes + SMALL.memory.segment_bytes);
        assert_complete(&engine, 60_000);
        wait_until_idle(&engine);
        assert_ne!(engine.wal_path(), directory.path().join("nova.wal"));
        assert_complete(&engine, 60_000);
        drop(engine);
        assert_complete(
            &Engine::open_with_limits(directory.path(), SMALL).unwrap(),
            60_000,
        );
    }

    #[test]
    fn writes_are_refused_while_memory_is_full_and_the_disk_fails() {
        let directory = tempdir().unwrap();
        let is_failing = Arc::new(Mutex::new(true));
        let fail = {
            let is_failing = Arc::clone(&is_failing);
            hook(move |stage| {
                if stage == Stage::SegmentWritten && *is_failing.lock().unwrap() {
                    return Err(Error::other("injected failure"));
                }
                Ok(())
            })
        };
        let engine = Engine::open_with_hook(directory.path(), SMALL, fail).unwrap();
        let mut written = 0;
        let refused = loop {
            match engine.commit_one(batch(written, 500)) {
                Ok(()) => written += 500,
                Err(error) => break error,
            }
            assert!(written < 100_000);
        };
        assert_eq!(refused.code(), "MEMORY_LIMIT");
        assert_complete(&engine, written);

        // Refused writes leave nothing behind, however many there are.
        let bytes = engine.memory_bytes();
        for host in 0..1_500 {
            let new: SeriesKey = format!(r#"new{{host="{host}"}}"#).parse().unwrap();
            let records = (0..500).map(|timestamp| (new.clone(), Point::new(timestamp, 1.0)));
            assert!(engine.write_batch(records).is_err());
        }
        assert_eq!((engine.series_count(), engine.memory_bytes()), (1, bytes));

        *is_failing.lock().unwrap() = false;
        wait_until_idle(&engine);
        engine.commit_one(batch(written, 500)).unwrap();
        assert_complete(&engine, written + 500);
    }

    #[test]
    fn closing_does_not_wait_for_a_failing_disk() {
        let directory = tempdir().unwrap();
        let fail = hook(|_| Err(Error::other("injected failure")));
        let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
        let mut model = Model::new();
        for operation in operations() {
            apply(&engine, &mut model, &operation);
        }
        drop(engine);
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        check(&engine, &model, "after closing");
    }

    #[test]
    fn every_log_that_is_not_in_segments_is_repaired() {
        let directory = tempdir().unwrap();
        let fail = hook(|stage| match stage {
            Stage::LogCreated => Ok(()),
            _ => Err(Error::other("injected failure")),
        });
        let engine = Engine::open_with_hook(directory.path(), limits(4), fail).unwrap();
        for timestamp in 0..10 {
            let point = Point::new(timestamp, 1.0);
            engine.write(series(0), &point).unwrap();
        }
        drop(engine);

        // Four points in each of the first two logs, which end with a point that is now cut short.
        for number in 0..2 {
            let path = logs::path(directory.path(), number);
            let log = fs::read(&path).unwrap();
            fs::write(&path, &log[..log.len() - 1]).unwrap();
        }
        let error = Engine::open(directory.path()).err().unwrap();
        assert!(error.is_log_damage());
        let points = |reports: Vec<nova_storage::LogReport>| -> Vec<_> {
            let summary = |report: &nova_storage::LogReport| (report.points, report.damage.len());
            reports.iter().map(summary).collect()
        };
        let found = inspect_logs(directory.path()).unwrap();
        let found = points(found.into_iter().map(|(_, report)| report).collect());
        assert_eq!(found, [(3, 1), (3, 1), (2, 0)]);
        let repaired = repair_logs(directory.path()).unwrap();
        let backups = repaired
            .iter()
            .filter(|(_, repair)| repair.backup.is_some());
        assert_eq!(backups.count(), 2);

        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let points = engine.range(&series(0), 0, 10).unwrap();
        let timestamps = points.iter().map(|point| point.timestamp);
        assert!(timestamps.eq([0, 1, 2, 4, 5, 6, 8, 9]));
    }

    #[test]
    fn a_damaged_block_fails_only_the_reads_that_need_it() {
        let directory = tempdir().unwrap();
        let engine = Engine::open_with_limits(directory.path(), limits(4)).unwrap();
        let mut model = Model::new();
        for operation in operations() {
            apply(&engine, &mut model, &operation);
            wait_until_idle(&engine);
        }
        let first = engine.shared.read_memory().disk()[0].path().to_owned();
        let mut bytes = fs::read(&first).unwrap();
        // The first block follows the 12-byte header. Series are sorted, so it belongs to `cpu`.
        bytes[14] ^= 1;
        fs::write(&first, bytes).unwrap();

        let error = engine.range(&series(0), i64::MIN, i64::MAX).unwrap_err();
        assert!(matches!(error, EngineError::Storage(_)));
        assert_eq!(error.code(), "CORRUPT");
        assert!(engine.range(&series(0), 13, 13).is_ok());
        assert!(engine.range(&series(1), i64::MIN, i64::MAX).is_ok());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        /// Reads return what an ordered map would, wherever segments end, whether points are in
        /// memory or on disk, and across restarts.
        #[test]
        fn matches_an_ordered_map_across_restarts(
            operations in prop::collection::vec(
                (
                    prop::collection::vec((0_usize..3, 0_i64..20, -9_i32..9), 1..6),
                    prop::bool::weighted(0.15),
                ),
                1..30,
            ),
            segment_points in 1_usize..12,
        ) {
            let directory = tempdir().unwrap();
            let open = || Engine::open_with_limits(directory.path(), limits(segment_points));
            let mut engine = open().unwrap();
            let mut model = Model::new();
            for (operation, restart) in operations {
                let operation = operation
                    .into_iter()
                    .map(|(index, timestamp, value)| (index, timestamp, f64::from(value)))
                    .collect();
                apply(&engine, &mut model, &operation);
                if restart {
                    drop(engine);
                    engine = open().unwrap();
                }
                check(&engine, &model, "random operations");
            }
        }
    }
}
