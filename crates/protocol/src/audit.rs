//! The `AUDIT` command, which shows who carried out administrative commands.

use std::{fmt::Write, net::IpAddr, num::NonZeroUsize};

use nova_types::{quote, unquote};
use thiserror::Error;

use crate::{
    ParseError,
    mistakes::{InvalidNumber, Number, forms},
    split_words,
};

/// How many words an entry has.
const WIDTH: usize = 7;

/// One command on record, or several equal ones that were refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditEntry {
    /// Counts up from 1 since the server started.
    pub number: u64,
    /// When it arrived, in milliseconds since 1970. For several, when the first did.
    pub timestamp: i64,
    /// Who sent it, if the server knows that.
    pub user: Option<String>,
    /// From where, unless the server did it by itself.
    pub address: Option<IpAddr>,
    /// `OK`, the code of the error, or `UNANSWERED`.
    pub result: String,
    /// How many equal ones this stands for.
    pub count: u64,
    /// The command, without anything that is secret.
    pub command: String,
}

/// Parses `[<count>]`, how many entries to show.
pub(crate) fn parse(arguments: &str) -> Result<Option<NonZeroUsize>, ParseError> {
    match split_words(arguments)?[..] {
        [] => Ok(None),
        [count] => count
            .parse()
            .map(Some)
            .map_err(|_| ParseError::InvalidNumber(InvalidNumber::new(Number::Limit, count))),
        _ => Err(ParseError::WrongArity(forms::AUDIT)),
    }
}

/// Formats the answer to `AUDIT`: `AUDIT <count>`, followed for each entry by its number, time, user, address, result,
/// how many it stands for, and the command. A user or an address that isn't known is `-`.
#[must_use]
pub fn write_audit(entries: &[AuditEntry]) -> String {
    let mut text = format!("AUDIT {}", entries.len());
    for AuditEntry {
        number,
        timestamp,
        user,
        address,
        result,
        count,
        command,
    } in entries
    {
        let user = match user.as_deref() {
            None => "-".into(),
            // Nobody else is shown like this.
            Some("-") => "\"-\"".into(),
            Some(user) => quote(user),
        };
        let address = address.map_or_else(|| "-".to_owned(), |address| address.to_string());
        let command = quote(command);
        write!(
            text,
            " {number} {timestamp} {user} {address} {result} {count} {command}"
        )
        .expect("writing to a string never fails");
    }
    text
}

/// The text is not an answer to `AUDIT`.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("malformed record of commands")]
pub struct MalformedAudit;

/// Parses what [`write_audit`] wrote.
///
/// # Errors
///
/// Returns an error if the text has another form.
pub fn parse_audit(text: &str) -> Result<Vec<AuditEntry>, MalformedAudit> {
    let words = split_words(text).map_err(|_| MalformedAudit)?;
    let ["AUDIT", count, entries @ ..] = &words[..] else {
        return Err(MalformedAudit);
    };
    let (entries, rest) = entries.as_chunks::<WIDTH>();
    if !rest.is_empty() || *count != entries.len().to_string() {
        return Err(MalformedAudit);
    }
    let entries = entries.iter().map(entry);
    entries.collect::<Option<_>>().ok_or(MalformedAudit)
}

fn entry(words: &[&str; WIDTH]) -> Option<AuditEntry> {
    let [number, timestamp, user, address, result, count, command] = words;
    Some(AuditEntry {
        number: number.parse().ok()?,
        timestamp: timestamp.parse().ok()?,
        user: match *user {
            "-" => None,
            user => Some(unquote(user)?),
        },
        address: match *address {
            "-" => None,
            address => Some(address.parse().ok()?),
        },
        result: (*result).to_owned(),
        count: count.parse().ok()?,
        command: unquote(command)?,
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::{AuditEntry, MalformedAudit, parse_audit, write_audit};
    use crate::{Command, parse};

    #[test]
    fn takes_a_count_or_nothing() {
        assert_eq!(parse("AUDIT"), Ok(Command::Audit(None)));
        assert_eq!(parse("audit 5"), Ok(Command::Audit(NonZeroUsize::new(5))));
        for (command, code) in [
            ("AUDIT 0", "INVALID_NUMBER"),
            ("AUDIT -1", "INVALID_NUMBER"),
            ("AUDIT RESET", "INVALID_NUMBER"),
            ("AUDIT 1 2", "WRONG_ARITY"),
        ] {
            assert_eq!(parse(command).unwrap_err().code(), code, "{command}");
        }
    }

    #[test]
    fn answers_read_back_as_they_were() {
        let first = AuditEntry {
            number: 8,
            timestamp: 1_766_540_000_000,
            user: Some("-".to_owned()),
            address: Some("2001:db8::7".parse().unwrap()),
            result: "OK".to_owned(),
            count: 1,
            command: r#"DELETE MATCHING cpu{host="a b",az=~"\"x\\d"} ALL"#.to_owned(),
        };
        let second = AuditEntry {
            number: 7,
            user: None,
            address: None,
            result: "WRONGPASS".to_owned(),
            count: 12,
            command: "LOGIN".to_owned(),
            ..first.clone()
        };
        let entries = [first, second];
        let text = write_audit(&entries);
        assert!(text.starts_with(
            r#"AUDIT 2 8 1766540000000 "-" 2001:db8::7 OK 1 "DELETE MATCHING cpu{host=\"a b\","#
        ));
        assert!(text.ends_with(" 7 1766540000000 - - WRONGPASS 12 LOGIN"));
        assert_eq!(parse_audit(&text).unwrap(), entries);
        assert_eq!(parse_audit("AUDIT 0"), Ok(Vec::new()));
        for text in [
            "",
            "AUDIT",
            "AUDIT 1",
            "AUDIT 2 7 1 - - OK 1 PING",
            "AUDIT 1 7 1 - - OK 1",
            "AUDIT 1 x 1 - - OK 1 PING",
            "AUDIT 1 7 1 - somewhere OK 1 PING",
        ] {
            assert_eq!(parse_audit(text), Err(MalformedAudit), "{text}");
        }
    }
}
