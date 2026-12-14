//! Requests of Redis clients must be accepted or rejected without panicking, whatever arrives and in
//! whatever pieces, and a request that is complete must not depend on what follows it.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_protocol::resp::read_request;

const MAX_BYTES: usize = 4096;

fuzz_target!(|input: &[u8]| {
    let mut rest = input;
    while let Ok(Some(request)) = read_request(rest, MAX_BYTES) {
        let length = request.length;
        assert!((2..=MAX_BYTES).contains(&length));
        assert_eq!(read_request(&rest[..length], MAX_BYTES), Ok(Some(request)));
        for end in 0..length.min(64) {
            assert_eq!(read_request(&rest[..end], MAX_BYTES), Ok(None));
        }
        rest = &rest[length..];
    }
    // What is incomplete may only be kept as long as it can become a request.
    if read_request(rest, MAX_BYTES) == Ok(None) {
        assert!(rest.len() < MAX_BYTES);
    }
});
