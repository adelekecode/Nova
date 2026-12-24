//! Requests as text, and how points are divided into batches.

use std::fmt::Write;

use nova_protocol::{Command, Feature, parse};
use nova_types::{Point, SeriesKey};

use crate::Error;

/// Most bytes that a batch can take in the server's log, with one byte for the length of each label. A server accepts
/// more since it can store longer labels, but earlier ones don't.
pub const MAX_BATCH_BYTES: usize = 16 * 1024;
/// What a batch takes there without any points: a marker and the number of points.
const EMPTY_BATCH_BYTES: usize = 4;

const BATCH: &str = "BATCH";

/// One or more requests that are sent together.
#[derive(Debug)]
pub struct Requests {
    max_request_bytes: usize,
    text: String,
    /// Where each request starts.
    starts: Vec<usize>,
    /// What the last batch takes in the server's log.
    batch_bytes: usize,
    /// What the server has to be able to do for this, if not all servers can.
    pub feature: Option<Feature>,
}

impl Requests {
    pub const fn new(max_request_bytes: usize) -> Self {
        Self {
            max_request_bytes,
            text: String::new(),
            starts: Vec::new(),
            batch_bytes: 0,
            feature: None,
        }
    }

    /// Creates a single request, if the server will understand it as `command`.
    ///
    /// Programs can put any text into conditions and groups, also text that ends the request and starts
    /// another one.
    pub fn command(text: &str, command: &Command, max_request_bytes: usize) -> Result<Self, Error> {
        if text.contains('\n') || parse(text).as_ref() != Ok(command) {
            return Err(Error::Invalid(
                "a label name or value contains something that can't be sent",
            ));
        }
        let mut requests = Self::new(max_request_bytes);
        requests.start(text)?;
        requests.feature = command.feature();
        Ok(requests)
    }

    /// Creates a write of one point.
    pub fn write(point: &EncodedPoint, max_request_bytes: usize) -> Result<Self, Error> {
        let mut requests = Self::new(max_request_bytes);
        requests.start(&format!("WRITE{}", point.text))?;
        Ok(requests)
    }

    fn start(&mut self, text: &str) -> Result<(), Error> {
        self.check_length(text.len())?;
        self.starts.push(self.text.len());
        self.text.push_str(text);
        self.text.push('\n');
        Ok(())
    }

    /// Checks the length of a request without the end of the line.
    const fn check_length(&self, length: usize) -> Result<(), Error> {
        if length < self.max_request_bytes {
            return Ok(());
        }
        Err(Error::TooLarge {
            limit: self.max_request_bytes,
        })
    }

    /// Whether a point can be added to the last batch.
    pub fn has_room_for(&self, point: &EncodedPoint) -> bool {
        let Some(start) = self.starts.last() else {
            return false;
        };
        let length = self.text.len() - start + point.text.len();
        length <= self.max_request_bytes && self.batch_bytes + point.record_bytes <= MAX_BATCH_BYTES
    }

    /// Adds a point to the last batch, or to a new one if it has no room.
    pub fn add(&mut self, point: &EncodedPoint) -> Result<(), Error> {
        if self.has_room_for(point) {
            self.text.pop();
            self.text.push_str(&point.text);
            self.text.push('\n');
        } else {
            self.check_length(BATCH.len() + point.text.len())?;
            self.starts.push(self.text.len());
            self.text.push_str(BATCH);
            self.text.push_str(&point.text);
            self.text.push('\n');
            self.batch_bytes = EMPTY_BATCH_BYTES;
            self.feature = Some(Feature::Batch);
        }
        self.batch_bytes += point.record_bytes;
        Ok(())
    }

    /// Adds a point to the only batch, or fails if it has no room.
    pub fn add_to_batch(&mut self, point: &EncodedPoint) -> Result<(), Error> {
        if self.is_empty() || self.has_room_for(point) {
            return self.add(point);
        }
        Err(Error::TooLarge {
            limit: self.max_request_bytes.min(MAX_BATCH_BYTES),
        })
    }

    /// Returns the number of requests.
    pub const fn len(&self) -> usize {
        self.starts.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.starts.is_empty()
    }

    /// Returns the text without the first few requests.
    pub fn after(&self, requests: usize) -> &str {
        self.starts
            .get(requests)
            .map_or("", |&start| &self.text[start..])
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.starts.clear();
    }
}

/// A point as it is written in a request.
#[derive(Debug, Default)]
pub struct EncodedPoint {
    /// Starts with a space.
    text: String,
    /// What the point takes in the server's log, as a part of a batch with labels.
    record_bytes: usize,
}

impl EncodedPoint {
    pub fn new(series: &SeriesKey, point: &Point) -> Self {
        let mut encoded = Self::default();
        encoded.set(series, point);
        encoded
    }

    /// Replaces the point, and keeps the memory.
    pub fn set(&mut self, series: &SeriesKey, point: &Point) {
        let Point { timestamp, value } = point;
        self.text.clear();
        // Very large and very small values get an exponent, so a value never takes hundreds of bytes.
        write!(self.text, " {series} {timestamp} {value:?}")
            .expect("writing to a string never fails");
        let labels = series.labels.iter();
        let labels: usize = labels
            .map(|(name, value)| 2 + name.len() + value.len())
            .sum();
        self.record_bytes = 2 + series.metric.as_str().len() + 1 + labels + 16;
    }
}

