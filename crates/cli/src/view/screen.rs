//! The terminal during a live view. It is left as it was before, however the view ends.

use std::{
    io::{self, IsTerminal, Write},
    time::Duration,
};

use rustix::{
    io::read,
    termios::{
        LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcgetwinsize, tcsetattr,
    },
};
use tokio::{signal::ctrl_c, time::sleep};

use crate::ending::{LEAVE_VIEW, view_shown};

/// A second screen, without a cursor, where long lines are cut off.
const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l";
/// Lets the terminal wait with showing a frame until it is complete.
const BEGIN_FRAME: &str = "\x1b[?2026h\x1b[H";
const END_FRAME: &str = "\x1b[J\x1b[?2026l";

const CTRL_C: u8 = 0x03;
const KEY_INTERVAL: Duration = Duration::from_millis(50);

/// Columns and lines, which are those of old terminals if the output doesn't go to one.
pub fn size() -> (usize, usize) {
    match tcgetwinsize(io::stdout()) {
        Ok(size) if size.ws_col > 0 && size.ws_row > 0 => {
            (usize::from(size.ws_col), usize::from(size.ws_row))
        }
        _ => (80, 24),
    }
}

/// Receives keys without showing them, as long as it exists.
pub struct Keys {
    /// How the terminal was before, if the input comes from one.
    original: Option<Termios>,
}

impl Keys {
    pub fn open() -> io::Result<Self> {
        let input = io::stdin();
        if !input.is_terminal() {
            return Ok(Self { original: None });
        }
        let original = tcgetattr(&input)?;
        let mut modes = original.clone();
        // Ctrl-C arrives as a key, and reading returns at once if none was pressed.
        modes
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
        modes.special_codes[SpecialCodeIndex::VMIN] = 0;
        modes.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&input, OptionalActions::Now, &modes)?;
        Ok(Self {
            original: Some(original),
        })
    }

    /// Waits until the user wants to stop, with Ctrl-C or the key Q.
    pub async fn stopped(&self) {
        let pressed = async {
            while !self.was_pressed() {
                sleep(KEY_INTERVAL).await;
            }
        };
        // The signal still comes from elsewhere, or if the input isn't a terminal.
        tokio::select! {
            () = pressed => {}
            _ = ctrl_c() => {}
        }
    }

    fn was_pressed(&self) -> bool {
        let mut keys = [0; 64];
        match self.original {
            Some(_) => read(io::stdin(), &mut keys).is_ok_and(|count| {
                let mut keys = keys[..count].iter();
                keys.any(|key| matches!(*key, CTRL_C | b'q' | b'Q'))
            }),
            None => false,
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        if let Some(original) = &self.original {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, original);
        }
    }
}

/// Shows one frame after the other, instead of what was on the terminal before.
pub struct Screen;

impl Screen {
    pub fn open() -> io::Result<Self> {
        let screen = Self;
        view_shown(true);
        show(ENTER)?;
        Ok(screen)
    }

    /// Replaces the frame before. Lines for which there is no room are left out.
    #[expect(clippy::unused_self, reason = "there must be a screen")]
    pub fn draw(&self, lines: &[String]) -> io::Result<()> {
        let (_, height) = size();
        // The rest of each line is cleared.
        let lines = lines[..lines.len().min(height)].join("\x1b[K\r\n");
        show(&format!("{BEGIN_FRAME}{lines}\x1b[K{END_FRAME}"))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = show(LEAVE_VIEW);
        view_shown(false);
    }
}

fn show(text: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    output.write_all(text.as_bytes())?;
    output.flush()
}
