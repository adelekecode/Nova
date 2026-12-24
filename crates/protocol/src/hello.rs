//! What a server says about itself with `HELLO`: which versions of the protocol it speaks, and what it can do.
//!
//! `docs/COMPATIBILITY.md` says what may change within a version.

use std::fmt;

use crate::{
    Command, ParseError,
    mistakes::forms,
    next_word,
    timeseries::{CreateOptions, TimeSeriesCommand},
};

/// The oldest version of the protocol that this version of Nova speaks.
pub const OLDEST_PROTOCOL: u32 = 1;
/// The newest one.
pub const NEWEST_PROTOCOL: u32 = 1;

/// Something that a server can do and that others may not, for example because they are older.
///
/// A client that wants to know before it sends something asks with `HELLO`. A name never changes its meaning and is never
/// used again: what clients would notice gets a new name. A new error code, or a field of `INFO`, gets none.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum Feature {
    /// `AUDIT`.
    Audit,
    /// `BACKUP START` and `BACKUP STATUS`.
    Backup,
    /// `BATCH`.
    Batch,
    /// `DELETE`.
    Delete,
    /// Labels that aren't part of the name of a series: `TS.CREATE`, and the options of `TS.ADD`.
    Describe,
    /// Writing and querying over HTTP, also for Prometheus and in its language. It may be turned off in the settings.
    Http,
    /// `LIST`, `TOP`, and `MEMORY`.
    Lists,
    /// `EXPLAIN` in front of `DELETE`, `RETENTION SET`, `RETENTION REMOVE`, or `MERGE`. Older servers refuse it.
    Previews,
    /// `QUERY` and `EXPLAIN QUERY`.
    Query,
    /// `REPLICA`, and following a primary. It may be turned off in the settings.
    Replication,
    /// `RETENTION` and its changes.
    Retention,
    /// Queries by the name of a rollup. A server without them finds no series, and says nothing.
    RollupNames,
    /// `ROLLUP` and its changes.
    Rollups,
    /// Rollups from one series into another: `TS.CREATERULE`, `TS.DELETERULE`, and `TS.INFO`.
    Rules,
    /// The commands of Redis for time series, such as `TS.ADD`, which only clients of Redis can send.
    TimeSeries,
}

impl Feature {
    /// All of them, in the order of their names.
    pub const ALL: [Self; 15] = [
        Self::Audit,
        Self::Backup,
        Self::Batch,
        Self::Delete,
        Self::Describe,
        Self::Http,
        Self::Lists,
        Self::Previews,
        Self::Query,
        Self::Replication,
        Self::Retention,
        Self::RollupNames,
        Self::Rollups,
        Self::Rules,
        Self::TimeSeries,
    ];

    /// The name in `HELLO`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Audit => "audit",
            Self::Backup => "backup",
            Self::Batch => "batch",
            Self::Delete => "delete",
            Self::Describe => "describe",
            Self::Http => "http",
            Self::Lists => "lists",
            Self::Previews => "previews",
            Self::Query => "query",
            Self::Replication => "replication",
            Self::Retention => "retention",
            Self::RollupNames => "rollup-names",
            Self::Rollups => "rollups",
            Self::Rules => "rules",
            Self::TimeSeries => "timeseries",
        }
    }
}

impl fmt::Display for Feature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl Command {
    /// The feature that a command belongs to, or `None` if every server has it.
    ///
    /// Every command is named here, so that nobody can add one without deciding this.
    #[must_use]
    pub const fn feature(&self) -> Option<Feature> {
        match self {
            Self::Ping | Self::Write { .. } | Self::Range { .. } | Self::Info => None,
            Self::Batch { .. } => Some(Feature::Batch),
            Self::Query(_) | Self::Explain(_) => Some(Feature::Query),
            Self::Retention(_) => Some(Feature::Retention),
            Self::Rollup(_) => Some(Feature::Rollups),
            Self::List(_) | Self::Top(_) | Self::Memory(_) => Some(Feature::Lists),
            Self::Delete(_) => Some(Feature::Delete),
            Self::Preview(_) => Some(Feature::Previews),
            Self::Audit(_) => Some(Feature::Audit),
            Self::Backup(_) => Some(Feature::Backup),
        }
    }
}

impl TimeSeriesCommand {
    /// The feature that a command belongs to. Every command is named here too.
    #[must_use]
    pub fn feature(&self) -> Feature {
        match self {
            Self::Create { .. } => Feature::Describe,
            Self::Add { options, .. } if *options != CreateOptions::default() => Feature::Describe,
            Self::Add { .. }
            | Self::AddMany(_)
            | Self::Get(..)
            | Self::Range(..)
            | Self::GetMany(..)
            | Self::RangeMany(..) => Feature::TimeSeries,
            Self::Info(_) | Self::CreateRule(_) | Self::DeleteRule { .. } => Feature::Rules,
        }
    }
}

/// Reads a line of Nova's own protocol if its command is `HELLO`, and returns `None` for any other. The word is the
/// version that the client wants to speak, if it says one.
///
/// Like `AUTH`, this isn't a [`Command`], because it concerns the connection and not the database.
#[must_use]
pub fn parse_hello(line: &str) -> Option<Result<Option<&str>, ParseError>> {
    let (name, words) = next_word(line).ok()??;
    if !name.eq_ignore_ascii_case("HELLO") {
        return None;
    }
    let mut words = words.split_ascii_whitespace();
    Some(match (words.next(), words.next()) {
        (version, None) => Ok(version),
        // Clients of Redis can send a password here, so this repeats nothing.
        _ => Err(ParseError::WrongArity(forms::HELLO)),
    })
}

