//! The parser must accept or reject any request line without panicking.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|line: &str| {
    if let Err(error) = nova_protocol::parse(line) {
        assert!(!error.code().is_empty());
    }
});
