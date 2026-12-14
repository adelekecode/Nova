//! Fixed encodings. Columns on disk outlive the code that wrote them, so if one of these tests
//! fails, the change needs a new codec byte instead of new expected bytes.

use nova_compression::{
    TimestampCodec, ValueCodec, compress_block, decode_strings, decode_timestamps, decode_values,
    decompress_block, encode_strings,
};

use crate::{values, words};

const START: i64 = 1_700_000_000_000;

#[track_caller]
fn check_timestamps(codec: TimestampCodec, timestamps: &[i64], expected: &[u8]) {
    assert_eq!(codec.encode(timestamps), expected, "{codec:?}");
    let decoded = decode_timestamps(expected, timestamps.len()).unwrap();
    assert_eq!(decoded, timestamps, "{codec:?}");
}

#[track_caller]
fn check_values(codec: ValueCodec, words_in: &[u64], expected: &[u8]) {
    assert_eq!(codec.encode(&values(words_in)), expected, "{codec:?}");
    let decoded = decode_values(expected, words_in.len()).unwrap();
    assert_eq!(words(&decoded), words_in, "{codec:?}");
}

#[test]
fn timestamp_bytes() {
    // Regular, slightly late, after a long gap, and out of order.
    let timestamps = [0, 1_000, 2_000, 3_003, 4_003, 70_000, 69_999].map(|offset| START + offset);
    let extremes = [i64::MAX, i64::MIN, 0];
    check_timestamps(
        TimestampCodec::Plain,
        &timestamps,
        &[
            0x00, 0x00, 0x68, 0xE5, 0xCF, 0x8B, 0x01, 0x00, 0x00, 0xE8, 0x6B, 0xE5, 0xCF, 0x8B,
            0x01, 0x00, 0x00, 0xD0, 0x6F, 0xE5, 0xCF, 0x8B, 0x01, 0x00, 0x00, 0xBB, 0x73, 0xE5,
            0xCF, 0x8B, 0x01, 0x00, 0x00, 0xA3, 0x77, 0xE5, 0xCF, 0x8B, 0x01, 0x00, 0x00, 0x70,
            0x79, 0xE6, 0xCF, 0x8B, 0x01, 0x00, 0x00, 0x6F, 0x79, 0xE6, 0xCF, 0x8B, 0x01, 0x00,
            0x00,
        ],
    );
    check_timestamps(TimestampCodec::Plain, &[], &[0]);
    check_timestamps(
        TimestampCodec::Delta,
        &timestamps,
        &[
            0x01, 0x80, 0xA0, 0xAB, 0xFE, 0xF9, 0x62, 0xD0, 0x0F, 0xD0, 0x0F, 0xD6, 0x0F, 0xD0,
            0x0F, 0x9A, 0x87, 0x08, 0x01,
        ],
    );
    check_timestamps(
        TimestampCodec::Delta,
        &extremes,
        &[
            0x01, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
        ],
    );
    check_timestamps(TimestampCodec::Delta, &[], &[1]);
    check_timestamps(
        TimestampCodec::DeltaOfDelta,
        &timestamps,
        &[
            0x02, 0x00, 0x00, 0x01, 0x8B, 0xCF, 0xE5, 0x68, 0x00, 0xE0, 0x3E, 0x84, 0x0E, 0xFB,
            0xE0, 0x00, 0x0F, 0xDE, 0x5F, 0x7F, 0xFF, 0x7F, 0x19, 0x00,
        ],
    );
    check_timestamps(
        TimestampCodec::DeltaOfDelta,
        &extremes,
        &[
            0x02, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0xFD, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFC,
        ],
    );
    check_timestamps(TimestampCodec::DeltaOfDelta, &[], &[2]);
    check_timestamps(
        TimestampCodec::DeltaRuns,
        &timestamps,
        &[
            0x03, 0x80, 0xA0, 0xAB, 0xFE, 0xF9, 0x62, 0x01, 0xD0, 0x0F, 0x02, 0xD6, 0x0F, 0x01,
            0xD0, 0x0F, 0x01, 0x9A, 0x87, 0x08, 0x01, 0x01, 0x01,
        ],
    );
    check_timestamps(
        TimestampCodec::DeltaRuns,
        &extremes,
        &[
            0x03, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x01, 0x02, 0x01,
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x01,
        ],
    );
    check_timestamps(TimestampCodec::DeltaRuns, &[], &[3]);
}

