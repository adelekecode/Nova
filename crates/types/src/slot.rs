//! Which of [`SLOTS`] slots a series belongs to, for a database spread over several servers.
//!
//! The slot is CRC-16/XMODEM of the series' *slot key*, modulo [`SLOTS`]: the function that Redis Cluster uses for its
//! keys, so that clients in any language can compute it. The slot key is one fixed way to write a series as bytes:
//!
//! - the metric name, as its bytes;
//! - then, for each label in ascending order of its name, the byte `0xFF`, and the name and the value, each as its
//!   length in 4 bytes, least significant first, and its UTF-8 bytes.
//!
//! A metric name never has the byte `0xFF`, and UTF-8 text never has it either, so the metric ends where the first
//! label begins, and the lengths keep names and values, which can be any text, from being read in two ways. A series
//! without labels has its metric name as its slot key, which is also what a Redis cluster client hashes for that key.
//!
//! With *tag labels*, a series that has at least one of them has only those labels in its slot key, written the same
//! way, without its metric. Series with the same values of the tag labels share a slot, whatever else they have.
//!
//! Nothing here may ever change once data is placed by it: the tests compare fixed values for that reason.

use crate::SeriesKey;

/// The number of slots, as in Redis Cluster.
pub const SLOTS: u16 = 16_384;

/// The polynomial of CRC-16/XMODEM, without its highest bit.
const POLYNOMIAL: u16 = 0x1021;

/// Comes before each label in a slot key. It is never in a metric name or in UTF-8 text.
const LABEL_MARK: u8 = 0xFF;

/// The CRC of each byte, so that a byte takes one step, not eight.
const TABLE: [u16; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        #[expect(clippy::cast_possible_truncation, reason = "the index is below 256")]
        let mut crc = (index as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 == 0 {
                crc << 1
            } else {
                (crc << 1) ^ POLYNOMIAL
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

/// A CRC-16/XMODEM that is being computed: width 16, polynomial 0x1021, starting at 0, with no reflection and nothing
/// added at the end.
#[derive(Clone, Copy, Debug, Default)]
struct Crc16(u16);

impl Crc16 {
    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let [high, _] = self.0.to_be_bytes();
            self.0 = (self.0 << 8) ^ TABLE[usize::from(high ^ byte)];
        }
    }

    /// Adds a name or a value of a label: its length, and its bytes.
    fn update_text(&mut self, text: &str) {
        self.update(&text_length(text));
        self.update(text.as_bytes());
    }

    const fn slot(self) -> u16 {
        self.0 & (SLOTS - 1)
    }
}

/// Returns the CRC-16/XMODEM of the bytes. That of `b"123456789"` is `0x31C3`.
#[must_use]
pub fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = Crc16::default();
    crc.update(bytes);
    crc.0
}

/// Returns the slot of the bytes, all of them, as Redis Cluster computes it for a key without a hash tag.
#[must_use]
pub fn key_slot(bytes: &[u8]) -> u16 {
    let mut crc = Crc16::default();
    crc.update(bytes);
    crc.slot()
}

/// Returns the slot that a Redis cluster client computes for a key, with the hash tags of Redis: if the key has a `{`,
/// and a `}` after it with at least one byte between them, only what is between the first `{` and the first `}` after
/// it is hashed. Otherwise the whole key is.
///
/// Nova doesn't place series by it, since the braces of a Nova key hold labels. It tells where such a client sends a
/// key.
#[must_use]
pub fn redis_key_slot(key: &[u8]) -> u16 {
    let tag = key.iter().position(|&byte| byte == b'{').and_then(|open| {
        let rest = &key[open + 1..];
        rest.iter()
            .position(|&byte| byte == b'}')
            .filter(|&close| close > 0)
            .map(|close| &rest[..close])
    });
    key_slot(tag.unwrap_or(key))
}

/// Returns the slot of a series. `tags` names the tag labels, if there are any, in any order.
#[must_use]
pub fn series_slot(series: &SeriesKey, tags: &[&str]) -> u16 {
    let mut crc = Crc16::default();
    write_slot_key(series, tags, |part| match part {
        Part::Bytes(bytes) => crc.update(bytes),
        Part::Text(text) => crc.update_text(text),
    });
    crc.slot()
}

