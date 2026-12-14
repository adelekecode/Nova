//! Adding floating-point numbers with little loss of precision.

/// A sum that also tracks the rounding errors of its additions (Neumaier's algorithm).
///
/// The order of the additions can change the last digits of the result. RFC 0002 defines it for queries.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sum {
    total: f64,
    correction: f64,
}

impl Sum {
    /// Starts with one value.
    #[must_use]
    pub const fn of(value: f64) -> Self {
        Self {
            total: value,
            correction: 0.0,
        }
    }

    /// Adds another sum, with the errors it tracked.
    pub fn merge(&mut self, other: Self) {
        let total = self.total + other.total;
        let error = if self.total.abs() >= other.total.abs() {
            (self.total - total) + other.total
        } else {
            (other.total - total) + self.total
        };
        self.total = total;
        self.correction += error + other.correction;
    }

    /// Returns the result, rounded once. NaN always has the same bits.
    #[must_use]
    pub fn value(self) -> f64 {
        // Once the total is infinite or NaN, the correction is meaningless.
        let value = if self.total.is_finite() {
            self.total + self.correction
        } else {
            self.total
        };
        // Which NaN an operation returns depends on the platform.
        if value.is_nan() { f64::NAN } else { value }
    }
}

/// Adds the values in order, starting from zero.
impl Extend<f64> for Sum {
    fn extend<T: IntoIterator<Item = f64>>(&mut self, values: T) {
        for value in values {
            self.merge(Self::of(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Sum;

    /// These are stored in segments, so they must never change.
    #[test]
    fn sums_have_fixed_bits() {
        let tenths = [0.1; 10];
        let nan = f64::from_bits(0xFFF8_0000_0000_1234);
        let cases: [(&[f64], u64); 9] = [
            (&[], 0.0_f64.to_bits()),
            (&[-0.0], 0.0_f64.to_bits()),
            (&tenths, 1.0_f64.to_bits()),
            // Without the correction, the one is lost.
            (&[1e100, 1.0, -1e100], 1.0_f64.to_bits()),
            (&[1.0, 2.0, f64::INFINITY], f64::INFINITY.to_bits()),
            (&[f64::INFINITY, f64::NEG_INFINITY], 0x7FF8_0000_0000_0000),
            (&[1.0, nan, 2.0], 0x7FF8_0000_0000_0000),
            // The total leaves the range of floats, and doesn't come back.
            (&[1e308, 1e308, -1e308], f64::INFINITY.to_bits()),
            (&[9_007_199_254_740_991.0, 1.0], 0x4340_0000_0000_0000),
        ];
        for (values, expected) in cases {
            let mut sum = Sum::default();
            sum.extend(values.iter().copied());
            assert_eq!(sum.value().to_bits(), expected, "{values:?}");
        }
    }
}