#[cfg(test)]
mod tests {
    use nova_protocol::{Command, WriteCommand, parse};
    use nova_types::{LabelSet, MetricName, Point, SeriesKey};
    use nova_wal::{MAX_PAYLOAD_BYTES, WalFrame, WalRecord};
    use proptest::prelude::*;

    use super::{EncodedPoint, MAX_BATCH_BYTES, Requests};
    use crate::Error;

    fn series() -> impl Strategy<Value = SeriesKey> {
        let labels = prop::collection::btree_map("[a-z]{1,64}", r"[ -~é]{1,60}", 0..8);
        ("[a-z]{1,255}", labels).prop_map(|(metric, labels)| {
            SeriesKey::new(
                MetricName::new(metric).unwrap(),
                LabelSet::new(labels).unwrap(),
            )
        })
    }

    fn points() -> impl Strategy<Value = Vec<(SeriesKey, Point)>> {
        let points = prop::collection::vec((any::<i64>(), any::<f64>()), 1..300);
        (prop::collection::vec(series(), 1..4), points).prop_map(|(series, points)| {
            let points = points.into_iter().enumerate();
            let points = points.map(|(index, (timestamp, value))| {
                let series = series[index % series.len()].clone();
                (series, Point::new(timestamp, value))
            });
            points.collect()
        })
    }

    /// Compares bits, because NaN doesn't equal itself.
    fn key(write: WriteCommand) -> (SeriesKey, i64, u64) {
        (write.series, write.timestamp, write.value.to_bits())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn batches_hold_every_point_and_fit_in_the_server(
            points in points(),
            max_request_bytes in 2_000_usize..40_000,
        ) {
            let mut requests = Requests::new(max_request_bytes);
            for (series, point) in &points {
                requests.add(&EncodedPoint::new(series, point)).unwrap();
            }

            let mut sent = Vec::new();
            for line in requests.after(0).split_inclusive('\n') {
                prop_assert!(line.len() <= max_request_bytes);
                let Ok(Command::Batch { writes }) = parse(line.trim_end_matches('\n')) else {
                    panic!("not a batch: {line}");
                };
                let records: Vec<_> = writes
                    .iter()
                    .map(|write| WalRecord {
                        series: write.series.clone(),
                        point: Point::new(write.timestamp, write.value),
                    })
                    .collect();
                prop_assert!(WalFrame::batch(&records).is_ok());
                sent.extend(writes);
            }
            let expected = points.into_iter().map(|(series, point)| WriteCommand {
                series,
                timestamp: point.timestamp,
                value: point.value,
            });
            prop_assert!(sent.into_iter().map(key).eq(expected.map(key)));
        }
    }

    #[test]
    fn batches_are_as_large_as_the_limits_allow() {
        // So there is room for longer lengths, too.
        assert_eq!(2 * MAX_BATCH_BYTES, MAX_PAYLOAD_BYTES as usize);
        let point =
            |timestamp| EncodedPoint::new(&"cpu".parse().unwrap(), &Point::new(timestamp, 1.5));
        // " cpu 0 1.5" has ten characters, so two of them and the rest need 26.
        for (max_request_bytes, requests) in [(26, 1), (25, 2)] {
            let mut batches = Requests::new(max_request_bytes);
            batches.add(&point(0)).unwrap();
            batches.add(&point(1)).unwrap();
            assert_eq!(batches.len(), requests, "{max_request_bytes}");
        }

        // Each point takes 22 bytes in the log.
        let mut batches = Requests::new(usize::MAX);
        for index in 0..=(MAX_BATCH_BYTES - 4) / 22 {
            assert_eq!(batches.len(), usize::from(index > 0));
            batches.add(&point(0)).unwrap();
        }
        assert_eq!(batches.len(), 2);
    }

    #[test]
    fn requests_that_the_server_would_refuse_are_not_created() {
        let point = EncodedPoint::new(&"cpu".parse().unwrap(), &Point::new(0, 1.5));
        // "WRITE cpu 0 1.5" and the end of the line.
        assert!(Requests::write(&point, 16).is_ok());
        let error = Requests::write(&point, 15).err().unwrap();
        assert!(matches!(error, Error::TooLarge { limit: 15 }), "{error}");
        let mut requests = Requests::new(15);
        assert!(requests.add(&point).is_err());
        assert!(requests.is_empty());
    }

    #[test]
    fn requests_can_be_sent_from_any_of_them_on() {
        let mut requests = Requests::new(16);
        for timestamp in 0..3 {
            let series = "cpu".parse().unwrap();
            requests
                .add(&EncodedPoint::new(&series, &Point::new(timestamp, 1.0)))
                .unwrap();
        }
        assert_eq!(requests.len(), 3);
        assert_eq!(requests.after(1), "BATCH cpu 1 1.0\nBATCH cpu 2 1.0\n");
        assert_eq!(requests.after(3), "");
        requests.clear();
        assert!(requests.is_empty());
        assert_eq!(requests.after(0), "");
    }
}