/// Returns the slot key of a series, whose CRC-16/XMODEM gives [`series_slot`]. `tags` names the tag labels, if there
/// are any, in any order.
#[must_use]
pub fn slot_key(series: &SeriesKey, tags: &[&str]) -> Vec<u8> {
    let mut key = Vec::new();
    write_slot_key(series, tags, |part| match part {
        Part::Bytes(bytes) => key.extend_from_slice(bytes),
        Part::Text(text) => {
            key.extend_from_slice(&text_length(text));
            key.extend_from_slice(text.as_bytes());
        }
    });
    key
}

enum Part<'a> {
    /// Bytes as they are.
    Bytes(&'a [u8]),
    /// A name or a value of a label, after its length.
    Text(&'a str),
}

/// Gives the parts of the slot key of a series, in order. It is the one place that says what a slot key is.
fn write_slot_key<'a>(series: &'a SeriesKey, tags: &[&str], mut write: impl FnMut(Part<'a>)) {
    let is_tag = |name: &str| tags.contains(&name);
    let tagged = series.labels.iter().any(|(name, _)| is_tag(name));
    if !tagged {
        write(Part::Bytes(series.metric.as_str().as_bytes()));
    }
    // The labels are kept in ascending order of their names, by bytes.
    for (name, value) in series.labels.iter() {
        if !tagged || is_tag(name) {
            write(Part::Bytes(&[LABEL_MARK]));
            write(Part::Text(name));
            write(Part::Text(value));
        }
    }
}

/// The length of a name or a value of a label, in 4 bytes, least significant first. A whole series is far shorter than
/// 4 GiB.
fn text_length(text: &str) -> [u8; 4] {
    u32::try_from(text.len()).unwrap_or(u32::MAX).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::{SLOTS, crc16, key_slot, redis_key_slot, series_slot, slot_key};
    use crate::{LabelSet, MetricName, SeriesKey};

    type Labels<'a> = &'a [(&'a str, &'a str)];

    fn series(metric: &str, labels: Labels<'_>) -> SeriesKey {
        SeriesKey::new(
            MetricName::new(metric).unwrap(),
            LabelSet::new(labels.iter().copied()).unwrap(),
        )
    }

    #[test]
    fn the_crc_is_that_of_xmodem() {
        // The check value of CRC-16/XMODEM, which the crc16.c of Redis also gives.
        assert_eq!(crc16(b"123456789"), 0x31C3);
        assert_eq!(crc16(b""), 0);
        assert_eq!(crc16(&[0]), 0);
        assert_eq!(crc16(&[1]), 0x1021);
    }

    #[test]
    fn keys_have_the_slots_that_redis_gives_them() {
        // `CLUSTER KEYSLOT somekey` and `CLUSTER KEYSLOT foo{hash_tag}` in the documentation of Redis.
        assert_eq!(redis_key_slot(b"somekey"), 11_058);
        assert_eq!(redis_key_slot(b"foo{hash_tag}"), 2_515);
        assert_eq!(key_slot(b"hash_tag"), 2_515);
        for (key, slot) in [
            (&b"foo"[..], 12_182),
            (b"bar", 5_061),
            (b"cpu", 9_296),
            (b"123456789", 0x31C3 & (SLOTS - 1)),
            (b"", 0),
        ] {
            assert_eq!(key_slot(key), slot, "{}", String::from_utf8_lossy(key));
            assert_eq!(redis_key_slot(key), slot);
        }
    }

    #[test]
    fn hash_tags_follow_the_rules_of_redis() {
        // The examples of the Redis Cluster specification.
        assert_eq!(redis_key_slot(b"{user1000}.following"), 3_443);
        assert_eq!(redis_key_slot(b"{user1000}.followers"), 3_443);
        // Nothing between the braces: the whole key.
        assert_eq!(redis_key_slot(b"foo{}{bar}"), key_slot(b"foo{}{bar}"));
        assert_eq!(redis_key_slot(b"foo{}{bar}"), 8_363);
        assert_eq!(redis_key_slot(b"{}foo"), key_slot(b"{}foo"));
        // From the first `{` to the first `}` after it.
        assert_eq!(redis_key_slot(b"foo{{bar}}zap"), key_slot(b"{bar"));
        assert_eq!(redis_key_slot(b"foo{{bar}}zap"), 4_015);
        assert_eq!(redis_key_slot(b"foo{bar}{zap}"), key_slot(b"bar"));
        // No `}` after the `{`.
        assert_eq!(redis_key_slot(b"foo}{bar"), key_slot(b"foo}{bar"));
        assert_eq!(redis_key_slot(b"foo{bar"), key_slot(b"foo{bar"));
    }

    /// Fixed forever: a change here moves series to other slots.
    #[test]
    fn series_have_fixed_slots() {
        let cases: [(&str, Labels<'_>, u16); 8] = [
            ("cpu", &[], 9_296),
            ("cpu", &[("host", "a")], 9_566),
            ("cpu", &[("host", "a"), ("dc", "eu")], 8_335),
            (
                "http_requests_total",
                &[("method", "GET"), ("code", "200"), ("path", "/api/v1")],
                6_727,
            ),
            ("m", &[("a", "b\0c")], 13_939),
            ("m", &[("a\0b", "c")], 8_985),
            (
                "temp:celsius",
                &[("room", "Küche"), ("sensor", "字😀")],
                4_701,
            ),
            ("x", &[("le", "+Inf")], 7_907),
        ];
        for (metric, labels, slot) in cases {
            assert_eq!(
                series_slot(&series(metric, labels), &[]),
                slot,
                "{metric} {labels:?}"
            );
        }
    }

    #[test]
    fn the_slot_key_is_written_in_one_way() {
        assert_eq!(slot_key(&series("cpu", &[]), &[]), b"cpu");
        assert_eq!(
            slot_key(&series("cpu", &[("host", "a"), ("dc", "eu")]), &[]),
            b"cpu\xff\x02\0\0\0dc\x02\0\0\0eu\xff\x04\0\0\0host\x01\0\0\0a"
        );
        assert_eq!(
            slot_key(
                &series("cpu", &[("tenant", "acme"), ("host", "a")]),
                &["tenant"]
            ),
            b"\xff\x06\0\0\0tenant\x04\0\0\0acme"
        );
        // A metric alone has the slot that a Redis cluster client gives it.
        assert_eq!(
            series_slot(&series("cpu", &[]), &[]),
            redis_key_slot(b"cpu")
        );
    }

    #[test]
    fn tag_labels_keep_series_together() {
        let tags = ["tenant"];
        let slot = series_slot(&series("cpu", &[("tenant", "acme"), ("host", "a")]), &tags);
        assert_eq!(slot, 8_393);
        assert_eq!(
            series_slot(&series("mem", &[("tenant", "acme")]), &tags),
            slot
        );
        assert_eq!(
            series_slot(
                &series("disk", &[("tenant", "acme"), ("dev", "sda")]),
                &tags
            ),
            slot
        );
        // A series without a tag label is placed by all of it.
        assert_eq!(
            series_slot(&series("cpu", &[("host", "a")]), &tags),
            series_slot(&series("cpu", &[("host", "a")]), &[])
        );
        // Several tag labels: all that the series has, in the order of their names.
        let both = ["tenant", "region"];
        assert_eq!(
            series_slot(
                &series("a", &[("region", "eu"), ("tenant", "acme"), ("x", "1")]),
                &both
            ),
            series_slot(
                &series("b", &[("tenant", "acme"), ("region", "eu")]),
                &["region", "tenant"]
            ),
        );
        assert_ne!(
            series_slot(&series("a", &[("region", "eu"), ("tenant", "acme")]), &both),
            series_slot(&series("a", &[("tenant", "acme")]), &both),
        );
    }

    /// Series whose labels differ a little, as most do, spread evenly: each slot has about as many as the others.
    #[test]
    fn series_spread_evenly_over_the_slots() {
        const PER_SLOT: usize = 16;
        let total = usize::from(SLOTS) * PER_SLOT;
        for name in ["host", "instance", "pod"] {
            let mut counts = vec![0_usize; usize::from(SLOTS)];
            for index in 0..total {
                let value = format!("{name}-{index}");
                counts[usize::from(series_slot(&series("cpu", &[(name, &value)]), &[]))] += 1;
            }
            // What a group owns is a range of many slots, such as 256 of them for 64 groups. Each range has its
            // share within 1%.
            for range in counts.chunks(256) {
                let sum: usize = range.iter().sum();
                assert!(sum.abs_diff(total / 64) < total / 64 / 100, "{name}: {sum}");
            }
            // Each slot too, more roughly: a CRC of names that count up isn't quite random. A chi-squared sum,
            // which would be about 16,383 for slots chosen at random, is up to 1.22 times that for these names.
            let expected = f64::from(u32::try_from(PER_SLOT).unwrap());
            let chi_squared: f64 = counts
                .iter()
                .map(|&count| {
                    let difference = f64::from(u32::try_from(count).unwrap()) - expected;
                    difference * difference / expected
                })
                .sum();
            assert!(chi_squared < 1.5 * 16_383.0, "{name}: {chi_squared}");
            let (least, most) = (counts.iter().min().unwrap(), counts.iter().max().unwrap());
            assert!(*least >= 2 && *most <= 40, "{name}: from {least} to {most}");
        }
    }

    fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z_]{1,8}",
            any::<String>().prop_filter("not empty", |text| !text.is_empty()),
        ]
    }

    fn labels() -> impl Strategy<Value = Vec<(String, String)>> {
        proptest::collection::btree_map(text(), text(), 0..6)
            .prop_map(|labels| labels.into_iter().collect())
    }

    proptest! {
        #[test]
        fn the_slot_is_that_of_the_slot_key(
            metric in "[a-zA-Z_:][a-zA-Z0-9_.:-]{0,16}",
            labels in labels(),
            tagged in any::<bool>(),
        ) {
            let key = SeriesKey::new(MetricName::new(metric).unwrap(), LabelSet::new(labels.clone()).unwrap());
            let tags: Vec<&str> = labels.iter().take(usize::from(tagged)).map(|(name, _)| name.as_str()).collect();
            let slot = series_slot(&key, &tags);
            prop_assert!(slot < SLOTS);
            prop_assert_eq!(slot, key_slot(&slot_key(&key, &tags)));
        }

        #[test]
        fn the_order_of_labels_makes_no_difference(
            metric in "[a-z]{1,8}",
            labels in labels(),
            rotate in 0_usize..6,
        ) {
            let mut turned = labels.clone();
            if !turned.is_empty() {
                let by = rotate % turned.len();
                turned.rotate_left(by);
                turned.reverse();
            }
            let first = SeriesKey::new(MetricName::new(metric.clone()).unwrap(), LabelSet::new(labels).unwrap());
            let second = SeriesKey::new(MetricName::new(metric).unwrap(), LabelSet::new(turned).unwrap());
            prop_assert_eq!(series_slot(&first, &[]), series_slot(&second, &[]));
        }

        #[test]
        fn different_series_have_different_slot_keys(
            first in ("[a-z]{1,4}", labels()),
            second in ("[a-z]{1,4}", labels()),
        ) {
            let make = |(metric, labels): (String, Vec<(String, String)>)| {
                SeriesKey::new(MetricName::new(metric).unwrap(), LabelSet::new(labels).unwrap())
            };
            let (first, second) = (make(first), make(second));
            prop_assert_eq!(first == second, slot_key(&first, &[]) == slot_key(&second, &[]));
        }

        #[test]
        fn random_series_fill_the_slots(seed in any::<u64>()) {
            // 4,096 series of random names over 64 ranges of 256 slots, as 64 groups would own them.
            let mut ranges: HashMap<u16, usize> = HashMap::new();
            for index in 0..4_096_u64 {
                let value = format!("{:016x}", seed.wrapping_add(index).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                *ranges.entry(series_slot(&series("m", &[("id", &value)]), &[]) / 256).or_default() += 1;
            }
            prop_assert_eq!(ranges.len(), 64);
            prop_assert!(ranges.values().all(|&count| (20..=110).contains(&count)), "{:?}", ranges);
        }
    }
}
