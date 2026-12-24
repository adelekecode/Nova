//! Collecting points into `BATCH` commands that the server accepts.

use std::{
    collections::HashSet,
    hash::{BuildHasher, RandomState},
    mem,
    ops::RangeInclusive,
};

use super::Row;
use crate::data::Value;

const COMMAND: &str = "BATCH";
/// The longest request that is sent, with its line break. A batch that fits into the log has at most this as text, also
/// if every character of its names is an escape. Servers accept 256 KiB by default.
const MAX_REQUEST_BYTES: usize = 96 * 1024;
/// How much a batch can take in the server's log.
const MAX_LOG_BYTES: usize = 16 * 1024;
/// At most what each batch, and each point in it, takes there in addition to the names and labels of its series.
const LOG_BYTES_PER_BATCH: usize = 4;
const LOG_BYTES_PER_POINT: usize = 19;

/// A command, and what is needed to report what became of it.
#[derive(Debug)]
pub struct Batch {
    pub command: String,
    pub points: u64,
    /// The lines that the points are from.
    pub lines: RangeInclusive<u64>,
    /// Identifies the series and timestamp of each point.
    pub hashes: Vec<u64>,
}

#[derive(Debug)]
pub struct BatchBuilder {
    command: String,
    log_bytes: usize,
    first_line: u64,
    last_line: u64,
    hashes: Vec<u64>,
    hasher: RandomState,
}

/// A single point that no request has room for.
#[derive(Debug, Eq, PartialEq)]
pub struct TooLong;

impl BatchBuilder {
    pub fn new() -> Self {
        Self {
            command: String::new(),
            log_bytes: LOG_BYTES_PER_BATCH,
            first_line: 0,
            last_line: 0,
            hashes: Vec::new(),
            hasher: RandomState::new(),
        }
    }

    /// Adds a point. If there is no room for it, the points before it are returned as a batch.
    ///
    /// An error leaves the points before it in place.
    pub fn push(&mut self, row: &Row, line: u64) -> Result<Option<Batch>, TooLong> {
        let series = row.series.to_string();
        let point = format!(" {series} {} {}", row.timestamp, Value(row.value));
        let log_bytes = LOG_BYTES_PER_POINT + row.series.stored_bytes();

        if COMMAND.len() + point.len() >= MAX_REQUEST_BYTES {
            return Err(TooLong);
        }
        let has_room = self.command.len() + point.len() < MAX_REQUEST_BYTES
            && self.log_bytes + log_bytes <= MAX_LOG_BYTES;
        let full = if has_room { None } else { self.take() };
        if self.hashes.is_empty() {
            self.command.push_str(COMMAND);
            self.first_line = line;
        }
        self.command.push_str(&point);
        self.log_bytes += log_bytes;
        self.last_line = line;
        let hash = self.hasher.hash_one((&series, row.timestamp));
        self.hashes.push(hash);
        Ok(full)
    }

    /// Returns the points that are left, if any.
    pub fn take(&mut self) -> Option<Batch> {
        if self.hashes.is_empty() {
            return None;
        }
        self.log_bytes = LOG_BYTES_PER_BATCH;
        Some(Batch {
            command: mem::take(&mut self.command),
            points: self.hashes.len() as u64,
            lines: self.first_line..=self.last_line,
            hashes: mem::take(&mut self.hashes),
        })
    }
}

/// Points that were sent, but whose storage isn't confirmed.
///
/// Batches arrive in any order. Two that contain the same timestamp of a series must not be on their
/// way together, or a line could replace one that follows it in the file.
#[derive(Debug, Default)]
pub struct InFlight(HashSet<u64>);

impl InFlight {
    /// Whether a batch has to wait. Two points can have the same hash, which only costs time.
    pub fn conflicts(&self, batch: &Batch) -> bool {
        batch.hashes.iter().any(|hash| self.0.contains(hash))
    }

    pub fn insert(&mut self, batch: &Batch) {
        self.0.extend(&batch.hashes);
    }

