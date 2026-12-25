//! The contents of a frame: one point, or a batch of points that is stored completely or not at
//! all. RFC 0003 specifies the layouts.

use nova_types::{
    InvalidLabels, InvalidMetricName, InvalidSeries, LabelSet, MetricName, Point, SeriesKey,
};

use crate::{LogPosition, Mark, WalError, WalRecord, format::START_MARKER};

// A payload that starts with a marker holds a batch. Any other payload is a single point and
// starts with the length of its metric name, which is far lower than the markers. Every value with
// `MARKER` as its second byte is reserved for markers, so that older versions recognize new ones.
const MARKER: u8 = 0xFF;
const BATCH_MARKER: [u8; 2] = [0xFF, MARKER];
const LABELED_BATCH_MARKER: [u8; 2] = [0xFE, MARKER];
/// Only in salted logs: a batch with lengths of two bytes for labels.
const LONG_BATCH_MARKER: [u8; 2] = [0xFC, MARKER];
/// The whole payload of a log whose contents moved elsewhere.
pub const MOVED_MARKER: [u8; 2] = [0xFD, MARKER];
/// Only in salted logs: how far the log was synchronized. It holds no points.
pub const MARK_MARKER: [u8; 2] = [0xFA, MARKER];
/// The length of the payload of a mark: the marker, its kind, a position, and a time.
pub const MARK_BYTES: usize = 19;
/// Only in salted logs, as their first frame: where the log begins in the stream of replication. It holds no points.
pub const POSITION_MARKER: [u8; 2] = [0xF9, MARKER];
/// Only in salted logs: a command, such as a deletion, that replication sends in order with the writes. What follows
/// the version is up to the engine.
pub const COMMAND_MARKER: [u8; 2] = [0xF8, MARKER];
/// The marker of the newest kind of record. A new kind gets the next lower first byte.
pub(crate) const NEWEST_MARKER: [u8; 2] = COMMAND_MARKER;
/// Later versions are from a newer Nova.
pub(crate) const COMMAND_VERSION: u8 = 1;
/// The marker, the version, the stream, the number and ID of the term, and the position.
pub const POSITION_BYTES: usize = 2 + 1 + 16 + 8 + 16 + 8;
/// Later versions are from a newer Nova.
pub(crate) const POSITION_VERSION: u8 = 1;
/// Kinds of marks. Later ones are from a newer version.
const MORE_CAN_FOLLOW: u8 = 1;
const LOG_IS_COMPLETE: u8 = 2;
/// As [`MORE_CAN_FOLLOW`], and names the log before, which is durable through its end.
const PREVIOUS_IS_DURABLE: u8 = 3;
/// As [`MORE_CAN_FOLLOW`], in the start of a new log: names the log before, which may not be durable through its end
/// yet.
const FOLLOWS: u8 = 4;
/// The newest kind of mark. Earlier versions stop at a later one with [`crate::WalError::UnsupportedRecord`].
pub(crate) const NEWEST_MARK: u8 = FOLLOWS;
/// A mark of either kind: the number, salt and length of the log before follow.
pub const PREVIOUS_MARK_BYTES: usize = MARK_BYTES + 8 + 4 + 8;

const ENDS_EARLY: WalError = WalError::Corrupt("payload too short");
const MISPLACED_MARKER: WalError = WalError::Corrupt("a marker where Nova never writes it");

/// How a payload stores the labels of a series.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Labels {
    /// No series has any.
    None,
    /// Their number and each length take one byte.
    Short,
    /// Their number and each length take two bytes.
    Long,
}

impl Labels {
    /// Returns the shortest way to store the labels of a series.
    fn of(series: &SeriesKey) -> Self {
        let fits = |len: usize| u8::try_from(len).is_ok();
        let mut labels = series.labels.iter();
        if labels.len() == 0 {
            Self::None
        } else if fits(labels.len())
            && labels.all(|(name, value)| fits(name.len()) && fits(value.len()))
        {
            Self::Short
        } else {
            Self::Long
        }
    }

    const fn marker(self) -> [u8; 2] {
        match self {
            Self::None => BATCH_MARKER,
            Self::Short => LABELED_BATCH_MARKER,
            Self::Long => LONG_BATCH_MARKER,
        }
    }

    fn encode_len(self, payload: &mut Vec<u8>, len: usize) -> Result<(), WalError> {
        const TOO_LONG: WalError = WalError::Corrupt("label too long");
        if self == Self::Long {
            let len = u16::try_from(len).map_err(|_| TOO_LONG)?;
            payload.extend_from_slice(&len.to_le_bytes());
        } else {
            payload.push(u8::try_from(len).map_err(|_| TOO_LONG)?);
        }
        Ok(())
    }

