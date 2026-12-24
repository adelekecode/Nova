//! Decoding bytes that no encoder produced.

use nova_compression::{
    CodecError, MAX_BLOCK_BYTES, MAX_COLUMN_POINTS, MAX_STRINGS, TimestampCodec, ValueCodec,
    compress_block, decode_strings, decode_timestamp_runs, decode_timestamps,
    decode_timestamps_into, decode_value_runs, decode_values, decode_values_into, decompress_block,
    encode_strings,
};
use proptest::{collection::vec, prelude::*};

use crate::{
    strategies::{blocks, strings, timestamps, value_words},
    values,
};

/// Damages an encoding of `count` items in every small way. `decode` returns how many items it
/// decoded.
///
/// Missing and extra bytes are always noticed. A changed bit can turn one valid encoding into
/// another, but never into one of a different length.
fn check_damage(encoded: &[u8], count: usize, decode: impl Fn(&[u8]) -> Result<usize, CodecError>) {
    assert_eq!(decode(encoded), Ok(count));
    for len in 0..encoded.len() {
        assert!(decode(&encoded[..len]).is_err(), "cut to {len} bytes");
    }
    assert!(decode(&[encoded, &[0]].concat()).is_err(), "one more byte");
    for bit in 0..encoded.len() * 8 {
        let mut damaged = encoded.to_vec();
        damaged[bit / 8] ^= 1 << (bit % 8);
        if let Ok(decoded) = decode(&damaged) {
            assert_eq!(decoded, count, "bit {bit}");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 32 }))]

    #[test]
    fn damaged_timestamps_never_decode_to_another_length(column in timestamps(24)) {
        for codec in TimestampCodec::ALL {
            check_damage(&codec.encode(&column), column.len(), |encoded| {
                decode_timestamps(encoded, column.len()).map(|decoded| decoded.len())
            });
        }
    }

    #[test]
    fn damaged_values_never_decode_to_another_length(column in value_words(24)) {
        for codec in ValueCodec::ALL {
            check_damage(&codec.encode(&values(&column)), column.len(), |encoded| {
                decode_values(encoded, column.len()).map(|decoded| decoded.len())
            });
        }
    }

    #[test]
    fn damaged_strings_never_decode_to_another_length(list in strings(12)) {
        check_damage(&encode_strings(&list), list.len(), |encoded| {
            decode_strings(encoded, list.len()).map(|decoded| decoded.len())
        });
    }

    #[test]
    fn damaged_blocks_never_decode_to_another_length(block in blocks(200)) {
        check_damage(&compress_block(&block), block.len(), |encoded| {
            decompress_block(encoded).map(|decoded| decoded.len())
        });
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 1_024 }))]

    #[test]
    fn arbitrary_bytes_never_decode_to_another_length(
        codec in 0..10_u8,
        body in vec(any::<u8>(), 0..100),
        count in 0..100_usize,
    ) {
        let encoded = [&[codec], &body[..]].concat();
        if let Ok(timestamps) = decode_timestamps(&encoded, count) {
            prop_assert_eq!(timestamps.len(), count);
        }
        if let Ok(values) = decode_values(&encoded, count) {
            prop_assert_eq!(values.len(), count);
        }
        if let Ok(strings) = decode_strings(&encoded, count) {
            prop_assert_eq!(strings.len(), count);
        }
        // Runs agree with the decoder about what the bytes hold, also when they are damaged.
        let mut runs = Vec::new();
        match decode_timestamp_runs(&encoded, count, &mut runs) {
            Ok(true) => {
                prop_assert_eq!(runs.iter().map(|run| run.2).sum::<usize>(), count);
                let timestamps = decode_timestamps(&encoded, count).unwrap();
                let first = runs.first().map(|run| run.0);
                prop_assert_eq!(first, timestamps.first().copied());
            }
            Ok(false) => prop_assert!(runs.is_empty()),
            Err(error) => {
                prop_assert!(runs.is_empty());
                prop_assert_eq!(Err(error), decode_timestamps(&encoded, count).map(|_| ()));
            }
        }
        let mut runs = Vec::new();
        match decode_value_runs(&encoded, count, &mut runs) {
            Ok(true) => {
                prop_assert_eq!(runs.iter().map(|run| run.1).sum::<usize>(), count);
                prop_assert!(decode_values(&encoded, count).is_ok());
            }
            Ok(false) => prop_assert!(runs.is_empty()),
            Err(error) => {
                prop_assert!(runs.is_empty());
                prop_assert_eq!(Err(error), decode_values(&encoded, count).map(|_| ()));
            }
        }
        if let Ok(block) = decompress_block(&encoded) {
            prop_assert!(block.len() <= MAX_BLOCK_BYTES);
        }
    }
}

