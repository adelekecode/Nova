use std::{
    fs::{File, OpenOptions},
    io::{self, BufReader, ErrorKind, Read, Write},
    path::Path,
};

use crc32fast::Hasher;
use nova_types::{MetricName, Point};
use thiserror::Error;

const MAGIC: [u8; 4] = *b"NVW1";
const BATCH_MARKER: [u8; 2] = [0xFF, 0xFF];
const HEADER_BYTES: usize = 12;
/// Maximum WAL frame payload length, in bytes.
pub const MAX_PAYLOAD_BYTES: u32 = 1024;

/// An append-only write-ahead log.
pub struct Wal {
    log: FrameLog<File>,
}

/// A recovered WAL entry.
#[derive(Clone, Debug, PartialEq)]
pub struct WalRecord {
    /// Metric receiving the point.
    pub metric: MetricName,
    /// Persisted point.
    pub point: Point,
}

/// An encoded, checksummed unit of the log that is recovered completely or not at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalFrame(Vec<u8>);

impl WalFrame {
    /// Encodes one point.
    ///
    /// # Errors
    ///
    /// Returns an error if the record cannot be encoded.
    pub fn record(metric: &MetricName, point: &Point) -> Result<Self, WalError> {
        Self::new(&encode_record(metric, point)?)
    }

    /// Encodes multiple points as one atomic frame.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::BatchTooLarge`] when the batch does not fit in one frame.
    pub fn batch(records: &[WalRecord]) -> Result<Self, WalError> {
        Self::new(&encode_batch(records)?)
    }

    fn new(payload: &[u8]) -> Result<Self, WalError> {
        // A single record always fits, so only a batch can exceed the limit.
        let payload_len = u32::try_from(payload.len())
            .ok()
            .filter(|&len| len <= MAX_PAYLOAD_BYTES)
            .ok_or(WalError::BatchTooLarge)?;

        let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
        frame.extend_from_slice(&MAGIC);
        frame.extend_from_slice(&payload_len.to_le_bytes());
        frame.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
        frame.extend_from_slice(payload);
        Ok(Self(frame))
    }
}

/// WAL errors.
#[derive(Debug, Error)]
pub enum WalError {
    /// An I/O operation failed.
    #[error("WAL I/O error: {0}")]
    Io(#[from] io::Error),
    /// A frame failed validation.
    #[error("corrupt WAL frame: {0}")]
    Corrupt(&'static str),
    /// A batch does not fit in one frame. Nothing was written.
    #[error(
        "batch exceeds the maximum of {} encoded bytes; split it into smaller batches",
        MAX_PAYLOAD_BYTES
    )]
    BatchTooLarge,
    /// A recovered metric was invalid.
    #[error("corrupt WAL frame: invalid metric name")]
    InvalidMetric,
}

impl WalError {
    /// A stable, machine-readable identifier for this error, suitable for wire responses and
    /// client-side matching. Unlike the [`std::fmt::Display`] message, this string does not
    /// change across releases.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "IO",
            Self::Corrupt(_) => "CORRUPT",
            Self::BatchTooLarge => "BATCH_TOO_LARGE",
            Self::InvalidMetric => "INVALID_METRIC",
        }
    }
}

