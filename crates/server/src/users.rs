//! Who may connect to a server, and what each of them may do.

use std::{
    collections::BTreeMap,
    fmt::{self, Write as _},
    io::Read as _,
    path::Path,
};

use anyhow::{Context, anyhow, bail, ensure};
use nova_protocol::{
    Command, DEFAULT_USER, Login, RetentionCommand, RollupCommand, timeseries::TimeSeriesCommand,
};
use sha2::{Digest as _, Sha256};
use toml::{
    Spanned,
    de::{DeTable, DeValue},
};

use crate::{commands::Refusal, password::Password, redis::Request};

const MAX_USERS: usize = 1000;
const MAX_NAME_BYTES: usize = 64;
/// So that clients can change to a new password one after the other.
const MAX_PASSWORDS: usize = 2;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// What a command needs. Each stands alone, so whoever may write can't read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum Right {
    /// Read points, and the names and limits of series.
    Read,
    /// Write points, and create series.
    Write,
    /// Delete points, and change how long they are kept.
    Admin,
    /// Follow this server as a replica, or vote, which reads everything and can move the role of the primary.
    Replicate,
}

impl Right {
    const ALL: [Self; 4] = [Self::Read, Self::Write, Self::Admin, Self::Replicate];

    const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
            Self::Replicate => "replicate",
        }
    }
}

impl fmt::Display for Right {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// What a user may do.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rights([bool; Right::ALL.len()]);

impl Rights {
    pub const ALL: Self = Self([true; Right::ALL.len()]);

