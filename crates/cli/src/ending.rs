//! Ending nova-cli with a signal leaves the terminal as it was when nova-cli started.
//!
//! The line editor, the hidden question for a password and live views each change how the terminal works, and put
//! it back when they end. A signal such as from `kill` or from a closed terminal would end the program before that,
//! and leave a terminal that doesn't show what is typed. So nova-cli receives those signals itself, puts the terminal
//! back, and ends with the status that a shell expects of a program that a signal ended: 128 and the signal's number.
//! Ctrl-C isn't one of them: it stops what runs, and nova-cli goes on.

use std::{
    fs::File,
    io::{self, Write},
    process,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
};

use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
use tokio::signal::unix::{SignalKind, signal};

/// Whether a live view shows its own screen now, which has to be left too.
static VIEW_SHOWN: AtomicBool = AtomicBool::new(false);

/// Leaves the screen of a live view, and shows the cursor and wraps long lines again.
pub const LEAVE_VIEW: &str = "\x1b[?7h\x1b[?25h\x1b[?1049l";

/// The signals, with their numbers, which are the same on every system that nova-cli runs on.
const SIGNALS: [(fn() -> SignalKind, i32); 2] =
    [(SignalKind::terminate, 15), (SignalKind::hangup, 1)];

/// Says whether a live view shows its own screen.
pub fn view_shown(shown: bool) {
    VIEW_SHOWN.store(shown, SeqCst);
}

/// From now on, a signal that asks nova-cli to end puts the terminal back first. Call it before anything changes
/// the terminal.
pub fn put_back_on_signals() -> io::Result<()> {
    // The terminal that the program belongs to, which can be used even if input or output go elsewhere.
    let terminal = File::options().read(true).write(true).open("/dev/tty").ok();
    let modes = terminal.as_ref().and_then(|it| tcgetattr(it).ok());
    for (kind, number) in SIGNALS {
        let mut received = signal(kind())?;
        let (terminal, modes) = (
            terminal.as_ref().map(File::try_clone).transpose()?,
            modes.clone(),
        );
        tokio::spawn(async move {
            if received.recv().await.is_some() {
                put_back(terminal.as_ref(), modes.as_ref());
                process::exit(128 + number);
            }
        });
    }
    Ok(())
}

fn put_back(terminal: Option<&File>, modes: Option<&Termios>) {
    if VIEW_SHOWN.load(SeqCst) {
        let mut output = io::stdout().lock();
        let _ = output.write_all(LEAVE_VIEW.as_bytes());
        let _ = output.flush();
    }
    if let (Some(terminal), Some(modes)) = (terminal, modes) {
        let _ = tcsetattr(terminal, OptionalActions::Now, modes);
    }
}