impl Wal {
    /// Opens or creates a WAL file.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] when the directory or file cannot be opened.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(path)?;
        Ok(Self {
            log: FrameLog::new(file),
        })
    }

    /// Appends and flushes one point before returning. See [`Wal::append_frames`] for failures.
    ///
    /// # Errors
    ///
    /// Returns an error if the record cannot be encoded, written, or synchronized.
    pub fn append(&mut self, metric: &MetricName, point: &Point) -> Result<(), WalError> {
        self.append_frames([&WalFrame::record(metric, point)?])
    }

    /// Appends and flushes multiple points in one WAL frame. See [`Wal::append_frames`] for
    /// failures.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::BatchTooLarge`] when the batch does not fit in one frame, or another
    /// error if the records cannot be encoded, written, or synchronized.
    pub fn append_batch(&mut self, records: &[WalRecord]) -> Result<(), WalError> {
        self.append_frames([&WalFrame::batch(records)?])
    }

    /// Appends several frames and makes them durable with a single synchronization.
    ///
    /// Either every frame is durable when this returns, or none is kept: a failed append is rolled
    /// back, so it never leaves a partial frame ahead of later writes. If the rollback also fails,
    /// every later append retries it and fails until it succeeds. After a crash partway through,
    /// recovery may keep the complete frames that were written before it.
    ///
    /// # Errors
    ///
    /// Returns an error if the frames cannot be written or synchronized.
    pub fn append_frames<'a>(
        &mut self,
        frames: impl IntoIterator<Item = &'a WalFrame>,
    ) -> Result<(), WalError> {
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend_from_slice(&frame.0);
        }
        if !bytes.is_empty() {
            self.log.append(&bytes)?;
        }
        Ok(())
    }

    /// Flushes pending WAL writes through Nova's durability boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if buffered data cannot be flushed or synchronized.
    pub fn flush(&mut self) -> Result<(), WalError> {
        self.log.sync()?;
        Ok(())
    }

    /// Replays every complete, valid record in a WAL file.
    ///
    /// An incomplete final frame is the trace of an interrupted append, so it is truncated away. A
    /// complete frame that fails validation is reported as corruption and the file is not changed.
    ///
    /// # Errors
    ///
    /// Returns an error when the WAL cannot be read or contains a corrupt complete frame.
    pub fn replay(path: impl AsRef<Path>) -> Result<Vec<WalRecord>, WalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Vec::new());
        }

        let mut reader = BufReader::new(File::open(path)?);
        let mut records = Vec::new();
        let mut valid_len = 0_u64;

        loop {
            let mut header = [0_u8; HEADER_BYTES];
            let header_read = read_available(&mut reader, &mut header)?;
            if header_read == 0 {
                break;
            }
            if header_read < HEADER_BYTES {
                repair_tail(path, valid_len)?;
                break;
            }

            if header[0..4] != MAGIC {
                return Err(WalError::Corrupt("invalid magic bytes"));
            }
            let payload_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
            if payload_len > MAX_PAYLOAD_BYTES {
                return Err(WalError::Corrupt("payload exceeds limit"));
            }
            let expected_checksum =
                u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
            let mut payload = vec![0_u8; payload_len as usize];
            let payload_read = read_available(&mut reader, &mut payload)?;
            if payload_read < payload.len() {
                if contains_complete_payload(&payload[..payload_read], expected_checksum) {
                    return Err(WalError::Corrupt("invalid payload length"));
                }
                repair_tail(path, valid_len)?;
                break;
            }

            let mut hasher = Hasher::new();
            hasher.update(&payload);
            if hasher.finalize() != expected_checksum {
                return Err(WalError::Corrupt("checksum mismatch"));
            }
            records.extend(decode_payload(&payload)?);
            valid_len += HEADER_BYTES as u64 + u64::from(payload_len);
        }

        Ok(records)
    }
}

/// File operations the append path depends on, separated so tests can inject failures.
trait LogFile: Write {
    fn len(&self) -> io::Result<u64>;
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

impl LogFile for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }
}

/// Appends whole frames, guaranteeing that nothing follows frames that failed to persist.
struct FrameLog<F> {
    file: F,
    /// Length to restore before the next append, set while a failed append may still be on disk.
    rollback_to: Option<u64>,
}

impl<F: LogFile> FrameLog<F> {
    fn new(file: F) -> Self {
        Self {
            file,
            rollback_to: None,
        }
    }

    fn append(&mut self, frames: &[u8]) -> io::Result<()> {
        self.roll_back_failed_append()?;
        self.rollback_to = Some(self.file.len()?);
        match self.write_and_sync(frames) {
            Ok(()) => {
                self.rollback_to = None;
                Ok(())
            }
            Err(error) => {
                // The original error explains the failure. If rollback fails too, `rollback_to`
                // stays set and blocks later appends until the failed append is gone.
                let _ = self.roll_back_failed_append();
                Err(error)
            }
        }
    }

    fn sync(&mut self) -> io::Result<()> {
        self.roll_back_failed_append()?;
        self.file.flush()?;
        self.file.sync()
    }

    fn write_and_sync(&mut self, frames: &[u8]) -> io::Result<()> {
        self.file.write_all(frames)?;
        self.file.flush()?;
        self.file.sync()
    }

    fn roll_back_failed_append(&mut self) -> io::Result<()> {
        if let Some(len) = self.rollback_to {
            self.file.truncate(len)?;
            self.file.sync()?;
            self.rollback_to = None;
        }
        Ok(())
    }
}

fn encode_record(metric: &MetricName, point: &Point) -> Result<Vec<u8>, WalError> {
    let metric_bytes = metric.as_str().as_bytes();
    let metric_len =
        u16::try_from(metric_bytes.len()).map_err(|_| WalError::Corrupt("metric too long"))?;

    let mut payload = Vec::with_capacity(18 + metric_bytes.len());
    encode_record_into(&mut payload, metric_len, metric_bytes, point);
    Ok(payload)
}

