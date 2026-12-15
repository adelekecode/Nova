//! Finding the smallest and the largest of many values.

use crate::marker::STALE_MARKER;

/// What a list of values has in it, in the order of [`f64::total_cmp`], where `-0.0` comes before `0.0`.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// The smallest and the largest value, or `None` if every value is NaN.
    pub range: Option<(f64, f64)>,
    /// How many values are [stale markers](crate::is_stale_marker).
    pub markers: usize,
}

impl Bounds {
    /// Looks at every value once.
    ///
    /// There is no branch in the loop, so that compilers can look at several values at a time. Comparing one after the
    /// other took longer than reading and decoding a block.
    #[must_use]
    pub fn of(values: &[f64]) -> Self {
        let infinity = order(f64::INFINITY);
        let (mut min, mut max, mut markers) = (i64::MAX, i64::MIN, 0_u64);
        for value in values {
            let place = order(*value);
            // NaN is outside of both infinities.
            let is_number = -infinity - 1 <= place && place <= infinity;
            min = min.min(if is_number { place } else { i64::MAX });
            max = max.max(if is_number { place } else { i64::MIN });
            markers += u64::from(value.to_bits() == STALE_MARKER);
        }
        Self {
            range: (min <= max).then(|| (value_at(min), value_at(max))),
            markers: usize::try_from(markers).unwrap_or(usize::MAX),
        }
    }
}

/// Maps a value to a number with the same order, as [`f64::total_cmp`] does.
const fn order(value: f64) -> i64 {
    let bits = value.to_bits().cast_signed();
    // For negative values, all bits but the sign are the other way around.
    bits ^ ((bits >> 63).cast_unsigned() >> 1).cast_signed()
}

/// Maps a number from [`order`] back to its value.
const fn value_at(place: i64) -> f64 {
    let bits = place ^ ((place >> 63).cast_unsigned() >> 1).cast_signed();
    f64::from_bits(bits.cast_unsigned())
}

#[cfg(test)]
mod tests {
    use super::Bounds;
    use crate::marker::{STALE_MARKER, is_stale_marker};

    /// The same, one value after the other.
    fn expected(values: &[f64]) -> (Option<(u64, u64)>, usize) {
        let numbers = || values.iter().copied().filter(|value| !value.is_nan());
        let min = numbers().min_by(f64::total_cmp);
        let max = numbers().max_by(f64::total_cmp);
        let markers = values.iter().filter(|value| is_stale_marker(**value));
        let range = min
            .zip(max)
            .map(|(min, max)| (min.to_bits(), max.to_bits()));
        (range, markers.count())
    }

    fn found(values: &[f64]) -> (Option<(u64, u64)>, usize) {
        let Bounds { range, markers } = Bounds::of(values);
        (
            range.map(|(min, max)| (min.to_bits(), max.to_bits())),
            markers,
        )
    }

    #[test]
    fn special_values_have_a_place() {
        let special = [
            0.0,
            -0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::NAN,
            -f64::NAN,
            // The NaNs that are closest to the infinities, and those farthest from them.
            f64::from_bits(0x7FF0_0000_0000_0001),
            f64::from_bits(0xFFF0_0000_0000_0001),
            f64::from_bits(u64::MAX >> 1),
            f64::from_bits(u64::MAX),
            f64::from_bits(STALE_MARKER),
        ];
        assert_eq!(found(&[]), (None, 0));
        for first in special {
            assert_eq!(found(&[first]), expected(&[first]), "{first:?}");
            for second in special {
                let values = [first, second];
                assert_eq!(found(&values), expected(&values), "{values:?}");
            }
        }
    }

    #[test]
    fn many_values_give_the_same_as_one_after_the_other() {
        // Multiplying by an odd number visits all kinds of bits, always in the same order.
        let mut bits = 1_u64;
        let mut next = || {
            bits = bits.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(23);
            bits
        };
        for len in 0..500 {
            let values: Vec<_> = (0..len).map(|_| f64::from_bits(next())).collect();
            assert_eq!(found(&values), expected(&values), "{values:?}");
            // Few different values, so that many are equal, and some are NaN.
            let values: Vec<_> = values
                .iter()
                .map(|value| [0.0, -0.0, 1.5, -1.5, f64::NAN][(value.to_bits() % 5) as usize])
                .collect();
            assert_eq!(found(&values), expected(&values), "{values:?}");
        }
    }
}
