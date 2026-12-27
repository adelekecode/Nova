//! The head of a request to the address that tells how the server is, which anyone can send before logging in, is read
//! without panicking, and a login in it is read as it was written.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::Input;
use nova_protocol::DEFAULT_USER;
use nova_server::fuzz_head;

fuzz_target!(|input: &[u8]| {
    let (line, _, _) = fuzz_head(input);
    if let Some((method, target)) = line {
        assert!(!method.contains([' ', '\r']) && !target.contains([' ', '\r']));
        let start = format!("{method} {target} HTTP/1.");
        assert!(input.starts_with(start.as_bytes()), "{input:?}");
    }

    // The user can't hold the colon that ends it, and the password can hold anything.
    let mut input = Input(input);
    let user = String::from_utf8_lossy(input.bytes()).replace(':', "");
    let password = String::from_utf8_lossy(input.0).into_owned();
    let login = base64(format!("{user}:{password}").as_bytes());
    let head = format!("GET /status HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {login}\r\n\r\n");
    let (_, _, found) = fuzz_head(head.as_bytes());
    let user = if user.is_empty() { DEFAULT_USER } else { &user };
    assert_eq!(found, Some((user.to_owned(), password)));
});

/// Writes bytes in base64 with padding, as RFC 4648 does.
fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let mut group = [0; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let bits = u32::from(group[0]) << 16 | u32::from(group[1]) << 8 | u32::from(group[2]);
        for place in 0..4 {
            if place <= chunk.len() {
                text.push(char::from(
                    LETTERS[(bits >> (18 - 6 * place) & 63) as usize],
                ));
            } else {
                text.push('=');
            }
        }
    }
    text
}