fn encode_batch(records: &[WalRecord]) -> Result<Vec<u8>, WalError> {
    let count = u16::try_from(records.len()).map_err(|_| WalError::BatchTooLarge)?;
    let mut payload = Vec::with_capacity(4 + records.len() * 18);
    payload.extend_from_slice(&BATCH_MARKER);
    payload.extend_from_slice(&count.to_le_bytes());

    for record in records {
        let metric_bytes = record.metric.as_str().as_bytes();
        let metric_len =
            u16::try_from(metric_bytes.len()).map_err(|_| WalError::Corrupt("metric too long"))?;
        encode_record_into(&mut payload, metric_len, metric_bytes, &record.point);
    }

    Ok(payload)
}

fn encode_record_into(payload: &mut Vec<u8>, metric_len: u16, metric_bytes: &[u8], point: &Point) {
    payload.extend_from_slice(&metric_len.to_le_bytes());
    payload.extend_from_slice(metric_bytes);
    payload.extend_from_slice(&point.timestamp.to_le_bytes());
    payload.extend_from_slice(&point.value.to_bits().to_le_bytes());
}

/// Reads until the buffer is full or the input ends, returning the number of bytes read.
fn read_available(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match reader.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(bytes) => read += bytes,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

/// Returns whether data that ends before its declared length starts with a complete payload.
///
/// The checksum does not cover the length field. If a shorter prefix matches the checksum, the
/// frame was fully written and its length was damaged later, so treating it as an interrupted
/// append would discard durable data.
fn contains_complete_payload(available: &[u8], expected_checksum: u32) -> bool {
    let mut hasher = Hasher::new();
    available.iter().any(|byte| {
        hasher.update(std::slice::from_ref(byte));
        hasher.clone().finalize() == expected_checksum
    })
}

fn repair_tail(path: &Path, valid_len: u64) -> Result<(), WalError> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(valid_len)?;
    file.sync_data()?;
    Ok(())
}

fn decode_payload(payload: &[u8]) -> Result<Vec<WalRecord>, WalError> {
    if payload.starts_with(&BATCH_MARKER) {
        return decode_batch_payload(payload);
    }
    decode_record_payload(payload).map(|record| vec![record])
}

fn decode_batch_payload(payload: &[u8]) -> Result<Vec<WalRecord>, WalError> {
    if payload.len() < 4 {
        return Err(WalError::Corrupt("batch payload too short"));
    }

    let count = usize::from(u16::from_le_bytes(
        payload[2..4].try_into().expect("fixed slice"),
    ));
    let mut offset = 4;
    let mut records = Vec::with_capacity(count);

    for _ in 0..count {
        if payload.len().saturating_sub(offset) < 18 {
            return Err(WalError::Corrupt("payload too short"));
        }
        let metric_len = usize::from(u16::from_le_bytes(
            payload[offset..offset + 2].try_into().expect("fixed slice"),
        ));
        let record_len = 18 + metric_len;
        if payload.len().saturating_sub(offset) < record_len {
            return Err(WalError::Corrupt("invalid payload length"));
        }
        records.push(decode_record_payload(
            &payload[offset..offset + record_len],
        )?);
        offset += record_len;
    }

    if offset != payload.len() {
        return Err(WalError::Corrupt("invalid payload length"));
    }

    Ok(records)
}