    pub const fn has(self, right: Right) -> bool {
        self.0[right as usize]
    }
}

impl FromIterator<Right> for Rights {
    fn from_iter<I: IntoIterator<Item = Right>>(rights: I) -> Self {
        let mut all = Self::default();
        for right in rights {
            all.0[right as usize] = true;
        }
        all
    }
}

/// Returns what a request needs, or nothing if everyone who is logged in can send it.
///
/// Every command is named here, so that nobody can add one without deciding this.
pub const fn right_for(request: &Request) -> Option<Right> {
    match request {
        Request::Login(_) | Request::Connection(_) | Request::Hello => None,
        Request::Replicate(..) | Request::Vote(..) => Some(Right::Replicate),
        // It shows the ID of the stream, and a promotion changes which server takes writes.
        Request::Replica(_) => Some(Right::Admin),
        Request::Info => Some(Right::Read),
        Request::Nova(command) => match command {
            Command::Ping => None,
            Command::Range { .. }
            | Command::Query(_)
            | Command::Explain(_)
            | Command::List(_)
            | Command::Top(_)
            | Command::Memory(_)
            | Command::Info
            | Command::Retention(RetentionCommand::List)
            | Command::Rollup(RollupCommand::List) => Some(Right::Read),
            Command::Write { .. } | Command::Batch { .. } => Some(Right::Write),
            // Keeping points for a millisecond deletes them too.
            Command::Retention(RetentionCommand::Set { .. } | RetentionCommand::Remove { .. })
            | Command::Delete(_)
            // Only those who may carry out a command need to know what it would do.
            | Command::Preview(_)
            // It shows which users there are, and from where they connect.
            | Command::Audit(_)
            // A backup has all data, and fills a disk.
            | Command::Backup(_)
            // Rollups keep points until their values are calculated, and removing one ends its values.
            | Command::Rollup(RollupCommand::Set { .. } | RollupCommand::Remove { .. }) => {
                Some(Right::Admin)
            }
        },
        Request::TimeSeries(command) => match command {
            TimeSeriesCommand::Get(..)
            | TimeSeriesCommand::GetMany(..)
            | TimeSeriesCommand::Info(_)
            | TimeSeriesCommand::Range(..)
            | TimeSeriesCommand::RangeMany(..) => Some(Right::Read),
            // They can say how long a new series is kept, but change nothing about one that exists.
            TimeSeriesCommand::Create { .. }
            | TimeSeriesCommand::Add { .. }
            | TimeSeriesCommand::AddMany(_) => Some(Right::Write),
            // As for `ROLLUP SET`: a rule keeps points until its values are calculated.
            TimeSeriesCommand::CreateRule(_) | TimeSeriesCommand::DeleteRule { .. } => {
                Some(Right::Admin)
            }
        },
    }
}

/// Returns whether a request changes data, which a replica refuses.
pub const fn changes_data(request: &Request) -> bool {
    match request {
        Request::Nova(Command::Backup(_) | Command::Preview(_) | Command::Audit(_))
        | Request::Login(_)
        | Request::Hello
        | Request::Connection(_)
        | Request::Info
        | Request::Replicate(..)
        | Request::Vote(..)
        // A replica has to accept it, to become the primary.
        | Request::Replica(_) => false,
        Request::Nova(_) | Request::TimeSeries(_) => {
            matches!(right_for(request), Some(Right::Write | Right::Admin))
        }
    }
}

/// Refuses a request from a user without a right.
pub fn right_needed(right: Right) -> Refusal {
    let message = format_args!("this needs the right `{right}`, which your user doesn't have");
    Refusal::new("NOPERM", message)
}

/// The hash of a password, as the file with the users has it.
pub type PasswordHash = [u8; 32];

/// Returns the hash of a password. A fast one is enough, because nobody can guess 256 random bits.
pub fn hash(password: &str) -> PasswordHash {
    Sha256::digest(password).into()
}

/// Everyone who may connect. If there is nobody, no login is needed.
#[derive(Clone, Debug, Default)]
pub struct Users(BTreeMap<String, User>);

/// Which users are others than before. Only their names, since nothing else about them may be shown.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserChanges {
    pub added: Vec<String>,
    /// Those with other rights or passwords.
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

impl UserChanges {
    pub const fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

#[derive(Clone, PartialEq)]
struct User {
    rights: Rights,
    passwords: Vec<PasswordHash>,
    limits: UserLimits,
}

/// What a user may hold at once. Nothing is limited unless it is set. Nova never limits how many requests or points a
/// user sends per second, only memory and connections.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UserLimits {
    /// How many connections may be logged in as the user at the same time.
    pub max_connections: Option<usize>,
    /// How many bytes of answers may wait for the user's clients together, counted as for `max_waiting_bytes` of the
    /// server.
    pub max_waiting_bytes: Option<usize>,
}

impl fmt::Debug for User {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("User")
            .field("rights", &self.rights)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Users {
    /// Returns the user `default`, who has this password and may do everything, or nobody if there is no password.
    #[must_use]
    pub fn new(password: Option<&Password>) -> Self {
        let user = password.map(|password| {
            let user = User {
                rights: Rights::ALL,
                passwords: vec![hash(password.reveal())],
                limits: UserLimits::default(),
            };
            (DEFAULT_USER.to_owned(), user)
        });
        Self(user.into_iter().collect())
    }

    /// Adds the users in a file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be used, also if there is nobody in it. It says in which line the mistake
    /// is, and doesn't repeat what is there, because it could be a password.
    pub fn with_file(mut self, path: &Path) -> anyhow::Result<Self> {
        let mut read = || {
            let mut text = String::new();
            let file = std::fs::File::open(path)?;
            file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
            ensure!(
                text.len() as u64 <= MAX_FILE_BYTES,
                "it has more than {MAX_FILE_BYTES} bytes"
            );
            self.add(&text)
        };
        read().with_context(|| format!("users_file can't be used: {}", path.display()))?;
        Ok(self)
    }

    fn add(&mut self, text: &str) -> anyhow::Result<()> {
        let line = |at: usize| text[..at.min(text.len())].matches('\n').count() + 1;
        let document = DeTable::parse(text).map_err(|error| {
            let line = line(error.span().map_or(0, |span| span.start));
            anyhow!("line {line} is not valid TOML")
        })?;
        let before = self.0.len();
        for (name, value) in document.get_ref() {
            let line_of_name = line(name.span().start);
            let users = value.get_ref().as_table();
            let Some(users) = users.filter(|_| name.get_ref() == "users") else {
                bail!(
                    "line {line_of_name} has something else than users. Each begins with [users.<name>]"
                );
            };
            for (name, user) in users {
                let line_of_name = line(name.span().start);
                let name = name.get_ref();
                check_name(name).with_context(|| format!("line {line_of_name}"))?;
                let user = read_user(user, line)
                    .with_context(|| format!("the user in line {line_of_name}"))?;
                ensure!(
                    self.0.insert(name.to_string(), user).is_none(),
                    "the user in line {line_of_name} has the password from password_file or NOVA_PASSWORD already. \
                     Remove one of them"
                );
            }
        }
        let added = self.0.len() - before;
        ensure!(added > 0, "there is no user in it");
        ensure!(
            added <= MAX_USERS,
            "it has {added} users, and {MAX_USERS} are allowed"
        );
        Ok(())
    }

    /// Returns whether nobody needs to log in.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns how many there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Compares these with those that come after them.
    pub(crate) fn changes(&self, later: &Self) -> UserChanges {
        let only = |of: &Self, without: &Self| -> Vec<String> {
            let names = of.0.keys();
            names
                .filter(|name| !without.0.contains_key(*name))
                .cloned()
                .collect()
        };
        let changed = self.0.iter().filter(|(name, user)| {
            let later = later.0.get(*name);
            later.is_some_and(|later| later != *user)
        });
        UserChanges {
            added: only(later, self),
            changed: changed.map(|(name, _)| name.clone()).collect(),
            removed: only(self, later),
        }
    }

    /// Returns each user with the limits that it has.
    pub fn limits(&self) -> impl Iterator<Item = (&str, UserLimits)> {
        self.0
            .iter()
            .map(|(name, user)| (name.as_str(), user.limits))
    }

    /// Returns each password with its user, and what that one may do.
    pub fn passwords(&self) -> impl Iterator<Item = (&str, &PasswordHash, Rights)> {
        self.0.iter().flat_map(|(name, user)| {
            let passwords = user.passwords.iter();
            passwords.map(|password| (name.as_str(), password, user.rights))
        })
    }
}

/// Returns what has to be in the file for a user with this password.
///
/// # Errors
///
/// Returns an error if a user can't have this name.
pub fn describe_user(name: &str, rights: &[Right], password: &Password) -> anyhow::Result<String> {
    check_name(name)?;
    // In TOML, a name with dots would be several.
    let key = if name.contains('.') {
        format!("\"{name}\"")
    } else {
        name.to_owned()
    };
    let rights: Vec<_> = Right::ALL
        .iter()
        .filter(|right| rights.contains(right))
        .map(|right| format!("\"{right}\""))
        .collect();
    let mut hex = String::new();
    for byte in hash(password.reveal()) {
        write!(hex, "{byte:02x}").expect("writing to a string never fails");
    }
    Ok(format!(
        "[users.{key}]\nrights = [{}]\npassword_sha256 = [\"{hex}\"]\n",
        rights.join(", ")
    ))
}

fn check_name(name: &str) -> anyhow::Result<()> {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
    ensure!(
        (1..=MAX_NAME_BYTES).contains(&name.len()) && name.bytes().all(is_allowed),
        "the name of a user has 1 to {MAX_NAME_BYTES} letters, digits, `_`, `-`, or `.`"
    );
    // So that every name can be used wherever one is sent.
    ensure!(
        Login::parse([name, "x"]).is_ok(),
        "the name of a user can't be sent in AUTH"
    );
    Ok(())
}

fn read_user(user: &Spanned<DeValue<'_>>, line: impl Fn(usize) -> usize) -> anyhow::Result<User> {
    const FORM: &str = "needs `rights` and `password_sha256`, which `nova-server password --user <name> --rights \
                        <rights>` prints";
    let Some(fields) = user.get_ref().as_table() else {
        bail!(FORM);
    };
    let mut rights = None;
    let mut passwords = None;
    let mut limits = UserLimits::default();
    for (name, value) in fields {
        let line = line(name.span().start);
        match &**name.get_ref() {
            "rights" => {
                let error = "must be a list of \"read\", \"write\", and \"admin\"";
                let read = |text: &str| Right::ALL.into_iter().find(|right| right.name() == text);
                let found: Vec<_> = list(value, read)
                    .with_context(|| format!("`rights` in line {line} {error}"))?;
                ensure!(!found.is_empty(), "`rights` in line {line} {error}");
                rights = Some(found.into_iter().collect());
            }
            "password_sha256" => {
                let error = "must be a list of one or two hashes with 64 hexadecimal digits each, and not the \
                             password itself";
                let found = list(value, read_hash)
                    .filter(|found| (1..=MAX_PASSWORDS).contains(&found.len()))
                    .with_context(|| format!("`password_sha256` in line {line} {error}"))?;
                passwords = Some(found);
            }
            "max_connections" => {
                let found = count(value).filter(|&count| count > 0);
                let error = "must be a whole number of at least 1";
                limits.max_connections = Some(
                    found.with_context(|| format!("`max_connections` in line {line} {error}"))?,
                );
            }
            "max_waiting_bytes" => {
                let found = count(value)
                    .or_else(|| size(value))
                    .filter(|&bytes| bytes > 0);
                let error = "must be a number of bytes of at least 1, also as a text with a unit, such as \"64 MiB\"";
                limits.max_waiting_bytes = Some(
                    found.with_context(|| format!("`max_waiting_bytes` in line {line} {error}"))?,
                );
            }
            _ => bail!(
                "line {line} has another name than `rights`, `password_sha256`, `max_connections`, and \
                 `max_waiting_bytes`"
            ),
        }
    }
    match (rights, passwords) {
        (Some(rights), Some(passwords)) => Ok(User {
            rights,
            passwords,
            limits,
        }),
        _ => bail!(FORM),
    }
}

/// Reads a whole number that isn't negative.
fn count(value: &Spanned<DeValue<'_>>) -> Option<usize> {
    let integer = value.get_ref().as_integer()?;
    let count = u64::from_str_radix(integer.as_str(), integer.radix()).ok()?;
    usize::try_from(count).ok()
}

/// Reads a number of bytes with a unit, such as `64 MiB`.
fn size(value: &Spanned<DeValue<'_>>) -> Option<usize> {
    let text = value.get_ref().as_str()?;
    crate::config::without_unit(text)?.parse().ok()
}

/// Reads a list of texts. Returns `None` if it is something else, or if one of them can't be read.
fn list<T>(value: &Spanned<DeValue<'_>>, read: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
    let values = value.get_ref().as_array()?;
    let texts = values.iter().map(|value| value.get_ref().as_str());
    texts.map(|text| read(text?)).collect()
}

fn read_hash(text: &str) -> Option<PasswordHash> {
    let mut hash = [0; 32];
    if text.len() != 2 * hash.len() || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    for (byte, digits) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
        let digits = std::str::from_utf8(digits).ok()?;
        *byte = u8::from_str_radix(digits, 16).ok()?;
    }
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";

