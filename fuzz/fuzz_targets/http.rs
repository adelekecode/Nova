//! What requests over HTTP contain is accepted or refused without panicking. All points that are accepted can be stored,
//! and mean the same in Nova's own protocol.

#![no_main]

use libfuzzer_sys::fuzz_target;

/// What to put before the input, and after it. Random text almost never is JSON.
const FRAMES: [(&str, &str); 8] = [
    ("", ""),
    ("cpu 1 2\n", ""),
    ("cpu{a=\"", "\"} 1 2"),
    ("[", "]"),
    ("[{\"metric\": \"cpu\", ", "}]"),
    (
        "[{\"metric\": \"cpu\", \"points\": [], \"labels\": {",
        "}}]",
    ),
    ("[{\"metric\": \"cpu\", \"points\": [", "]}]"),
    ("Basic ", ""),
];

fuzz_target!(|text: &str| {
    for (start, end) in FRAMES {
        nova_server::fuzz_http(&format!("{start}{text}{end}"));
    }
});
