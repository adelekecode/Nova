//! Who may connect to a server, and what each of them may do.

use std::{
    collections::{BTreeMap, HashSet},
    fmt::{self, Write as _},
    io::Read as _,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, anyhow, bail, ensure};
use nova_protocol::{
    Command, DEFAULT_USER, ListCommand, Login, QueryCommand, RetentionCommand, RollupCommand,
    resp::Reply, timeseries::TimeSeriesCommand,
};
use nova_types::{Listed, MetricName, SeriesKey};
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
/// Patterns in `metrics` of one user. More belong in a name that they share.
const MAX_METRIC_PATTERNS: usize = 1000;
const MAX_PATTERN_BYTES: usize = 256;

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

/// The metrics that a user may use, if its entry in the users file has `metrics`: names in which `*` stands for any
/// text, also none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricPatterns(Vec<Box<str>>);

impl MetricPatterns {
    /// Returns whether a metric is one of them.
    #[must_use]
    pub fn allows(&self, metric: &str) -> bool {
        self.0
            .iter()
            .any(|pattern| matches_pattern(pattern, metric))
    }

    fn read(text: &str) -> Option<Box<str>> {
        // A pattern has to be able to match a valid name, so a `*` can stand for one letter.
        let is_valid =
            text.len() <= MAX_PATTERN_BYTES && MetricName::new(text.replace('*', "a")).is_ok();
        is_valid.then(|| text.into())
    }
}

/// What a user that may only use some metrics sees during one request: the metrics of its patterns, without those whose
/// values are calculated from points of others, as if they weren't there.
#[derive(Debug)]
pub struct View {
    patterns: Arc<MetricPatterns>,
    hidden: HashSet<String>,
}

impl View {
    /// Returns the view of a user with these patterns, given each metric whose values are calculated from points of
    /// another, with that one.
    pub fn new(patterns: Arc<MetricPatterns>, derived: &[(String, MetricName)]) -> Self {
        let mut view = Self {
            patterns,
            hidden: HashSet::new(),
        };
        // A rollup can be calculated from the values of another, which can be hidden too.
        loop {
            let hidden = derived.iter().filter(|(metric, source)| {
                !view.hidden.contains(metric)
                    && view.patterns.allows(metric)
                    && !view.allows(source.as_str())
            });
            let hidden: Vec<_> = hidden.map(|(metric, _)| metric.clone()).collect();
            if hidden.is_empty() {
                return view;
            }
            view.hidden.extend(hidden);
        }
    }

    /// Returns the patterns of the metrics that the user may use.
    #[must_use]
    pub const fn patterns(&self) -> &Arc<MetricPatterns> {
        &self.patterns
    }

    /// Returns the metrics that fit the patterns, but whose values are calculated from points of others.
    #[must_use]
    pub const fn hidden(&self) -> &HashSet<String> {
        &self.hidden
    }

    /// Returns whether the user may use a metric.
    #[must_use]
    pub fn allows(&self, metric: &str) -> bool {
        self.patterns.allows(metric) && !self.hidden.contains(metric)
    }

    /// A view of the metrics with these patterns, without any that are calculated.
    #[cfg(all(test, feature = "http"))]
    pub(crate) fn of(patterns: &[&str]) -> Self {
        let patterns = patterns.iter().map(|pattern| Box::from(*pattern)).collect();
        Self::new(Arc::new(MetricPatterns(patterns)), &[])
    }
}

/// Returns a refusal as a user with a view may see it. A rollup can have a name outside the view also if its values
/// are made of the user's metrics, so its name is left out.
#[must_use]
pub fn as_seen_with(refusal: Refusal, view: Option<&View>) -> Refusal {
    match (refusal.code, view) {
        (ROLLUP_OUTPUT, Some(_)) => Refusal::new(ROLLUP_OUTPUT, ROLLUP_OUTPUT_SEEN),
        _ => refusal,
    }
}

const ROLLUP_OUTPUT: &str = "ROLLUP_OUTPUT";
/// What a user with a view is told about a write into the values of a rollup.
const ROLLUP_OUTPUT_SEEN: &str =
    "the series has values of a rollup, which only Nova itself can change";

