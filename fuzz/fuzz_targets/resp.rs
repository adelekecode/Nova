//! Requests of Redis clients must be accepted or rejected without panicking, whatever arrives and in
//! whatever pieces, and a request that is complete must not depend on what follows it.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_protocol::resp::{Start, read_request};

const MAX_BYTES: usize = 4096;

fuzz_target!(|input: &[u8]| {
    let mut rest = input;
    while let Ok(Start::Request(request)) = read_request(rest, MAX_BYTES) {
        let length = request.length;
        assert!((2..=MAX_BYTES).contains(&length));
        let start = read_request(&rest[..length], MAX_BYTES);
        assert_eq!(start, Ok(Start::Request(request)));
        for end in 0..length.min(64) {
            let start = read_request(&rest[..end], MAX_BYTES);
            let Ok(Start::Incomplete { needed }) = start else {
                panic!("a part of a request was taken for one");
            };
            assert!(end < needed && needed <= length);
        }
        rest = &rest[length..];
    }
    // What is incomplete may only be kept as long as it can become a request.
    if let Ok(Start::Incomplete { needed }) = read_request(rest, MAX_BYTES) {
        assert!(rest.len() < needed && needed <= MAX_BYTES);
    }
});