    fn decode_len(self, rest: &mut &[u8]) -> Result<usize, WalError> {
        if self == Self::Long {
            return Ok(u16::from_le_bytes(take_array(rest)?).into());
        }
        let [len] = take_array(rest)?;
        Ok(len.into())
    }
}

/// Encodes one point.
#[cfg(test)]
pub fn encode_point(series: &SeriesKey, point: &Point) -> Result<Vec<u8>, WalError> {
    let mut payload = Vec::new();
    add_point(&mut payload, series, point)?;
    Ok(payload)
}

/// Adds the payload of one point to `payload`.
pub fn add_point(payload: &mut Vec<u8>, series: &SeriesKey, point: &Point) -> Result<(), WalError> {
    let labels = Labels::of(series);
    if labels != Labels::None {
        payload.extend_from_slice(&labels.marker());
        payload.extend_from_slice(&1_u16.to_le_bytes());
    }
    encode_record(payload, series, point, labels)
}

/// Returns how many bytes [`add_point`] adds, or the error that it would return, without adding anything.
pub fn check_point(series: &SeriesKey) -> Result<usize, WalError> {
    let metric = series.metric.as_str().len();
    if u16::try_from(metric).is_err() {
        return Err(WalError::Corrupt("metric too long"));
    }
    let labels = Labels::of(series);
    let mut bytes = 2 + metric + 16;
    if labels != Labels::None {
        let len_bytes = if labels == Labels::Long { 2 } else { 1 };
        let too_long = |len: usize| match labels {
            Labels::Long => u16::try_from(len).is_err(),
            _ => u8::try_from(len).is_err(),
        };
        if too_long(series.labels.len()) {
            return Err(WalError::Corrupt("label too long"));
        }
        bytes += 4 + len_bytes;
        for text in series.labels.iter().flat_map(|(name, value)| [name, value]) {
            if too_long(text.len()) {
                return Err(WalError::Corrupt("label too long"));
            }
            bytes += len_bytes + text.len();
        }
    }
    Ok(bytes)
}

/// The bytes that [`add_point`] adds at most.
pub fn point_size(series: &SeriesKey) -> usize {
    4 + record_size(series)
}

#[cfg(test)]
pub fn encode_batch(records: &[WalRecord]) -> Result<Vec<u8>, WalError> {
    let mut payload = Vec::new();
    add_batch(&mut payload, records)?;
    Ok(payload)
}

/// Adds the payload of a batch to `payload`. One long label makes the lengths in all records longer, so it only
/// happens if it has to.
pub fn add_batch(payload: &mut Vec<u8>, records: &[WalRecord]) -> Result<(), WalError> {
    let count = u16::try_from(records.len()).map_err(|_| WalError::BatchTooLarge)?;
    let labels = records.iter().map(|record| Labels::of(&record.series));
    let labels = labels.max().unwrap_or(Labels::None);
    payload.extend_from_slice(&labels.marker());
    payload.extend_from_slice(&count.to_le_bytes());
    for record in records {
        encode_record(payload, &record.series, &record.point, labels)?;
    }
    Ok(())
}

fn encode_record(
    payload: &mut Vec<u8>,
    series: &SeriesKey,
    point: &Point,
    labels: Labels,
) -> Result<(), WalError> {
    let metric = series.metric.as_str().as_bytes();
    let metric_len =
        u16::try_from(metric.len()).map_err(|_| WalError::Corrupt("metric too long"))?;
    payload.extend_from_slice(&metric_len.to_le_bytes());
    payload.extend_from_slice(metric);
    if labels != Labels::None {
        labels.encode_len(payload, series.labels.len())?;
        for (name, value) in series.labels.iter() {
            for text in [name, value] {
                labels.encode_len(payload, text.len())?;
                payload.extend_from_slice(text.as_bytes());
            }
        }
    }
    payload.extend_from_slice(&point.timestamp.to_le_bytes());
    payload.extend_from_slice(&point.value.to_bits().to_le_bytes());
    Ok(())
}