/// Does the same as [`as_seen_with`] for each refusal inside an answer, such as the one for each point of `TS.MADD`.
/// An answer that is written already has none: those are of reads.
pub fn hide_in(reply: &mut Reply, view: Option<&View>) {
    if view.is_none() {
        return;
    }
    match reply {
        Reply::Error(text) if text.split(' ').next() == Some(ROLLUP_OUTPUT) => {
            *text = Refusal::new(ROLLUP_OUTPUT, ROLLUP_OUTPUT_SEEN).to_resp();
        }
        Reply::Array(replies) => {
            for reply in replies {
                hide_in(reply, view);
            }
        }
        Reply::Map(pairs) => {
            for (name, value) in pairs {
                hide_in(name, view);
                hide_in(value, view);
            }
        }
        _ => {}
    }
}

/// Each user of a users file with the patterns of its metrics, if it has some.
pub type FuzzedUsers = Vec<(String, Option<Vec<String>>)>;

/// Reads a users file, which `users_file` can name. Returns each user with the patterns of its metrics, if it has some,
/// or the whole message of the error. This is only for fuzzing.
#[doc(hidden)]
pub fn fuzz_users_file(text: &str) -> Result<FuzzedUsers, String> {
    let mut users = Users::new(None);
    users.add(text).map_err(|error| format!("{error:#}"))?;
    let users = users.metrics().map(|(name, patterns)| {
        let patterns =
            patterns.map(|patterns| patterns.0.iter().map(ToString::to_string).collect());
        (name.to_owned(), patterns)
    });
    Ok(users.collect())
}

/// Returns whether a whole text matches a pattern in which `*` stands for any text. This is only for fuzzing.
#[doc(hidden)]
#[must_use]
pub fn fuzz_matches_pattern(pattern: &str, text: &str) -> bool {
    matches_pattern(pattern, text)
}

/// Returns whether a user that may use the metrics of those patterns that are valid may send a request, and whether
/// one that may use every metric may. This is only for fuzzing.
pub(crate) fn fuzz_check_metrics(request: &Request, patterns: &[&str]) -> (bool, bool) {
    let view = |patterns: Vec<Box<str>>| View::new(Arc::new(MetricPatterns(patterns)), &[]);
    let narrow = view(
        patterns
            .iter()
            .filter_map(|pattern| MetricPatterns::read(pattern))
            .collect(),
    );
    let wide = view(vec!["*".into()]);
    (
        check_metrics(request, &narrow).is_ok(),
        check_metrics(request, &wide).is_ok(),
    )
}

/// Returns whether a whole text matches a pattern in which `*` stands for any text.
fn matches_pattern(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            // The last part ends the text, after whatever the `*` before it stands for.
            return rest.len() >= part.len() && rest.ends_with(part);
        }
        // Taking the first place where a part is found leaves the most for those after it.
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    // Without any `*`, the name is the pattern.
    rest.is_empty()
}

/// Refuses a name that a user with `metrics` may not use. It names only what the user sent, and is the same whether
/// there is such a metric.
pub fn metric_not_allowed(metric: &str) -> Refusal {
    let message = format_args!("your user may not use the metric {metric}");
    Refusal::new("NOPERM", message)
}

/// Refuses a request that a user with `metrics` can't send, because its answer would be about others' series.
pub fn not_for_limited_users(name: &str) -> Refusal {
    let message =
        format_args!("{name} is about all series, and your user may only use some metrics");
    Refusal::new("NOPERM", message)
}

