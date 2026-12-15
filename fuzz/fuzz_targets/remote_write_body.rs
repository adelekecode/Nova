//! A compressed body is expanded to exactly the size that it announces, or refused without panicking.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_prometheus::{WriteRequest, announced_size, check_size, expand, max_compressed};

/// Larger bodies would only be slower.
const MAX_BYTES: usize = 1 << 20;

fuzz_target!(|input: &[u8]| {
    check(input);
    // Random bytes almost never announce the right size, so nearly all of them would be refused at once.
    if let Some(size) = expanded_size(input).filter(|&size| size <= MAX_BYTES) {
        let mut body = Vec::with_capacity(input.len() + 5);
        let mut rest = size;
        while rest >= 0x80 {
            body.push((rest & 0x7f) as u8 | 0x80);
            rest >>= 7;
        }
        body.push(rest as u8);
        body.extend_from_slice(input);
        assert_eq!(announced_size(&body), Ok(Some(size)));
        check(&body);
    }
});

fn check(body: &[u8]) {
    let Ok(Some(size)) = announced_size(body) else {
        return;
    };
    let is_possible = check_size(body.len(), size).is_ok();
    if size > MAX_BYTES {
        return;
    }
    if let Ok(expanded) = expand(body) {
        assert_eq!(expanded.len(), size);
        // No real body may be refused because of its length. Elements without any content don't count, which only a
        // strange program writes.
        assert!(is_possible || body.len() > max_compressed(size));
        let _ = WriteRequest::read(&expanded);
    }
}

/// Adds up what the elements of a body expand to, without looking at anything else.
fn expanded_size(mut rest: &[u8]) -> Option<usize> {
    let mut size = 0_usize;
    while let Some((&tag, after)) = rest.split_first() {
        let long = usize::from(tag >> 2);
        let (length, skipped) = match tag & 3 {
            0 if long < 60 => (long + 1, long + 1),
            0 => {
                let bytes = after.get(..long - 59)?;
                let number = bytes.iter().rev();
                let length = number.fold(0, |number, &byte| number << 8 | usize::from(byte)) + 1;
                (length, length.checked_add(long - 59)?)
            }
            1 => ((long & 7) + 4, 1),
            2 => (long + 1, 2),
            _ => (long + 1, 4),
        };
        size = size.checked_add(length)?;
        rest = after.get(skipped..)?;
    }
    Some(size)
}