/// Encodes a mark.
pub fn encode_mark(mark: Mark) -> Vec<u8> {
    let mut payload = Vec::with_capacity(PREVIOUS_MARK_BYTES);
    payload.extend_from_slice(&MARK_MARKER);
    // The mark at the start of a log names the one it follows, a later one the log before once it is durable, and the
    // mark that ends a log names none.
    debug_assert!(
        mark.previous.is_none() || mark.follows.is_none(),
        "a mark names one log"
    );
    debug_assert!(
        !mark.is_last || (mark.previous.is_none() && mark.follows.is_none()),
        "the mark that ends a log names none"
    );
    let named = mark.previous.or(mark.follows);
    payload.push(match (mark.is_last, mark.previous, mark.follows) {
        (true, ..) => LOG_IS_COMPLETE,
        (false, Some(_), _) => PREVIOUS_IS_DURABLE,
        (false, None, Some(_)) => FOLLOWS,
        (false, None, None) => MORE_CAN_FOLLOW,
    });
    payload.extend_from_slice(&mark.synced.to_le_bytes());
    payload.extend_from_slice(&mark.time_ms.to_le_bytes());
    if let (false, Some(previous)) = (mark.is_last, named) {
        payload.extend_from_slice(&previous.number.to_le_bytes());
        payload.extend_from_slice(&previous.salt.to_le_bytes());
        payload.extend_from_slice(&previous.len.to_le_bytes());
    }
    payload
}

/// Returns whether a payload of a salted log is a mark. It is decoded with [`decode_mark`] then.
pub fn is_mark(payload: &[u8]) -> bool {
    payload.starts_with(&MARK_MARKER)
}

/// Decodes a mark. A kind that this version doesn't know is from a newer one.
pub fn decode_mark(payload: &[u8]) -> Result<Mark, WalError> {
    let mut rest = payload.get(MARK_MARKER.len()..).ok_or(ENDS_EARLY)?;
    let [kind] = take_array(&mut rest)?;
    let is_last = match kind {
        MORE_CAN_FOLLOW | PREVIOUS_IS_DURABLE | FOLLOWS => false,
        LOG_IS_COMPLETE => true,
        0 => return Err(WalError::Corrupt("invalid kind of mark")),
        _ => return Err(WalError::UnsupportedRecord),
    };
    let synced = u64::from_le_bytes(take_array(&mut rest)?);
    let time_ms = i64::from_le_bytes(take_array(&mut rest)?);
    let named = if matches!(kind, PREVIOUS_IS_DURABLE | FOLLOWS) {
        Some(crate::Previous {
            number: u64::from_le_bytes(take_array(&mut rest)?),
            salt: u32::from_le_bytes(take_array(&mut rest)?),
            len: u64::from_le_bytes(take_array(&mut rest)?),
        })
    } else {
        None
    };
    let (previous, follows) = if kind == FOLLOWS {
        (None, named)
    } else {
        (named, None)
    };
    if !rest.is_empty() {
        return Err(WalError::Corrupt("invalid payload length"));
    }
    Ok(Mark {
        synced,
        time_ms,
        is_last,
        previous,
        follows,
    })
}

/// Encodes where a log begins in the stream of replication.
pub fn encode_position(position: &LogPosition) -> Vec<u8> {
    let mut payload = Vec::with_capacity(POSITION_BYTES);
    payload.extend_from_slice(&POSITION_MARKER);
    payload.push(POSITION_VERSION);
    payload.extend_from_slice(&position.stream);
    payload.extend_from_slice(&position.term_number.to_le_bytes());
    payload.extend_from_slice(&position.term_id);
    payload.extend_from_slice(&position.position.to_le_bytes());
    payload
}

/// Returns whether a payload of a salted log says where the log begins. It is decoded with [`decode_position`] then.
pub fn is_position(payload: &[u8]) -> bool {
    payload.starts_with(&POSITION_MARKER)
}

/// Decodes where a log begins. A version that this one doesn't know is from a newer Nova.
pub fn decode_position(payload: &[u8]) -> Result<LogPosition, WalError> {
    let mut rest = payload.get(POSITION_MARKER.len()..).ok_or(ENDS_EARLY)?;
    match take_array(&mut rest)? {
        [POSITION_VERSION] => {}
        [0] => return Err(WalError::Corrupt("invalid version of a position")),
        _ => return Err(WalError::UnsupportedRecord),
    }
    let position = LogPosition {
        stream: take_array(&mut rest)?,
        term_number: u64::from_le_bytes(take_array(&mut rest)?),
        term_id: take_array(&mut rest)?,
        position: u64::from_le_bytes(take_array(&mut rest)?),
    };
    if !rest.is_empty() {
        return Err(WalError::Corrupt("invalid payload length"));
    }
    Ok(position)
}

/// Encodes a command, as [`COMMAND_MARKER`] says.
pub fn encode_command(command: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(COMMAND_MARKER.len() + 1 + command.len());
    payload.extend_from_slice(&COMMAND_MARKER);
    payload.push(COMMAND_VERSION);
    payload.extend_from_slice(command);
    payload
}

/// Returns whether a payload of a salted log is a command. It is decoded with [`decode_command`] then.
pub fn is_command(payload: &[u8]) -> bool {
    payload.starts_with(&COMMAND_MARKER)
}