#[test]
fn missing_unknown_and_misplaced_codecs_are_named() {
    for encoded in [&[][..], &[9], &[0xFF, 0, 0]] {
        let unknown = CodecError::UnknownCodec;
        assert_eq!(decode_timestamps(encoded, 0), Err(unknown));
        assert_eq!(decode_values(encoded, 0), Err(unknown));
        assert_eq!(decode_strings(encoded, 0), Err(unknown));
        assert_eq!(decompress_block(encoded), Err(unknown));
    }
    // Codec bytes are unique across kinds of data, so mixing up columns is noticed.
    let timestamps = TimestampCodec::DeltaOfDelta.encode(&[1, 2, 3]);
    assert_eq!(decode_values(&timestamps, 3), Err(CodecError::UnknownCodec));
    let values = ValueCodec::Xor.encode(&[1.0, 2.0, 3.0]);
    assert_eq!(decode_timestamps(&values, 3), Err(CodecError::UnknownCodec));
}

#[test]
fn requests_over_the_limit_are_refused() {
    let too_many = CodecError::TooManyPoints;
    for count in [MAX_COLUMN_POINTS + 1, usize::MAX] {
        assert_eq!(decode_timestamps(&[0], count), Err(too_many));
        assert_eq!(decode_values(&[0], count), Err(too_many));
    }
    for count in [MAX_STRINGS + 1, usize::MAX] {
        assert_eq!(decode_strings(&[6, 0], count), Err(too_many));
    }
    let mut timestamps = vec![0; MAX_COLUMN_POINTS + 1];
    assert_eq!(decode_timestamps_into(&[0], &mut timestamps), Err(too_many));
    let mut values = vec![0.0; MAX_COLUMN_POINTS + 1];
    assert_eq!(decode_values_into(&[0], &mut values), Err(too_many));
}

#[test]
fn run_lengths_must_fit_the_column() {
    let empty = [0_u8];
    let one_too_many = [4];
    let huge = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
    for len in [&empty[..], &one_too_many[..], &huge[..]] {
        let timestamps = [&[3, 20][..], len].concat();
        assert_eq!(decode_timestamps(&timestamps, 3), Err(CodecError::Corrupt));
        let values = [&[5, 0, 0, 0, 0, 0, 0, 0, 0][..], len].concat();
        assert_eq!(decode_values(&values, 3), Err(CodecError::Corrupt));
    }
}

#[test]
fn empty_runs_are_rejected_even_if_the_column_is_complete() {
    // Both columns also hold a run of three, so only the empty run is wrong.
    let timestamps = [3, 20, 0, 20, 3];
    assert_eq!(decode_timestamps(&timestamps, 3), Err(CodecError::Corrupt));
    let run = |len| [0, 0, 0, 0, 0, 0, 0, 0, len];
    let values = [&[5][..], &run(0), &run(3)].concat();
    assert_eq!(decode_values(&values, 3), Err(CodecError::Corrupt));
}

#[test]
fn impossible_xor_windows_are_rejected() {
    let column = |bits: &[u8]| [&[4, 0, 0, 0, 0, 0, 0, 0, 0][..], bits].concat();
    // A one, then a zero: use the last window, but there is none yet.
    let no_window = column(&[0b1000_0000, 0]);
    assert_eq!(decode_values(&no_window, 2), Err(CodecError::Corrupt));
    // 31 leading zeros and 64 changed bits do not fit in a value.
    let too_wide = column(&[0xFF; 12]);
    assert_eq!(decode_values(&too_wide, 2), Err(CodecError::Corrupt));
}

