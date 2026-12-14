//! Shows how far a long command is, if somebody is watching.

use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(200);

/// A line on the error output that is replaced while the number grows, and removed at the end.
pub struct Progress {
    last_shown: Instant,
    shown: bool,
    terminal: bool,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            last_shown: Instant::now(),
            shown: false,
            terminal: io::stderr().is_terminal() && io::stdout().is_terminal(),
        }
    }

    pub fn show(&mut self, points: u64) {
        if self.terminal && self.last_shown.elapsed() >= INTERVAL {
            eprint!("\r{points} points");
            self.last_shown = Instant::now();
            self.shown = true;
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.shown {
            eprint!("\r\x1b[K");
        }
    }
}
