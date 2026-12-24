//! The `BACKUP` command and its answers.

use std::fmt::Write as _;

use thiserror::Error;

use crate::{ParseError, mistakes::forms, next_word, split_words, words};

/// A parsed `BACKUP` command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackupCommand {
    /// Make a backup, and answer once it is complete. That can take hours.
    Start {
        /// How to call it. The server decides which names are possible, and uses the time if there is none.
        name: Option<String>,
    },
    /// Show whether a backup is being made, how the last one ended, and which is the newest.
    Status,
}

/// Parses everything after the command's name: `START [<name>] | STATUS`.
pub(crate) fn parse(arguments: &str) -> Result<BackupCommand, ParseError> {
    let (action, arguments) =
        next_word(arguments)?.ok_or(ParseError::UnknownCommand(Some(forms::BACKUP)))?;
    if action.eq_ignore_ascii_case("START") {
        match split_words(arguments)?[..] {
            [] => Ok(BackupCommand::Start { name: None }),
            [name] => Ok(BackupCommand::Start {
                name: Some(name.to_owned()),
            }),
            _ => Err(ParseError::WrongArity(forms::BACKUP_START)),
        }
    } else if action.eq_ignore_ascii_case("STATUS") {
        words(arguments, forms::BACKUP_STATUS).map(|[]| BackupCommand::Status)
    } else {
        Err(ParseError::UnknownCommand(Some(forms::BACKUP)))
    }
}

/// A complete backup: the answer to [`BackupCommand::Start`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompleteBackup {
    /// Its name, which has no whitespace.
    pub name: String,
    /// Number of points.
    pub points: u64,
    /// The size of all files.
    pub bytes: u64,
    /// How many blocks are damaged, because they were already in the database.
    pub damaged_blocks: u64,
    /// How many segments of the database are so damaged that their points can't be read anymore once the server stops.
    /// The backup has their indexes from memory.
    pub unusable_segments: u64,
    /// How many segments the backup lacks, because they couldn't be read. Notes in it say what they had, and older
    /// backups may have them. Servers before this field send nothing, which reads as 0.
    pub left_out_segments: u64,
}

/// The text is not the answer to a backup.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed answer to BACKUP START")]
pub struct MalformedBackup;

/// Formats as `BACKUP <name> <points> <bytes> <damaged blocks> <unusable segments>`.
#[must_use]
pub fn write_backup(backup: &CompleteBackup) -> String {
    let CompleteBackup {
        name,
        points,
        bytes,
        damaged_blocks,
        unusable_segments,
        left_out_segments,
    } = backup;
    format!(
        "BACKUP {name} {points} {bytes} {damaged_blocks} {unusable_segments} {left_out_segments}"
    )
}

/// Parses what [`write_backup`] wrote. Later versions may add words at the end, which are ignored.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_backup(text: &str) -> Result<CompleteBackup, MalformedBackup> {
    let words: Vec<_> = text.split_ascii_whitespace().collect();
    let [
        "BACKUP",
        name,
        points,
        bytes,
        damaged_blocks,
        unusable_segments,
        ref later @ ..,
    ] = words[..]
    else {
        return Err(MalformedBackup);
    };
    let number = |word: &str| word.parse().map_err(|_| MalformedBackup);
    Ok(CompleteBackup {
        name: name.to_owned(),
        points: number(points)?,
        bytes: number(bytes)?,
        damaged_blocks: number(damaged_blocks)?,
        unusable_segments: number(unusable_segments)?,
        left_out_segments: later.first().map_or(Ok(0), |word| number(word))?,
    })
}

/// Formats the answer to [`BackupCommand::Status`]: `BACKUPS`, followed by `<name>=<value>` for each field.
///
/// `message` is why the last backup failed. It comes last, because it is the only one with whitespace.
#[must_use]
pub fn write_backup_status(fields: &[(&str, String)], message: Option<&str>) -> String {
    let mut text = "BACKUPS".to_owned();
    for (name, value) in fields {
        write!(text, " {name}={value}").expect("writing to a string never fails");
    }
    if let Some(message) = message {
        text.push_str(MESSAGE);
        text.push_str(message);
    }
    text
}