fn decode_record_payload(payload: &[u8]) -> Result<WalRecord, WalError> {
    if payload.len() < 18 {
        return Err(WalError::Corrupt("payload too short"));
    }
    let metric_len = usize::from(u16::from_le_bytes(
        payload[0..2].try_into().expect("fixed slice"),
    ));
    let expected_len = 18 + metric_len;
    if payload.len() != expected_len {
        return Err(WalError::Corrupt("invalid payload length"));
    }
    let metric = std::str::from_utf8(&payload[2..2 + metric_len])
        .map_err(|_| WalError::Corrupt("metric is not UTF-8"))?;
    let timestamp_start = 2 + metric_len;
    let timestamp = i64::from_le_bytes(
        payload[timestamp_start..timestamp_start + 8]
            .try_into()
            .expect("fixed slice"),
    );
    let value_bits = u64::from_le_bytes(
        payload[timestamp_start + 8..timestamp_start + 16]
            .try_into()
            .expect("fixed slice"),
    );

    Ok(WalRecord {
        metric: MetricName::new(metric).map_err(|_| WalError::InvalidMetric)?,
        point: Point::new(timestamp, f64::from_bits(value_bits)),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Seek, SeekFrom, Write},
        path::Path,
    };

    use nova_types::{MetricName, Point};
    use tempfile::tempdir;

    use super::{
        FrameLog, HEADER_BYTES, LogFile, MAGIC, MAX_PAYLOAD_BYTES, Wal, WalError, WalFrame,
        WalRecord,
    };

    /// A real file whose writes, syncs, and truncations can be made to fail.
    struct FaultyFile {
        file: File,
        /// Bytes accepted before writes fail as if the disk were full.
        space: usize,
        fail_syncs: usize,
        fail_truncates: usize,
    }

    impl FaultyFile {
        fn open(path: &Path) -> Self {
            Self {
                file: OpenOptions::new()
                    .create(true)
                    .append(true)
                    .read(true)
                    .open(path)
                    .unwrap(),
                space: usize::MAX,
                fail_syncs: 0,
                fail_truncates: 0,
            }
        }
    }

    fn take_failure(remaining: &mut usize) -> io::Result<()> {
        if *remaining == 0 {
            return Ok(());
        }
        *remaining -= 1;
        Err(io::Error::other("injected failure"))
    }

    impl Write for FaultyFile {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if self.space == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let written = self.file.write(&buffer[..buffer.len().min(self.space)])?;
            self.space -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    impl LogFile for FaultyFile {
        fn len(&self) -> io::Result<u64> {
            LogFile::len(&self.file)
        }

        fn truncate(&mut self, len: u64) -> io::Result<()> {
            take_failure(&mut self.fail_truncates)?;
            self.file.truncate(len)
        }

        fn sync(&mut self) -> io::Result<()> {
            take_failure(&mut self.fail_syncs)?;
            self.file.sync()
        }
    }

    /// Returns a complete, valid frame holding one point at `timestamp`.
    fn frame(timestamp: i64) -> Vec<u8> {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        Wal::open(&path)
            .unwrap()
            .append(
                &MetricName::new("cpu.usage").unwrap(),
                &Point::new(timestamp, 1.5),
            )
            .unwrap();
        fs::read(path).unwrap()
    }

    fn replayed_timestamps(path: &Path) -> Vec<i64> {
        Wal::replay(path)
            .unwrap()
            .iter()
            .map(|record| record.point.timestamp)
            .collect()
    }

    #[test]
    fn partial_append_is_rolled_back_at_every_cut_point() {
        for space in 0..frame(200).len() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("nova.wal");
            let mut log = FrameLog::new(FaultyFile::open(&path));
            log.append(&frame(100)).unwrap();

            log.file.space = space;
            let error = log.append(&frame(200)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::StorageFull);

            log.file.space = usize::MAX;
            log.append(&frame(300)).unwrap();
            assert_eq!(replayed_timestamps(&path), vec![100, 300], "cut at {space}");
        }
    }

    #[test]
    fn failed_group_is_rolled_back_completely() {
        let group = [frame(200), frame(201), frame(202)].concat();
        for space in 0..group.len() {
            let directory = tempdir().unwrap();
            let path = directory.path().join("nova.wal");
            let mut log = FrameLog::new(FaultyFile::open(&path));
            log.append(&frame(100)).unwrap();

            log.file.space = space;
            log.append(&group).unwrap_err();
            assert_eq!(replayed_timestamps(&path), vec![100], "cut at {space}");
        }
    }

    #[test]
    fn frames_appended_together_are_replayed_in_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let metric = MetricName::new("cpu.usage").unwrap();
        let frames: Vec<_> = [300, 100, 200]
            .map(|timestamp| WalFrame::record(&metric, &Point::new(timestamp, 1.5)).unwrap())
            .into();

        let mut wal = Wal::open(&path).unwrap();
        wal.append_frames(&frames).unwrap();
        wal.append_frames([]).unwrap();

        assert_eq!(replayed_timestamps(&path), vec![300, 100, 200]);
    }

    #[test]
    fn append_that_fails_to_sync_is_not_replayed() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        log.append(&frame(100)).unwrap();

        log.file.fail_syncs = 1;
        log.append(&frame(200)).unwrap_err();

        assert_eq!(replayed_timestamps(&path), vec![100]);
    }

    #[test]
    fn appends_are_refused_until_a_failed_rollback_succeeds() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut log = FrameLog::new(FaultyFile::open(&path));
        log.append(&frame(100)).unwrap();

        log.file.space = 5;
        log.file.fail_truncates = 2;
        log.append(&frame(200)).unwrap_err();
        log.file.space = usize::MAX;
        log.append(&frame(300)).unwrap_err();

        log.append(&frame(400)).unwrap();
        assert_eq!(replayed_timestamps(&path), vec![100, 400]);
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(WalError::Corrupt("bad frame").code(), "CORRUPT");
        assert_eq!(WalError::BatchTooLarge.code(), "BATCH_TOO_LARGE");
        assert_eq!(WalError::InvalidMetric.code(), "INVALID_METRIC");
        let io_error = std::io::Error::other("disk full");
        assert_eq!(WalError::Io(io_error).code(), "IO");
    }

    #[test]
    fn round_trips_records() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let metric = MetricName::new("cpu.usage").unwrap();
        let point = Point::new(1_700_000_000_000, 42.5);

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &point).unwrap();
        drop(wal);

        let records = Wal::replay(path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].metric, metric);
        assert_eq!(records[0].point, point);
    }

    #[test]
    fn round_trips_batch_records_as_one_frame() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let first = WalRecord {
            metric: MetricName::new("cpu.usage").unwrap(),
            point: Point::new(100, 1.5),
        };
        let second = WalRecord {
            metric: MetricName::new("mem.used").unwrap(),
            point: Point::new(100, 2.5),
        };

        let mut wal = Wal::open(&path).unwrap();
        wal.append_batch(&[first.clone(), second.clone()]).unwrap();
        drop(wal);

        let records = Wal::replay(path).unwrap();
        assert_eq!(records, vec![first, second]);
    }

    #[test]
    fn oversized_batch_is_rejected_without_writing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let record = WalRecord {
            metric: MetricName::new("cpu.usage").unwrap(),
            point: Point::new(100, 1.5),
        };
        let mut wal = Wal::open(&path).unwrap();

        // Each record takes 27 bytes after a 4-byte batch header, so 37 fit in 1,024 bytes.
        let error = wal.append_batch(&vec![record.clone(); 38]).unwrap_err();
        assert!(matches!(error, WalError::BatchTooLarge));
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);

        wal.append_batch(&vec![record; 37]).unwrap();
        assert_eq!(Wal::replay(&path).unwrap().len(), 37);
    }

    #[test]
    fn repairs_truncated_header_tail() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let metric = MetricName::new("cpu.usage").unwrap();

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &Point::new(100, 1.5)).unwrap();
        wal.append(&metric, &Point::new(200, 2.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&MAGIC[0..2])
            .unwrap();

        let records = Wal::replay(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &Point::new(300, 3.5)).unwrap();
        drop(wal);

        let records = Wal::replay(&path).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.point.clone())
                .collect::<Vec<_>>(),
            vec![
                Point::new(100, 1.5),
                Point::new(200, 2.5),
                Point::new(300, 3.5)
            ]
        );
    }

    #[test]
    fn repairs_truncated_payload_tail() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let metric = MetricName::new("cpu.usage").unwrap();

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &Point::new(100, 1.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &Point::new(200, 2.5)).unwrap();
        drop(wal);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(valid_len + HEADER_BYTES as u64 + 3)
            .unwrap();

        let records = Wal::replay(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].point, Point::new(100, 1.5));
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);
    }

    #[test]
    fn complete_corrupt_frames_fail_without_repair() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let metric = MetricName::new("cpu.usage").unwrap();

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&metric, &Point::new(100, 1.5)).unwrap();
        drop(wal);
        let valid_len = fs::metadata(&path).unwrap().len();

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(HEADER_BYTES as u64)).unwrap();
        file.write_all(&[0xFF]).unwrap();
        file.sync_data().unwrap();
        drop(file);

        let error = Wal::replay(&path).unwrap_err();
        assert!(matches!(error, WalError::Corrupt("checksum mismatch")));
        assert_eq!(fs::metadata(&path).unwrap().len(), valid_len);
    }

    #[test]
    fn rejects_frames_over_the_payload_limit() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("nova.wal");
        let mut file = File::create(&path).unwrap();
        file.write_all(&MAGIC).unwrap();
        file.write_all(&(MAX_PAYLOAD_BYTES + 1).to_le_bytes())
            .unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();
        file.sync_data().unwrap();
        drop(file);

        let error = Wal::replay(&path).unwrap_err();
        assert!(matches!(error, WalError::Corrupt("payload exceeds limit")));
    }
}
