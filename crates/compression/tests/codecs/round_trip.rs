//! Whatever goes in comes out, with every codec.

use nova_compression::{
    MAX_BLOCK_BYTES, MAX_COLUMN_POINTS, MAX_STRING_BYTES, MAX_STRINGS, TimestampCodec, ValueCodec,
    compress_block, decode_strings, decode_timestamp_runs, decode_timestamps,
    decode_timestamps_into, decode_value_runs, decode_values, decode_values_into, decompress_block,
    encode_strings, encode_timestamps, encode_values,
};
use proptest::prelude::*;

use crate::{
    strategies::{blocks, decimal, strings, timestamps, value_words},
    values, words,
};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 256 }))]

    #[test]
    fn timestamps_round_trip(column in timestamps(150)) {
        let selected = encode_timestamps(&column);
        prop_assert_eq!(&decode_timestamps(&selected, column.len()).unwrap(), &column);
        for codec in TimestampCodec::ALL {
            let encoded = codec.encode(&column);
            prop_assert_eq!(&decode_timestamps(&encoded, column.len()).unwrap(), &column);
            prop_assert_eq!(encoded.len(), codec.encoded_len(&column), "{:?}", codec);
            prop_assert!(selected.len() <= encoded.len(), "{codec:?} is smaller");
        }
    }

    #[test]
    fn values_round_trip(column in value_words(150)) {
        let column_values = values(&column);
        let selected = encode_values(&column_values);
        let decoded = decode_values(&selected, column.len()).unwrap();
        prop_assert_eq!(&words(&decoded), &column);
        for codec in ValueCodec::ALL {
            let encoded = codec.encode(&column_values);
            let decoded = decode_values(&encoded, column.len()).unwrap();
            prop_assert_eq!(&words(&decoded), &column);
            prop_assert_eq!(encoded.len(), codec.encoded_len(&column_values), "{:?}", codec);
            prop_assert!(selected.len() <= encoded.len(), "{codec:?} is smaller");
        }
    }

    /// Runs read without unpacking them hold exactly the points of the column, and only the codecs of runs give them.
    #[test]
    fn runs_hold_the_points_of_the_column(stamps in timestamps(150), column in value_words(150)) {
        for codec in TimestampCodec::ALL {
            let encoded = codec.encode(&stamps);
            let mut runs = Vec::new();
            let found = decode_timestamp_runs(&encoded, stamps.len(), &mut runs).unwrap();
            prop_assert_eq!(found, codec == TimestampCodec::DeltaRuns);
            if found {
                let unpacked: Vec<i64> = runs
                    .iter()
                    .flat_map(|&(first, step, len)| {
                        (0..i64::try_from(len).unwrap()).map(move |at| first.wrapping_add(step.wrapping_mul(at)))
                    })
                    .collect();
                prop_assert_eq!(&unpacked, &stamps);
            } else {
                prop_assert!(runs.is_empty());
            }
        }
        let column_values = values(&column);
        for codec in ValueCodec::ALL {
            let encoded = codec.encode(&column_values);
            let mut runs = Vec::new();
            let found = decode_value_runs(&encoded, column.len(), &mut runs).unwrap();
            prop_assert_eq!(found, codec == ValueCodec::Runs);
            if found {
                prop_assert!(runs.iter().all(|&(_, len)| len > 0));
                let unpacked: Vec<f64> =
                    runs.iter().flat_map(|&(value, len)| std::iter::repeat_n(value, len)).collect();
                prop_assert_eq!(&words(&unpacked), &column);
            } else {
                prop_assert!(runs.is_empty());
            }
        }
    }

    /// Floats have at least 15 digits, so every decimal number with that many is found.
    #[test]
    fn decimals_are_stored_as_whole_numbers(
        number in -999_999_999_999_999..=999_999_999_999_999_i64,
        shift in 0..50_u32,
        places in 0..=22_u32,
    ) {
        let value = decimal(number >> shift, places);
        let encoded = ValueCodec::Decimal.encode(&[value]);
        prop_assert_eq!(encoded[2], 0, "{} is an exception", value);
        prop_assert!(encoded.len() <= 3 + 8);
    }

    #[test]
    fn strings_round_trip(list in strings(60)) {
        let encoded = encode_strings(&list);
        prop_assert_eq!(decode_strings(&encoded, list.len()).unwrap(), list);
    }

    #[test]
    fn blocks_round_trip(block in blocks(2_000)) {
        let encoded = compress_block(&block);
        prop_assert!(encoded.len() <= block.len() + 5);
        prop_assert_eq!(&decompress_block(&encoded).unwrap()[..], &block[..]);
    }
}

#[test]
fn the_longest_columns_round_trip() {
    let mut timestamps = vec![1_700_000_000_000; MAX_COLUMN_POINTS];
    timestamps[MAX_COLUMN_POINTS / 2] = i64::MIN;
    for codec in TimestampCodec::ALL {
        let encoded = codec.encode(&timestamps);
        let decoded = decode_timestamps(&encoded, MAX_COLUMN_POINTS).unwrap();
        assert!(decoded == timestamps, "{codec:?}");
    }

    let mut values = vec![42.5; MAX_COLUMN_POINTS];
    values[MAX_COLUMN_POINTS / 2] = f64::NAN;
    for codec in ValueCodec::ALL {
        let encoded = codec.encode(&values);
        let decoded = decode_values(&encoded, MAX_COLUMN_POINTS).unwrap();
        assert!(words(&decoded) == words(&values), "{codec:?}");
    }
}