    pub fn remove(&mut self, hashes: &[u64]) {
        for hash in hashes {
            self.0.remove(hash);
        }
    }
}

#[cfg(test)]
mod tests {
    use nova_protocol::{Command, parse};

    use super::{Batch, BatchBuilder, InFlight, MAX_REQUEST_BYTES};
    use crate::transfer::Row;

    fn row(series: &str, timestamp: i64) -> Row {
        Row {
            series: series.parse().unwrap(),
            timestamp,
            value: 0.5,
        }
    }

    fn batches(rows: impl Iterator<Item = Row>) -> Vec<Batch> {
        let mut builder = BatchBuilder::new();
        let mut batches = Vec::new();
        for (row, line) in rows.zip(1..) {
            batches.extend(builder.push(&row, line).unwrap());
        }
        batches.extend(builder.take());
        assert!(builder.take().is_none());
        batches
    }

    #[test]
    fn batches_fill_requests_and_contain_everything_in_order() {
        for series in ["c", r#"cpu{host="web \"1\"",region="lagos"}"#] {
            let batches = batches((0..5000).map(|timestamp| row(series, timestamp)));
            let mut expected = 0..5000;
            let mut lines = 1..;
            for batch in &batches {
                assert!(batch.command.len() < MAX_REQUEST_BYTES);
                let Ok(Command::Batch { writes }) = parse(&batch.command) else {
                    panic!("{}", batch.command);
                };
                assert_eq!(batch.points, writes.len() as u64);
                assert_eq!(*batch.lines.start(), lines.start);
                lines.start = batch.lines.end() + 1;
                for write in writes {
                    assert_eq!(write.series.to_string(), series);
                    assert_eq!(Some(write.timestamp), expected.next());
                }
            }
            assert_eq!(expected.next(), None);
            let largest = batches.iter().map(|batch| batch.command.len()).max();
            assert!(largest > Some(7000), "{largest:?}");
        }
    }

    /// The longest series that a client may write, where every character has to be written as an escape.
    fn longest(timestamp: i64) -> Row {
        let value = r"\u{1}".repeat(250);
        let labels: Vec<_> = (0..48)
            .map(|index| format!("l{index:02}=\"{value}\""))
            .collect();
        let row = row(&format!("m{{{}}}", labels.join(",")), timestamp);
        row.series.check_written().unwrap();
        row
    }

    #[test]
    fn the_longest_series_fits_into_a_request_with_a_point_of_its_own() {
        let mut builder = BatchBuilder::new();
        assert!(builder.push(&row("cpu", 1), 1).unwrap().is_none());
        // Each takes more than half of what a batch may take in the log.
        let first = builder.push(&longest(1), 2).unwrap().unwrap();
        assert_eq!(first.command, "BATCH cpu 1 0.5");
        let second = builder.push(&longest(2), 3).unwrap().unwrap();
        assert!(second.command.len() > 60_000, "{}", second.command.len());
        assert!(second.command.len() < MAX_REQUEST_BYTES);
        let Ok(Command::Batch { writes }) = parse(&second.command) else {
            panic!("{}", second.command);
        };
        assert_eq!(writes[0].series, longest(1).series);
        assert_eq!(builder.take().unwrap().lines, 3..=3);
    }

    #[test]
    fn the_same_point_has_to_wait() {
        let mut builder = BatchBuilder::new();
        let mut batch = |series, timestamp| {
            builder.push(&row(series, timestamp), 1).unwrap();
            builder.take().unwrap()
        };
        let mut in_flight = InFlight::default();
        let first = batch("cpu", 1);
        in_flight.insert(&first);
        assert!(!in_flight.conflicts(&batch("cpu", 2)));
        assert!(!in_flight.conflicts(&batch("mem", 1)));
        assert!(in_flight.conflicts(&batch("cpu", 1)));
        in_flight.remove(&first.hashes);
        assert!(!in_flight.conflicts(&batch("cpu", 1)));
    }
}