/// Decides whether a user with `metrics` may send a request: one that names series only if their metrics are among
/// those, and only the requests that are listed here. Nothing is looked up before.
///
/// Every request is named here, so that nobody can add one without deciding this.
///
/// # Errors
///
/// Returns the refusal for the first name that isn't allowed, or for the request.
pub fn check_metrics(request: &Request, view: &View) -> Result<(), Refusal> {
    let metric = |metric: &MetricName| {
        if view.allows(metric.as_str()) {
            Ok(())
        } else {
            Err(metric_not_allowed(metric.as_str()))
        }
    };
    let series = |key: &SeriesKey| metric(&key.metric);
    let refused = |name: &str| Err(not_for_limited_users(name));
    match request {
        // A selector has one metric. What `EXPLAIN QUERY` counts is of the series of the query only.
        Request::Nova(
            Command::Query(QueryCommand { selector, .. })
            | Command::Explain(QueryCommand { selector, .. })
            | Command::Memory(Some(selector))
            | Command::List(ListCommand {
                listed:
                    Listed::Labels(Some(selector))
                    | Listed::Values {
                        selector: Some(selector),
                        ..
                    }
                    | Listed::Series(selector),
                ..
            }),
        ) => metric(&selector.metric),
        // `TS.INFO` leaves out rules from or into others' series.
        Request::Nova(Command::Write { series: key, .. } | Command::Range { series: key, .. })
        | Request::TimeSeries(
            TimeSeriesCommand::Create { series: key, .. }
            | TimeSeriesCommand::Add { series: key, .. }
            | TimeSeriesCommand::Get(key, _)
            | TimeSeriesCommand::Range(key, _)
            | TimeSeriesCommand::Info(key),
        ) => series(key),
        Request::Nova(Command::Batch { writes }) => {
            writes.iter().try_for_each(|write| series(&write.series))
        }
        // Points that can't be read are refused on their own, as they are for everyone.
        Request::TimeSeries(TimeSeriesCommand::AddMany(points)) => {
            let mut keys = points.iter().filter_map(|point| point.as_ref().ok());
            keys.try_for_each(|point| series(&point.series))
        }
        // Without names: `INFO` leaves out what is about all series, lists and counts are of the user's series, and
        // so are those of `TS.MGET` and `TS.MRANGE`. `RETENTION` and `ROLLUP` show the rules and rollups of the
        // user's metrics.
        Request::Login(_)
        | Request::Connection(_)
        | Request::Hello
        | Request::Info
        | Request::Nova(
            Command::Ping
            | Command::Info
            | Command::List(_)
            | Command::Top(_)
            | Command::Retention(RetentionCommand::List)
            | Command::Rollup(RollupCommand::List),
        )
        | Request::TimeSeries(TimeSeriesCommand::GetMany(..) | TimeSeriesCommand::RangeMany(..)) => {
            Ok(())
        }
        Request::Nova(Command::Memory(None)) => refused("MEMORY"),
        Request::Replicate(..) | Request::Vote(..) => refused("REPLICATE"),
        Request::Replica(_) => refused("REPLICA"),
        // They need `admin`, which such users can't have.
        Request::Nova(
            command @ (Command::Retention(
                RetentionCommand::Set { .. } | RetentionCommand::Remove { .. },
            )
            | Command::Rollup(RollupCommand::Set { .. } | RollupCommand::Remove { .. })
            | Command::Delete(_)
            | Command::Preview(_)
            | Command::Audit(_)
            | Command::Backup(_)),
        ) => refused(admin_name(command)),
        Request::TimeSeries(TimeSeriesCommand::CreateRule(_)) => refused("TS.CREATERULE"),
        Request::TimeSeries(TimeSeriesCommand::DeleteRule { .. }) => refused("TS.DELETERULE"),
    }
}

