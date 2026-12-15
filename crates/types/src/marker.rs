//! The value that says a series has ended.

/// The bits of a *stale marker*, which Prometheus sends when a series ends. It is a note in place of a
/// value, so it isn't a measurement. Every other NaN is one.
pub const STALE_MARKER: u64 = 0x7FF0_0000_0000_0002;

/// Returns whether a value is a stale marker, which takes exactly its bits.
#[must_use]
pub const fn is_stale_marker(value: f64) -> bool {
    value.to_bits() == STALE_MARKER
}

#[cfg(test)]
mod tests {
    use super::is_stale_marker;

    #[test]
    fn only_one_nan_is_a_marker() {
        assert!(is_stale_marker(f64::from_bits(0x7FF0_0000_0000_0002)));
        for other in [
            0x7FF0_0000_0000_0001,
            0x7FF0_0000_0000_0003,
            // The same with the sign, and what a calculation makes of it.
            0xFFF0_0000_0000_0002,
            0x7FF8_0000_0000_0002,
            // What Prometheus and Nova use for all other NaN values.
            0x7FF8_0000_0000_0001,
            0x7FF8_0000_0000_0000,
            f64::INFINITY.to_bits(),
            2,
            0,
        ] {
            assert!(!is_stale_marker(f64::from_bits(other)), "{other:#x}");
        }
    }
}
