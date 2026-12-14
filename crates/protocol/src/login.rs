//! Logging in, which is the same in Nova's own protocol and in that of Redis.

use std::fmt;

use crate::{ParseError, mistakes::forms, next_word};

/// Who a client is if it only gives a password.
pub const DEFAULT_USER: &str = "default";

/// A user and their password.
///
/// Neither is ever shown, because people type passwords in place of names by mistake.
#[derive(Clone, Eq, PartialEq)]
pub struct Login {
    /// The name of the user.
    pub user: String,
    /// Their password.
    pub password: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Login([hidden])")
    }
}

impl Login {
    /// Parses what follows `AUTH`, which is `[<user>] <password>`.
    ///
    /// # Errors
    ///
    /// Returns an error unless there are one or two words.
    pub fn parse<'a>(words: impl IntoIterator<Item = &'a str>) -> Result<Self, ParseError> {
        let mut words = words.into_iter();
        let (user, password) = match (words.next(), words.next(), words.next()) {
            (Some(password), None, _) => (DEFAULT_USER, password),
            (Some(user), Some(password), None) => (user, password),
            _ => return Err(ParseError::WrongArity(forms::AUTH)),
        };
        Ok(Self {
            user: user.to_owned(),
            password: password.to_owned(),
        })
    }
}

/// Parses a line of Nova's own protocol if its command is `AUTH`, and returns `None` for any other.
///
/// This isn't a [`Command`](crate::Command), because it concerns the connection and not the database.
#[must_use]
pub fn parse_auth(line: &str) -> Option<Result<Login, ParseError>> {
    // A name that can't be read isn't `AUTH`.
    let (name, words) = next_word(line).ok()??;
    name.eq_ignore_ascii_case("AUTH")
        .then(|| Login::parse(words.split_whitespace()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_logins() {
        let parse = |line| {
            parse_auth(line).map(|login| login.map(|Login { user, password }| (user, password)))
        };
        let login = |user: &str, password: &str| Some(Ok((user.to_owned(), password.to_owned())));
        assert_eq!(parse("AUTH secret"), login("default", "secret"));
        assert_eq!(parse(" auth ann  s{e\"cr=et "), login("ann", "s{e\"cr=et"));
        for line in ["AUTH", "AUTH ", "AUTH a b c"] {
            assert_eq!(
                parse(line),
                Some(Err(ParseError::WrongArity(forms::AUTH))),
                "{line}"
            );
        }
        for line in ["", "PING", "AUTHOR x", "AUTH{ x", "\"AUTH\" x"] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn never_shows_a_login() {
        let login = parse_auth("AUTH name-or-secret secret").unwrap().unwrap();
        assert!(!format!("{login:?} {login:#?}").contains("secret"));
    }
}
