//! Arbitrary columns, shaped so that every branch of every codec is reached.

use proptest::{collection::vec, prelude::*};

use crate::words;

pub fn timestamps(max_len: usize) -> impl Strategy<Value = Vec<i64>> {
    let unrelated = vec(any::<i64>(), 0..=max_len);
    let extreme = vec(
        prop_oneof![
            Just(i64::MIN),
            Just(-1_i64),
            Just(0),
            Just(1),
            Just(i64::MAX)
        ],
        0..=max_len,
    );
    // Shifting makes steps of every magnitude equally likely.
    let step = (any::<i64>(), 0..64_u32).prop_map(|(step, shift)| step >> shift);
    let irregular = (any::<i64>(), vec(step, 0..=max_len)).prop_map(|(start, steps)| {
        steps
            .into_iter()
            .scan(start, |timestamp, step| {
                *timestamp = timestamp.wrapping_add(step);
                Some(*timestamp)
            })
            .collect::<Vec<_>>()
    });
    let regular = (any::<i64>(), any::<i64>(), 0..=max_len).prop_map(|(start, interval, count)| {
        std::iter::successors(Some(start), |last| Some(last.wrapping_add(interval)))
            .take(count)
            .collect::<Vec<_>>()
    });
    prop_oneof![unrelated, extreme, irregular, regular]
}

/// Values as bits, so that failures show NaN payloads.
pub fn value_words(max_len: usize) -> impl Strategy<Value = Vec<u64>> {
    let unrelated = vec(any::<u64>(), 0..=max_len);
    let special = vec(
        prop_oneof![
            Just(0.0_f64.to_bits()),
            Just((-0.0_f64).to_bits()),
            Just(f64::INFINITY.to_bits()),
            Just(f64::MIN_POSITIVE.to_bits()),
            Just(f64::NAN.to_bits()),
            Just(f64::NAN.to_bits() | 0x1234),
            Just(u64::MAX),
        ],
        0..=max_len,
    );
    // Differences with every number of leading and trailing zeros, and repeats.
    let difference = prop_oneof![
        Just(0_u64),
        (any::<u64>(), 0..64_u32, 0..64_u32).prop_map(|(bits, right, left)| bits >> right << left),
    ];
    let related = (any::<u64>(), vec(difference, 0..=max_len)).prop_map(|(start, differences)| {
        differences
            .into_iter()
            .scan(start, |word, difference| {
                *word ^= difference;
                Some(*word)
            })
            .collect::<Vec<_>>()
    });
    prop_oneof![unrelated, special, related, decimal_words(max_len)]
}

/// Decimal numbers with up to as many places as a float can have, close together or far apart, with
/// some other values between them.
fn decimal_words(max_len: usize) -> impl Strategy<Value = Vec<u64>> {
    let column = (0..25_u32, 0..64_u32, 0..20_u32).prop_flat_map(move |(places, shift, odd)| {
        let decimal = any::<i64>().prop_map(move |number| decimal(number >> shift, places));
        vec(
            prop_oneof![
                20 - odd => decimal,
                odd => any::<u64>().prop_map(f64::from_bits),
            ],
            0..=max_len,
        )
    });
    column.prop_map(|column| words(&column))
}

/// Returns the float closest to a number divided by a power of ten.
pub fn decimal(number: i64, places: u32) -> f64 {
    format!("{number}e-{places}").parse().unwrap()
}

/// Short strings that often repeat, mixed with longer ones that rarely do.
pub fn strings(max_len: usize) -> impl Strategy<Value = Vec<String>> {
    vec(prop_oneof!["[a-c]{0,2}", ".{0,40}"], 0..=max_len)
}

pub fn blocks(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        vec(any::<u8>(), 0..=max_len),
        vec(0..3_u8, 0..=max_len),
        (any::<u8>(), 0..=max_len).prop_map(|(byte, len)| vec![byte; len]),
    ]
}
