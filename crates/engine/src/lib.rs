//! Nova's single-node time-series engine.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard},
};

pub use nova_storage::{DamagedRange, LogRepair, LogReport};
use nova_storage::{Wal, WalError, WalFrame, WalRecord};
use nova_types::{MetricName, Point};
use thiserror::Error;

const LOCK_FILE_NAME: &str = "nova.lock";
const WAL_FILE_NAME: &str = "nova.wal";

type Series = HashMap<MetricName, BTreeMap<i64, f64>>;

/// Durable, in-memory-first time-series engine.
///
/// An open engine holds an exclusive lock on its data directory until it is dropped.
///
/// An engine can be shared between threads. Writes run one at a time, and reads continue while a
/// write is being synchronized.
pub struct Engine {
    series: RwLock<Series>,
    /// Locked for the whole of a commit, so points become visible in log order.
    wal: Mutex<Wal>,
    wal_path: PathBuf,
    /// Held for its lock, and declared last so the WAL closes before the lock is released.
    _directory_lock: File,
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
    pub fn point(metric: MetricName, point: Point) -> Result<Self, EngineError> {
        let frame = WalFrame::record(&metric, &point)?;
        Ok(Self {
            records: vec![WalRecord { metric, point }],
            frame,
        })
    }

    /// Prepares an atomic write of multiple points.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch is too large for one WAL frame.
    pub fn batch(
        records: impl IntoIterator<Item = (MetricName, Point)>,
    ) -> Result<Self, EngineError> {
        let records: Vec<_> = records
            .into_iter()
            .map(|(metric, point)| WalRecord { metric, point })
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
    /// Opens an engine and rebuilds its in-memory index from the WAL.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::DataDirectoryLocked`] when another engine has the directory open, or
    /// another error if durable storage cannot be opened or recovered.
    pub fn open(data_directory: impl AsRef<Path>) -> Result<Self, EngineError> {
        let data_directory = data_directory.as_ref();
        // Replay can truncate the WAL, so the lock must be held before recovery starts.
        let directory_lock = lock_data_directory(data_directory)?;
        let wal_path = data_directory.join(WAL_FILE_NAME);
        let records = Wal::replay(&wal_path)?;
        let mut series = Series::new();
        insert_all(&mut series, records);
        let wal = Wal::open(&wal_path)?;
        Ok(Self {
            series: RwLock::new(series),
            wal: Mutex::new(wal),
            wal_path,
            _directory_lock: directory_lock,
        })
    }

    /// Durably writes a point.
    ///
    /// A write is an upsert keyed on `(metric, timestamp)`: writing the same timestamp again
    /// replaces the previously visible value, and the point count does not grow. Points may be
    /// written in any timestamp order — Nova does not require monotonically increasing
    /// timestamps per metric, and [`Engine::range`] always returns results in ascending
    /// timestamp order regardless of the order they were written in or replayed from the WAL.
    ///
    /// # Errors
    ///
    /// Returns an error if the point cannot be appended and synchronized to the WAL.
    pub fn write(&self, metric: MetricName, point: &Point) -> Result<(), EngineError> {
        self.commit(vec![PreparedWrite::point(metric, point.clone())?])
    }

    /// Durably writes a batch of points as a single atomic WAL frame.
    ///
    /// The batch becomes visible only after the full frame has been written and synchronized.
    /// Within the batch, duplicate `(metric, timestamp)` pairs use the last value in command
    /// order, matching repeated [`Engine::write`] calls.
    ///
    /// # Errors
    ///
    /// Returns an error if the batch cannot be appended and synchronized to the WAL.
    pub fn write_batch(
        &self,
        records: impl IntoIterator<Item = (MetricName, Point)>,
    ) -> Result<(), EngineError> {
        self.commit(vec![PreparedWrite::batch(records)?])
    }

    /// Makes several independent writes durable with a single synchronization.
    ///
    /// The writes become visible in order, and only after all of them are durable. If this returns
    /// an error, none of them is visible or kept. A crash during the call can leave some of the
    /// writes stored, but each one is stored completely or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the writes cannot be appended and synchronized to the WAL.
    pub fn commit(&self, writes: Vec<PreparedWrite>) -> Result<(), EngineError> {
        let mut wal = self.lock_wal();
        wal.append_frames(writes.iter().map(|write| &write.frame))?;
        let mut series = self.series.write().unwrap_or_else(PoisonError::into_inner);
        for write in writes {
            insert_all(&mut series, write.records);
        }
        Ok(())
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

    /// Returns points inclusively between `start` and `end`, ordered by timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRange`] when `start` is greater than `end`.
    pub fn range(
        &self,
        metric: &MetricName,
        start: i64,
        end: i64,
    ) -> Result<Vec<Point>, EngineError> {
        if start > end {
            return Err(EngineError::InvalidRange);
        }
        let series = self.read_series();
        let Some(points) = series.get(metric) else {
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
        self.read_series().values().map(BTreeMap::len).sum()
    }

    /// Returns the number of distinct metrics.
    #[must_use]
    pub fn metric_count(&self) -> usize {
        self.read_series().len()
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

    fn read_series(&self) -> RwLockReadGuard<'_, Series> {
        self.series.read().unwrap_or_else(PoisonError::into_inner)
    }
}

fn insert_all(series: &mut Series, records: Vec<WalRecord>) {
    for record in records {
        series
            .entry(record.metric)
            .or_default()
            .insert(record.point.timestamp, record.point.value);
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

    use nova_storage::WalError;
    use nova_types::{MetricName, Point};
    use tempfile::tempdir;

    use super::{Engine, EngineError, PreparedWrite, inspect_log, repair_log};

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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
        let cpu = MetricName::new("cpu.usage").unwrap();
        let mem = MetricName::new("mem.used").unwrap();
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
        let metric = MetricName::new("temperature").unwrap();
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
}
