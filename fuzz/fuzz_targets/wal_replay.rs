//! Replay must recover a log the same way every time, and leave damaged logs unchanged.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{comparable, contents, write_log};
use nova_wal::{Wal, WalError};

fuzz_target!(|input: &[u8]| {
    let (path, log) = write_log(input);
    match Wal::replay(&path) {
        Ok(records) => {
            // Only an unfinished frame at the end may have been removed.
            assert!(log.starts_with(&contents(&path)));
            let again = Wal::replay(&path).expect("a recovered log is intact");
            assert_eq!(comparable(&records), comparable(&again));
        }
        Err(error) => {
            assert!(
                error.is_damage() || matches!(error, WalError::UnsupportedRecord | WalError::Moved),
                "{error}"
            );
            assert_eq!(contents(&path), log);
        }
    }
});
