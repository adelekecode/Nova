//! Times relative to now, such as `-1h`, which become milliseconds before a command is sent.

use anyhow::bail;
use nova_protocol::times::parse_time;
pub use nova_protocol::times::{now, parse_duration, parse_timestamp};

use crate::syntax::{Beginning, following, split};

/// Replaces relative times and periods with units by milliseconds, where the command takes them.
///
/// Everything else stays, so that the server explains what is wrong with it.
pub fn resolve(command: &str, now: i64) -> String {
    let Beginning { words, current, .. } = split(command);
    let mut result = String::with_capacity(command.len() + 16);
    for (index, word) in words.iter().copied().chain([current]).enumerate() {
        let millis = match following(&words[..index]).arguments.first() {
            Some(&("<time>" | "<start>" | "<end>")) => parse_time(word, now),
            Some(&"<period>") => parse_duration(word),
            _ => None,
        };
        if index > 0 {
            result.push(' ');
        }
        match millis {
            Some(millis) => result.push_str(&millis.to_string()),
            None => result.push_str(word),
        }
    }
    result
}

/// Refuses relative times in `DELETE`. They would be later than in the command that showed what is there, so points
/// could be deleted that nobody has seen.
pub fn check_deletion(command: &str) -> anyhow::Result<()> {
    let Beginning { words, current, .. } = split(command);
    let words: Vec<_> = words.into_iter().chain([current]).collect();
    if !words[0].eq_ignore_ascii_case("DELETE") {
        return Ok(());
    }
    for (index, word) in words.iter().enumerate() {
        let expected = following(&words[..index]).arguments.first();
        if matches!(expected, Some(&("<start>" | "<end>"))) && parse_time(word, 0).is_some() {
            bail!(
                "DELETE takes no relative times such as {word}, because they would be later than when you looked at \
                 the points. Use fixed times in milliseconds, and look at the same range with RANGE or QUERY first"
            );
        }
    }
    Ok(())
}

/// Writes milliseconds since 1970 as a date and a time, which are those of UTC.
pub fn format_time(millis: i64) -> String {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    const DAYS_PER_ERA: i64 = 146_097;
    // Years start in March here, so that the day that only leap years have is the last. The calendar
    // repeats every 400 years, which is an era.
    let days = millis.div_euclid(DAY) + 719_468;
    let (era, day) = (days.div_euclid(DAYS_PER_ERA), days.rem_euclid(DAYS_PER_ERA));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + i64::from(month <= 2);

    let millis = millis.rem_euclid(DAY);
    let (seconds, millis) = (millis / 1000, millis % 1000);
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let fraction = if millis == 0 {
        String::new()
    } else {
        format!(".{millis:03}")
    };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}{fraction} UTC")
}

#[cfg(test)]
mod tests {
    use super::{check_deletion, format_time, resolve};

    const NOW: i64 = 1_700_000_000_000;

    #[test]
    fn deletions_need_fixed_times() {
        for command in [
            "DELETE cpu -1h now",
            "delete cpu 1 now",
            "DELETE MATCHING cpu -1h 5",
            "DELETE MATCHING cpu{a=\"b c\"} 1 +5m",
        ] {
            let refused = check_deletion(command).unwrap_err().to_string();
            assert!(refused.contains("fixed times"), "{command}: {refused}");
        }
        for command in [
            "",
            "RANGE cpu -1h now",
            "DELETE",
            "DELETE now ALL",
            "DELETE MATCHING now 1 2",
            "DELETE cpu -5 5",
            "DELETE cpu{a=\"-1h now\"} 1 2",
            "DELETE cpu ALL",
        ] {
            assert!(check_deletion(command).is_ok(), "{command}");
        }
    }

    #[test]
    fn writes_dates() {
        for (millis, expected) in [
            (0, "1970-01-01 00:00:00 UTC"),
            (-1, "1969-12-31 23:59:59.999 UTC"),
            (951_782_400_000, "2000-02-29 00:00:00 UTC"),
            (951_868_800_000, "2000-03-01 00:00:00 UTC"),
            (1_700_000_000_000, "2023-11-14 22:13:20 UTC"),
            (1_735_689_599_000, "2024-12-31 23:59:59 UTC"),
            (4_107_542_400_000, "2100-03-01 00:00:00 UTC"),
            (-62_135_596_800_000, "0001-01-01 00:00:00 UTC"),
        ] {
            assert_eq!(format_time(millis), expected);
        }
        // The first and the last time there is.
        assert!(format_time(i64::MIN).starts_with("-292275055-05-16"));
        assert!(format_time(i64::MAX).starts_with("292278994-08-17"));
    }

    #[test]
    fn resolves_times_where_a_command_takes_them() {
        for (command, expected) in [
            ("PING", "PING"),
            ("write now now 5", "write now 1700000000000 5"),
            ("WRITE cpu 1000 -1", "WRITE cpu 1000 -1"),
            (
                "BATCH cpu -1s 1 mem now 2",
                "BATCH cpu 1699999999000 1 mem 1700000000000 2",
            ),
            (
                "RANGE  cpu{host=\"a  now\"} -1s now",
                "RANGE cpu{host=\"a  now\"} 1699999999000 1700000000000",
            ),
            (
                "QUERY cpu -1m +1m avg every 1m30s by now",
                "QUERY cpu 1699999940000 1700000060000 avg every 90000 by now",
            ),
            (
                "EXPLAIN QUERY cpu -1s now LAST 1h",
                "EXPLAIN QUERY cpu 1699999999000 1700000000000 LAST 1h",
            ),
            ("RANGE cpu -1x now-", "RANGE cpu -1x now-"),
            ("RANGE cpu{a=\"-1h now", "RANGE cpu{a=\"-1h now"),
            ("DROP cpu -1h", "DROP cpu -1h"),
        ] {
            assert_eq!(resolve(command, NOW), expected, "{command}");
        }
    }
}