const MESSAGE: &str = " message=";

/// Parses what [`write_backup_status`] wrote. Returns `None` if the text has another form.
#[must_use]
pub fn parse_backup_status(text: &str) -> Option<Vec<(&str, &str)>> {
    let fields = text.strip_prefix("BACKUPS")?;
    if !fields.is_empty() && !fields.starts_with(' ') {
        return None;
    }
    let (fields, message) = match fields.split_once(MESSAGE) {
        Some((fields, message)) => (fields, Some(("message", message))),
        None => (fields, None),
    };
    fields
        .split_ascii_whitespace()
        .map(|field| field.split_once('='))
        .chain(message.map(Some))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        BackupCommand, CompleteBackup, parse_backup, parse_backup_status, write_backup,
        write_backup_status,
    };
    use crate::{Command, parse};

    #[test]
    fn a_name_can_be_left_out() {
        let start = |name: Option<&str>| {
            let name = name.map(str::to_owned);
            Ok(Command::Backup(BackupCommand::Start { name }))
        };
        assert_eq!(parse("backup start"), start(None));
        assert_eq!(parse("BACKUP START nightly-1"), start(Some("nightly-1")));
        // Whether a name is possible isn't decided here.
        assert_eq!(parse("BACKUP START ../a"), start(Some("../a")));
        assert_eq!(
            parse("BACKUP Status"),
            Ok(Command::Backup(BackupCommand::Status))
        );
        for (command, code) in [
            ("BACKUP", "UNKNOWN_COMMAND"),
            ("BACKUP nightly", "UNKNOWN_COMMAND"),
            ("BACKUP START a b", "WRONG_ARITY"),
            ("BACKUP STATUS a", "WRONG_ARITY"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn answers_can_be_read() {
        let backup = CompleteBackup {
            name: "2026-12-14T021500Z".to_owned(),
            points: 12,
            bytes: 345,
            damaged_blocks: 6,
            unusable_segments: 1,
            left_out_segments: 2,
        };
        let text = write_backup(&backup);
        assert_eq!(text, "BACKUP 2026-12-14T021500Z 12 345 6 1 2");
        assert_eq!(parse_backup(&text), Ok(backup.clone()));
        assert_eq!(parse_backup(&format!("{text} 7")), Ok(backup.clone()));
        // A server before the last field.
        let older = CompleteBackup {
            left_out_segments: 0,
            ..backup
        };
        assert_eq!(
            parse_backup("BACKUP 2026-12-14T021500Z 12 345 6 1"),
            Ok(older)
        );
        for text in [
            "",
            "BACKUP",
            "BACKUP a 1 2 3",
            "BACKUP a 1 2 x 0",
            "BACKUP a 1 2 3 0 x",
            "BACKUPS a 1 2 3 4",
        ] {
            assert!(parse_backup(text).is_err(), "{text}");
        }

        let fields = [("running", "none".to_owned()), ("last", "a".to_owned())];
        let text = write_backup_status(&fields, Some("the disk = full  now"));
        assert_eq!(
            text,
            "BACKUPS running=none last=a message=the disk = full  now"
        );
        let expected = [
            ("running", "none"),
            ("last", "a"),
            ("message", "the disk = full  now"),
        ];
        assert_eq!(parse_backup_status(&text).unwrap(), expected);
        let text = write_backup_status(&fields, None);
        assert_eq!(parse_backup_status(&text).unwrap(), expected[..2]);
        for text in ["BACKUP a", "BACKUPSa=1", "BACKUPS a"] {
            assert_eq!(parse_backup_status(text), None, "{text}");
        }
    }
}
