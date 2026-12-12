//! Whatever goes in comes out, with every codec.

use nova_compression::{
    MAX_BLOCK_BYTES, MAX_COLUMN_POINTS, MAX_STRING_BYTES, MAX_STRINGS, TimestampCodec, ValueCodec,
    compress_block, decode_strings, decode_timestamps, decode_timestamps_into, decode_values,
    decode_values_into, decompress_block, encode_strings, encode_timestamps, encode_values,
};
use proptest::prelude::*;

use crate::{
    strategies::{blocks, strings, timestamps, value_words},
    values, words,
};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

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
    let _ = encode_values(&vec![0.0; MAX_COLUMN_POINTS + 1]);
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
