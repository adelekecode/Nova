//! How Prometheus writes times and durations in parameters.

use nova_promql::parse_duration;

const MILLISECONDS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Reads a time in milliseconds. It is written as seconds since 1970, which can have decimals, or as in RFC 3339.
pub fn read_time(text: &str) -> Option<i64> {
    match read_seconds(text) {
        Some(seconds) => Some(seconds),
        None => read_date(text),
    }
}

/// Reads a duration in milliseconds. It is written as seconds, which can have decimals, or with units such as `1h30m`.
pub fn read_duration(text: &str) -> Option<i64> {
    if let Ok(seconds) = text.parse::<f64>() {
        // Prometheus counts nanoseconds, and leaves out what is shorter than a millisecond.
        let nanoseconds = seconds * 1e9;
        #[expect(clippy::cast_possible_truncation, reason = "it was checked")]
        return is_small(nanoseconds).then_some(nanoseconds as i64 / 1_000_000);
    }
    parse_duration(text)?.ok()
}

fn read_seconds(text: &str) -> Option<i64> {
    let seconds: f64 = text.parse().ok()?;
    if !is_small(seconds * 1000.0) {
        return None;
    }
    // Multiplying the seconds would round large numbers in another way.
    #[expect(clippy::cast_possible_truncation, reason = "it was checked")]
    let (whole, part) = (
        seconds.trunc() as i64,
        (seconds.fract() * 1000.0).round() as i64,
    );
    whole.checked_mul(1000)?.checked_add(part)
}

/// Whether a number certainly fits into 64 bits.
fn is_small(number: f64) -> bool {
    number.abs() < 9.2e18
}

/// Reads a time such as `2026-12-14T21:30:00.5+01:00`.
fn read_date(text: &str) -> Option<i64> {
    let (date, time) = text.split_once('T')?;
    let [year, month, day] = read_numbers(date, '-', [4, 2, 2])?;
    let (time, offset) = if let Some(time) = time.strip_suffix('Z') {
        (time, 0)
    } else {
        let sign = time.rfind(['+', '-'])?;
        let (time, offset) = time.split_at(sign);
        let [hours, minutes] = read_numbers(&offset[1..], ':', [2, 2])?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        let offset_minutes = hours * 60 + minutes;
        let is_east = offset.starts_with('+');
        (
            time,
            if is_east {
                offset_minutes
            } else {
                -offset_minutes
            },
        )
    };
    let (time, decimals) = time.split_once('.').unwrap_or((time, "0"));
    let [hour, minute, second] = read_numbers(time, ':', [2, 2, 2])?;
    let is_valid = (1..=12).contains(&month)
        && (1..=days_of(year, month)).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    if !is_valid || decimals.is_empty() || !decimals.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let milliseconds: String = decimals.chars().chain("00".chars()).take(3).collect();
    let minutes = hour * 60 + minute - offset;
    Some(
        days_since_1970(year, month, day) * MILLISECONDS_PER_DAY
            + (minutes * 60 + second) * 1000
            + milliseconds.parse::<i64>().ok()?,
    )
}

/// Reads numbers with these lengths between separators.
fn read_numbers<const COUNT: usize>(
    text: &str,
    separator: char,
    lengths: [usize; COUNT],
) -> Option<[i64; COUNT]> {
    let mut numbers = [0; COUNT];
    let mut parts = text.split(separator);
    for (number, length) in numbers.iter_mut().zip(lengths) {
        let part = parts.next()?;
        if part.len() != length || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

const fn days_of(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Counts the days from 1970 to a date, which can be before that.
const fn days_since_1970(year: i64, month: i64, day: i64) -> i64 {
    // Years begin in March here, so that the day that only some of them have is the last one.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let of_years = 365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    of_years + (153 * month + 2) / 5 + day - 1 - 719_468
}

#[cfg(test)]
mod tests {
    use super::{read_duration, read_time};

    #[test]
    fn reads_times() {
        for (text, expected) in [
            ("0", 0),
            ("4", 4_000),
            ("1700000000.123", 1_700_000_000_123),
            ("1700000000.1236", 1_700_000_000_124),
            ("-1.5", -1_500),
            ("1.7e9", 1_700_000_000_000),
            ("9100000000000000", 9_100_000_000_000_000_000),
            ("1970-01-01T00:00:00Z", 0),
            ("2023-11-14T22:13:20Z", 1_700_000_000_000),
            ("2023-11-14T23:13:20.5+01:00", 1_700_000_000_500),
            ("2023-11-14T16:43:20.123456789-05:30", 1_700_000_000_123),
            ("2024-02-29T00:00:00Z", 1_709_164_800_000),
            ("2000-03-01T00:00:00Z", 951_868_800_000),
            ("1969-12-31T23:59:59.999Z", -1),
            ("0000-01-01T00:00:00Z", -62_167_219_200_000),
            ("9999-12-31T23:59:59Z", 253_402_300_799_000),
        ] {
            assert_eq!(read_time(text), Some(expected), "{text}");
        }
        for text in [
            "",
            "now",
            "NaN",
            "inf",
            "1e300",
            "9300000000000000000",
            "2023-11-14",
            "2023-11-14T22:13:20",
            "2023-11-14T22:13Z",
            "2023-11-14 22:13:20Z",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20.xZ",
            "2023-11-14T22:13:20+1:00",
            "2023-11-14T22:13:20+24:00",
            "2023-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2023-13-01T00:00:00Z",
            "2023-00-01T00:00:00Z",
            "2023-01-00T00:00:00Z",
            "2023-01-01T24:00:00Z",
            "2023-01-01T00:60:00Z",
            "2023-01-01T00:00:60Z",
            "+023-01-01T00:00:00Z",
            "é",
        ] {
            assert_eq!(read_time(text), None, "{text}");
        }
    }

    #[test]
    fn reads_durations() {
        for (text, expected) in [
            ("15", 15_000),
            ("0.3", 300),
            ("0.0009", 0),
            ("-1", -1_000),
            ("1m", 60_000),
            ("1h30m", 5_400_000),
            ("250ms", 250),
            ("0s", 0),
        ] {
            assert_eq!(read_duration(text), Some(expected), "{text}");
        }
        for text in ["", "m", "1x", "30m1h", "NaN", "inf", "1e10", "300y", "-1m"] {
            assert_eq!(read_duration(text), None, "{text}");
        }
    }
}