#[test]
fn whole_numbers_at_every_limit_round_trip() {
    let largest = 9_007_199_254_740_992.0_f64;
    let half = largest / 2.0;
    let column = [
        largest,
        -largest,
        largest,
        0.0,
        half - 0.5,
        half - 1.0,
        half,
        half + 1.0,
        largest - 1.0,
        1.0 - largest,
        0.5,
        -0.5,
        0.499_999_999_999_999_94,
        -0.0,
        // These are whole numbers too, but not all of their neighbors are floats.
        largest + 2.0,
        -1e300,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
    ];
    // Also by themselves and in pairs, so that the others don't decide how they are stored.
    let pairs = column
        .iter()
        .flat_map(|first| column.map(|second| vec![*first, second]));
    let single = column.iter().map(|value| vec![*value]);
    for column in pairs.chain(single).chain([column.to_vec()]) {
        let encoded = ValueCodec::Decimal.encode(&column);
        assert_eq!(encoded.len(), ValueCodec::Decimal.encoded_len(&column));
        let decoded = decode_values(&encoded, column.len()).unwrap();
        assert_eq!(words(&decoded), words(&column), "{column:?}");
    }
}

#[test]
fn a_few_other_values_do_not_spoil_a_decimal_column() {
    let mut column: Vec<_> = (0..4_096)
        .map(|number| f64::from(number % 100) / 10.0)
        .collect();
    let without = encode_values(&column).len();
    for position in [0, 1, 500, 2_000, 4_095] {
        // Readings that are missing, negative zero, and a number with more places.
        column[position] = [f64::NAN, -0.0, 0.1 + 0.2, 1.0 / 3.0, 5.123_456_789][position % 5];
    }
    let encoded = encode_values(&column);
    assert_eq!(encoded[0], ValueCodec::Decimal as u8);
    assert!(encoded.len() <= without + 5 * 10, "{}", encoded.len());
    let decoded = decode_values(&encoded, column.len()).unwrap();
    assert_eq!(words(&decoded), words(&column));
}

#[test]
fn the_longest_string_lists_round_trip() {
    let distinct: Vec<String> = (0..MAX_STRINGS).map(|index| index.to_string()).collect();
    let encoded = encode_strings(&distinct);
    assert!(decode_strings(&encoded, MAX_STRINGS).unwrap() == distinct);

    let longest = ["x".repeat(MAX_STRING_BYTES)];
    let encoded = encode_strings(&longest);
    assert_eq!(decode_strings(&encoded, 1).unwrap(), longest);
}

#[test]
fn the_longest_blocks_round_trip() {
    let block = vec![7; MAX_BLOCK_BYTES];
    let encoded = compress_block(&block);
    assert!(encoded.len() < block.len() / 100);
    assert!(decompress_block(&encoded).unwrap()[..] == block[..]);
}

#[test]
fn decoding_into_a_buffer_replaces_its_contents() {
    let mut timestamps = [9; 3];
    let mut values = [9.0; 3];
    for start in [100, -100] {
        let column = [start, start + 10, start + 20];
        decode_timestamps_into(&encode_timestamps(&column), &mut timestamps).unwrap();
        assert_eq!(timestamps, column);
    }
    for column in [[1.5, 1.5, 1.5], [0.0, -0.0, f64::INFINITY]] {
        decode_values_into(&encode_values(&column), &mut values).unwrap();
        assert_eq!(words(&values), words(&column));
    }
}

#[test]
#[should_panic(expected = "column is too long")]
fn timestamp_columns_over_the_limit_are_refused() {
    let _ = encode_timestamps(&vec![0; MAX_COLUMN_POINTS + 1]);
}

#[test]
#[should_panic(expected = "column is too long")]
fn value_columns_over_the_limit_are_refused() {
    let column = vec![0.0; MAX_COLUMN_POINTS + 1];
    // Every codec checks the length. Finding the smallest one for so many values takes Miri most of an hour.
    let _ = if cfg!(miri) {
        ValueCodec::Plain.encode(&column)
    } else {
        encode_values(&column)
    };
}

#[test]
#[should_panic(expected = "too many strings")]
fn string_lists_over_the_limit_are_refused() {
    let _ = encode_strings(&vec![""; MAX_STRINGS + 1]);
}

#[test]
#[should_panic(expected = "string is too long")]
fn strings_over_the_limit_are_refused() {
    let _ = encode_strings(&["x".repeat(MAX_STRING_BYTES + 1)]);
}

#[test]
#[should_panic(expected = "block is too long")]
fn blocks_over_the_limit_are_refused() {
    let _ = compress_block(&vec![0; MAX_BLOCK_BYTES + 1]);
}
