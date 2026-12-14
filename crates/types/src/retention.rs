//! How long points are kept.

use std::{cmp::Ordering, fmt, num::NonZeroU64, str::FromStr};

/// The units of a limit in milliseconds, with the largest first. A year has 365 days.
const UNITS: [(&str, u64); 7] = [
    ("y", 365 * 24 * 60 * 60 * 1000),
    ("w", 7 * 24 * 60 * 60 * 1000),
    ("d", 24 * 60 * 60 * 1000),
    ("h", 60 * 60 * 1000),
    ("m", 60 * 1000),
    ("s", 1000),
    ("ms", 1),
];

/// How long points are kept, counted from their timestamps. By default that is forever.
///
/// A longer limit is greater than a shorter one, and forever is greater than any other.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Retention(Option<NonZeroU64>);

impl Retention {
    /// Points never expire.
    pub const FOREVER: Self = Self(None);

    /// Creates a limit in milliseconds, where zero means forever.
    #[must_use]
    pub const fn from_millis(millis: u64) -> Self {
        Self(NonZeroU64::new(millis))
    }

    /// Returns the limit in milliseconds, or `None` if points are kept forever.
    #[must_use]
    pub const fn millis(self) -> Option<NonZeroU64> {
        self.0
    }

    /// Returns the first timestamp that has not expired at a time in milliseconds.
    #[must_use]
    pub const fn cutoff(self, now: i64) -> i64 {
        match self.0 {
            None => i64::MIN,
            Some(millis) => now.saturating_sub_unsigned(millis.get()),
        }
    }
}

impl Ord for Retention {
    fn cmp(&self, other: &Self) -> Ordering {
        let key = |limit: &Self| limit.0.map_or(u128::MAX, |millis| millis.get().into());
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for Retention {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Formats as `forever`, or as a number of days or of the largest smaller unit that is exact.
impl fmt::Display for Retention {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(millis) = self.0.map(NonZeroU64::get) else {
            return formatter.write_str("forever");
        };
        let mut units = UNITS.into_iter().skip_while(|(unit, _)| *unit != "d");
        let (unit, size) = units
            .find(|(_, size)| millis.is_multiple_of(*size))
            .expect("every number is a multiple of one");
        write!(formatter, "{}{unit}", millis / size)
    }
}

/// The text is not a limit that [`Retention`] can hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidRetention;

impl fmt::Display for InvalidRetention {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a retention must be forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y",
        )
    }
}

impl std::error::Error for InvalidRetention {}

/// Parses `forever`, or a whole number directly followed by `ms`, `s`, `m`, `h`, `d`, `w`, or `y`.
///
/// Zero is refused, since it could be meant as either extreme.
impl FromStr for Retention {
    type Err = InvalidRetention;

    fn from_str(text: &str) -> Result<Self, InvalidRetention> {
        if text.eq_ignore_ascii_case("forever") {
            return Ok(Self::FOREVER);
        }
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        let (number, unit) = text.split_at(digits);
        let (_, size) = UNITS
            .into_iter()
            .find(|(name, _)| *name == unit)
            .ok_or(InvalidRetention)?;
        let number: u64 = number.parse().map_err(|_| InvalidRetention)?;
        number
            .checked_mul(size)
            .and_then(NonZeroU64::new)
            .map(|millis| Self(Some(millis)))
            .ok_or(InvalidRetention)
    }
}

#[cfg(test)]
mod tests {
    use super::Retention;

    const DAY: u64 = 24 * 60 * 60 * 1000;

    #[test]
    fn parses_every_unit() {
        for (text, millis) in [
            ("1ms", 1),
            ("90s", 90_000),
            ("5m", 300_000),
            ("36h", 36 * 3_600_000),
            ("30d", 30 * DAY),
            ("2w", 14 * DAY),
            ("1y", 365 * DAY),
            ("forever", 0),
            ("FOREVER", 0),
        ] {
            assert_eq!(text.parse(), Ok(Retention::from_millis(millis)), "{text}");
        }
    }

    #[test]
    fn refuses_what_could_be_misunderstood() {
        for text in [
            "",
            "30",
            "d",
            "0d",
            "0",
            "-1d",
            "+1d",
            "1.5d",
            "1 d",
            "1D",
            "1M",
            "1d12h",
            "99999999999999999999d",
            "9999999999999999y",
        ] {
            assert!(text.parse::<Retention>().is_err(), "{text}");
        }
    }

    #[test]
    fn displays_the_largest_exact_unit_up_to_days() {
        for (text, shown) in [
            ("1y", "365d"),
            ("2w", "14d"),
            ("24h", "1d"),
            ("36h", "36h"),
            ("120s", "2m"),
            ("1500ms", "1500ms"),
            ("Forever", "forever"),
        ] {
            let retention: Retention = text.parse().unwrap();
            assert_eq!(retention.to_string(), shown);
            assert_eq!(shown.parse(), Ok(retention));
        }
    }

    #[test]
    fn longer_limits_are_greater() {
        let [short, long] = [1, u64::MAX].map(Retention::from_millis);
        assert!(short < long && long < Retention::FOREVER);
    }

    #[test]
    fn cutoffs_stay_within_the_range_of_timestamps() {
        assert_eq!(Retention::from_millis(10).cutoff(100), 90);
        assert_eq!(Retention::from_millis(u64::MAX).cutoff(100), i64::MIN);
        assert_eq!(Retention::FOREVER.cutoff(i64::MAX), i64::MIN);
    }
}