/// Returns what the engine put into a command. A version that this one doesn't know is from a newer Nova.
pub fn decode_command(payload: &[u8]) -> Result<&[u8], WalError> {
    let mut rest = payload.get(COMMAND_MARKER.len()..).ok_or(ENDS_EARLY)?;
    match take_array(&mut rest)? {
        [COMMAND_VERSION] => {}
        [0] => return Err(WalError::Corrupt("invalid version of a command")),
        _ => return Err(WalError::UnsupportedRecord),
    }
    if rest.is_empty() {
        return Err(WalError::Corrupt("an empty command"));
    }
    Ok(rest)
}

/// Returns how many bytes of a batch one point of a series takes at most.
///
/// Every length counts as two bytes, because another series in the batch can have a long label.
pub fn record_size(series: &SeriesKey) -> usize {
    let labels = series.labels.iter();
    let labels: usize = labels
        .map(|(name, value)| 4 + name.len() + value.len())
        .sum();
    2 + series.metric.as_str().len() + 2 + labels + 16
}

/// Creates the key of a series from what a log has. Salted logs can have longer names than plain ones.
type NewKey = fn(&str, &[(&str, &str)]) -> Result<SeriesKey, InvalidSeries>;

/// The rules for names of the builds that wrote plain logs. Later builds only write salted logs, so these never change
/// again, also when clients may write longer names: a plain log holds what those builds accepted, and nothing else.
const PLAIN_METRIC_BYTES: usize = 255;
const PLAIN_LABELS: usize = 32;
const PLAIN_NAME_BYTES: usize = 64;
const PLAIN_VALUE_BYTES: usize = 255;

fn plain_key(metric: &str, labels: &[(&str, &str)]) -> Result<SeriesKey, InvalidSeries> {
    if metric.len() > PLAIN_METRIC_BYTES {
        return Err(InvalidSeries::Metric(InvalidMetricName));
    }
    let metric = MetricName::new(metric).map_err(InvalidSeries::Metric)?;
    if labels.len() > PLAIN_LABELS {
        return Err(InvalidSeries::Labels(InvalidLabels::TooMany));
    }
    let is_plain_name = |name: &str| {
        let mut bytes = name.bytes();
        name.len() <= PLAIN_NAME_BYTES
            && bytes
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    let is_plain_value = |value: &str| {
        (1..=PLAIN_VALUE_BYTES).contains(&value.len()) && !value.chars().any(char::is_control)
    };
    if !labels
        .iter()
        .all(|&(name, value)| is_plain_name(name) && is_plain_value(value))
    {
        return Err(InvalidSeries::Labels(InvalidLabels::Name));
    }
    // This also refuses a name twice.
    let labels = LabelSet::new(labels.iter().copied()).map_err(InvalidSeries::Labels)?;
    Ok(SeriesKey::new(metric, labels))
}

/// Decodes a whole payload of a salted log, or one that was just encoded.
pub fn decode(payload: &[u8]) -> Result<Vec<WalRecord>, WalError> {
    decode_with(payload, SeriesKey::from_stored)
}

fn decode_with(payload: &[u8], new_key: NewKey) -> Result<Vec<WalRecord>, WalError> {
    let mut rest = payload;
    let records = match payload.split_first_chunk::<2>() {
        Some((marker @ &[_, MARKER], batch)) => {
            let labels = match *marker {
                BATCH_MARKER => Labels::None,
                LABELED_BATCH_MARKER => Labels::Short,
                LONG_BATCH_MARKER => Labels::Long,
                MOVED_MARKER | START_MARKER | MARK_MARKER | POSITION_MARKER | COMMAND_MARKER => {
                    return Err(MISPLACED_MARKER);
                }
                _ => return Err(WalError::UnsupportedRecord),
            };
            rest = batch;
            decode_batch(&mut rest, labels, new_key)?
        }
        _ => vec![decode_record(&mut rest, Labels::None, new_key)?],
    };
    if rest.is_empty() {
        Ok(records)
    } else {
        Err(WalError::Corrupt("invalid payload length"))
    }
}

/// Returns whether only a newer version can have written this payload at the beginning of a log.
pub fn is_newer(payload: &[u8]) -> bool {
    let known = [
        BATCH_MARKER,
        LABELED_BATCH_MARKER,
        LONG_BATCH_MARKER,
        MOVED_MARKER,
        START_MARKER,
        MARK_MARKER,
        POSITION_MARKER,
        COMMAND_MARKER,
    ];
    payload
        .first_chunk::<2>()
        .is_some_and(|marker| marker[1] == MARKER && !known.contains(marker))
}

/// Decodes a whole payload of a plain log. `is_first` is for the one at the beginning of the file.
///
/// Newer versions never add to such a log, so there are no unknown kinds of records in it. See [`is_newer`] for the
/// first one.
pub fn decode_plain(payload: &[u8], is_first: bool) -> Result<Vec<WalRecord>, WalError> {
    match payload.split_first_chunk::<2>() {
        // It replaces a whole log. Elsewhere, values happen to have the same bytes.
        Some((&MOVED_MARKER, [])) if is_first => Err(WalError::Moved),
        Some((marker @ &[_, MARKER], _))
            if ![BATCH_MARKER, LABELED_BATCH_MARKER].contains(marker) =>
        {
            Err(MISPLACED_MARKER)
        }
        _ => decode_with(payload, plain_key),
    }
}

fn decode_batch(
    rest: &mut &[u8],
    labels: Labels,
    new_key: NewKey,
) -> Result<Vec<WalRecord>, WalError> {
    let count = u16::from_le_bytes(take_array(rest)?);
    // This reserves no memory for a count that may be wrong.
    (0..count)
        .map(|_| decode_record(rest, labels, new_key))
        .collect()
}

fn decode_record(rest: &mut &[u8], labels: Labels, new_key: NewKey) -> Result<WalRecord, WalError> {
    let metric_len = u16::from_le_bytes(take_array(rest)?);
    let metric = take_text(rest, usize::from(metric_len))?;
    let labels = match labels {
        Labels::None => Vec::new(),
        Labels::Short | Labels::Long => decode_labels(rest, labels)?,
    };
    let series = new_key(metric, &labels).map_err(|error| match error {
        InvalidSeries::Metric(_) => WalError::InvalidMetric,
        _ => WalError::Corrupt("invalid labels"),
    })?;
    let timestamp = i64::from_le_bytes(take_array(rest)?);
    let value = f64::from_bits(u64::from_le_bytes(take_array(rest)?));
    Ok(WalRecord {
        series,
        point: Point::new(timestamp, value),
    })
}

fn decode_labels<'a>(
    rest: &mut &'a [u8],
    labels: Labels,
) -> Result<Vec<(&'a str, &'a str)>, WalError> {
    let count = labels.decode_len(rest)?;
    let mut text = || {
        let len = labels.decode_len(rest)?;
        take_text(rest, len)
    };
    (0..count).map(|_| Ok((text()?, text()?))).collect()
}