#[test]
fn value_bytes() {
    let column = [
        12.0_f64.to_bits(),
        12.0_f64.to_bits(),
        24.0_f64.to_bits(),
        15.0_f64.to_bits(),
        15.5_f64.to_bits(),
        (-0.0_f64).to_bits(),
        0.0_f64.to_bits(),
        // NaN with a payload.
        0x7FF8_0000_0000_1234,
    ];
    check_values(
        ValueCodec::Plain,
        &column,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x28, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x28, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x40, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x2E, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2F, 0x40, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x7F,
        ],
    );
    check_values(ValueCodec::Plain, &[], &[0]);
    check_values(
        ValueCodec::Xor,
        &column,
        &[
            0x04, 0x40, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6B, 0x03, 0xAC, 0x3B, 0xDE,
            0x07, 0x01, 0xF8, 0x05, 0xF8, 0x00, 0xE1, 0xF3, 0xFF, 0xC0, 0x00, 0x00, 0x00, 0x00,
            0x91, 0xA0,
        ],
    );
    check_values(ValueCodec::Xor, &[], &[4]);
    check_values(
        ValueCodec::Runs,
        &column,
        &[
            0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x28, 0x40, 0x02, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x38, 0x40, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2E, 0x40, 0x01,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2F, 0x40, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x34,
            0x12, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x7F, 0x01,
        ],
    );
    check_values(ValueCodec::Runs, &[], &[5]);
}

#[test]
fn decimal_bytes() {
    let column = [
        12.5_f64.to_bits(),
        12.7_f64.to_bits(),
        (-0.0_f64).to_bits(),
        12.6_f64.to_bits(),
        0x7FF8_0000_0000_1234,
        13.0_f64.to_bits(),
    ];
    let expected = [
        // One decimal place, compared with the first whole number. Two exceptions.
        &[8, 0b0000_0010, 2][..],
        // Two values after the start, then one value after that.
        &[2, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80],
        &[1, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x7F],
        // 125 in zigzag. Differences of 2, 2, 1, 1, and 5 are stored as 1, 1, 0, 0, and 4 above 1.
        &[0xFA, 0x01, 3, 2, 0b0010_0100, 0b0000_1000],
    ]
    .concat();
    check_values(ValueCodec::Decimal, &column, &expected);

    // No decimal places, compared with the previous one: 10, 11, and 9 are 1, 2, and 0 above 9.
    let counter = [1_000.0, 1_010.0, 1_021.0, 1_030.0_f64].map(f64::to_bits);
    let expected = [8, 0b0000_0001, 0, 0xD0, 0x0F, 2, 18, 0b0110_0000];
    check_values(ValueCodec::Decimal, &counter, &expected);

    check_values(ValueCodec::Decimal, &[0.25_f64.to_bits()], &[8, 4, 0, 50]);
    check_values(ValueCodec::Decimal, &[], &[8]);
}

#[test]
fn dictionary_bytes() {
    let strings = ["host", "region", "host", "zone", "r\u{e9}gion"];
    let expected = [
        &[6, 4][..],
        b"\x04host",
        b"\x06region",
        b"\x04zone",
        b"\x07r\xC3\xA9gion",
        // Positions 0, 1, 0, 2, 3 in two bits each.
        &[0b0001_0010, 0b1100_0000],
    ]
    .concat();
    assert_eq!(encode_strings(&strings), expected);
    assert_eq!(decode_strings(&expected, 5).unwrap(), strings);

    // A single distinct string needs no positions.
    assert_eq!(encode_strings(&["a"; 3]), [6, 1, 1, b'a']);
    assert_eq!(decode_strings(&[6, 1, 1, b'a'], 3).unwrap(), ["a"; 3]);
}

#[test]
fn block_bytes() {
    assert_eq!(compress_block(b"abc"), [0, 3, 0, 0, 0, b'a', b'b', b'c']);
    assert_eq!(&decompress_block(b"\0\x03\0\0\0abc").unwrap()[..], b"abc");

    // One literal, a copy of 14 bytes from 1 byte back, then five literals. Which of the possible
    // encodings the compressor picks is not part of the format.
    let compressed = b"\x07\x14\0\0\0\x1Aa\x01\0\x50aaaaa";
    assert_eq!(&decompress_block(compressed).unwrap()[..], [b'a'; 20]);
    assert_eq!(compress_block(&[b'a'; 1_000])[..5], [7, 0xE8, 3, 0, 0]);
}
