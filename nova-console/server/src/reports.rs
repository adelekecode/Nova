//! What went wrong lately, for the admin site. It is only in memory, so it begins again with every start of the
//! console. The log has the same, and keeps it for longer.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::Serialize;
use uuid::Uuid;

use crate::time;

const KEPT: usize = 100;
/// Letters of a reason. Some programs say a lot when they end.
const LONGEST: usize = 600;

#[derive(Clone, Serialize)]
pub struct Report {
    pub at: i64,
    pub database: Uuid,
    pub what: &'static str,
    pub reason: String,
}

/// How the last nightly backups went.
#[derive(Clone, Copy, Serialize)]
pub struct Night {
    pub at: i64,
    pub done: u32,
    pub failed: u32,
}

#[derive(Default)]
pub struct Reports {
    list: Mutex<VecDeque<Report>>,
    night: Mutex<Option<Night>>,
}

impl Reports {
    pub fn add(&self, database: Uuid, what: &'static str, reason: &str) {
        let mut list = lock(&self.list);
        if list.len() == KEPT {
            list.pop_back();
        }
        list.push_front(Report {
            at: time::now(),
            database,
            what,
            reason: reason.chars().take(LONGEST).collect(),
        });
    }

    /// The newest first.
    pub fn list(&self) -> Vec<Report> {
        lock(&self.list).iter().cloned().collect()
    }

    pub fn finish_night(&self, done: u32, failed: u32) {
        let at = time::now();
        *lock(&self.night) = Some(Night { at, done, failed });
    }

    pub fn night(&self) -> Option<Night> {
        *lock(&self.night)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_newest_are_kept_and_none_is_long() {
        let reports = Reports::default();
        for number in 0..=KEPT {
            reports.add(
                Uuid::nil(),
                "a test",
                &format!("{number} {}", "ä".repeat(LONGEST)),
            );
        }
        let list = reports.list();
        assert_eq!(list.len(), KEPT);
        assert!(list[0].reason.starts_with("100 "));
        assert!(list[KEPT - 1].reason.starts_with("1 "));
        assert!(
            list.iter()
                .all(|report| report.reason.chars().count() == LONGEST)
        );
    }
}