fn take_text<'a>(rest: &mut &'a [u8], len: usize) -> Result<&'a str, WalError> {
    let (text, after) = rest.split_at_checked(len).ok_or(ENDS_EARLY)?;
    *rest = after;
    std::str::from_utf8(text).map_err(|_| WalError::Corrupt("a name is not UTF-8"))
}

fn take_array<const N: usize>(rest: &mut &[u8]) -> Result<[u8; N], WalError> {
    let (array, after) = rest.split_first_chunk().ok_or(ENDS_EARLY)?;
    *rest = after;
    Ok(*array)
}

#[cfg(test)]
mod tests {
    use nova_types::{
        LabelSet, MAX_LABELS, MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, MAX_WRITTEN_SERIES_BYTES,
        MetricName, Point, STORED_LABEL_BYTES, SeriesKey,
    };

    use super::{check_point, decode, decode_plain, encode_batch, encode_point, record_size};
    use crate::{MAX_PAYLOAD_BYTES, WalError, WalRecord};

    fn record(labels: &[(&str, &str)]) -> WalRecord {
        WalRecord {
            series: SeriesKey::new(
                MetricName::new("cpu").unwrap(),
                LabelSet::new(labels.iter().copied()).unwrap(),
            ),
            point: Point::new(100, 1.5),
        }
    }

    #[test]
    fn layouts_are_stable() {
        let point = [&100_i64.to_le_bytes()[..], &1.5_f64.to_le_bytes()].concat();
        let plain = record(&[]);
        let labeled = record(&[("host", "a b"), ("az", "1")]);

        // The first two are the layouts from before labels existed.
        let single = [&b"\x03\0cpu"[..], &point].concat();
        assert_eq!(encode_point(&plain.series, &plain.point).unwrap(), single);
        let batch = [&b"\xFF\xFF\x02\0"[..], &single, &single].concat();
        assert_eq!(
            encode_batch(&[plain.clone(), plain.clone()]).unwrap(),
            batch
        );

        let labels = b"\x03\0cpu\x02\x02az\x011\x04host\x03a b";
        let one = [&b"\xFE\xFF\x01\0"[..], labels, &point].concat();
        assert_eq!(encode_point(&labeled.series, &labeled.point).unwrap(), one);
        let mixed = [
            &b"\xFE\xFF\x02\0"[..],
            b"\x03\0cpu\0",
            &point,
            labels,
            &point,
        ]
        .concat();
        assert_eq!(
            encode_batch(&[plain.clone(), labeled.clone()]).unwrap(),
            mixed
        );

        assert_eq!(decode(&single).unwrap(), std::slice::from_ref(&plain));
        assert_eq!(decode(&batch).unwrap(), [plain.clone(), plain.clone()]);
        assert_eq!(decode(&one).unwrap(), std::slice::from_ref(&labeled));
        assert_eq!(decode(&mixed).unwrap(), [plain, labeled]);
    }

