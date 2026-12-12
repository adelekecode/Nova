//! Nova's single-node time-series engine.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

pub use nova_index::IndexLimits;
use nova_index::{IndexError, SeriesIndex};
pub use nova_storage::{DamagedRange, LogRepair, LogReport};
use nova_storage::{Wal, WalError, WalFrame, WalRecord};
use nova_types::{Point, SeriesId, SeriesKey};
use thiserror::Error;

const LOCK_FILE_NAME: &str = "nova.lock";
const WAL_FILE_NAME: &str = "nova.wal";

/// Durable, in-memory-first time-series engine.
///
/// An open engine holds an exclusive lock on its data directory until it is dropped.
///
/// An engine can be shared between threads. Writes run one at a time, and reads continue while a
/// write is being synchronized.
pub struct Engine {
    memory: RwLock<Memory>,
    /// Locked for the whole of a commit, so points become visible in log order.
    wal: Mutex<Wal>,
    wal_path: PathBuf,
    /// Held for its lock, and declared last so the WAL closes before the lock is released.
    _directory_lock: File,
}

/// Every series and its points.
#[derive(Default)]
struct Memory {
    index: SeriesIndex,
    points: HashMap<SeriesId, BTreeMap<i64, f64>>,
}

impl Memory {
    /// Finds or creates the series of every record, adding those it creates to `created`.
    fn resolve(
        &mut self,
        records: Vec<WalRecord>,
        created: &mut Vec<SeriesId>,
    ) -> Result<Vec<(SeriesId, Point)>, IndexError> {
        records
            .into_iter()
            .map(|WalRecord { series, point }| {
                let id = if let Some(id) = self.index.id(&series) {
                    id
                } else {
                    let id = self.index.get_or_create(&series)?;
                    created.push(id);
                    id
                };
                Ok((id, point))
            })
            .collect()
    }

    /// Removes series that were created for writes that did not happen.
    fn forget(&mut self, created: impl IntoIterator<Item = SeriesId>) {
        for id in created {
            self.index.remove(id);
        }
    }

    fn insert(&mut self, points: impl IntoIterator<Item = (SeriesId, Point)>) {
        for (id, point) in points {
            self.points
                .entry(id)
                .or_default()
                .insert(point.timestamp, point.value);
        }
    }
}

/// A validated and encoded write, ready for [`Engine::commit`].
pub struct PreparedWrite {
    records: Vec<WalRecord>,
    frame: WalFrame,
}

impl PreparedWrite {
    /// Prepares a write of one point.
    ///
    /// # Errors
    ///
    /// Returns an error if the point cannot be encoded.
    pub fn point(series: SeriesKey, point: Point) -> Result<Self, EngineError> {
        let frame = WalFrame::record(&series, &point)?;
        Ok(Self {
            records: vec![WalRecord { series, point }],
            frame,
        })
    }

    /// Prepares an atomic write of multiple points.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch is too large for one WAL frame.
    pub fn batch(
        records: impl IntoIterator<Item = (SeriesKey, Point)>,
    ) -> Result<Self, EngineError> {
        let records: Vec<_> = records
            .into_iter()
            .map(|(series, point)| WalRecord { series, point })
            .collect();
        let frame = WalFrame::batch(&records)?;
        Ok(Self { records, frame })
    }
}

/// Engine errors.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Durable storage failed.
    #[error(transparent)]
    Wal(#[from] WalError),
    /// The write would create a series beyond a limit. Nothing was written.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// A supplied range was inverted.
    #[error("range start must be less than or equal to range end")]
    InvalidRange,
    /// Another engine already has the data directory open.
    #[error("data directory {} is already in use by another Nova instance", .0.display())]
    DataDirectoryLocked(PathBuf),
}

impl EngineError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Wal(error) => error.code(),
            Self::Index(error) => error.code(),
            Self::InvalidRange => "INVALID_RANGE",
            Self::DataDirectoryLocked(_) => "DATA_DIRECTORY_LOCKED",
        }
    }

    /// Returns whether the log is damaged, so that [`repair_log`] can recover its intact writes.
    #[must_use]
    pub const fn is_log_damage(&self) -> bool {
        matches!(self, Self::Wal(error) if error.is_damage())
    }
}

impl Engine {
    /// Opens an engine with the default limits on series. See [`Engine::open_with_limits`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Engine::open_with_limits`].
    pub fn open(data_directory: impl AsRef<Path>) -> Result<Self, EngineError> {
        Self::open_with_limits(data_directory, IndexLimits::default())
    }

