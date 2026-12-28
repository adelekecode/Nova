//! What a log says besides its points.
//!
//! A start needs it for replication, and to finish a command that the end of the process interrupted. It is noted while
//! the log is replayed, so that a log without damage is read only once.

use std::{collections::HashMap, path::Path};

use nova_storage::{Change, Intact, LogPosition, LogReport, WalError, read_changes};

use crate::{commands::Command, last_change::Place, logs::LiveLog, rollups::FinishedRound};

/// What the logs say that a start has replayed, by their numbers. One that was damaged, or that an earlier version wrote,
/// is missing, and has to be read again.
pub type Logged = HashMap<u64, LogNotes>;

#[cfg(test)]
thread_local! {
    /// How many logs this thread has read again.
    pub static READ_AGAIN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default)]
pub struct LogNotes {
    /// Where the log begins in the stream of replication.
    pub position: Option<LogPosition>,
    pub changes: u64,
    pub last_change: Option<Place>,
    /// The records of finished rounds, each with how many changes of the log come before it.
    pub rounds: Vec<(FinishedRound, u64)>,
    /// The command that the log ends with, after the deletions that directly precede it if it is one too. Empty if the
    /// log ends with a write.
    pub last_commands: Vec<Vec<u8>>,
}

impl LogNotes {
    /// Notes what [`read_for_start`](nova_storage::read_for_start) passes on, except for the points.
    pub fn add(&mut self, intact: &Intact<'_>) {
        match intact {
            Intact::Position(position) => self.position = Some(*position),
            Intact::Write(write) => self.add_change(write.offset, None),
            Intact::Command { offset, command } => self.add_change(*offset, Some(command)),
        }
    }

    fn add_change(&mut self, offset: u64, command: Option<&[u8]>) {
        if let Some(command) = command {
            if Command::is_round(command)
                && let Ok(Command::FinishRound(round)) = Command::decode(command)
            {
                self.rounds.push((round, self.changes));
            }
            let last = self.last_commands.last();
            if last.is_some_and(|last| !Command::are_joined(last, command)) {
                self.last_commands.clear();
            }
            self.last_commands.push(command.to_vec());
        } else {
            self.last_commands.clear();
        }
        self.changes += 1;
        self.last_change = Some(Place { offset, changes: 1 });
    }

    /// Adds this to what is known about the logs, once all of a log was read and nothing was wrong with it.
    pub fn keep(self, log: &LiveLog, report: &LogReport, logged: &mut Logged) {
        // Logs of earlier versions have nothing but points.
        if report.is_salted {
            #[cfg(test)]
            self.check(&log.path);
            logged.insert(log.number, self);
        }
    }

    /// Reads a log again for this. If a part of it can't be read, this has what comes before that, and the error.
    pub fn read(path: &Path) -> (Self, Result<(), WalError>) {
        #[cfg(test)]
        READ_AGAIN.with(|count| count.set(count.get() + 1));
        let mut notes = Self::default();
        // Where the change begins, or marks before it.
        let mut offset = 0;
        let read = read_changes(path, 0, u64::MAX, |after, change| {
            match change {
                Change::Position(position) => notes.position = Some(position),
                Change::Write(_) => notes.add_change(offset, change.command()),
            }
            offset = after;
            true
        });
        (notes, read.map(drop))
    }

    /// Fails if this isn't what reading the log again finds.
    #[cfg(test)]
    fn check(&self, path: &Path) {
        let before = READ_AGAIN.get();
        let (read, result) = Self::read(path);
        READ_AGAIN.set(before);
        result.unwrap();
        assert_eq!(self.position, read.position);
        assert_eq!(self.changes, read.changes);
        assert_eq!(self.rounds, read.rounds);
        assert_eq!(self.last_commands, read.last_commands);
        let last = nova_storage::Wal::last_commands(path, Command::are_joined).unwrap();
        assert_eq!(self.last_commands, last);
        let mut last_changes = 0;
        if let Some(last) = self.last_change {
            read_changes(path, last.offset, u64::MAX, |_, _| {
                last_changes += 1;
                true
            })
            .unwrap();
        }
        assert_eq!(last_changes, self.changes.min(1));
    }
}