/// Returns the name of a command that needs `admin`.
const fn admin_name(command: &Command) -> &'static str {
    match command {
        Command::Retention(_) => "RETENTION",
        Command::Rollup(_) => "ROLLUP",
        Command::Delete(_) => "DELETE",
        Command::Preview(_) => "EXPLAIN",
        Command::Audit(_) => "AUDIT",
        Command::Backup(_) => "BACKUP",
        _ => "this command",
    }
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
    /// The only metrics that the user may use, if there is a limit.
    metrics: Option<Arc<MetricPatterns>>,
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
            .field("metrics", &self.metrics)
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
                metrics: None,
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

    /// Returns each user with the metrics that it may use, if it may only use some.
    pub fn metrics(&self) -> impl Iterator<Item = (&str, Option<&Arc<MetricPatterns>>)> {
        self.0
            .iter()
            .map(|(name, user)| (name.as_str(), user.metrics.as_ref()))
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
    let mut metrics = None;
    let mut line_of_metrics = 0;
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
            "metrics" => {
                let error = format!(
                    "must be a list of 1 to {MAX_METRIC_PATTERNS} names of metrics, in which `*` stands for any text"
                );
                let found = list(value, MetricPatterns::read)
                    .filter(|found| (1..=MAX_METRIC_PATTERNS).contains(&found.len()))
                    .with_context(|| format!("`metrics` in line {line} {error}"))?;
                metrics = Some(Arc::new(MetricPatterns(found)));
                line_of_metrics = line;
            }
            _ => bail!(
                "line {line} has another name than `rights`, `password_sha256`, `max_connections`, \
                 `max_waiting_bytes`, and `metrics`"
            ),
        }
    }
    let (Some(rights), Some(passwords)) = (rights, passwords) else {
        bail!(FORM);
    };
    let rights: Rights = rights;
    // Those change or copy every series.
    ensure!(
        metrics.is_none() || !(rights.has(Right::Admin) || rights.has(Right::Replicate)),
        "a user with `metrics`, as in line {line_of_metrics}, can't have the right `admin` or `replicate`, which are \
         about every series"
    );
    Ok(User {
        rights,
        passwords,
        limits,
        metrics,
    })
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
    fn patterns_match_whole_names() {
        let cases = [
            ("cpu", "cpu", true),
            ("cpu", "cpu2", false),
            ("cpu", "a_cpu", false),
            ("team_a_*", "team_a_", true),
            ("team_a_*", "team_a_cpu", true),
            ("team_a_*", "team_b_cpu", false),
            ("*", "anything:1m", true),
            ("*_total", "http_total", true),
            ("*_total", "http_total_x", false),
            ("a*b*c", "abc", true),
            ("a*b*c", "a_b_b_c", true),
            ("a*b*c", "a_c_b", false),
            ("a*a", "a", false),
            ("a*a", "aa", true),
            ("**", "", true),
        ];
        for (pattern, name, expected) in cases {
            assert_eq!(matches_pattern(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn values_made_of_others_points_are_hidden() {
        let patterns = Arc::new(MetricPatterns(vec!["team_*".into()]));
        let derived = [
            ("team_a:1h", "team_a"),
            ("team_b", "other"),
            ("team_c", "team_b"),
            ("other:1h", "other"),
        ];
        let derived: Vec<_> = derived
            .iter()
            .map(|(metric, source)| ((*metric).to_owned(), MetricName::new(*source).unwrap()))
            .collect();
        let view = View::new(patterns, &derived);
        assert!(view.allows("team_a") && view.allows("team_a:1h"));
        // Also what is calculated from those, which are made of another's points.
        for hidden in ["team_b", "team_c", "other:1h", "other"] {
            assert!(!view.allows(hidden), "{hidden}");
        }
    }

    #[test]
    fn some_users_may_only_use_some_metrics() {
        let text = format!(
            "[users.a]\nrights = [\"read\", \"write\"]\npassword_sha256 = [\"{HASH}\"]\n\
             metrics = [\"team_a_*\", \"shared\"]\n\
             [users.b]\nrights = [\"read\"]\npassword_sha256 = [\"{HASH}\"]\n"
        );
        let users = read(&text).unwrap();
        let metrics: Vec<_> = users.metrics().collect();
        let (name, Some(view)) = metrics[0] else {
            panic!("{metrics:?}");
        };
        assert_eq!(name, "a");
        assert!(view.allows("team_a_cpu") && view.allows("shared") && !view.allows("shared2"));
        assert_eq!(metrics[1], ("b", None));

        let user = |rights: &str, metrics: &str| {
            format!(
                "[users.a]\nrights = [{rights}]\npassword_sha256 = [\"{HASH}\"]\nmetrics = {metrics}\n"
            )
        };
        let error = read(&user("\"read\", \"admin\"", "[\"a\"]")).unwrap_err();
        assert!(
            error.contains("line 4, can't have the right `admin` or `replicate`"),
            "{error}"
        );
        assert!(read(&user("\"replicate\"", "[\"a\"]")).is_err());
        let error = "`metrics` in line 4 must be a list of 1 to 1000 names of metrics";
        for metrics in ["[]", "\"a\"", "[\"a b\"]", "[\"\"]", "[1]"] {
            let found = read(&user("\"read\"", metrics)).unwrap_err();
            assert!(found.contains(error), "{metrics}: {found}");
        }
        let long = format!("[\"{}\"]", "a".repeat(MAX_PATTERN_BYTES + 1));
        assert!(read(&user("\"read\"", &long)).is_err());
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