    fn read(text: &str) -> Result<Users, String> {
        let mut users = Users::default();
        users.add(text).map_err(|error| format!("{error:#}"))?;
        Ok(users)
    }

    #[test]
    fn reads_what_it_describes() {
        let password = Password::generate().unwrap();
        let rights = [Right::Admin, Right::Read];
        let mut text = String::new();
        for name in ["grafana", "a.b-c_D", "default", "7"] {
            text += &describe_user(name, &rights, &password).unwrap();
        }
        assert!(text.contains("[users.\"a.b-c_D\"]\nrights = [\"read\", \"admin\"]\n"));
        assert!(!text.contains(password.reveal()));
        let users = read(&text).unwrap();
        let names: Vec<_> = users.passwords().map(|(name, ..)| name).collect();
        assert_eq!(names, ["7", "a.b-c_D", "default", "grafana"]);
        for (_, found, rights) in users.passwords() {
            assert_eq!(*found, hash(password.reveal()));
            assert!(
                rights.has(Right::Read) && rights.has(Right::Admin) && !rights.has(Right::Write)
            );
        }
        for name in ["", "a b", "ä", "a\"", &"x".repeat(MAX_NAME_BYTES + 1)] {
            assert!(describe_user(name, &rights, &password).is_err(), "{name}");
        }
    }

