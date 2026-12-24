//! `EXPLAIN` before a command that removes points, which shows what it would remove.

use nova_types::{Retention, Selector};

use crate::{DeleteCommand, ParseError, RetentionCommand, delete, mistakes::forms, retention};

/// A command to show the effect of, without carrying it out.
#[derive(Clone, Debug, PartialEq)]
pub enum PreviewCommand {
    /// `DELETE`.
    Delete(DeleteCommand),
    /// `RETENTION SET`.
    SetRetention {
        /// Which series the rule would be for.
        selector: Selector,
        /// How long it would keep their points.
        retention: Retention,
    },
    /// `RETENTION REMOVE`.
    RemoveRetention {
        /// The conditions of the rule.
        selector: Selector,
    },
    /// Merging segments, which the server does by itself. There is no command for it.
    Merge,
}

#[cfg(test)]
impl PreviewCommand {
    /// Returns the command that this shows the effect of, if there is one.
    pub(crate) fn command(self) -> Option<crate::Command> {
        use crate::Command;
        Some(match self {
            Self::Delete(command) => Command::Delete(command),
            Self::SetRetention {
                selector,
                retention,
            } => Command::Retention(RetentionCommand::Set {
                selector,
                retention,
            }),
            Self::RemoveRetention { selector } => {
                Command::Retention(RetentionCommand::Remove { selector })
            }
            Self::Merge => return None,
        })
    }
}

/// Parses what follows `EXPLAIN` like the command itself, so that both mean the same.
pub(crate) fn parse(name: &str, arguments: &str) -> Result<PreviewCommand, ParseError> {
    match name.to_ascii_uppercase().as_str() {
        "DELETE" => return delete::parse(arguments).map(PreviewCommand::Delete),
        "RETENTION" => match retention::parse(arguments)? {
            RetentionCommand::List => {}
            RetentionCommand::Set {
                selector,
                retention,
            } => {
                return Ok(PreviewCommand::SetRetention {
                    selector,
                    retention,
                });
            }
            RetentionCommand::Remove { selector } => {
                return Ok(PreviewCommand::RemoveRetention { selector });
            }
        },
        "MERGE" if arguments.trim().is_empty() => return Ok(PreviewCommand::Merge),
        "MERGE" => return Err(ParseError::WrongArity(forms::EXPLAIN_MERGE)),
        _ => {}
    }
    Err(ParseError::UnknownCommand(Some(forms::EXPLAIN_ANY)))
}

#[cfg(test)]
mod tests {
    use super::PreviewCommand;
    use crate::{Command, parse};

    #[test]
    fn means_the_same_as_the_command() {
        for command in [
            "DELETE cpu 1 2",
            "delete MATCHING cpu{a=~\"b c\"} ALL",
            "RETENTION SET cpu 30d",
            "retention remove cpu{!a}",
        ] {
            let Command::Preview(preview) = parse(&format!("EXPLAIN {command}")).unwrap() else {
                panic!("{command}");
            };
            assert_eq!(parse(command).ok(), preview.command(), "{command}");
        }
        let merge = Ok(Command::Preview(PreviewCommand::Merge));
        assert_eq!(parse("explain merge "), merge);
    }

    #[test]
    fn mistakes_are_those_of_the_command() {
        for (command, code) in [
            ("EXPLAIN", "UNKNOWN_COMMAND"),
            ("EXPLAIN RETENTION", "UNKNOWN_COMMAND"),
            ("EXPLAIN ROLLUP REMOVE a", "UNKNOWN_COMMAND"),
            ("EXPLAIN WRITE cpu 1 2", "UNKNOWN_COMMAND"),
            ("EXPLAIN EXPLAIN DELETE cpu ALL", "UNKNOWN_COMMAND"),
            ("MERGE", "UNKNOWN_COMMAND"),
            ("EXPLAIN MERGE cpu", "WRONG_ARITY"),
            ("EXPLAIN DELETE cpu", "WRONG_ARITY"),
            ("EXPLAIN DELETE cpu 1 x", "INVALID_NUMBER"),
            ("EXPLAIN RETENTION SET cpu 0d", "INVALID_RETENTION"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }
}
