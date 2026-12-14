//! Reports how much each codec saves on typical columns. To see the table:
//!
//! ```text
//! cargo test -p nova-compression --test codecs ratio -- --nocapture
//! ```

use std::fmt::Debug;

use nova_compression::{TimestampCodec as T, ValueCodec as V, encode_timestamps, encode_values};

use crate::datasets::datasets;

/// How many times smaller an encoding is than the plain one.
fn ratio(plain: usize, encoded: usize) -> f64 {
    f64::from(u32::try_from(plain).unwrap()) / f64::from(u32::try_from(encoded).unwrap())
}

fn report(dataset: &str, column: &str, codec: &dyn Debug, ratio: f64) {
    let codec = format!("{codec:?}");
    println!("{dataset:<15}  {column:<10}  {codec:<12}  {ratio:8.1}x");
}

#[test]
fn typical_columns_become_smaller() {
    // The codec each column should get, and a ratio it must at least reach.
    let expected = [
        ("regular", (T::DeltaRuns, 2_000.0), (V::Decimal, 250.0)),
        ("jittered", (T::DeltaOfDelta, 7.0), (V::Decimal, 8.0)),
        ("constant", (T::DeltaRuns, 2_000.0), (V::Runs, 2_000.0)),
        ("slowly changing", (T::DeltaRuns, 90.0), (V::Xor, 25.0)),
        ("one decimal", (T::DeltaRuns, 2_000.0), (V::Decimal, 14.0)),
        ("two decimals", (T::DeltaRuns, 2_000.0), (V::Decimal, 10.0)),
        ("counter", (T::DeltaRuns, 2_000.0), (V::Decimal, 9.5)),
        ("full precision", (T::DeltaRuns, 2_000.0), (V::Xor, 1.1)),
        ("random", (T::Plain, 1.0), (V::Plain, 1.0)),
    ];
    for (dataset, expected) in datasets().iter().zip(expected) {
        let (timestamps, values) = (&dataset.timestamps, &dataset.values);
        let (name, (timestamp_codec, timestamp_ratio), (value_codec, value_ratio)) = expected;
        assert_eq!(dataset.name, name);

        let plain = T::Plain.encoded_len(timestamps);
        for codec in T::ALL {
            let ratio = ratio(plain, codec.encoded_len(timestamps));
            report(name, "timestamps", &codec, ratio);
        }
        assert_eq!(T::smallest_for(timestamps), timestamp_codec, "{name}");
        let achieved = ratio(plain, encode_timestamps(timestamps).len());
        assert!(achieved >= timestamp_ratio, "{name}: {achieved}");

        let plain = V::Plain.encoded_len(values);
        for codec in V::ALL {
            let ratio = ratio(plain, codec.encoded_len(values));
            report(name, "values", &codec, ratio);
        }
        assert_eq!(V::smallest_for(values), value_codec, "{name}");
        let achieved = ratio(plain, encode_values(values).len());
        assert!(achieved >= value_ratio, "{name}: {achieved}");
    }
}

/// Builds from before the decimal codec can't read it, so it is only used where it saves something.
#[test]
fn decimal_is_not_used_when_another_codec_is_as_small() {
    let values = [160.0, 27.0, 6.75];
    let len = V::Decimal.encoded_len(&values);
    assert_eq!(len, V::Xor.encoded_len(&values));
    assert!(
        len < V::Plain
            .encoded_len(&values)
            .min(V::Runs.encoded_len(&values))
    );
    assert_eq!(V::smallest_for(&values), V::Xor);
}