    /// The same hash as other programs calculate.
    #[test]
    fn a_user_can_have_two_passwords() {
        let other = "0".repeat(64);
        let text = format!(
            "[users.a]\npassword_sha256 = [\"{}\", \"{other}\"]\nrights = [\"write\"]",
            HASH.to_uppercase()
        );
        let users = read(&text).unwrap();
        let hashes: Vec<_> = users.passwords().map(|(_, hash, _)| *hash).collect();
        assert_eq!(hashes, [hash("hello world"), [0; 32]]);
        assert!(!format!("{users:?}").contains("185, 77"));
    }

    #[test]
    fn mistakes_name_the_line_and_nothing_from_it() {
        let hashes = format!("password_sha256 = [\"{HASH}\"]");
        let rights = "rights = [\"read\"]";
        for (text, expected) in [
            (String::new(), "there is no user in it"),
            ("[users]".to_owned(), "there is no user in it"),
            ("\n\n= hunter2".to_owned(), "line 3 is not valid TOML"),
            (
                "\nusers = \"hunter2\"".to_owned(),
                "line 2 has something else",
            ),
            (
                format!("[hunter2]\n{rights}\n{hashes}"),
                "line 1 has something else",
            ),
            (
                "[users.a]\n".to_owned(),
                "the user in line 1: needs `rights`",
            ),
            (
                "\n[users]\na = \"hunter2\"".to_owned(),
                "the user in line 3: needs `rights`",
            ),
            (format!("[users.a]\n{rights}"), "needs `rights`"),
            (format!("[users.a]\n{hashes}"), "needs `rights`"),
            (
                format!("[users.\"hunter2 \"]\n{rights}\n{hashes}"),
                "line 1: the name of a user",
            ),
            (
                format!("[users.a]\nrights = [\"hunter2\"]\n{hashes}"),
                "`rights` in line 2 must be",
            ),
            (
                format!("[users.a]\nrights = []\n{hashes}"),
                "`rights` in line 2 must be",
            ),
            (
                format!("[users.a]\nrights = \"read\"\n{hashes}"),
                "`rights` in line 2 must be",
            ),
            (
                format!("[users.a]\n{rights}\npassword_sha256 = [\"hunter2\"]"),
                "line 3 must be a list of one or two",
            ),
            (
                format!("[users.a]\n{rights}\npassword_sha256 = []"),
                "line 3 must be a list of one or two",
            ),
            (
                format!(
                    "[users.a]\n{rights}\npassword_sha256 = [\"{HASH}\", \"{HASH}\", \"{HASH}\"]"
                ),
                "line 3 must be",
            ),
            (
                format!(
                    "[users.a]\n{rights}\npassword_sha256 = [\"+{}\"]",
                    &HASH[1..]
                ),
                "line 3 must be",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nhunter2 = 1"),
                "line 4 has another name",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\n[users.a]\n{rights}"),
                "is not valid TOML",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nmax_connections = 0"),
                "`max_connections` in line 4 must be a whole number of at least 1",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nmax_connections = \"hunter2\""),
                "`max_connections` in line 4 must be",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nmax_connections = -1"),
                "`max_connections` in line 4 must be",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nmax_waiting_bytes = \"7 hunter2\""),
                "`max_waiting_bytes` in line 4 must be a number of bytes",
            ),
            (
                format!("[users.a]\n{rights}\n{hashes}\nmax_waiting_bytes = 0"),
                "`max_waiting_bytes` in line 4 must be",
            ),
        ] {
            let error = read(&text).unwrap_err();
            assert!(error.contains(expected), "{text}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        let password = Password::new("correct-horse-battery".to_owned()).unwrap();
        let mut users = Users::new(Some(&password));
        let error = users.add(&format!("[users.default]\n{rights}\n{hashes}"));
        let error = error.unwrap_err().to_string();
        assert!(error.contains("NOVA_PASSWORD already"), "{error}");
    }

    #[test]
    fn limits_are_off_unless_they_are_set() {
        let hashes = format!("password_sha256 = [\"{HASH}\"]");
        let text = format!(
            "[users.a]\nrights = [\"read\"]\n{hashes}\nmax_connections = 20\nmax_waiting_bytes = \"64 MiB\"\n\
             [users.b]\nrights = [\"read\"]\n{hashes}\nmax_waiting_bytes = 1000\n\
             [users.c]\nrights = [\"read\"]\n{hashes}\n"
        );
        let users = read(&text).unwrap();
        let limits: Vec<_> = users.limits().collect();
        let limited = |max_connections, max_waiting_bytes| UserLimits {
            max_connections,
            max_waiting_bytes,
        };
        assert_eq!(
            limits,
            [
                ("a", limited(Some(20), Some(64 << 20))),
                ("b", limited(None, Some(1000))),
                ("c", UserLimits::default()),
            ]
        );
    }

    #[test]
    fn there_is_a_limit_for_users() {
        let users = |count: usize| -> String {
            let user = |number| {
                format!("[users.u{number}]\nrights = [\"read\"]\npassword_sha256 = [\"{HASH}\"]\n")
            };
            (0..count).map(user).collect()
        };
        assert_eq!(
            read(&users(MAX_USERS)).unwrap().passwords().count(),
            MAX_USERS
        );
        assert!(
            read(&users(MAX_USERS + 1))
                .unwrap_err()
                .contains("1001 users")
        );
        assert!((users(MAX_USERS).len() as u64) < MAX_FILE_BYTES / 2);
    }
}
