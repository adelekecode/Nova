//! Repair must always produce a log that replays, without losing intact writes or the original. What a repair can get
//! wrong is only done on request.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{contents, write_log};
use nova_wal::{
    LogEnd, LogStart, RepairOptions, UnclearStart, UnknownRecords, Wal, WalError, inspect, repair,
};

fuzz_target!(|input: &[u8]| {
    let (path, log) = write_log(input);
    let unclear = if input.len().is_multiple_of(2) {
        UnclearStart::AssumeEarlierFormat
    } else {
        UnclearStart::AssumeCurrentFormat
    };
    let everything = RepairOptions {
        unknown: UnknownRecords::Drop,
        unclear,
    };
    let refuse = |options| {
        let error = repair(&path, LogEnd::Open, options).expect_err("refuse to repair the log");
        assert_eq!(contents(&path), log);
        error
    };
    let report = match inspect(&path, LogEnd::Open, unclear) {
        Ok(report) => report,
        Err(WalError::Moved | WalError::UnsupportedRecord) => {
            refuse(everything);
            return;
        }
        Err(error) => panic!("inspect the log: {error}"),
    };
    assert_eq!(report.len, log.len() as u64);

    match report.start {
        LogStart::Lost => {
            assert!(matches!(refuse(everything), WalError::LostStart));
            return;
        }
        LogStart::Unclear => {
            let error = refuse(RepairOptions::default());
            assert!(matches!(error, WalError::UnclearStart));
        }
        LogStart::Known if !report.unknown.is_empty() => {
            let error = refuse(RepairOptions::default());
            assert!(matches!(error, WalError::UnsupportedRecord));
        }
        LogStart::Known => {}
    }
    let repaired = repair(&path, LogEnd::Open, everything).expect("repair the log");
    let is_intact =
        report.damage.is_empty() && report.unknown.is_empty() && report.start == LogStart::Known;
    assert_eq!(repaired.backup.is_none(), is_intact);
    if let Some(backup) = repaired.backup {
        assert_eq!(contents(&backup), log);
    }
    let records = Wal::replay(&path).expect("a repaired log is intact");
    assert_eq!(records.len() as u64, report.points);
});
