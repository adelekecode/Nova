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

    /// Adds the same value a number of times, with exactly the result of adding it once after the other.
    ///
    /// That takes constant time when no addition rounds, which holds for runs of whole numbers and of numbers with
    /// few binary places, such as 0.5. The total then grows by exactly that many times the value, and the tracked
    /// error stays as it is. Otherwise the value is added once after the other.
    pub fn add_repeated(&mut self, value: f64, times: u64) {
        if times == 0 {
            return;
        }
        // A total that isn't finite stays so, and its error no longer counts. Adding zero changes at most the sign
        // of a zero total. So adding once has the same result as adding many times.
        if !self.total.is_finite() || !value.is_finite() || value == 0.0 {
            self.merge(Self::of(value));
            return;
        }
        if let Some(total) = exact_total(self.total, value, times) {
            self.total = total;
            // An addition that doesn't round tracks an error of exactly +0.
            self.correction += 0.0;
            return;
        }
        for _ in 0..times {
            self.merge(Self::of(value));
        }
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

/// Returns `total + times · value` if no partial sum `total + k · value` for `k` up to `times` needs rounding, so that
/// adding the value once after the other gives exactly this. Both are finite, and the value isn't zero.
///
/// Every partial sum is a whole multiple of the lowest bit that either has. A multiple of it that is smaller than 2^53
/// such bits is a float. The partial sums grow evenly, so the first and the last are the largest.
fn exact_total(total: f64, value: f64, times: u64) -> Option<f64> {
    let (total_bits, total_exponent) = parts(total);
    let (value_bits, value_exponent) = parts(value);
    let unit = if total == 0.0 {
        value_exponent
    } else {
        total_exponent.min(value_exponent)
    };
    let start = in_units(total_bits, total_exponent.saturating_sub(unit), 53)?;
    // The first sum is smaller than 2^53 units, and so is the total, so the value is smaller than 2^54 of them.
    let step = in_units(value_bits, value_exponent.saturating_sub(unit), 54)?;
    let end = start.checked_add(i128::from(times).checked_mul(step)?)?;
    if end.unsigned_abs() >= 1 << 53 {
        return None;
    }
    #[expect(clippy::cast_precision_loss, reason = "smaller than 2^53, so exact")]
    let end = end as f64;
    Some(end * power_of_two(unit))
}

/// Splits a finite number into an odd whole number, or zero, and the power of two that it is multiplied by.
fn parts(number: f64) -> (i64, i32) {
    let bits = number.to_bits();
    let exponent = i32::try_from((bits >> 52) & 0x7ff).expect("11 bits");
    let fraction = bits & ((1 << 52) - 1);
    let (whole, exponent) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    if whole == 0 {
        return (0, i32::MAX);
    }
    let zeros = whole.trailing_zeros();
    let whole = i64::try_from(whole >> zeros).expect("53 bits");
    let exponent = exponent + i32::try_from(zeros).expect("below 64");
    (if number < 0.0 { -whole } else { whole }, exponent)
}

/// Returns `whole · 2^shift` if it is smaller than 2^`bits`.
fn in_units(whole: i64, shift: i32, bits: u32) -> Option<i128> {
    let shift = u32::try_from(shift).ok()?;
    let length = i64::BITS - whole.unsigned_abs().leading_zeros();
    (whole == 0 || length.checked_add(shift)? < bits).then(|| i128::from(whole) << shift.min(bits))
}

/// Returns 2^`exponent`, which must be the lowest bit of a finite number, from -1074 to 971.
fn power_of_two(exponent: i32) -> f64 {
    let bits = if exponent >= -1022 {
        u64::try_from(exponent + 1023).expect("a normal exponent") << 52
    } else {
        1 << u32::try_from(exponent + 1074).expect("a subnormal exponent")
    };
    f64::from_bits(bits)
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

    /// A small generator, so that the cases are the same on every run.
    struct Numbers(u64);

    impl Numbers {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// Returns numbers of the kinds that measurements have, and some that are hard to add.
        fn number(&mut self) -> f64 {
            let choice = self.next() % 8;
            let whole = f64::from(u16::try_from(self.next() % 2001).unwrap()) - 1000.0;
            match choice {
                0 => whole,
                1 => whole / 4.0,
                2 => whole / 10.0,
                3 => whole * 1e15,
                4 => f64::from_bits(self.next()),
                5 => whole * f64::MIN_POSITIVE,
                6 => [0.0, -0.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN]
                    [(self.next() % 5) as usize],
                _ => whole * two_to(900),
            }
        }
    }

    /// A power of two, made from its bits. `powi` may be off by a little, and is under Miri.
    fn two_to(power: i32) -> f64 {
        let exponent = u64::try_from(1023 + power).unwrap();
        assert!((1..2047).contains(&exponent));
        f64::from_bits(exponent << 52)
    }

    /// The bits of a number, with every NaN the same: Rust doesn't promise a NaN's sign or payload, and Miri picks
    /// them at random.
    fn number_bits(number: f64) -> u64 {
        if number.is_nan() {
            f64::NAN.to_bits()
        } else {
            number.to_bits()
        }
    }

    fn bits(sum: Sum) -> (u64, u64, u64) {
        let correction = if sum.total.is_finite() {
            sum.correction.to_bits()
        } else {
            0
        };
        (number_bits(sum.total), correction, number_bits(sum.value()))
    }

    /// Adding a value many times at once must give the same bits as adding it once after the other, also where
    /// rounding starts in the middle of a run.
    #[test]
    fn repeated_values_add_up_like_single_ones() {
        let mut numbers = Numbers(0x9E37_79B9_7F4A_7C15);
        let mut constant = 0;
        for _ in 0..20_000 {
            let mut sum = Sum::default();
            for _ in 0..numbers.next() % 4 {
                sum.merge(Sum::of(numbers.number()));
            }
            let value = numbers.number();
            let times = match numbers.next() % 3 {
                0 => numbers.next() % 4,
                1 => numbers.next() % 5000,
                _ => numbers.next() % 100,
            };
            let (mut repeated, mut single) = (sum, sum);
            repeated.add_repeated(value, times);
            for _ in 0..times {
                single.merge(Sum::of(value));
            }
            assert_eq!(bits(repeated), bits(single), "{sum:?} + {times} × {value}");
            let is_finite = sum.total.is_finite() && value.is_finite() && value != 0.0;
            constant += usize::from(
                times > 1 && is_finite && super::exact_total(sum.total, value, times).is_some(),
            );
        }
        // Most cases of measurements take constant time.
        assert!(constant > 2_000, "{constant}");
    }

    #[test]
    fn exact_totals_are_found() {
        let exact = |total: f64, value: f64, times: u64| super::exact_total(total, value, times);
        assert_eq!(exact(0.0, 1.0, 1 << 52), Some(4_503_599_627_370_496.0));
        assert_eq!(
            exact(1.0, 1.0, (1 << 53) - 2),
            Some(9_007_199_254_740_991.0)
        );
        assert_eq!(exact(1.0, 1.0, (1 << 53) - 1), None);
        assert_eq!(exact(-3.0, 0.25, 12), Some(0.0));
        assert_eq!(
            exact(two_to(900), two_to(900), 3),
            Some(two_to(902))
        );
        assert_eq!(exact(1.0, two_to(-60), 1), None);
        assert_eq!(exact(1.0, 0.1, 1), None);
        assert_eq!(exact(5e-324, 5e-324, 9), Some(5e-323));
        assert_eq!(exact(f64::MAX, f64::MAX, 1), None);
        // A run longer than one could add one after the other.
        let mut sum = Sum::of(0.5);
        sum.add_repeated(0.25, 1 << 50);
        assert_eq!(sum.value().to_bits(), (0.5 + two_to(48)).to_bits());
    }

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
