//! Changes other than points that the log holds as well, so that replicas get them in the same order: deletions and
//! retention rules. Only an engine with replication writes them.
//!
//! The record is durable in the log before the file that the change is kept in is replaced, and the log decides: if
//! the file can't be stored afterwards, the change is carried out again before anything else is written, and a start
//! after a crash carries out the last command of the last log if the files lack it.

use nova_storage::{Wal, WalFrame};
use nova_types::{Retention, Selector, SeriesKey};
use tracing::info;

use crate::{
    ActiveLog, EngineError, RetentionRule, Shared, WalError, deletions::deletion_of, logs,
    rollups::Rollups,
};

const DELETE_SERIES: u8 = 1;
const DELETE_MATCHING: u8 = 2;
const SET_RETENTION: u8 = 3;
const REMOVE_RETENTION: u8 = 4;

/// A change that isn't a write of points.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    DeleteSeries {
        series: SeriesKey,
        start: i64,
        end: i64,
    },
    DeleteMatching {
        selector: Selector,
        start: i64,
        end: i64,
    },
    SetRetention {
        selector: Selector,
        retention: Retention,
    },
    RemoveRetention {
        selector: Selector,
    },
}

impl Command {
    /// Returns the bytes of the record: what kind of command it is, then its parts. Text comes with its length.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let text = |bytes: &mut Vec<u8>, text: String| {
            let length = u32::try_from(text.len()).unwrap_or(u32::MAX);
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.extend_from_slice(text.as_bytes());
        };
        match self {
            Self::DeleteSeries { series, start, end } => {
                bytes.push(DELETE_SERIES);
                text(&mut bytes, series.to_string());
                bytes.extend_from_slice(&start.to_le_bytes());
                bytes.extend_from_slice(&end.to_le_bytes());
            }
            Self::DeleteMatching {
                selector,
                start,
                end,
            } => {
                bytes.push(DELETE_MATCHING);
                text(&mut bytes, selector.to_string());
                bytes.extend_from_slice(&start.to_le_bytes());
                bytes.extend_from_slice(&end.to_le_bytes());
            }
            Self::SetRetention {
                selector,
                retention,
            } => {
                bytes.push(SET_RETENTION);
                text(&mut bytes, selector.to_string());
                let millis = retention.millis().map_or(0, std::num::NonZeroU64::get);
                bytes.extend_from_slice(&millis.to_le_bytes());
            }
            Self::RemoveRetention { selector } => {
                bytes.push(REMOVE_RETENTION);
                text(&mut bytes, selector.to_string());
            }
        }
        bytes
    }

    /// Reads a record that [`Command::encode`] wrote.
    ///
    /// # Errors
    ///
    /// Returns an error if the record is damaged, or a newer version of Nova wrote a kind that this one doesn't know.
    pub fn decode(bytes: &[u8]) -> Result<Self, EngineError> {
        let mut reader = Reader(bytes);
        let command = match reader.byte()? {
            DELETE_SERIES => Self::DeleteSeries {
                series: reader.parsed()?,
                start: reader.number()?,
                end: reader.number()?,
            },
            DELETE_MATCHING => Self::DeleteMatching {
                selector: reader.parsed()?,
                start: reader.number()?,
                end: reader.number()?,
            },
            SET_RETENTION => Self::SetRetention {
                selector: reader.parsed()?,
                retention: Retention::from_millis(reader.number()?.cast_unsigned()),
            },
            REMOVE_RETENTION => Self::RemoveRetention {
                selector: reader.parsed()?,
            },
            _ => return Err(WalError::UnsupportedRecord.into()),
        };
        if !reader.0.is_empty() {
            return Err(damaged());
        }
        Ok(command)
    }

    /// Returns whether it deletes points, which starts a new log.
    pub const fn deletes(&self) -> bool {
        matches!(
            self,
            Self::DeleteSeries { .. } | Self::DeleteMatching { .. }
        )
    }
}

/// Where the record of a command comes from.
#[derive(Clone, Copy, Debug)]
pub enum Record<'a> {
    /// It is the engine's own change. The log gets a record of it with replication.
    New,
    /// A primary sent it, and the log gets the change exactly as it came, so that both logs have the same changes.
    Given(&'a [u8]),
    /// The log has it already, and it is carried out again.
    Logged,
}

impl Command {
    /// Changes the rules as it says. Returns whether they changed.
    fn change_rules(
        &self,
        rules: &mut Vec<RetentionRule>,
        rollups: &Rollups,
    ) -> Result<bool, EngineError> {
        match self {
            Self::SetRetention {
                selector,
                retention,
            } => {
                if let Some(rule) = rollups.with_output(&selector.metric) {
                    return Err(EngineError::RollupOutput(rule.rollup.name.clone()));
                }
                rules.retain(|rule| rule.selector != *selector);
                rules.push(RetentionRule {
                    selector: selector.clone(),
                    retention: *retention,
                });
                Ok(true)
            }
            Self::RemoveRetention { selector } => {
                let before = rules.len();
                rules.retain(|rule| rule.selector != *selector);
                Ok(rules.len() < before)
            }
            Self::DeleteSeries { .. } | Self::DeleteMatching { .. } => Ok(false),
        }
    }
}

impl Shared {
    /// Carries out a command. Returns whether it changed something, which only rules tell.
    pub fn run(&self, command: &Command, record: Record<'_>) -> Result<bool, EngineError> {
        if command.deletes() {
            self.delete(command, record)?;
            return Ok(true);
        }
        let mut log = self.lock_log();
        self.finish_command(&mut log)?;
        self.carry_out(&mut log, command, record)
    }