    /// Opens an engine and rebuilds its in-memory state from the WAL.
    ///
    /// The limits apply to series created from now on. Everything in the WAL is recovered even if
    /// it exceeds them, so lowering a limit never prevents a restart.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::DataDirectoryLocked`] when another engine has the directory open, or
    /// another error if durable storage cannot be opened or recovered.
    pub fn open_with_limits(
        data_directory: impl AsRef<Path>,
        limits: IndexLimits,
    ) -> Result<Self, EngineError> {
        let data_directory = data_directory.as_ref();
        // Replay can truncate the WAL, so the lock must be held before recovery starts.
        let directory_lock = lock_data_directory(data_directory)?;
        let wal_path = data_directory.join(WAL_FILE_NAME);
        let mut memory = Memory {
            index: SeriesIndex::new(IndexLimits::NONE),
            ..Memory::default()
        };
        let mut index_error = None;
        Wal::replay_each(&wal_path, |WalRecord { series, point }| {
            match memory.index.get_or_create(&series) {
                Ok(id) => memory.insert([(id, point)]),
                Err(error) => index_error = Some(error),
            }
        })?;
        if let Some(error) = index_error {
            return Err(error.into());
        }
        memory.index.set_limits(limits);
        let wal = Wal::open(&wal_path)?;
        Ok(Self {
            memory: RwLock::new(memory),
            wal: Mutex::new(wal),
            wal_path,
            _directory_lock: directory_lock,
        })
    }

    /// Durably writes a point.
    ///
    /// A write is an upsert keyed on `(series, timestamp)`: writing the same timestamp again
    /// replaces the previously visible value, and the point count does not grow. Points may be
    /// written in any timestamp order — Nova does not require monotonically increasing
    /// timestamps per series, and [`Engine::range`] always returns results in ascending
    /// timestamp order regardless of the order they were written in or replayed from the WAL.
    ///
    /// # Errors
    ///
    /// Returns an error if the point would create a series beyond a limit, or cannot be appended
    /// and synchronized to the WAL.
    pub fn write(&self, series: SeriesKey, point: &Point) -> Result<(), EngineError> {
        self.commit_one(PreparedWrite::point(series, point.clone())?)
    }

    /// Durably writes a batch of points as a single atomic WAL frame.
    ///
    /// The batch becomes visible only after the full frame has been written and synchronized.
    /// Within the batch, duplicate `(series, timestamp)` pairs use the last value in command
    /// order, matching repeated [`Engine::write`] calls.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch would create a series beyond a limit, or cannot be appended and
    /// synchronized to the WAL.
    pub fn write_batch(
        &self,
        records: impl IntoIterator<Item = (SeriesKey, Point)>,
    ) -> Result<(), EngineError> {
        self.commit_one(PreparedWrite::batch(records)?)
    }

    fn commit_one(&self, write: PreparedWrite) -> Result<(), EngineError> {
        self.commit(vec![write])?.into_iter().collect()
    }

    /// Makes several independent writes durable with a single synchronization.
    ///
    /// Returns one result for each write, in order. A write that would create a series beyond a
    /// limit is refused on its own, and the others go ahead. The accepted writes become visible in
    /// order, and only after all of them are durable.
    ///
    /// A crash during the call can leave some of the writes stored, but each one is stored
    /// completely or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the writes cannot be appended and synchronized to the WAL. None of them
    /// is then visible or kept.
    pub fn commit(
        &self,
        writes: Vec<PreparedWrite>,
    ) -> Result<Vec<Result<(), EngineError>>, EngineError> {
        let mut wal = self.lock_wal();
        let mut created = Vec::new();
        let mut frames = Vec::with_capacity(writes.len());
        let mut accepted = Vec::with_capacity(writes.len());
        let mut results = Vec::with_capacity(writes.len());

        // Reads can run while the log is synchronized, so the lock is taken again afterwards. Until
        // then, new series have no points and stay invisible.
        let mut memory = self.write_memory();
        for write in writes {
            let created_before = created.len();
            results.push(match memory.resolve(write.records, &mut created) {
                Ok(points) => {
                    frames.push(write.frame);
                    accepted.push(points);
                    Ok(())
                }
                Err(error) => {
                    memory.forget(created.drain(created_before..));
                    Err(error.into())
                }
            });
        }
        drop(memory);

        let appended = wal.append_frames(&frames);
        let mut memory = self.write_memory();
        if let Err(error) = appended {
            memory.forget(created);
            return Err(error.into());
        }
        memory.insert(accepted.into_iter().flatten());
        Ok(results)
    }

