//! What a free database can use, and how often it can be asked.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use serde::Serialize;

use crate::{
    error::{ApiError, ApiResult},
    time::DAY,
};

/// Limits of every database. They are part of the answers, so that the website can't disagree with them.
#[derive(Clone, Copy, Serialize)]
pub struct Limits {
    pub databases: usize,
    pub keys: usize,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub series: usize,
    pub retention_ms: i64,
    pub points_per_request: usize,
    /// For imports in the console, whose requests don't repeat the labels of every point.
    pub points_per_import: usize,
    pub writes_per_second: f64,
    pub reads_per_second: f64,
    pub request_bytes: usize,
    /// For each question.
    pub query_series: usize,
    pub query_points_read: usize,
    pub query_points_returned: usize,
    pub query_ms: u64,
    /// For each person and day.
    pub assistant_questions: i32,
    /// For each database, and charts for each dashboard.
    pub saved_queries: usize,
    pub dashboards: usize,
    pub charts: usize,
}

pub const LIMITS: Limits = Limits {
    databases: 3,
    keys: 10,
    memory_bytes: 64 * 1024 * 1024,
    disk_bytes: 256 * 1024 * 1024,
    series: 10_000,
    retention_ms: 30 * DAY,
    points_per_request: 5_000,
    points_per_import: 20_000,
    writes_per_second: 50.0,
    reads_per_second: 20.0,
    request_bytes: 1024 * 1024,
    query_series: 1_000,
    query_points_read: 20_000_000,
    query_points_returned: 100_000,
    query_ms: 10_000,
    assistant_questions: 40,
    saved_queries: 50,
    dashboards: 10,
    charts: 12,
};

/// Allows a number of requests per second, and twice as many at once after a pause.
pub struct RateLimit {
    per_second: f64,
    state: Mutex<(f64, Instant)>,
}

impl RateLimit {
    pub fn new(per_second: f64) -> Self {
        Self {
            per_second,
            state: Mutex::new((per_second * 2.0, Instant::now())),
        }
    }

    /// Takes one request, or returns how long to wait for it.
    pub fn take(&self) -> Result<(), Duration> {
        self.take_at(Instant::now())
    }

    /// Takes one request, or says how long to wait.
    pub fn check(&self) -> ApiResult<()> {
        self.take().map_err(|wait| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "TOO_MANY_REQUESTS",
                format!(
                    "Too many requests. Wait {} ms, or send more points in each request.",
                    wait.as_millis().max(1)
                ),
            )
        })
    }

    fn take_at(&self, now: Instant) -> Result<(), Duration> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (left, last) = *state;
        let refilled = now.saturating_duration_since(last).as_secs_f64() * self.per_second;
        let left = (left + refilled).min(self.per_second * 2.0);
        if left < 1.0 {
            *state = (left, now);
            return Err(Duration::from_secs_f64((1.0 - left) / self.per_second));
        }
        *state = (left - 1.0, now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_allowed_again_after_a_while() {
        let limit = RateLimit::new(10.0);
        let start = Instant::now();
        assert!((0..20).all(|_| limit.take_at(start).is_ok()));
        assert!(limit.take_at(start).is_err());
        let later = start + Duration::from_millis(250);
        assert!(limit.take_at(later).is_ok());
        assert!(limit.take_at(later).is_ok());
        assert!(limit.take_at(later).is_err());
    }
}
