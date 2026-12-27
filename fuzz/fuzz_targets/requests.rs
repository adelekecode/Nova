//! A request in a line of Nova's own protocol or in the words of RESP is read without panicking, and a user who may use
//! only some metrics may never send one that a user who may use all of them may not.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, words};
use nova_server::fuzz_requests;

const PATTERNS: [&str; 6] = ["*", "cpu", "cpu*", "*_total", "m*e*m", "a"];

const KNOWN: [&str; 40] = [
    "QUERY",
    "EXPLAIN",
    "MEMORY",
    "WRITE",
    "DELETE",
    "LIST",
    "TOP",
    "SERIES",
    "HELLO",
    "AUTH",
    "REPLICA",
    "OF",
    "PROMOTE",
    "VOTE",
    "REPLICATE",
    "RETENTION",
    "ROLLUP",
    "SET",
    "INFO",
    "PING",
    "ECHO",
    "TS.ADD",
    "TS.MADD",
    "TS.RANGE",
    "TS.MRANGE",
    "TS.MGET",
    "TS.INFO",
    "TS.QUERYINDEX",
    "FILTER",
    "cpu",
    "cpu_total",
    "mem",
    "host=a",
    "{host=\"a\"}",
    "1",
    "1000",
    "-",
    "+",
    "*",
    "AVG",
];

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let mut patterns = Vec::new();
    for _ in 0..input.byte() % 4 {
        let choice = input.byte();
        patterns.push(if choice < 192 {
            PATTERNS[usize::from(choice) % PATTERNS.len()].to_owned()
        } else {
            String::from_utf8_lossy(input.bytes()).into_owned()
        });
    }
    let words = words(&mut input, &KNOWN);
    let line = words.join(" ");
    let arguments: Vec<&[u8]> = words.iter().map(|word| word.as_bytes()).collect();
    let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
    for (narrow, wide) in fuzz_requests(&line, &arguments, &patterns) {
        assert!(!narrow || wide, "{line:?} {patterns:?}");
    }
});