    /// Flushes pending durable state before shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL cannot be synchronized.
    pub fn flush(&self) -> Result<(), EngineError> {
        self.lock_wal().flush()?;
        Ok(())
    }

    /// Returns the points of one series inclusively between `start` and `end`, ordered by timestamp.
    ///
    /// A series without labels is distinct from those of the same metric that have labels.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRange`] when `start` is greater than `end`.
    pub fn range(
        &self,
        series: &SeriesKey,
        start: i64,
        end: i64,
    ) -> Result<Vec<Point>, EngineError> {
        if start > end {
            return Err(EngineError::InvalidRange);
        }
        let memory = self.read_memory();
        let points = memory
            .index
            .id(series)
            .and_then(|id| memory.points.get(&id));
        let Some(points) = points else {
            return Ok(Vec::new());
        };
        Ok(points
            .range(start..=end)
            .map(|(&timestamp, &value)| Point::new(timestamp, value))
            .collect())
    }

    /// Returns the total number of points currently indexed.
    #[must_use]
    pub fn point_count(&self) -> usize {
        self.read_memory().points.values().map(BTreeMap::len).sum()
    }

    /// Returns the number of series.
    #[must_use]
    pub fn series_count(&self) -> usize {
        self.read_memory().points.len()
    }

    /// Returns the number of distinct metrics.
    #[must_use]
    pub fn metric_count(&self) -> usize {
        self.read_memory().index.metric_count()
    }

    /// Returns the active WAL path.
    #[must_use]
    pub fn wal_path(&self) -> &Path {
        &self.wal_path
    }

    // A poisoned lock is safe to reuse. The WAL rolls back an unfinished append before the next
    // one, and points reach memory only once they are durable.