    #[test]
    fn cut_or_extended_payloads_are_rejected() {
        let records = [record(&[]), record(&[("host", "a")])];
        let payload = encode_batch(&records).unwrap();
        for len in 0..payload.len() {
            assert!(decode(&payload[..len]).is_err(), "length {len}");
        }
        let extended = [&payload[..], &[0]].concat();
        assert!(matches!(decode(&extended), Err(WalError::Corrupt(_))));
    }

    #[test]
    fn only_long_labels_make_lengths_longer() {
        let stored = |labels: &[(&str, &str)]| WalRecord {
            series: SeriesKey::from_stored("cpu", labels).unwrap(),
            ..record(&[])
        };
        let text = "v".repeat(256);
        let short = stored(&[("a.b", &text[..255])]);
        let long = stored(&[("a", &text)]);
        let point = [&100_i64.to_le_bytes()[..], &1.5_f64.to_le_bytes()].concat();

        let one = [
            &b"\xFC\xFF\x01\0\x03\0cpu\x01\0\x01\0a\0\x01"[..],
            text.as_bytes(),
            &point,
        ]
        .concat();
        assert_eq!(encode_point(&long.series, &long.point).unwrap(), one);
        // A single long label is enough, wherever it is.
        let mixed = [
            &b"\xFC\xFF\x03\0"[..],
            &one[4..],
            b"\x03\0cpu\0\0",
            &point,
            b"\x03\0cpu\x01\0\x03\0a.b\xFF\0",
            &text.as_bytes()[..255],
            &point,
        ]
        .concat();
        let records = [long.clone(), record(&[]), short.clone()];
        assert_eq!(encode_batch(&records).unwrap(), mixed);
        assert_eq!(decode(&mixed).unwrap(), records);
        // What the points are expected to take is exact here, and never too little elsewhere.
        let expected = |records: &[WalRecord]| -> usize {
            records.iter().map(|one| record_size(&one.series)).sum()
        };
        assert_eq!(expected(&records), mixed.len() - 4);
        let batch = encode_batch(&records[1..]).unwrap();
        assert!(batch.starts_with(b"\xFE\xFF"));
        assert!(expected(&records[1..]) >= batch.len() - 4);
        let error = decode_plain(&one, true).unwrap_err();
        assert!(matches!(error, WalError::Corrupt(_)));

        let payload = encode_point(&short.series, &short.point).unwrap();
        assert!(payload.starts_with(b"\xFE\xFF"));
        assert_eq!(decode(&payload).unwrap(), [short]);
        // Their number can be what is too long.
        for (count, marker) in [(255, b"\xFE\xFF"), (256, b"\xFC\xFF")] {
            let names: Vec<_> = (0..count).map(|number| number.to_string()).collect();
            let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
            let record = stored(&labels);
            let payload = encode_point(&record.series, &record.point).unwrap();
            assert!(payload.starts_with(marker), "{count}");
            assert_eq!(decode(&payload).unwrap(), [record]);
        }
    }

    #[test]
    fn plain_logs_keep_their_rules_for_names() {
        let point = [0; 16];
        let labels: &[u8] = b"\x01\x03a.b\x03a\nb";
        let payload = [&b"\xFE\xFF\x01\0\x03\0cpu"[..], labels, &point].concat();
        let error = decode_plain(&payload, false).unwrap_err();
        assert!(matches!(error, WalError::Corrupt("invalid labels")));
        let series = &decode(&payload).unwrap()[0].series;
        assert_eq!(series.labels.get("a.b"), Some("a\nb"));

        // Earlier builds took metrics of up to 255 bytes.
        let metric = "m".repeat(256);
        let len = u16::try_from(metric.len()).unwrap().to_le_bytes();
        let payload = [&len[..], metric.as_bytes(), &point].concat();
        let error = decode_plain(&payload, false).unwrap_err();
        assert!(matches!(error, WalError::InvalidMetric));
        assert_eq!(decode(&payload).unwrap()[0].series.metric.as_str(), metric);
    }