#[test]
fn impossible_decimals_are_rejected() {
    let exception = |gap: &[u8]| [gap, &[0; 8]].concat();
    let past_every_value = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
    let cases: [(&str, Vec<u8>); 7] = [
        ("no such power of ten", vec![46, 0, 2, 0, 0]),
        ("too many bits", [&[0, 0, 2, 57, 0][..], &[0; 15]].concat()),
        ("nonzero unused bits", vec![0, 0, 2, 1, 0, 0b0010_0000]),
        (
            "exception after the end",
            [&[0, 1], &exception(&[3])[..], &[2, 0, 0]].concat(),
        ),
        (
            "distance that overflows",
            [
                &[0, 2],
                &exception(&[0])[..],
                &exception(&past_every_value),
                &[2, 0, 0],
            ]
            .concat(),
        ),
        (
            "more exceptions than values",
            [&[0, 4], &exception(&[0]).repeat(4)[..], &[2, 0, 0]].concat(),
        ),
        ("one more byte", vec![0, 0, 2, 0, 0, 0]),
    ];
    // Without any of these problems, it is a column.
    assert_eq!(decode_values(&[8, 0, 0, 2, 0, 0], 3), Ok(vec![1.0; 3]));
    for (problem, body) in cases {
        let encoded = [&[8], &body[..]].concat();
        let decoded = decode_values(&encoded, 3);
        assert_eq!(decoded, Err(CodecError::Corrupt), "{problem}");
    }
}

#[test]
fn whole_numbers_that_no_writer_uses_wrap_around() {
    // Starts with the largest whole number, then goes one further.
    let start = [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
    for base in [0, 1] {
        let encoded = [&[8, base, 0][..], &start, &[0, 2]].concat();
        let limit = 9_223_372_036_854_775_808.0;
        assert_eq!(decode_values(&encoded, 2), Ok(vec![limit, -limit]));
    }
}

#[test]
fn impossible_dictionaries_are_rejected() {
    let too_long = [&[6, 1, 0x80, 0x02][..], &[b'x'; 256]].concat();
    let cases: [(&str, &[u8], usize); 7] = [
        ("more entries than strings", &[6, 2, 1, b'a', 1, b'b', 0], 1),
        ("no entries", &[6, 0], 1),
        ("entries but no strings", &[6, 1, 1, b'a'], 0),
        ("index past the entries", &[6, 3, 0, 0, 0, 0b0001_1100], 3),
        ("not UTF-8", &[6, 1, 1, 0xFF], 1),
        ("string past the end", &[6, 1, 5, b'a'], 1),
        ("string over the limit", &too_long, 1),
    ];
    for (problem, encoded, count) in cases {
        assert_eq!(
            decode_strings(encoded, count),
            Err(CodecError::Corrupt),
            "{problem}"
        );
    }
}

#[test]
fn blocks_cannot_claim_more_than_they_could_hold() {
    let block = |len: usize, body: &[u8]| {
        let len = u32::try_from(len).unwrap().to_le_bytes();
        [&[7][..], &len, body].concat()
    };
    // A valid body that copies one byte over and over, as decompression bombs do.
    let bomb = [&[0x1F, b'a', 1, 0][..], &[0xFF; 100], &[0, 0x50], b"aaaaa"].concat();
    let len = 1 + 4 + 15 + 100 * 255 + 5;
    assert_eq!(
        decompress_block(&block(len, &bomb)).unwrap(),
        vec![b'a'; len]
    );
    for claimed in [
        0,
        len - 1,
        len + 1,
        bomb.len() * 255 + 1,
        MAX_BLOCK_BYTES,
        MAX_BLOCK_BYTES + 1,
        u32::MAX as usize,
    ] {
        let encoded = block(claimed, &bomb);
        assert_eq!(
            decompress_block(&encoded),
            Err(CodecError::Corrupt),
            "{claimed}"
        );
    }
}