    fn lock_wal(&self) -> MutexGuard<'_, Wal> {
        self.wal.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_memory(&self) -> RwLockReadGuard<'_, Memory> {
        self.memory.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_memory(&self) -> RwLockWriteGuard<'_, Memory> {
        self.memory.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reports which parts of a closed database's log are intact, without changing the log.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another
/// error if the log does not exist or cannot be read.
pub fn inspect_log(data_directory: impl AsRef<Path>) -> Result<LogReport, EngineError> {
    let (wal_path, _lock) = lock_existing_log(data_directory.as_ref())?;
    Ok(nova_storage::inspect(&wal_path)?)
}

/// Removes the damaged parts of a closed database's log, keeping every intact write and a copy of
/// the original log. A log without damage is left alone.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another
/// error if the log does not exist or cannot be repaired. The original log is then still in place.
pub fn repair_log(data_directory: impl AsRef<Path>) -> Result<LogRepair, EngineError> {
    let (wal_path, _lock) = lock_existing_log(data_directory.as_ref())?;
    Ok(nova_storage::repair(&wal_path)?)
}

/// Locks a data directory only if it holds a log, so a mistyped path never creates a directory.
fn lock_existing_log(data_directory: &Path) -> Result<(PathBuf, File), EngineError> {
    let wal_path = data_directory.join(WAL_FILE_NAME);
    fs::metadata(&wal_path).map_err(WalError::from)?;
    Ok((wal_path, lock_data_directory(data_directory)?))
}

/// Takes an exclusive lock on a data directory, creating the directory if needed.
///
/// The operating system releases the lock when the returned file closes, including after a crash,
/// so a leftover lock file never blocks a restart.
fn lock_data_directory(directory: &Path) -> Result<File, EngineError> {
    fs::create_dir_all(directory).map_err(WalError::from)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(LOCK_FILE_NAME))
        .map_err(WalError::from)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(EngineError::DataDirectoryLocked(directory.to_path_buf()))
        }
        Err(TryLockError::Error(error)) => Err(WalError::from(error).into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use nova_storage::{Wal, WalError};
    use nova_types::{Point, SeriesKey};
    use tempfile::tempdir;

    use super::{Engine, EngineError, IndexLimits, PreparedWrite, inspect_log, repair_log};

    fn series(text: &str) -> SeriesKey {
        text.parse().unwrap()
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(EngineError::InvalidRange.code(), "INVALID_RANGE");
        assert_eq!(
            EngineError::from(WalError::InvalidMetric).code(),
            "INVALID_METRIC"
        );
        assert_eq!(
            EngineError::DataDirectoryLocked("data".into()).code(),
            "DATA_DIRECTORY_LOCKED"
        );
    }

    #[test]
    fn writes_committed_together_apply_in_order_and_survive_restart() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let point = |timestamp, value| (metric.clone(), Point::new(timestamp, value));
        let expected = vec![Point::new(100, 3.0), Point::new(200, 2.0)];

        let engine = Engine::open(directory.path()).unwrap();
        engine
            .commit(vec![
                PreparedWrite::point(metric.clone(), Point::new(100, 1.0)).unwrap(),
                PreparedWrite::batch([point(200, 2.0), point(100, 2.5)]).unwrap(),
                PreparedWrite::point(metric.clone(), Point::new(100, 3.0)).unwrap(),
            ])
            .unwrap();
        assert_eq!(engine.range(&metric, 0, 300).unwrap(), expected);

        drop(engine);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(engine.range(&metric, 0, 300).unwrap(), expected);
    }

    #[test]
    fn reads_do_not_wait_for_a_write_being_synchronized() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();
        engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();

        // A commit holds this lock while it writes and synchronizes the log.
        let _wal = engine.lock_wal();
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| sender.send(engine.range(&metric, 0, 200).unwrap().len()));
            assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(1));
        });
    }

    #[test]
    fn repair_requires_an_existing_database_that_is_not_open() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(repair_log(&missing).is_err());
        assert!(inspect_log(&missing).is_err());
        assert!(!missing.exists());

        let engine = Engine::open(directory.path()).unwrap();
        assert!(matches!(
            repair_log(directory.path()),
            Err(EngineError::DataDirectoryLocked(_))
        ));
        drop(engine);
        assert!(repair_log(directory.path()).unwrap().backup.is_none());
    }

    #[test]
    fn second_engine_is_refused_until_the_first_closes() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let first = Engine::open(directory.path()).unwrap();
        first.write(metric.clone(), &Point::new(100, 1.0)).unwrap();

        // An unfinished frame, as another engine would see it partway through a write. Opening
        // must be refused before recovery can truncate it.
        OpenOptions::new()
            .append(true)
            .open(first.wal_path())
            .unwrap()
            .write_all(b"NV")
            .unwrap();
        let wal_len = fs::metadata(first.wal_path()).unwrap().len();

        let error = Engine::open(directory.path()).err().unwrap();
        assert!(matches!(error, EngineError::DataDirectoryLocked(_)));
        assert_eq!(fs::metadata(first.wal_path()).unwrap().len(), wal_len);

        drop(first);
        let reopened = Engine::open(directory.path()).unwrap();
        assert_eq!(
            reopened.range(&metric, 0, 200).unwrap(),
            vec![Point::new(100, 1.0)]
        );
    }

    #[test]
    fn survives_restart_and_reads_ranges() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine
                .write(metric.clone(), &Point::new(100, 20.0))
                .unwrap();
            engine
                .write(metric.clone(), &Point::new(200, 21.5))
                .unwrap();
            engine
                .write(metric.clone(), &Point::new(300, 23.0))
                .unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 150, 300).unwrap(),
            vec![Point::new(200, 21.5), Point::new(300, 23.0)]
        );
        assert_eq!(engine.point_count(), 3);
    }

    #[test]
    fn duplicate_timestamp_upserts_the_value() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();

        engine
            .write(metric.clone(), &Point::new(100, 20.0))
            .unwrap();
        engine
            .write(metric.clone(), &Point::new(100, 99.0))
            .unwrap();

        assert_eq!(
            engine.range(&metric, 0, 200).unwrap(),
            vec![Point::new(100, 99.0)]
        );
        assert_eq!(engine.point_count(), 1);
    }

    #[test]
    fn out_of_order_writes_are_returned_in_timestamp_order() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        let engine = Engine::open(directory.path()).unwrap();

        engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
        engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
        engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();

        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 1.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
    }

    #[test]
    fn duplicate_and_out_of_order_writes_survive_restart() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
            engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
            engine
                .write(metric.clone(), &Point::new(100, 99.0))
                .unwrap();
            engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 99.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
        assert_eq!(engine.point_count(), 3);
    }

    #[test]
    fn batch_writes_are_visible_and_survive_restart() {
        let directory = tempdir().unwrap();
        let cpu = series("cpu.usage");
        let mem = series("mem.used");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine
                .write_batch([
                    (cpu.clone(), Point::new(100, 1.0)),
                    (mem.clone(), Point::new(100, 2.0)),
                    (cpu.clone(), Point::new(100, 3.0)),
                ])
                .unwrap();

            assert_eq!(
                engine.range(&cpu, 0, 200).unwrap(),
                vec![Point::new(100, 3.0)]
            );
            assert_eq!(
                engine.range(&mem, 0, 200).unwrap(),
                vec![Point::new(100, 2.0)]
            );
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&cpu, 0, 200).unwrap(),
            vec![Point::new(100, 3.0)]
        );
        assert_eq!(
            engine.range(&mem, 0, 200).unwrap(),
            vec![Point::new(100, 2.0)]
        );
    }

    #[test]
    fn repairs_truncated_wal_tail_on_startup() {
        let directory = tempdir().unwrap();
        let metric = series("temperature");
        {
            let engine = Engine::open(directory.path()).unwrap();
            engine.write(metric.clone(), &Point::new(100, 1.0)).unwrap();
            engine.write(metric.clone(), &Point::new(200, 2.0)).unwrap();
        }

        let wal_path = directory.path().join("nova.wal");
        let valid_len = fs::metadata(&wal_path).unwrap().len();
        OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap()
            .write_all(b"NV")
            .unwrap();

        {
            let engine = Engine::open(directory.path()).unwrap();
            assert_eq!(
                engine.range(&metric, 0, 300).unwrap(),
                vec![Point::new(100, 1.0), Point::new(200, 2.0)]
            );
            assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
            engine.write(metric.clone(), &Point::new(300, 3.0)).unwrap();
        }

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(
            engine.range(&metric, 0, 400).unwrap(),
            vec![
                Point::new(100, 1.0),
                Point::new(200, 2.0),
                Point::new(300, 3.0)
            ]
        );
    }

    #[test]
    fn labels_distinguish_series_and_survive_restart() {
        let directory = tempdir().unwrap();
        let keys = [
            series("cpu"),
            series(r#"cpu{host="a"}"#),
            series(r#"cpu{host="b",az="1 2"}"#),
        ];
        let check = |engine: &Engine| {
            for (value, key) in (0_i32..).zip(&keys) {
                let expected = [Point::new(100, f64::from(value))];
                assert_eq!(engine.range(key, 0, 200).unwrap(), expected, "{key}");
            }
            assert!(
                engine
                    .range(&series(r#"cpu{host="c"}"#), 0, 200)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!((engine.metric_count(), engine.series_count()), (1, 3));
        };

        let engine = Engine::open(directory.path()).unwrap();
        engine
            .write(keys[0].clone(), &Point::new(100, 0.0))
            .unwrap();
        engine
            .write_batch([
                (keys[1].clone(), Point::new(100, 1.0)),
                (keys[2].clone(), Point::new(100, 2.0)),
            ])
            .unwrap();
        check(&engine);
        drop(engine);
        check(&Engine::open(directory.path()).unwrap());
    }

    #[test]
    fn a_write_over_a_limit_is_refused_alone_and_leaves_nothing() {
        let directory = tempdir().unwrap();
        let limits = IndexLimits {
            series: 2,
            ..IndexLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        let point = |name| PreparedWrite::point(series(name), Point::new(100, 1.0)).unwrap();
        let too_many = ["b", "c"].map(|name| (series(name), Point::new(100, 1.0)));

        let results = engine
            .commit(vec![
                point("a"),
                PreparedWrite::batch(too_many).unwrap(),
                point("b"),
                point("a"),
                point("c"),
            ])
            .unwrap();
        let codes: Vec<_> = results
            .iter()
            .map(|result| result.as_ref().err().map(EngineError::code))
            .collect();
        let refused = Some("SERIES_LIMIT");
        assert_eq!(codes, [None, refused, None, None, refused]);
        assert_eq!((engine.series_count(), engine.point_count()), (2, 2));

        // The refused writes must not come back, and a lower limit must not prevent a restart.
        drop(engine);
        let limits = IndexLimits {
            series: 1,
            ..IndexLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        assert_eq!((engine.series_count(), engine.point_count()), (2, 2));
        engine.write(series("b"), &Point::new(200, 1.0)).unwrap();
        assert!(engine.write(series("c"), &Point::new(200, 1.0)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_commit_does_not_use_up_series_limits() {
        let directory = tempdir().unwrap();
        let limits = IndexLimits {
            series: 1,
            ..IndexLimits::default()
        };
        let engine = Engine::open_with_limits(directory.path(), limits).unwrap();
        // This device accepts data but cannot be synchronized.
        let failing = Wal::open("/dev/null").unwrap();
        let working = std::mem::replace(&mut *engine.lock_wal(), failing);
        assert!(engine.write(series("a"), &Point::new(100, 1.0)).is_err());
        assert_eq!((engine.metric_count(), engine.series_count()), (0, 0));

        *engine.lock_wal() = working;
        engine.write(series("b"), &Point::new(100, 1.0)).unwrap();
        assert_eq!(engine.series_count(), 1);
    }
}