/// The answer to `HELLO`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Hello {
    /// The version of Nova. Ask for a [feature](Self::has) instead of comparing it.
    pub version: String,
    /// The version of the protocol that the connection speaks.
    pub protocol: u32,
    /// The oldest and the newest version of the protocol that the server speaks.
    pub protocols: (u32, u32),
    /// The names of what the server can do. A newer server can have some that this version of Nova doesn't know.
    pub features: Vec<String>,
}

impl Hello {
    /// What a server of this version of Nova says that has these features.
    #[must_use]
    pub fn new(version: &str, features: &[Feature]) -> Self {
        Self {
            version: version.to_owned(),
            protocol: NEWEST_PROTOCOL,
            protocols: (OLDEST_PROTOCOL, NEWEST_PROTOCOL),
            features: features.iter().map(ToString::to_string).collect(),
        }
    }

    /// Whether the server has a feature.
    #[must_use]
    pub fn has(&self, feature: Feature) -> bool {
        self.features.iter().any(|name| name == feature.name())
    }

    /// Reads the answer of a server. Names that aren't known are left out. Returns `None` if it isn't one.
    #[must_use]
    pub fn parse(answer: &str) -> Option<Self> {
        let facts = answer.strip_prefix("HELLO ")?;
        let find = |wanted: &str| {
            let mut facts = facts.split(' ').filter_map(|fact| fact.split_once('='));
            facts.find_map(|(name, value)| (name == wanted).then_some(value))
        };
        if find("server")? != "nova" {
            return None;
        }
        let (oldest, newest) = find("protocols")?.split_once('-')?;
        let features = find("features")?.split(',');
        Some(Self {
            version: find("version")?.to_owned(),
            protocol: find("protocol")?.parse().ok()?,
            protocols: (oldest.parse().ok()?, newest.parse().ok()?),
            features: features
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
        })
    }
}

/// The answer in Nova's own protocol. More names can be added at the end.
impl fmt::Display for Hello {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            version,
            protocol,
            protocols: (oldest, newest),
            features,
        } = self;
        write!(
            formatter,
            "HELLO server=nova version={version} protocol={protocol} protocols={oldest}-{newest} features={}",
            features.join(",")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_with_or_without_a_version() {
        assert_eq!(parse_hello("HELLO"), Some(Ok(None)));
        assert_eq!(parse_hello(" hello  1 "), Some(Ok(Some("1"))));
        assert_eq!(parse_hello("HELLO x"), Some(Ok(Some("x"))));
        for line in ["HELLO 1 2", "HELLO 3 AUTH default hunter2"] {
            let error = parse_hello(line).unwrap().unwrap_err();
            assert_eq!(error, ParseError::WrongArity(forms::HELLO));
            assert!(!error.to_string().contains("hunter2"));
        }
        for line in ["", "PING", "HELLOS", "WRITE hello 1 1", "\"HELLO\""] {
            assert_eq!(parse_hello(line), None, "{line}");
        }
    }

    #[test]
    fn what_is_written_can_be_read() {
        let hello = Hello::new("0.2.0", &[Feature::Batch, Feature::Rollups]);
        let text =
            "HELLO server=nova version=0.2.0 protocol=1 protocols=1-1 features=batch,rollups";
        assert_eq!(hello.to_string(), text);
        assert_eq!(Hello::parse(text), Some(hello.clone()));
        assert!(hello.has(Feature::Rollups));
        assert!(!hello.has(Feature::Backup));

        // A witness of a build without much could have none.
        let nothing = Hello::new("0.2.0", &[]);
        assert_eq!(Hello::parse(&nothing.to_string()), Some(nothing));
    }

    #[test]
    fn a_newer_server_can_say_more() {
        let text = "HELLO server=nova version=3.0.0 protocol=1 protocols=1-2 features=batch,time-travel mood=good odd";
        let hello = Hello::parse(text).unwrap();
        assert_eq!(hello.protocols, (1, 2));
        assert_eq!(hello.features, ["batch", "time-travel"]);
        for other in [
            "",
            "HELLO",
            "HELLO server=redis version=8 protocol=1 protocols=1-1 features=",
            "HELLO server=nova version=1 protocol=x protocols=1-1 features=",
            "HELLO server=nova version=1 protocol=1 protocols=1 features=",
            "HELLO server=nova version=1 protocol=1 protocols=1-1",
            "ERR UNKNOWN_COMMAND unknown command",
        ] {
            assert_eq!(Hello::parse(other), None, "{other}");
        }
    }

    #[test]
    fn names_are_sorted_and_can_be_listed() {
        let names = Feature::ALL.map(Feature::name);
        assert!(names.is_sorted_by(|one, next| one < next), "{names:?}");
        let is_plain = |name: &str| {
            name.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        };
        assert!(names.into_iter().all(is_plain));
    }

    /// `docs/COMMANDS.md` is where people look a name up.
    #[test]
    fn the_documentation_has_every_feature() {
        let documentation = include_str!("../../../docs/COMMANDS.md");
        let (_, rest) = documentation
            .split_once("| Feature | What it stands for |\n| --- | --- |\n")
            .unwrap();
        let table = rest.lines().take_while(|line| line.starts_with('|'));
        let names: Vec<_> = table
            .map(|line| line.split('`').nth(1).unwrap_or(line))
            .collect();
        assert_eq!(names, Feature::ALL.map(Feature::name));
    }
}
