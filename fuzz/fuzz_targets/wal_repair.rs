//! Repair must always produce a log that replays, without losing intact writes or the original.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{contents, write_log};
use nova_wal::{LogEnd, Wal, WalError, inspect, repair};

fuzz_target!(|input: &[u8]| {
    let (path, log) = write_log(input);
    let report = match inspect(&path, LogEnd::Open) {
        Ok(report) => report,
        Err(WalError::UnsupportedRecord | WalError::Moved) => {
            assert!(repair(&path, LogEnd::Open).is_err());
            assert_eq!(contents(&path), log);
            return;
        }
        Err(error) => panic!("inspect the log: {error}"),
    };
    assert_eq!(report.len, log.len() as u64);

    let repaired = repair(&path, LogEnd::Open).expect("repair the log");
    match repaired.backup {
        Some(backup) => {
            assert!(!report.damage.is_empty());
            assert_eq!(contents(&backup), log);
        }
        None => assert!(report.damage.is_empty()),
    }
    let records = Wal::replay(&path).expect("a repaired log is intact");
    assert_eq!(records.len() as u64, report.points);
});