    /// A labeled record of a plain log with one point.
    fn plain_record(metric: &str, labels: &[(&str, &str)]) -> Vec<u8> {
        let mut payload = b"\xFE\xFF\x01\0".to_vec();
        payload.extend(u16::try_from(metric.len()).unwrap().to_le_bytes());
        payload.extend(metric.as_bytes());
        payload.push(u8::try_from(labels.len()).unwrap());
        for text in labels.iter().flat_map(|&(name, value)| [name, value]) {
            payload.push(u8::try_from(text.len()).unwrap());
            payload.extend(text.as_bytes());
        }
        payload.extend([0; 16]);
        payload
    }

    #[test]
    fn plain_logs_accept_what_earlier_builds_wrote_and_nothing_more() {
        let metric = |bytes: usize| "m".repeat(bytes);
        let error = |metric: &str, labels: &[(&str, &str)]| {
            decode_plain(&plain_record(metric, labels), false).err()
        };
        // The metric: at most 255 bytes, of the characters that it has always had.
        assert!(error(&metric(255), &[]).is_none());
        for refused in [metric(256), "m/".to_owned(), String::new()] {
            assert!(
                matches!(error(&refused, &[]), Some(WalError::InvalidMetric)),
                "{refused}"
            );
        }
        let invalid = |labels: &[(&str, &str)]| {
            matches!(
                error("cpu", labels),
                Some(WalError::Corrupt("invalid labels"))
            )
        };
        // At most 32 labels.
        let names: Vec<_> = (0..33).map(|index| format!("l{index}")).collect();
        let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
        assert!(error("cpu", &labels[..32]).is_none());
        assert!(invalid(&labels));
        // Names of at most 64 bytes, a letter or _ first, then letters, digits, and _.
        let (longest, too_long) = ("n".repeat(64), "n".repeat(65));
        for name in [longest.as_str(), "_", "_a1", "A_9"] {
            assert!(error("cpu", &[(name, "v")]).is_none(), "{name}");
        }
        for name in [too_long.as_str(), "", "1a", "a.b", "a-b", "a b", "é"] {
            assert!(invalid(&[(name, "v")]), "{name}");
        }
        // Values of 1 to 255 bytes, without control characters.
        let longest = "v".repeat(255);
        for value in [longest.as_str(), "a b", "é", "\u{2028}"] {
            assert!(error("cpu", &[("a", value)]).is_none(), "{value}");
        }
        // One more byte needs a length of two bytes, which only the long kind of record has, and plain logs refuse.
        let too_long = "v".repeat(254) + "é";
        let series = SeriesKey::from_stored("cpu", &[("a", too_long.as_str())]).unwrap();
        let payload = encode_point(&series, &Point::new(1, 1.0)).unwrap();
        assert!(payload.starts_with(b"\xFC\xFF"));
        assert!(decode_plain(&payload, false).is_err());
        for value in ["", "a\nb", "\0", "\u{7f}", "\u{85}"] {
            assert!(invalid(&[("a", value)]), "{value:?}");
        }
        // No name twice.
        assert!(invalid(&[("a", "1"), ("a", "2")]));
        // Salted logs take all of these.
        let payload = plain_record(&metric(256), &[("a.b", "a\nb")]);
        assert_eq!(
            decode(&payload).unwrap()[0].series.metric.as_str(),
            metric(256)
        );
    }

    #[test]
    fn invalid_labels_are_rejected() {
        let point = [0; 16];
        for labels in [
            &b"\x01\x01a\0"[..],
            b"\x02\x01a\x01b\x01a\x01c",
            b"\x01\x01a\x01\xFF",
        ] {
            let payload = [&b"\xFE\xFF\x01\0\x03\0cpu"[..], labels, &point].concat();
            assert!(matches!(decode(&payload), Err(WalError::Corrupt(_))));
        }
    }

