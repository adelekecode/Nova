//! The contents of a frame: one point, or a batch of points that is stored completely or not at
//! all. RFC 0003 specifies the layouts.

use nova_types::{LabelSet, MetricName, Point, SeriesKey};

use crate::{WalError, WalRecord};

// A payload that starts with a marker holds a batch. Any other payload is a single point and
// starts with the length of its metric name, which is far lower than the markers. Every value with
// `MARKER` as its second byte is reserved for markers, so that older versions recognize new ones.
const MARKER: u8 = 0xFF;
const BATCH_MARKER: [u8; 2] = [0xFF, MARKER];
const LABELED_BATCH_MARKER: [u8; 2] = [0xFE, MARKER];
/// The whole payload of a log whose contents moved elsewhere.
pub const MOVED_MARKER: [u8; 2] = [0xFD, MARKER];

const ENDS_EARLY: WalError = WalError::Corrupt("payload too short");

/// Encodes one point.
pub fn encode_point(series: &SeriesKey, point: &Point) -> Result<Vec<u8>, WalError> {
    let mut payload = Vec::new();
    if series.labels.is_empty() {
        encode_record(&mut payload, series, point, false)?;
    } else {
        payload.extend_from_slice(&LABELED_BATCH_MARKER);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        encode_record(&mut payload, series, point, true)?;
    }
    Ok(payload)
}

/// Encodes a batch.
///
/// Batches without labels keep the layout they had before labels existed, so that older versions
/// can still read the log.
pub fn encode_batch(records: &[WalRecord]) -> Result<Vec<u8>, WalError> {
    let count = u16::try_from(records.len()).map_err(|_| WalError::BatchTooLarge)?;
    let labeled = records
        .iter()
        .any(|record| !record.series.labels.is_empty());
    let mut payload = Vec::new();
    payload.extend_from_slice(if labeled {
        &LABELED_BATCH_MARKER
    } else {
        &BATCH_MARKER
    });
    payload.extend_from_slice(&count.to_le_bytes());
    for record in records {
        encode_record(&mut payload, &record.series, &record.point, labeled)?;
    }
    Ok(payload)
}

fn encode_record(
    payload: &mut Vec<u8>,
    series: &SeriesKey,
    point: &Point,
    labeled: bool,
) -> Result<(), WalError> {
    let metric = series.metric.as_str().as_bytes();
    let metric_len =
        u16::try_from(metric.len()).map_err(|_| WalError::Corrupt("metric too long"))?;
    payload.extend_from_slice(&metric_len.to_le_bytes());
    payload.extend_from_slice(metric);
    if labeled {
        payload.push(short_len(series.labels.len())?);
        for (name, value) in series.labels.iter() {
            for text in [name, value] {
                payload.push(short_len(text.len())?);
                payload.extend_from_slice(text.as_bytes());
            }
        }
    }
    payload.extend_from_slice(&point.timestamp.to_le_bytes());
    payload.extend_from_slice(&point.value.to_bits().to_le_bytes());
    Ok(())
}

/// Returns how many bytes of a batch one point of a series takes at most.
pub fn record_size(series: &SeriesKey) -> usize {
    let labels = series.labels.iter();
    let labels: usize = labels
        .map(|(name, value)| 2 + name.len() + value.len())
        .sum();
    2 + series.metric.as_str().len() + 1 + labels + 16
}

/// The limits on labels in `nova_types` keep every count and length within a byte.
fn short_len(len: usize) -> Result<u8, WalError> {
    u8::try_from(len).map_err(|_| WalError::Corrupt("label too long"))
}

/// Decodes a whole payload.
pub fn decode(payload: &[u8]) -> Result<Vec<WalRecord>, WalError> {
    let mut rest = payload;
    let records = if let Some(batch) = payload.strip_prefix(&BATCH_MARKER) {
        rest = batch;
        decode_batch(&mut rest, false)?
    } else if let Some(batch) = payload.strip_prefix(&LABELED_BATCH_MARKER) {
        rest = batch;
        decode_batch(&mut rest, true)?
    } else if payload == MOVED_MARKER {
        return Err(WalError::Moved);
    } else if payload.get(1) == Some(&MARKER) {
        return Err(WalError::UnsupportedRecord);
    } else {
        vec![decode_record(&mut rest, false)?]
    };
    if rest.is_empty() {
        Ok(records)
    } else {
        Err(WalError::Corrupt("invalid payload length"))
    }
}

fn decode_batch(rest: &mut &[u8], labeled: bool) -> Result<Vec<WalRecord>, WalError> {
    let count = u16::from_le_bytes(take_array(rest)?);
    (0..count).map(|_| decode_record(rest, labeled)).collect()
}

fn decode_record(rest: &mut &[u8], labeled: bool) -> Result<WalRecord, WalError> {
    let metric_len = u16::from_le_bytes(take_array(rest)?);
    let metric = MetricName::new(take_text(rest, usize::from(metric_len))?)
        .map_err(|_| WalError::InvalidMetric)?;
    let labels = if labeled {
        decode_labels(rest)?
    } else {
        LabelSet::default()
    };
    let timestamp = i64::from_le_bytes(take_array(rest)?);
    let value = f64::from_bits(u64::from_le_bytes(take_array(rest)?));
    Ok(WalRecord {
        series: SeriesKey::new(metric, labels),
        point: Point::new(timestamp, value),
    })
}

fn decode_labels(rest: &mut &[u8]) -> Result<LabelSet, WalError> {
    let [count] = take_array(rest)?;
    let mut text = || {
        let [len] = take_array(rest)?;
        take_text(rest, usize::from(len))
    };
    let labels = (0..count)
        .map(|_| Ok((text()?, text()?)))
        .collect::<Result<Vec<_>, WalError>>()?;
    LabelSet::new(labels).map_err(|_| WalError::Corrupt("invalid labels"))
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
        LabelSet, MAX_LABEL_NAME_BYTES, MAX_LABEL_VALUE_BYTES, MAX_LABELS, MAX_METRIC_NAME_BYTES,
        MetricName, Point, SeriesKey,
    };

    use super::{decode, encode_batch, encode_point};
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
    fn invalid_labels_are_rejected() {
        let point = [0; 16];
        for labels in [
            &b"\x01\x010\x01a"[..],
            b"\x01\x01a\0",
            b"\x02\x01a\x01b\x01a\x01c",
            b"\x01\x01a\x01\xFF",
        ] {
            let payload = [&b"\xFE\xFF\x01\0\x03\0cpu"[..], labels, &point].concat();
            assert!(matches!(decode(&payload), Err(WalError::Corrupt(_))));
        }
    }

    #[test]
    fn the_largest_valid_series_fits_in_one_frame() {
        let labels = LabelSet::new((0..MAX_LABELS).map(|index| {
            (
                format!("l{index:0width$}", width = MAX_LABEL_NAME_BYTES - 1),
                "v".repeat(MAX_LABEL_VALUE_BYTES),
            )
        }))
        .unwrap();
        let metric = MetricName::new("m".repeat(MAX_METRIC_NAME_BYTES)).unwrap();
        let series = SeriesKey::new(metric, labels);
        let payload = encode_point(&series, &Point::new(1, 1.0)).unwrap();
        assert!(payload.len() <= MAX_PAYLOAD_BYTES as usize);
        assert_eq!(decode(&payload).unwrap()[0].series, series);
    }
}
