//! Points in time and lengths of time, as people write them.

use std::time::{SystemTime, UNIX_EPOCH};

pub const SECOND: i64 = 1000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

/// Milliseconds since 1970.
pub fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

/// Reads a length such as `90s`, `5m`, or `1d` in milliseconds.
pub fn parse_length(text: &str) -> Option<i64> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    let unit = match unit {
        "ms" => 1,
        "s" => SECOND,
        "m" => MINUTE,
        "h" => HOUR,
        "d" => DAY,
        "w" => 7 * DAY,
        _ => return None,
    };
    number.parse::<i64>().ok()?.checked_mul(unit)
}

/// Reads `now`, a time before now such as `-15m`, or milliseconds since 1970.
pub fn parse_instant(text: &str, now: i64) -> Option<i64> {
    if text.eq_ignore_ascii_case("now") {
        return Some(now);
    }
    if let Ok(milliseconds) = text.parse() {
        return Some(milliseconds);
    }
    now.checked_sub(parse_length(text.strip_prefix('-')?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instants_can_be_relative() {
        assert_eq!(parse_instant("now", 5000), Some(5000));
        assert_eq!(parse_instant("-2s", 5000), Some(3000));
        assert_eq!(parse_instant("-2", 5000), Some(-2));
        assert_eq!(parse_instant("1700000000000", 0), Some(1_700_000_000_000));
        for text in [
            "",
            "-",
            "2s",
            "-2",
            "yesterday",
            "-5x",
            "-99999999999999999999d",
        ] {
            assert!(text == "-2" || parse_instant(text, 0).is_none(), "{text}");
        }
    }

    #[test]
    fn lengths_need_a_unit() {
        assert_eq!(parse_length("5m"), Some(5 * MINUTE));
        assert_eq!(parse_length("250ms"), Some(250));
        assert_eq!(parse_length("5"), None);
        assert_eq!(parse_length("9223372036854775807w"), None);
    }
}
