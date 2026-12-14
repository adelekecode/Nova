//! Every codec must give back the exact bits of any values, and refuse or fully decode anything else.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_compression::{CodecError, ValueCodec, decode_values, encode_values};
use nova_fuzz::{Edits, Input};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    if kind == 0xFF {
        // Bytes that no writer made.
        let count = usize::from(input.byte());
        check_decoding(input.0, count);
        return;
    }
    let edits = input.edits();
    let values = values(&mut input, kind);
    let smallest = encode_values(&values);
    check_exact(&smallest, &values);
    for codec in ValueCodec::ALL {
        let encoded = codec.encode(&values);
        assert_eq!(encoded.len(), codec.encoded_len(&values), "{codec:?}");
        assert!(smallest.len() <= encoded.len(), "{codec:?} is smaller");
        check_exact(&encoded, &values);
        check_damage(encoded, values.len(), &edits);
    }
});

/// Takes decimal numbers with the same number of places from the input, and other values between them.
fn values(input: &mut Input, kind: u8) -> Vec<f64> {
    let places = i32::from(kind % 25);
    let mut number = 0_i64;
    let mut values = Vec::new();
    while !input.is_empty() {
        let choice = input.byte();
        if choice == 0xFF {
            values.push(f64::from_bits(input.number()));
            continue;
        }
        number = match choice {
            // Anywhere, with every magnitude equally likely.
            0xF0..=0xFE => input.number().cast_signed() >> (input.byte() % 64),
            step => number.wrapping_add(i64::from(step.cast_signed())),
        };
        let decimal = format!("{number}e-{places}");
        values.push(decimal.parse().expect("the number is valid"));
    }
    values
}

fn check_exact(encoded: &[u8], values: &[f64]) {
    let decoded = decode_values(encoded, values.len()).expect("a writer made the column");
    assert_eq!(bits(&decoded), bits(values));
}

/// Changed, missing, and extra bytes must give an error or the expected number of values.
fn check_damage(mut encoded: Vec<u8>, count: usize, edits: &Edits) {
    let last = encoded.pop();
    assert!(decode_values(&encoded, count).is_err(), "a byte is missing");
    encoded.extend(last);
    encoded.push(0);
    assert_eq!(decode_values(&encoded, count), Err(CodecError::Corrupt));
    encoded.pop();
    edits.apply(&mut encoded);
    check_decoding(&encoded, count);
}

/// Whatever is accepted can be stored again.
fn check_decoding(encoded: &[u8], count: usize) {
    if let Ok(values) = decode_values(encoded, count) {
        assert_eq!(values.len(), count);
        check_exact(&encode_values(&values), &values);
    }
}

fn bits(values: &[f64]) -> Vec<u64> {
    values.iter().map(|value| value.to_bits()).collect()
}
