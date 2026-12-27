//! A users file is read without panicking, its errors are short and never repeat a hash of a password, and the patterns
//! of metrics match exactly the names that they stand for.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, check_message, words};
use nova_server::{fuzz_matches_pattern, fuzz_users_file};

/// Stands for the hash of a password, which no error may repeat.
const HASH: &str = "5e884898da28047151d0e56f8dc6292773603d0d6aabbdd62a11ef721d1542d8";

const KNOWN: [&str; 24] = [
    "[users.",
    "anna",
    "ben.c",
    "]\n",
    "rights = [\"read\"]\n",
    "rights = [\"write\", \"admin\"]\n",
    "rights = [\"replicate\"]\n",
    "password_sha256 = [\"5e884898da28047151d0e56f8dc6292773603d0d6aabbdd62a11ef721d1542d8\"]\n",
    "metrics = [",
    "]\n",
    "\"",
    ", ",
    "*",
    "cpu",
    "_",
    ":",
    "max_connections = 3\n",
    "max_waiting_bytes = \"64 MiB\"\n",
    "max_waiting_bytes = 0\n",
    "[other]\n",
    "#",
    "\n",
    "=",
    "'",
];

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    // Any pattern against any name, which needs no file.
    let pattern = String::from_utf8_lossy(input.bytes()).into_owned();
    let name = String::from_utf8_lossy(input.bytes()).into_owned();
    assert_eq!(
        fuzz_matches_pattern(&pattern, &name),
        matches(pattern.as_bytes(), name.as_bytes()),
        "{pattern:?} {name:?}"
    );

    let text = words(&mut input, &KNOWN).concat();
    match fuzz_users_file(&text) {
        Err(error) => {
            check_message(&error);
            assert!(!error.contains(HASH), "{error}");
        }
        Ok(users) => {
            for (_, patterns) in users {
                for pattern in patterns.unwrap_or_default() {
                    assert!(pattern.len() <= 256, "{pattern}");
                    // A `*` can stand for nothing, and for any text.
                    for name in [pattern.replace('*', ""), pattern.replace('*', "a_b:c")] {
                        assert!(fuzz_matches_pattern(&pattern, &name), "{pattern} {name}");
                    }
                }
            }
        }
    }
});

/// Whether a whole text matches a pattern in which `*` stands for any bytes, from the smallest parts of both.
fn matches(pattern: &[u8], text: &[u8]) -> bool {
    // Whether the first `i` bytes of the pattern match the first `j` bytes of the text.
    let mut fits = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    fits[0][0] = true;
    for i in 1..=pattern.len() {
        for j in 0..=text.len() {
            fits[i][j] = if pattern[i - 1] == b'*' {
                fits[i - 1][j] || (j > 0 && fits[i][j - 1])
            } else {
                j > 0 && pattern[i - 1] == text[j - 1] && fits[i - 1][j - 1]
            };
        }
    }
    fits[pattern.len()][text.len()]
}
