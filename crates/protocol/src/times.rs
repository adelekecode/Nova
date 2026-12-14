//! Times relative to now, such as `-1h`, and periods with units, such as `5m`.
//!
//! Commands only contain milliseconds. Whoever takes a command from a person replaces these before.

use std::time::{SystemTime, UNIX_EPOCH};

/// Units and their length in milliseconds. A year has 365 days.
const UNITS: [(&str, i64); 7] = [
    ("ms", 1),
    ("s", 1000),
    ("m", 60 * 1000),
    ("h", 60 * 60 * 1000),
    ("d", 24 * 60 * 60 * 1000),
    ("w", 7 * 24 * 60 * 60 * 1000),
    ("y", 365 * 24 * 60 * 60 * 1000),
];

/// The time of this computer in milliseconds since 1970.
#[must_use]
pub fn now() -> i64 {
    let millis = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_millis()),
        Err(before) => i64::try_from(before.duration().as_millis()).map(|millis| -millis),
    };
    millis.unwrap_or(i64::MAX)
}

/// Parses `now`, or a time before or after it such as `-1h30m` or `now+5s`.
///
/// Returns `None` for anything else. A number without a unit is a timestamp, even if it is negative.
#[must_use]
pub fn parse_time(word: &str, now: i64) -> Option<i64> {
    let offset = match word.split_at_checked(3) {
        Some((start, offset)) if start.eq_ignore_ascii_case("now") => {
            if offset.is_empty() {
                return Some(now);
            }
            offset
        }
        _ => word,
    };
    if let Some(before) = offset.strip_prefix('-') {
        now.checked_sub(parse_duration(before)?)
    } else {
        now.checked_add(parse_duration(offset.strip_prefix('+')?)?)
    }
}

/// Parses a relative time, or a number of milliseconds.
#[must_use]
pub fn parse_timestamp(word: &str, now: i64) -> Option<i64> {
    parse_time(word, now).or_else(|| word.parse().ok())
}

/// Parses a duration such as `90s` or `1h30m`, where every number has a unit.
#[must_use]
pub fn parse_duration(text: &str) -> Option<i64> {
    let mut rest = text;
    let mut total = 0_i64;
    while !rest.is_empty() {
        let (number, after) = rest.split_at(rest.find(|c: char| !c.is_ascii_digit())?);
        let end = after.find(|c: char| c.is_ascii_digit());
        let (unit, after) = after.split_at(end.unwrap_or(after.len()));
        let (_, millis) = UNITS.iter().find(|(name, _)| *name == unit)?;
        let part = number.parse::<i64>().ok()?.checked_mul(*millis)?;
        total = total.checked_add(part)?;
        rest = after;
    }
    (!text.is_empty()).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::parse_time;

    const NOW: i64 = 1_700_000_000_000;

    #[test]
    fn times_are_relative_to_now() {
        for (word, offset) in [
            ("now", 0),
            ("NOW", 0),
            ("-0s", 0),
            ("-250ms", -250),
            ("-90s", -90_000),
            ("+5m", 300_000),
            ("-1h30m", -5_400_000),
            ("now-1d", -86_400_000),
            ("now+2w", 14 * 86_400_000),
            ("-1y", -365 * 86_400_000),
        ] {
            assert_eq!(parse_time(word, NOW), Some(NOW + offset), "{word}");
        }
    }

    #[test]
    fn anything_else_is_left_to_the_server() {
        for word in [
            "",
            "0",
            "-1000",
            "1h",
            "-",
            "+",
            "-h",
            "-1x",
            "-1H",
            "-1h5",
            "-1.5h",
            "- 1h",
            "now1h",
            "nowé",
            "é",
            "--1h",
            "-99999999999999999999h",
            "-9223372036854775807y",
        ] {
            assert_eq!(parse_time(word, NOW), None, "{word}");
        }
        assert_eq!(parse_time("+1h", i64::MAX), None);
        assert_eq!(parse_time("-1h", i64::MIN), None);
    }
}