    #[test]
    fn the_largest_valid_series_fits_in_one_frame() {
        // The largest by the earlier limits: 32 labels, names of 64 bytes, values and the metric of 255.
        let earlier = SeriesKey::new(
            MetricName::new("m".repeat(255)).unwrap(),
            LabelSet::new((0..32).map(|index| (format!("l{index:063}"), "v".repeat(255)))).unwrap(),
        );
        // The largest that a client may write now: 12,288 bytes with 256 labels, and 12,288 bytes in one label.
        let names: Vec<_> = (0..MAX_LABELS).map(|n| format!("{n:03}")).collect();
        let (short, long) = ("v".repeat(42), "v".repeat(297));
        let mut labels: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), short.as_str()))
            .collect();
        labels[0].1 = &long;
        let many = SeriesKey::new(
            MetricName::new("m").unwrap(),
            LabelSet::new(labels).unwrap(),
        );
        let one = SeriesKey::new(
            MetricName::new("m").unwrap(),
            LabelSet::new([("l", "v".repeat(MAX_WRITTEN_SERIES_BYTES - 4))]).unwrap(),
        );
        for series in [&many, &one] {
            assert_eq!(series.stored_bytes(), MAX_WRITTEN_SERIES_BYTES);
            series.check_written().unwrap();
        }
        assert_eq!(many.labels.len(), 256);
        for series in [earlier, many, one] {
            let payload = encode_point(&series, &Point::new(1, 1.0)).unwrap();
            assert!(payload.len() <= MAX_PAYLOAD_BYTES as usize);
            assert_eq!(decode(&payload).unwrap()[0].series, series);
        }
    }

    #[test]
    fn the_longest_names_that_a_file_can_have_fit_in_one_frame() {
        let names: Vec<_> = (0..MAX_STORED_LABELS).map(|n| format!("{n:03}")).collect();
        let used = 1 + MAX_STORED_LABELS * (3 + 1 + STORED_LABEL_BYTES);
        let long = "v".repeat(MAX_STORED_SERIES_BYTES - used + 1);
        let mut labels: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
        labels[0].1 = &long;
        let series = SeriesKey::from_stored("m", &labels).unwrap();
        assert_eq!(series.stored_bytes(), MAX_STORED_SERIES_BYTES);
        let payload = encode_point(&series, &Point::new(1, 1.0)).unwrap();
        assert_eq!(payload.len(), 13_336);
        assert_eq!(decode(&payload).unwrap()[0].series, series);
    }

    /// A check before a write, without encoding, knows what encoding would give.
    #[test]
    fn a_check_gives_the_size_of_the_payload() {
        let long = "v".repeat(300);
        let names: Vec<_> = (0..MAX_STORED_LABELS).map(|n| format!("{n:03}")).collect();
        let many: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
        let cases: [&[(&str, &str)]; 5] = [
            &[],
            &[("a", "1")],
            &[("a", "1"), ("host", "web")],
            &[("a", "1"), ("b", long.as_str())],
            &many,
        ];
        for labels in cases {
            let series = SeriesKey::from_stored("cpu", labels).unwrap();
            let payload = encode_point(&series, &Point::new(1, 1.0)).unwrap();
            assert_eq!(check_point(&series).unwrap(), payload.len(), "{labels:?}");
            assert_eq!(crate::WalFrame::check_record(&series).ok(), Some(()));
        }
    }

    /// The capacity guide gives the bytes that each point takes in the log, for a series with 3 short labels and for one
    /// with 8 labels such as Kubernetes adds: `docs/guides/capacity.md`, the table under "Disk". These are its numbers.
    const GUIDE_LOG_BYTES: [(&str, f64); 2] = [
        (
            r#"cpu.usage{host="web-01",region="eu-west",service="api"}"#,
            70.0,
        ),
        (
            concat!(
                r#"container_cpu_usage_seconds_total{cluster="prod-eu-1",namespace="payments","#,
                r#"pod="api-7f9c6d5b8-x2k4q",container="api",node="ip-10-0-12-34","#,
                r#"instance="10.0.12.34:9100",job="kubernetes-pods",zone="eu-west-1b"}"#
            ),
            210.0,
        ),
    ];

    #[test]
    fn the_capacity_guide_gives_the_bytes_of_a_point_in_the_log() {
        // A frame has a header of its own, and a batch the marker and its count. Clients send many points at once.
        const POINTS: usize = 100;
        for (name, guide) in GUIDE_LOG_BYTES {
            let series: SeriesKey = name.parse().unwrap();
            let records = vec![
                WalRecord {
                    series: series.clone(),
                    point: Point::new(1_766_000_000_000, 0.5),
                };
                POINTS
            ];
            let frame = crate::HEADER_BYTES + encode_batch(&records).unwrap().len();
            #[expect(clippy::cast_precision_loss, reason = "small numbers")]
            let each = frame as f64 / POINTS as f64;
            // Each point has its timestamp and value, the name of its metric with its length, and each label with the
            // lengths of its name and value.
            let labels: usize = series
                .labels
                .iter()
                .map(|(name, value)| 2 + name.len() + value.len())
                .sum();
            assert_eq!(
                check_point(&series).unwrap(),
                2 + series.metric.as_str().len() + 16 + 1 + labels + 4
            );
            assert!(
                (each - guide).abs() <= guide * 0.05,
                "a point of {name} takes {each:.1} bytes in the log, and the guide says {guide}"
            );
        }
    }
}
