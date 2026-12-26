//! Dates, as people read them.

/// A moment in UTC by the calendar that is in use today, also for times before it was introduced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UtcTime {
    /// The year. 0 is the one before 1.
    pub year: i64,
    /// 1 to 12.
    pub month: i64,
    /// 1 to 31.
    pub day: i64,
    /// 0 to 23.
    pub hour: i64,
    /// 0 to 59.
    pub minute: i64,
    /// 0 to 59.
    pub second: i64,
}

impl UtcTime {
    /// Returns when a time in Unix milliseconds is, without the fraction of the second.
    #[must_use]
    pub const fn from_millis(millis: i64) -> Self {
        let seconds = millis.div_euclid(1000);
        let (days, second) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
        // Years start in March here, so that a leap day is the last day of one. 400 of them have 146,097 days.
        let days = days + 719_468;
        let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
        let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
        let day = day - (365 * year + year / 4 - year / 100);
        let month = (5 * day + 2) / 153;
        let day = day - (153 * month + 2) / 5 + 1;
        let (month, next_year) = if month < 10 {
            (month + 3, 0)
        } else {
            (month - 9, 1)
        };
        Self {
            year: era * 400 + year + next_year,
            month,
            day,
            hour: second / 3600,
            minute: second / 60 % 60,
            second: second % 60,
        }
    }
}

impl UtcTime {
    /// Returns the time in Unix milliseconds.
    #[must_use]
    pub const fn to_millis(self) -> i64 {
        // The reverse of `from_millis`, with years that start in March.
        let year = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let (era, year_of_era) = (year.div_euclid(400), year.rem_euclid(400));
        let month = if self.month > 2 {
            self.month - 3
        } else {
            self.month + 9
        };
        let day_of_year = (153 * month + 2) / 5 + self.day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        (days * 86_400 + self.hour * 3600 + self.minute * 60 + self.second) * 1000
    }

    /// Parses `2026-12-14T13:59:00Z`, also with a space in place of the `T`, and with ` UTC` or nothing in place of the
    /// `Z`, as [`UtcTime`] is shown. Returns `None` for anything else, and for dates that don't exist.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text
            .strip_suffix('Z')
            .or_else(|| text.strip_suffix(" UTC"))
            .unwrap_or(text);
        let (date, time) = text.split_once(['T', ' '])?;
        let number = |part: &str, digits: usize| {
            (part.len() == digits && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse::<i64>().ok())
                .flatten()
        };
        let mut date = date.split('-');
        let (year, month, day) = (
            number(date.next()?, 4)?,
            number(date.next()?, 2)?,
            number(date.next()?, 2)?,
        );
        let mut time = time.split(':');
        let (hour, minute) = (number(time.next()?, 2)?, number(time.next()?, 2)?);
        let second = time.next().map_or(Some(0), |second| number(second, 2))?;
        if date.next().is_some() || time.next().is_some() {
            return None;
        }
        let parsed = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        };
        // A day that doesn't exist, such as 31 February, comes back as another one.
        (hour < 24 && minute < 60 && second < 60 && Self::from_millis(parsed.to_millis()) == parsed)
            .then_some(parsed)
    }
}

/// Formats as `2026-12-14 02:15:00 UTC`.
impl std::fmt::Display for UtcTime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        } = self;
        write!(
            formatter,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC"
        )
    }
}

#[cfg(test)]
mod parse_tests {
    use super::UtcTime;

    #[test]
    fn times_are_parsed_as_they_are_shown() {
        for millis in [
            0,
            951_782_400_000,
            1_765_678_503_000,
            -1000,
            4_107_542_400_000,
        ] {
            let time = UtcTime::from_millis(millis);
            assert_eq!(time.to_millis(), millis);
            assert_eq!(UtcTime::parse(&time.to_string()), Some(time));
        }
        let expected = UtcTime::from_millis(1_765_720_740_000);
        for text in [
            "2025-12-14T13:59:00Z",
            "2025-12-14 13:59",
            "2025-12-14T13:59:00 UTC",
        ] {
            assert_eq!(UtcTime::parse(text), Some(expected), "{text}");
        }
        for text in [
            "2025-02-29T00:00Z",
            "2025-12-14",
            "2025-12-14T24:00Z",
            "x",
            "2025-1-14T13:59Z",
        ] {
            assert_eq!(UtcTime::parse(text), None, "{text}");
        }
    }
}