    /// Carries out a command while the log is locked.
    fn carry_out(
        &self,
        log: &mut ActiveLog,
        command: &Command,
        record: Record<'_>,
    ) -> Result<bool, EngineError> {
        if command.deletes() {
            let (target, start, end) = deletion_of(command)?;
            self.delete_locked(log, target, (start, end), command, record)?;
            return Ok(true);
        }
        let mut in_log = matches!(record, Record::Logged);
        let result = self.change_rules(|rules, rollups| {
            let is_changed = command.change_rules(rules, rollups)?;
            if is_changed {
                in_log = self.log_command(log, command, record)?;
            }
            Ok(is_changed)
        });
        if result.is_err() && in_log {
            log.unfinished = Some(command.clone());
        }
        result
    }

    /// Writes the record of a command to the log, and makes it durable. Returns whether the log has it now.
    pub fn log_command(
        &self,
        log: &mut ActiveLog,
        command: &Command,
        record: Record<'_>,
    ) -> Result<bool, EngineError> {
        let frame = match record {
            Record::Logged => return Ok(true),
            Record::New if self.replication.get().is_none() => return Ok(false),
            Record::New => WalFrame::with_command(&command.encode())?,
            Record::Given(payload) => WalFrame::from_payload(payload)?,
        };
        self.append(log, std::slice::from_ref(&frame))?;
        // Even in the fast mode: the file of the change is replaced next, and the log has to have it first.
        self.sync_contents(log)?;
        Ok(true)
    }

    /// Carries out a command again whose record is in the log, but whose file couldn't be stored. Nothing else may be
    /// written before that worked.
    pub fn finish_command(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        let Some(command) = log.unfinished.take() else {
            return Ok(());
        };
        info!(
            ?command,
            "carrying out a change again that the log has, but not its file"
        );
        self.carry_out(log, &command, Record::Logged).map(|_| ())
    }

    /// Carries out the last change of the last log if it is a command that the files lack, because the process ended
    /// in between.
    pub fn finish_last_command(&self) -> Result<(), EngineError> {
        let mut log = self.lock_log();
        let Some(payload) = Wal::last_command(logs::path(&self.directory, log.number))? else {
            return Ok(());
        };
        let command = Command::decode(&payload)?;
        // Changing rules again changes nothing if they were stored. A deletion is carried out again only if the list
        // lacks it, because the new log that it starts would leave out the writes that came after it.
        if command.deletes() && !self.lacks_deletion_of(log.number) {
            return Ok(());
        }
        info!(
            ?command,
            "carrying out the last change of the log, which its file lacks"
        );
        self.carry_out(&mut log, &command, Record::Logged)
            .map(|_| ())
    }
}

fn damaged() -> EngineError {
    WalError::Corrupt("a command in the log is damaged").into()
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, length: usize) -> Result<&[u8], EngineError> {
        if self.0.len() < length {
            return Err(damaged());
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, EngineError> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<i64, EngineError> {
        let bytes = self.take(8)?.try_into().map_err(|_| damaged())?;
        Ok(i64::from_le_bytes(bytes))
    }

    fn parsed<T: std::str::FromStr>(&mut self) -> Result<T, EngineError> {
        let length = self.take(4)?.try_into().map_err(|_| damaged())?;
        let length = usize::try_from(u32::from_le_bytes(length)).map_err(|_| damaged())?;
        let text = std::str::from_utf8(self.take(length)?).map_err(|_| damaged())?;
        text.parse().map_err(|_| damaged())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_come_back_as_they_were() {
        let commands = [
            Command::DeleteSeries {
                series: "cpu{host=\"a\"}".parse().unwrap(),
                start: -5,
                end: i64::MAX,
            },
            Command::DeleteMatching {
                selector: "cpu{host=~\"a.*\"}".parse().unwrap(),
                start: 1,
                end: 2,
            },
            Command::SetRetention {
                selector: "cpu".parse().unwrap(),
                retention: Retention::from_millis(60_000),
            },
            Command::SetRetention {
                selector: "cpu".parse().unwrap(),
                retention: Retention::FOREVER,
            },
            Command::RemoveRetention {
                selector: "cpu{host=\"a\"}".parse().unwrap(),
            },
        ];
        for command in commands {
            let bytes = command.encode();
            assert_eq!(Command::decode(&bytes).unwrap(), command);
            assert_eq!(command.deletes(), bytes[0] <= DELETE_MATCHING);
            // Every part counts: nothing may be missing, and nothing may follow.
            for end in 0..bytes.len() {
                assert_eq!(
                    Command::decode(&bytes[..end]).unwrap_err().code(),
                    "CORRUPT"
                );
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert_eq!(Command::decode(&longer).unwrap_err().code(), "CORRUPT");
        }
    }

    #[test]
    fn unknown_or_invalid_commands_are_refused() {
        assert!(matches!(
            Command::decode(&[9]),
            Err(EngineError::Wal(WalError::UnsupportedRecord))
        ));
        let mut bytes = vec![REMOVE_RETENTION];
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        bytes.extend_from_slice(b"{{{");
        assert_eq!(Command::decode(&bytes).unwrap_err().code(), "CORRUPT");
        let mut bytes = vec![REMOVE_RETENTION];
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&[0xFF, 0xFE]);
        assert_eq!(Command::decode(&bytes).unwrap_err().code(), "CORRUPT");
    }
}
