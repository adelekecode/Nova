//! Whether a replica's clock and default limit would do for a primary. After a promotion, it deletes expired points by
//! both, so a replica whose clock is wrong, or whose limit is shorter, doesn't stand for an election.

use std::num::NonZeroU64;

use nova_types::Retention;

use super::{Hub, primary::now_ms};

/// How far a replica's clock may differ from its primary's.
pub const MAX_CLOCK_OFF_MS: i64 = 60_000;

/// How a replica compares with its primary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fit {
    /// It hasn't heard from the primary since it started, so there is nothing to compare with.
    Unknown,
    /// Its clock is within a minute of the primary's, and their default limits are the same.
    Fits,
    /// Says how it differs.
    Unfit(String),
}

/// What a replica knows to compare itself with its primary.
#[derive(Clone, Copy, Debug)]
pub struct Comparison {
    /// How far its clock is ahead of the primary's, in milliseconds. Behind if negative.
    pub clock_off_ms: i64,
    pub own_limit: Retention,
    pub primary_limit: Retention,
}

impl Comparison {
    #[must_use]
    pub fn fit(&self) -> Fit {
        let mut reasons = Vec::new();
        if self.clock_off_ms.abs() > MAX_CLOCK_OFF_MS {
            let seconds = self.clock_off_ms.unsigned_abs() / 1000;
            let direction = if self.clock_off_ms > 0 {
                "ahead of"
            } else {
                "behind"
            };
            reasons.push(format!(
                "its clock is {seconds} seconds {direction} the primary's"
            ));
        }
        if self.own_limit != self.primary_limit {
            reasons.push(format!(
                "its default limit is {}, and the primary's is {}",
                self.own_limit, self.primary_limit
            ));
        }
        if reasons.is_empty() {
            Fit::Fits
        } else {
            Fit::Unfit(reasons.join(", and "))
        }
    }
}

impl Fit {
    /// The warning that goes with a promotion, if there is one.
    #[must_use]
    pub fn warning(&self) -> Option<String> {
        match self {
            Self::Fits => None,
            Self::Unknown => Some(
                "this server hasn't heard from a primary since it started, so its clock and default limit weren't \
                 compared with the primary's"
                    .to_owned(),
            ),
            Self::Unfit(reasons) => Some(format!(
                "{reasons}. It deletes expired points by both once expiry_delay_ms is over"
            )),
        }
    }
}

/// The default limit that a primary sends in `STATE`: milliseconds, or 0 for forever.
#[must_use]
pub fn limit_ms(limit: Retention) -> u64 {
    limit.millis().map_or(0, NonZeroU64::get)
}

impl Hub {
    /// Compares this replica with what its primary said last, adding the time since by a clock that can't be set.
    #[must_use]
    pub fn comparison(&self) -> Option<Comparison> {
        let following = self.lock_following();
        let state = following.primary.as_ref()?;
        let since = following.heard_at.map_or(0, |at| {
            i64::try_from(super::clock::since_ms(at)).unwrap_or(i64::MAX)
        });
        Some(Comparison {
            clock_off_ms: now_ms().saturating_sub(state.clock_ms.saturating_add(since)),
            own_limit: self.engine.default_retention(),
            primary_limit: Retention::from_millis(state.default_limit_ms),
        })
    }

    /// Whether this replica's clock and default limit would do for a primary.
    #[must_use]
    pub fn fit(&self) -> Fit {
        self.comparison()
            .map_or(Fit::Unknown, |comparison| comparison.fit())
    }
}

#[cfg(test)]
mod tests {
    use nova_types::Retention;

    use super::{Comparison, Fit};

    fn fit(clock_off_ms: i64, own: u64, primary: u64) -> Fit {
        Comparison {
            clock_off_ms,
            own_limit: Retention::from_millis(own),
            primary_limit: Retention::from_millis(primary),
        }
        .fit()
    }

    #[test]
    fn a_replica_fits_within_a_minute_and_with_the_same_limit() {
        assert_eq!(fit(0, 0, 0), Fit::Fits);
        assert_eq!(fit(60_000, 86_400_000, 86_400_000), Fit::Fits);
        assert_eq!(fit(-60_000, 0, 0), Fit::Fits);
    }

    #[test]
    fn a_replica_says_how_it_differs() {
        assert_eq!(
            fit(95_000, 0, 0),
            Fit::Unfit("its clock is 95 seconds ahead of the primary's".to_owned())
        );
        assert_eq!(
            fit(-61_000, 86_400_000, 0),
            Fit::Unfit(
                "its clock is 61 seconds behind the primary's, and its default limit is 1d, and the primary's is \
                 forever"
                    .to_owned()
            )
        );
        let warning = fit(0, 3_600_000, 86_400_000).warning().unwrap_or_default();
        assert!(
            warning.starts_with("its default limit is 1h, and the primary's is 1d."),
            "{warning}"
        );
        assert!(Fit::Unknown.warning().is_some());
        assert_eq!(Fit::Fits.warning(), None);
    }
}
