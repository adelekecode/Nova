//! Checks every codec through the public interface.

mod damage;
mod datasets;
mod format;
mod ratio;
mod round_trip;
mod strategies;

/// Compares values by their bits, because NaN is not equal to itself and zero equals negative zero.
fn words(values: &[f64]) -> Vec<u64> {
    values.iter().map(|value| value.to_bits()).collect()
}

fn values(words: &[u64]) -> Vec<f64> {
    words.iter().copied().map(f64::from_bits).collect()
}
