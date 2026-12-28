//! The settings of `nova-server`.
//!
//! Each is declared once, in [`settings`]. Its name in a file, its environment variable, its option, its checks,
//! and the table in `docs/OPERATIONS.md` follow from that. The names must stay the same, because files and
//! commands that work today depend on them.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, anyhow, ensure};
use clap::{Arg, ArgAction, ArgMatches, Command, parser::ValueSource, value_parser};
use nova_engine::{Durability, EngineOptions};
use nova_types::Retention;
use toml::de::{DeTable, DeValue};

use crate::{
    AuditSettings, IncompleteAnswers, PASSWORD_VARIABLE, ServerLimits,
    concurrency::usable_memory,
    replication::{FailoverMode, ReplicationSettings, Voters},
};

/// Stands for no address in `listen`.
pub const OFF: &str = "off";

/// Complete runtime configuration for `nova-server`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a setting of its own"
)]
pub struct ServerConfig {
    /// Address on which Nova accepts TCP connections that aren't encrypted, or [`OFF`].
    pub listen: String,
    /// Directory containing durable Nova data.
    pub data_dir: PathBuf,
    /// Directory for the backups that clients ask for, if any. See
    /// [`check_backup_directory`](crate::check_backup_directory).
    pub backup_dir: Option<PathBuf>,
    /// Where administrative commands are recorded.
    pub audit: AuditSettings,
    /// Address on which Nova answers HTTP requests for its health and metrics, if any.
    pub status_listen: Option<String>,
    /// Address on which Nova answers HTTP requests that write points and run queries, if any.
    pub http_listen: Option<String>,
    /// Most bytes of one HTTP request that writes points.
    pub http_max_body_bytes: usize,
    /// A file that contains the password which clients need. See [`read_password`](crate::read_password).
    pub password_file: Option<PathBuf>,
    /// A file with users that have passwords and rights of their own. See [`Users`](crate::Users).
    pub users_file: Option<PathBuf>,
    /// Whether other machines can connect although there is no password. See [`check_exposure`](crate::check_exposure).
    pub allow_without_password: bool,
    /// Address on which Nova accepts encrypted connections, if any.
    pub tls_listen: Option<String>,
    /// The certificate of the server, with its chain. See [`Certificate::read`](crate::Certificate::read).
    pub tls_cert_file: Option<PathBuf>,
    /// The key that belongs to the certificate.
    pub tls_key_file: Option<PathBuf>,
    /// Whether connections over HTTP have to be encrypted.
    pub http_tls: bool,
    /// Whether connections to the status address have to be encrypted.
    pub status_tls: bool,
    /// Whether everyone may read everything at the status address although there is a password.
    pub status_allow_without_password: bool,
    /// Whether to suppress the startup banner.
    pub no_banner: bool,
    /// TCP runtime limits.
    pub limits: ServerLimits,
    /// Limits on the series that clients can create and on memory, when writes are acknowledged, and how
    /// long points are kept.
    pub engine: EngineOptions,
    /// Says which limits for memory Nova lowered because there is little, if it did.
    pub memory_note: Option<String>,
    /// Whether this server sends its changes to replicas, or follows a primary.
    pub replication: ReplicationSettings,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7422".to_owned(),
            data_dir: PathBuf::from("./nova-data"),
            backup_dir: None,
            audit: AuditSettings::default(),
            status_listen: None,
            http_listen: None,
            http_max_body_bytes: 4 * 1024 * 1024,
            password_file: None,
            users_file: None,
            allow_without_password: false,
            tls_listen: None,
            tls_cert_file: None,
            tls_key_file: None,
            http_tls: false,
            status_tls: false,
            status_allow_without_password: false,
            no_banner: false,
            limits: ServerLimits::default(),
            // Writes are confirmed before they are on the disk, as Redis does, since Nova recovers by itself.
            engine: EngineOptions {
                durability: Durability::Fast,
                ..EngineOptions::default()
            },
            memory_note: None,
            replication: ReplicationSettings::default(),
        }
    }
}

/// Returns every setting, in the order in which they are documented.
#[expect(clippy::too_many_lines, reason = "it only lists them")]
fn settings() -> Vec<Setting> {
    vec![
        setting(
            "listen",
            "Address on which Nova accepts connections that aren't encrypted, or off if there is only tls_listen",
            |config| &mut config.listen,
        ),
        setting(
            "data_dir",
            "Directory containing durable Nova data",
            |config| &mut config.data_dir,
        )
        .also_after_subcommands(),
        setting(
            "backup_dir",
            "Directory in which `BACKUP START` makes backups. It must exist, and should be on another disk than the \
             data. Off by default",
            |config| &mut config.backup_dir,
        ),
        setting(
            "audit_memory_bytes",
            "Memory for the record of administrative commands and refused logins that `AUDIT` shows, in bytes. The oldest \
             entries make room for new ones",
            |config| &mut config.audit.memory_bytes,
        )
        .in_bytes()
        .at_least(64 << 10),
        setting(
            "audit_file",
            "File that also gets a line for each administrative command, before its client has the answer. It can't be \
             in the data directory. Off by default",
            |config| &mut config.audit.file,
        ),
        setting(
            "audit_file_bytes",
            "Maximum size of the file in audit_file, in bytes. It is then renamed to end with `.1`, in place of an \
             earlier one, and a new one begun",
            |config| &mut config.audit.file_bytes,
        )
        .in_bytes()
        .at_least(64 << 10),
        setting(
            "status_listen",
            "Address on which Nova answers HTTP requests for /health, /ready, /metrics, and /status. Off by \
             default. If there is a password and other machines can reach it, the last two need a user with the \
             right to read",
            |config| &mut config.status_listen,
        ),
        setting(
            "http_listen",
            "Address on which Nova accepts points and queries over HTTP, such as 127.0.0.1:7424. Off by default",
            |config| &mut config.http_listen,
        ),
        setting(
            "http_max_body_bytes",
            "Maximum size of one HTTP request that writes points, in bytes",
            |config| &mut config.http_max_body_bytes,
        )
        .in_bytes()
        .at_least(1 << 10),
        setting(
            "password_file",
            "File that contains the password which clients need. Without one, Nova only accepts connections from \
             this machine. It can also be in the environment variable `NOVA_PASSWORD`, but not in an option, \
             since other users of the machine can see those",
            |config| &mut config.password_file,
        ),
        setting(
            "users_file",
            "File with users that have passwords of their own, and each of the rights read, write, admin, and replicate only if \
             they need it. `nova-server password --user <name> --rights <rights>` prints what belongs there",
            |config| &mut config.users_file,
        ),
        setting(
            "allow_without_password",
            "Let everyone who can connect read and change all data",
            |config| &mut config.allow_without_password,
        ),
        setting(
            "tls_listen",
            "Address on which Nova accepts encrypted connections, such as 0.0.0.0:7425. Off by default. It needs a \
             certificate",
            |config| &mut config.tls_listen,
        ),
        setting(
            "tls_cert_file",
            "File with the certificate of this server and those that it was issued with, as PEM",
            |config| &mut config.tls_cert_file,
        ),
        setting(
            "tls_key_file",
            "File with the key that belongs to the certificate, as PEM without a passphrase",
            |config| &mut config.tls_key_file,
        ),
        setting(
            "http_tls",
            "Only accept encrypted connections on the address in http_listen, with the same certificate",
            |config| &mut config.http_tls,
        ),
        setting(
            "status_tls",
            "Only accept encrypted connections on the address in status_listen, with the same certificate",
            |config| &mut config.status_tls,
        ),
        setting(
            "status_allow_without_password",
            "Let everyone who can connect to the address in status_listen read /metrics and /status, although there is \
             a password",
            |config| &mut config.status_allow_without_password,
        ),
        setting(
            "durability",
            "When writes are acknowledged: after a disk synchronization each (always), after one that they share \
             (group), or before (fast, the default). With fast, losing power loses the acknowledged writes of the \
             last moments, as with Redis; if only Nova ends, none are lost",
            |config| &mut config.engine.durability,
        ),
        setting(
            "max_unsynced_ms",
            "How far back the writes can go that are lost with the power if the durability is fast, in milliseconds",
            |config| &mut config.engine.max_unsynced,
        )
        .at_least(1),
        setting(
            "retention",
            "How long points are kept, counted from their timestamps, such as 12h, 30d, or 1y. The units are ms, \
             s, m, h, d, w, and y. The default is forever, or in a restored database the limit that it had before. The \
             command RETENTION sets other limits for some series",
            |config| &mut config.engine.retention,
        )
        .also_after_subcommands(),
        setting(
            "expiry_delay_ms",
            "Expired points are never returned, but only deleted once the clock and the limits haven't been \
             changed for this long, in milliseconds. Until then, a mistake can be undone",
            |config| &mut config.engine.expiry_delay,
        ),
        setting(
            "warn_free_disk_bytes",
            "Free bytes on the disk below which Nova warns, or 0 for no warning. The default is 5 GiB, but at most \
             15% of the disk",
            |config| &mut config.engine.disk.warn_free_bytes,
        )
        .in_bytes(),
        setting(
            "min_free_disk_bytes",
            "Free bytes on the disk below which writes are refused with DISK_FULL, or 0 for no limit. The default is \
             512 MiB, but at most 5% of the disk",
            |config| &mut config.engine.disk.min_free_bytes,
        )
        .in_bytes(),
        setting(
            "max_connections",
            "Maximum number of concurrently active TCP connections. Each needs an open file, so Nova raises its limit \
             for open files if it is lower, or allows fewer connections if the system doesn't let it",
            |config| &mut config.limits.max_connections,
        )
        .at_least(1),
        setting(
            "max_request_bytes",
            "Maximum accepted request line length, in bytes",
            |config| &mut config.limits.max_request_bytes,
        )
        .in_bytes()
        // The shortest request is PING with the end of its line.
        .at_least(5)
        // A batch that fits into the log has at most this as text, also if every character of a name is an escape.
        .unwise_below(96 << 10, "clients such as nova-cli send requests with up to 96 KiB"),
        setting(
            "client_idle_timeout_ms",
            "How long a client can be idle before its connection can be closed to make room for another, and how \
             long it can take no response data, in milliseconds",
            |config| &mut config.limits.client_idle_timeout,
        )
        .unwise_below(1_000, "clients with a slow connection can lose it"),
        setting(
            "max_series",
            "Maximum number of series. Writes that would create more are refused",
            |config| &mut config.engine.limits.series.series,
        )
        .at_least(1),
        setting(
            "max_series_per_metric",
            "Maximum number of series with the same metric name",
            |config| &mut config.engine.limits.series.series_per_metric,
        )
        .at_least(1),
        setting(
            "max_values_per_label",
            "Maximum number of distinct values of one label name",
            |config| &mut config.engine.limits.series.values_per_label,
        )
        .at_least(1),
        setting(
            "max_memory_bytes",
            "Approximate bytes of memory for points and series. Writes wait for points to move to disk when it \
             is reached. If it isn't set, Nova uses less on Linux if a quarter of the memory is less",
            |config| &mut config.engine.limits.memory.total_bytes,
        )
        .in_bytes()
        .at_least(1)
        .unwise_below(16 << 20, "writes can be refused because there is no room for them"),
        setting(
            "max_segment_points",
            "Points after which a memory segment moves to disk",
            |config| &mut config.engine.limits.memory.segment_points,
        )
        .at_least(1)
        .unwise_below(1_000, "this makes many small files"),
        setting(
            "max_segment_bytes",
            "Bytes after which a memory segment moves to disk",
            |config| &mut config.engine.limits.memory.segment_bytes,
        )
        .in_bytes()
        .at_least(1)
        .unwise_below(1 << 20, "this makes many small files"),
        setting(
            "max_segment_age_ms",
            "How long the first point of a memory segment can wait before the segment moves to disk, in milliseconds. \
             With 0, it waits until the segment is full",
            |config| &mut config.engine.limits.memory.segment_age,
        ),
        setting(
            "max_concurrent_queries",
            "Maximum number of queries that run at once. Others wait. The default is one less than the number of \
             cores, but at least 4, and not more than can share an eighth of the memory",
            |config| &mut config.limits.max_concurrent_queries,
        )
        .at_least(1),
        setting(
            "max_query_series",
            "Maximum number of series one query can select",
            |config| &mut config.limits.query.max_series,
        )
        .at_least(1),
        setting(
            "max_query_scanned_points",
            "Maximum number of points one query can read",
            |config| &mut config.limits.query.max_points_scanned,
        )
        .at_least(1),
        setting(
            "max_query_result_points",
            "Maximum number of points one query can return",
            |config| &mut config.limits.query.max_result_points,
        )
        .at_least(1),
        setting(
            "max_query_memory_bytes",
            "Approximate bytes of memory one query can use. If it isn't set, Nova uses less on Linux if a \
             thirty-second of the memory is less",
            |config| &mut config.limits.query.max_memory_bytes,
        )
        .in_bytes()
        .at_least(1),
        setting(
            "query_timeout_ms",
            "Maximum time one query can run, and the maximum time it can wait to start, in milliseconds",
            |config| &mut config.limits.query.timeout,
        )
        .at_least(1),
        setting(
            "incomplete_answers",
            "What a query answers if points that it needs can't be read: what there is, and what is missing (answer, \
             the default), or the error INCOMPLETE (refuse)",
            |config| &mut config.limits.incomplete_answers,
        ),
        setting(
            "give_up_lost_files_days",
            "After how many days of failed tries Nova gives up a segment whose file is missing or damaged, as \
             nova-server repair --accept-loss would, while answers go on saying which points they lack. Only the \
             hours in which the server ran and tried count, also across restarts. 0 never gives up. See \
             docs/guides/problems/segments-missing.md",
            |config| &mut config.engine.give_up_hours,
        ),
        setting(
            "replication",
            "Give changes positions, keep logs for replicas, and let them connect with REPLICATE. Off by default. \
             See docs/rfcs/0021-replication.md",
            |config| &mut config.replication.enabled,
        ),
        setting(
            "replication_log_bytes",
            "How many bytes of logs to keep for replicas that were away, once their points are in segments. The \
             default is 4 GiB, but at most a tenth of the disk. With 0, replicas that were away need a new copy",
            |config| &mut config.replication.log_bytes,
        )
        .in_bytes(),
        setting(
            "log_archive_max_bytes",
            "How many bytes of logs to keep for restores to a chosen moment, once their points are in segments, in \
             kept-logs in the data directory. When space runs short, the oldest go first, before writes are refused. \
             0, the default, archives none, and leaves those of an earlier archive until space runs short",
            |config| &mut config.replication.archive_bytes,
        )
        .in_bytes(),
        setting(
            "replica_of",
            "Address of the primary that this server follows, such as 10.0.0.5:7422. Its host is a name, an IPv4 \
             address, or an IPv6 address in brackets, without white space, control characters, or =. It only counts \
             for an empty data directory: after the first start, the stored role counts",
            |config| &mut config.replication.replica_of,
        ),
        setting(
            "replica_name",
            "How the primary shows this replica. The name of the machine by default",
            |config| &mut config.replication.replica_name,
        )
        .text("a name, such as db-2"),
        setting(
            "max_replica_lag_ms",
            "How far behind its primary a replica can be, in milliseconds, and still count as ready on /ready. 0, \
             the default, sets no limit. Queries are answered either way",
            |config| &mut config.replication.max_lag_ms,
        )
        // 0 sets no limit, so it isn't unwise.
        .unwise_between(
            1,
            1_000,
            "a replica that is up to date is up to a second behind while nothing is written, since its primary says \
             where it is once a second, so /ready can answer 503 for part of each second",
        ),
        setting(
            "primary_user",
            "The user as which a replica logs in to its primary. It needs the right replicate",
            |config| &mut config.replication.primary_user,
        )
        .text(USER_NAME),
        setting(
            "primary_password_file",
            "A file with the password with which a replica logs in to its primary",
            |config| &mut config.replication.primary_password_file,
        ),
        setting(
            "primary_tls",
            "Whether a replica encrypts its connection to the primary",
            |config| &mut config.replication.primary_tls,
        ),
        setting(
            "primary_tls_ca",
            "Certificates that a replica trusts for its primary, in PEM. Those of the system by default",
            |config| &mut config.replication.primary_tls_ca,
        ),
        setting(
            "primary_allow_unencrypted",
            "Whether a replica may connect without encryption to a primary on another machine. Off by default",
            |config| &mut config.replication.primary_allow_unencrypted,
        ),
        setting(
            "failover",
            "Automatic failover: off, the default; observe, which votes and logs what it would do; or on, which \
             promotes a replica when the primary is gone, and has the old primary follow the new one when it comes \
             back. See docs/rfcs/0026-automatic-failover.md",
            |config| &mut config.replication.failover.mode,
        ),
        setting(
            "voters",
            "The address of every voter for automatic failover, this server included, in the same order on all of \
             them. At least three, such as two servers with data and a witness",
            |config| &mut config.replication.failover.voters,
        )
        .in_lists(),
        setting(
            "failover_lease_ms",
            "How long the primary's lease lasts, in milliseconds. Without one, it confirms no writes once failover \
             is on, and the other voters wait a second longer before they choose another primary",
            |config| &mut config.replication.failover.lease_ms,
        )
        .at_least(500),
        setting(
            "max_failover_lag_ms",
            "How old a replica's data may be, in milliseconds, and the replica still take over by itself: how far \
             behind its primary it was at its last contact, and how long the primary went on after that, by what the \
             other voters heard, less the second in which a replica hears from its primary. Set on the replica; the \
             voters use the value that it sends. With the fast durability, a replica that keeps up is up to about \
             half of max_unsynced_ms behind, plus one synchronization, so keep it well above that",
            |config| &mut config.replication.failover.max_lag_ms,
        )
        .at_least(1),
        setting(
            "failover_stall_ms",
            "How long writes may wait for a disk that hangs, in milliseconds, before this server gives up the lease of \
             a primary and stops standing for one. A disk that is full doesn't count",
            |config| &mut config.replication.failover.stall_ms,
        )
        .at_least(1000),
        setting(
            "witness",
            "This server only votes for automatic failover, and has no data. It needs a data directory of its own",
            |config| &mut config.replication.failover.witness,
        ),
        setting(
            "voters_user",
            "The user as which a voter logs in to the others. It needs the right replicate",
            |config| &mut config.replication.failover.user,
        )
        .text(USER_NAME),
        setting(
            "voters_password_file",
            "A file with the password with which a voter logs in to the others",
            |config| &mut config.replication.failover.password_file,
        ),
        setting(
            "voters_tls",
            "Whether a voter encrypts its connections to the others",
            |config| &mut config.replication.failover.tls,
        ),
        setting(
            "voters_tls_ca",
            "Certificates that a voter trusts for the others, in PEM. Those of the system by default",
            |config| &mut config.replication.failover.tls_ca,
        ),
        setting(
            "voters_allow_unencrypted",
            "Whether a voter may connect without encryption to others on another machine. Off by default",
            |config| &mut config.replication.failover.allow_unencrypted,
        ),
        setting("no_banner", "Suppress the startup banner", |config| &mut config.no_banner),
    ]
}

/// Settings that no longer have an effect, with the reason. Files and environments that still have them work, with a
/// warning, because they may also be used to start older versions of Nova.
const RETIRED: [(&str, &str); 1] = [(
    "max_new_series_per_second",
    "Nova doesn't limit how fast series are created, only the memory that they take (max_memory_bytes, max_series)",
)];

/// Environment variables that aren't settings, but have a use in Nova or its other programs, which can run in
/// the same environment.
const OTHER_VARIABLES: [&str; 8] = [
    "NOVA_CONFIG",
    PASSWORD_VARIABLE,
    "NOVA_USER",
    "NOVA_ADDRESS",
    "NOVA_TLS_CA",
    "NOVA_HOST",
    "NOVA_CLI_HISTORY",
    "NOVA_COMMIT",
];
/// How other such variables begin. Kubernetes sets the first two for a service with the name `nova`, and
/// `nova-cli` uses `NOVA_PORT` itself.
const OTHER_PREFIXES: [&str; 4] = ["NOVA_PORT", "NOVA_SERVICE_", "NOVA_BUILD_", "NOVA_TEST_"];

/// What a setting that names a user can be.
const USER_NAME: &str = "a user name, such as replica";

/// One thing that can be set.
struct Setting {
    name: &'static str,
    help: &'static str,
    field: Box<dyn Field>,
    /// The smallest number that can work. Smaller ones stop the server.
    least: u64,
    /// Numbers in this range can work, but probably not as intended. Says what happens.
    unwise: Option<(Range<u64>, &'static str)>,
    /// Whether the number counts bytes, so that it can have a unit.
    is_size: bool,
    /// Whether the option can also follow every subcommand, and not only [`CHECK_CONFIG`].
    is_global: bool,
    /// Whether a file can have a list of texts, which stands for them separated by commas.
    is_list: bool,
    /// What the text can be, where it isn't what its kind says, such as a name rather than an address.
    text: Option<&'static str>,
}

/// Declares a setting that sets this field.
fn setting<T: Value>(
    name: &'static str,
    help: &'static str,
    field: fn(&mut ServerConfig) -> &mut T,
) -> Setting {
    Setting {
        name,
        help,
        field: Box::new(field),
        least: 0,
        unwise: None,
        is_size: false,
        is_global: false,
        is_list: false,
        text: None,
    }
}

impl Setting {
    const fn at_least(mut self, least: u64) -> Self {
        self.least = least;
        self
    }

    const fn unwise_below(self, number: u64, effect: &'static str) -> Self {
        self.unwise_between(0, number, effect)
    }

    /// Numbers from `least` up to but without `number` can work, but probably not as intended.
    const fn unwise_between(mut self, least: u64, number: u64, effect: &'static str) -> Self {
        self.unwise = Some((least..number, effect));
        self
    }

    /// Lets the number have a unit of [`UNITS`].
    const fn in_bytes(mut self) -> Self {
        self.is_size = true;
        self
    }

    const fn in_lists(mut self) -> Self {
        self.is_list = true;
        self
    }

    /// Says what the text can be, in place of what its kind says.
    const fn text(mut self, values: &'static str) -> Self {
        self.text = Some(values);
        self
    }

    const fn also_after_subcommands(mut self) -> Self {
        self.is_global = true;
        self
    }

    fn variable(&self) -> String {
        format!("NOVA_{}", self.name.to_ascii_uppercase())
    }

    fn option(&self) -> String {
        format!("--{}", self.name.replace('_', "-"))
    }

    /// Says what the setting can be.
    fn values(&self) -> String {
        let number = match (self.field.kind(), self.least) {
            (Kind::Switch, _) => return "true or false".to_owned(),
            (Kind::Text(values), _) => return self.text.unwrap_or(values).to_owned(),
            (Kind::Number, 0) => "a whole number".to_owned(),
            (Kind::Number, least) => format!("a whole number of at least {least}"),
        };
        if self.is_size {
            format!("{number}, also with a unit: KiB, MiB, GiB, KB, MB, or GB")
        } else {
            number
        }
    }

    /// Sets the value, or returns `None` if the text has none that is possible.
    fn set(&self, config: &mut ServerConfig, text: &OsStr) -> Option<()> {
        if self.is_size {
            let bytes = without_unit(text.to_str()?)?;
            self.field.set(config, OsStr::new(&*bytes))
        } else {
            self.field.set(config, text)
        }
    }

    fn argument(&self) -> Arg {
        let argument = Arg::new(self.name)
            .long(self.option().split_off(2))
            .help(self.help)
            .global(self.is_global);
        if matches!(self.field.kind(), Kind::Switch) {
            argument.action(ArgAction::SetTrue)
        } else {
            argument
                .value_name(self.name.to_ascii_uppercase())
                .value_parser(value_parser!(OsString))
        }
    }
}

/// Units of sizes and their bytes. The names follow the standard, so 1 GB is less than 1 GiB.
const UNITS: [(&str, u64); 6] = [
    ("KiB", 1 << 10),
    ("MiB", 1 << 20),
    ("GiB", 1 << 30),
    ("KB", 1_000),
    ("MB", 1_000_000),
    ("GB", 1_000_000_000),
];

/// Turns a size with a unit, such as `64 MiB`, into a number of bytes. Text without a unit stays as it is.
pub(crate) fn without_unit(text: &str) -> Option<Cow<'_, str>> {
    let Some(start) = text.find(|letter: char| letter.is_ascii_alphabetic()) else {
        return Some(text.into());
    };
    let (number, unit) = text.split_at(start);
    let number: u64 = number.strip_suffix(' ').unwrap_or(number).parse().ok()?;
    // Nobody means bits here, so the case doesn't matter.
    let (_, bytes) = UNITS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(unit))?;
    Some(number.checked_mul(*bytes)?.to_string().into())
}

/// A place for the value of a setting.
trait Field {
    fn kind(&self) -> Kind;
    /// Sets the value, or returns `None` if the text has none that is possible.
    fn set(&self, config: &mut ServerConfig, text: &OsStr) -> Option<()>;
    fn show(&self, config: &mut ServerConfig) -> String;
}

impl<T: Value> Field for fn(&mut ServerConfig) -> &mut T {
    fn kind(&self) -> Kind {
        T::KIND
    }

    fn set(&self, config: &mut ServerConfig, text: &OsStr) -> Option<()> {
        *self(config) = T::read(text)?;
        Some(())
    }

    fn show(&self, config: &mut ServerConfig) -> String {
        self(config).show()
    }
}

/// How a value is written in a file.
#[derive(Clone, Copy)]
enum Kind {
    /// Between quotes. Says what it can be.
    Text(&'static str),
    Number,
    Switch,
}

/// What a setting can hold.
trait Value: Sized + 'static {
    const KIND: Kind;

    fn read(text: &OsStr) -> Option<Self>;
    fn show(&self) -> String;
}

impl Value for String {
    const KIND: Kind = Kind::Text("a host and a port, such as 127.0.0.1:7422");

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str().map(Self::from)
    }

    fn show(&self) -> String {
        self.clone()
    }
}

impl Value for PathBuf {
    const KIND: Kind = Kind::Text("a path");

    fn read(text: &OsStr) -> Option<Self> {
        (!text.is_empty()).then(|| text.into())
    }

    fn show(&self) -> String {
        self.display().to_string()
    }
}

impl Value for bool {
    const KIND: Kind = Kind::Switch;

    fn read(text: &OsStr) -> Option<Self> {
        match text.to_str()?.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for u64 {
    const KIND: Kind = Kind::Number;

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for usize {
    const KIND: Kind = Kind::Number;

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

/// In milliseconds.
impl Value for Duration {
    const KIND: Kind = Kind::Number;

    fn read(text: &OsStr) -> Option<Self> {
        u64::read(text).map(Self::from_millis)
    }

    fn show(&self) -> String {
        self.as_millis().to_string()
    }
}

impl Value for IncompleteAnswers {
    const KIND: Kind = Kind::Text("answer or refuse");

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for FailoverMode {
    const KIND: Kind = Kind::Text("off, observe, or on");

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for Voters {
    const KIND: Kind = Kind::Text(
        "a list of hosts and ports, such as [\"10.0.0.5:7422\", \"10.0.0.6:7422\", \"10.0.0.7:7422\"], or with commas \
         between them in an option",
    );

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for Durability {
    const KIND: Kind = Kind::Text("always, group, or fast");

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok()
    }

    fn show(&self) -> String {
        self.to_string()
    }
}

impl Value for Option<Retention> {
    const KIND: Kind =
        Kind::Text("forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y");

    fn read(text: &OsStr) -> Option<Self> {
        text.to_str()?.parse().ok().map(Some)
    }

    fn show(&self) -> String {
        self.unwrap_or(Retention::FOREVER).to_string()
    }
}

/// In whole days, kept in hours, with 0 for never.
impl Value for Option<u32> {
    const KIND: Kind = Kind::Number;

    fn read(text: &OsStr) -> Option<Self> {
        let days: u32 = text.to_str()?.parse().ok()?;
        if days == 0 {
            return Some(None);
        }
        Some(Some(days.saturating_mul(24)))
    }

    fn show(&self) -> String {
        self.map_or(0, |hours| hours / 24).to_string()
    }
}

/// Something that can be left out.
impl<T: Value> Value for Option<T> {
    const KIND: Kind = T::KIND;

    fn read(text: &OsStr) -> Option<Self> {
        T::read(text).map(Some)
    }

    fn show(&self) -> String {
        // Numbers that aren't set are chosen by Nova.
        let unset = match T::KIND {
            Kind::Number => "automatic",
            Kind::Text(_) | Kind::Switch => "not set",
        };
        self.as_ref().map_or_else(|| unset.to_owned(), T::show)
    }
}

/// Points and series can use one in so many bytes of the memory, if `max_memory_bytes` isn't set. With queries, answers,
/// and requests, Nova's limits add up to half of the memory, so that the other half is left for the rest of the process,
/// the system, and other programs.
const MEMORY_PART: u64 = 4;
/// One query can use one in so many bytes of the memory, if `max_query_memory_bytes` isn't set. So the 4 queries that
/// always run at once use an eighth of it.
const QUERY_MEMORY_PART: u64 = 32;
/// Answers that wait for clients can use one in so many bytes of the memory, and requests over HTTP as much.
const WAITING_PART: u64 = 16;
/// Nova doesn't lower a limit for memory below this by itself, since less can hardly work.
const LEAST_FOLLOWED_BYTES: u64 = 16 << 20;

/// The subcommand that takes every option too, because whoever runs it adds its name to a command that works.
const CHECK_CONFIG: &str = "check-config";

/// Adds an option for each setting to a program. [`load_config`] reads them.
#[must_use]
pub fn add_options(program: Command) -> Command {
    let settings = settings();
    program
        .args(settings.iter().map(Setting::argument))
        .mut_subcommands(|subcommand| {
            if subcommand.get_name() != CHECK_CONFIG {
                return subcommand;
            }
            // It has the others already.
            let options = settings.iter().filter(|setting| !setting.is_global);
            subcommand.args(options.map(Setting::argument))
        })
}

/// Turns `~` at the start of a path into the home directory. The shell does so too, but not in files, and not in
/// every option.
fn expand_home(
    path: PathBuf,
    variables: &BTreeMap<OsString, OsString>,
) -> Result<PathBuf, &'static str> {
    let Ok(rest) = path.strip_prefix("~") else {
        return Ok(path);
    };
    // Earlier versions of Nova created such a directory, and using another one now would look like lost data.
    if path.symlink_metadata().is_ok() {
        return Err(
            "starts with ~, which stands for the home directory, but this path also exists in a directory with the \
             name ~. Write ./~ if you mean that one, and otherwise rename it",
        );
    }
    variables
        .get(OsStr::new("HOME"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .or_else(std::env::home_dir)
        .map(|home| home.join(rest))
        .ok_or("starts with ~, but there is no home directory. Write the whole path")
}

/// Loads the configuration. Options win over environment variables, which win over the file, which wins over
/// the defaults. Also returns what probably isn't meant that way.
///
/// # Errors
///
/// Returns an error that names every setting with a value that can't work, and says what it can be. It never
/// shows the value, which could be a password in the wrong place.
pub fn load_config(
    file: Option<&Path>,
    variables: &BTreeMap<OsString, OsString>,
    options: &ArgMatches,
) -> anyhow::Result<(ServerConfig, Vec<String>)> {
    let memory = usable_memory(Path::new("/"));
    load_config_with(file, variables, options, memory)
}

/// Does the same as [`load_config`], for a machine or container with this much memory, if it is known.
fn load_config_with(
    file: Option<&Path>,
    variables: &BTreeMap<OsString, OsString>,
    options: &ArgMatches,
    memory: Option<u64>,
) -> anyhow::Result<(ServerConfig, Vec<String>)> {
    let mut loader = Loader::default();
    if let Some(path) = file {
        let path = expand_home(path.to_owned(), variables)
            .map_err(|problem| anyhow!("the path of the config file {problem}"))?;
        loader
            .read_file(&path)
            .with_context(|| format!("can't use the config file {}", path.display()))?;
    }
    let settings = settings();
    for setting in &settings {
        let variable = setting.variable();
        if let Some(text) = variables.get(OsStr::new(&variable)) {
            loader.set(setting, Some(text), variable);
        }
    }
    let after_subcommand = options
        .subcommand()
        .and_then(|(name, options)| (name == CHECK_CONFIG).then_some(options));
    for setting in &settings {
        // The last one counts, as it does for options that can follow every subcommand.
        let Some(options) = after_subcommand
            .into_iter()
            .chain([options])
            .find(|options| options.value_source(setting.name) == Some(ValueSource::CommandLine))
        else {
            continue;
        };
        let text = match setting.field.kind() {
            Kind::Switch => Some(OsStr::new("true")),
            Kind::Number | Kind::Text(_) => options
                .get_one::<OsString>(setting.name)
                .map(OsString::as_os_str),
        };
        loader.set(setting, text, setting.option());
    }
    loader.expand_paths(variables);
    loader.check_numbers(&settings);
    loader.check_disk_limits();
    loader.follow_memory(memory);
    loader.find_unknown(&settings, variables);
    ensure!(loader.problems.is_empty(), loader.problems.join("\n"));
    Ok((loader.config, loader.warnings))
}

#[derive(Default)]
struct Loader {
    config: ServerConfig,
    /// Where each setting was set that counts, for messages.
    origins: BTreeMap<&'static str, String>,
    problems: Vec<String>,
    warnings: Vec<String>,
}

impl Loader {
    /// Reads a file, which must not have anything else than settings.
    fn read_file(&mut self, path: &Path) -> anyhow::Result<()> {
        let contents = std::fs::read_to_string(path)?;
        let settings = settings();
        // An error about this line would repeat it.
        ensure!(
            !contents.lines().any(|line| is_password(line, &settings)),
            "it contains a password. Such files are often shared, so put it in a file of its own, and name that \
             with password_file"
        );
        let table = DeTable::parse(&contents)?;
        let mut entries: Vec<_> = table.get_ref().iter().collect();
        entries.sort_by_key(|(name, _)| name.span().start);
        let path = path.display();
        for (name, value) in entries {
            let before = &contents[..name.span().start];
            let line = before.matches('\n').count() + 1;
            let name = name.get_ref();
            let Some(setting) = settings.iter().find(|setting| setting.name == name) else {
                if let Some((_, reason)) = RETIRED.iter().find(|(retired, _)| *retired == name) {
                    self.warnings.push(format!(
                        "{name} in line {line} of {path} no longer has an effect: {reason}"
                    ));
                    continue;
                }
                let hint = if matches!(value.get_ref(), DeValue::Table(_)) {
                    ". Settings don't belong to a section, so write them without one".to_owned()
                } else {
                    did_you_mean(name, &settings, |setting| setting.name.to_owned())
                };
                self.problems.push(format!(
                    "{name:?} in line {line} of {path} is not a setting{hint}"
                ));
                continue;
            };
            let text = match (setting.field.kind(), value.get_ref()) {
                (Kind::Text(_), DeValue::String(text)) => Some(text.to_string()),
                (Kind::Number, DeValue::String(text)) if setting.is_size => Some(text.to_string()),
                (Kind::Switch, DeValue::Boolean(value)) => Some(value.to_string()),
                (Kind::Text(_), DeValue::Array(items)) if setting.is_list => {
                    let texts: Option<Vec<String>> = items
                        .iter()
                        .map(|item| match item.get_ref() {
                            DeValue::String(text) => Some(text.to_string()),
                            _ => None,
                        })
                        .collect();
                    texts.map(|texts| texts.join(","))
                }
                (Kind::Number, DeValue::Integer(number)) => {
                    let number = u64::from_str_radix(number.as_str(), number.radix());
                    number.ok().map(|number| number.to_string())
                }
                _ => None,
            };
            let origin = format!("{name} in line {line} of {path}");
            self.set(setting, text.as_ref().map(OsStr::new), origin);
        }
        Ok(())
    }

    /// Sets a setting, or remembers that the place has no possible value for it.
    fn set(&mut self, setting: &Setting, text: Option<&OsStr>, origin: String) {
        if setting.name == "durability" && text == Some(OsStr::new(Durability::OLD_FAST_NAME)) {
            self.warnings.push(format!(
                "{origin} is {:?}, the old name of \"fast\", which means the same. Write \"fast\" instead",
                Durability::OLD_FAST_NAME
            ));
        }
        if text
            .and_then(|text| setting.set(&mut self.config, text))
            .is_none()
        {
            let values = setting.values();
            self.problems.push(format!("{origin} must be {values}"));
        }
        self.origins.insert(setting.name, origin);
    }

    /// Replaces `~` in the paths that are used in the end.
    fn expand_paths(&mut self, variables: &BTreeMap<OsString, OsString>) {
        let mut expand = |name, path: &mut PathBuf| match expand_home(path.clone(), variables) {
            Ok(expanded) => *path = expanded,
            Err(problem) => {
                let origin = self.origins.get(name).map_or(name, String::as_str);
                self.problems.push(format!("{origin} {problem}"));
            }
        };
        expand("data_dir", &mut self.config.data_dir);
        if let Some(path) = &mut self.config.password_file {
            expand("password_file", path);
        }
        if let Some(path) = &mut self.config.audit.file {
            expand("audit_file", path);
        }
    }

    /// Checks the numbers that are used in the end. Others don't matter.
    fn check_numbers(&mut self, settings: &[Setting]) {
        for setting in settings {
            let Some(origin) = self.origins.get(setting.name) else {
                continue;
            };
            let Ok(number) = setting.field.show(&mut self.config).parse::<u64>() else {
                continue;
            };
            if number < setting.least {
                let values = setting.values();
                self.problems.push(format!("{origin} must be {values}"));
            } else if let Some((unwise, effect)) = &setting.unwise
                && unwise.contains(&number)
            {
                self.warnings
                    .push(format!("{origin} is very low: {effect}"));
            }
        }
    }

    /// The warning about the disk must not come second.
    fn check_disk_limits(&mut self) {
        if let (false, Some(warn), Some(min)) = (
            self.config.engine.disk.are_ordered(),
            self.origins.get("warn_free_disk_bytes"),
            self.origins.get("min_free_disk_bytes"),
        ) {
            self.problems.push(format!(
                "{warn} must be at least as large as {min}, or 0 for no warning"
            ));
        }
    }

    /// Lowers the limits for memory that aren't set, if the machine or container has little. A number that was set
    /// always counts, and the defaults are never raised.
    fn follow_memory(&mut self, memory: Option<u64>) {
        let Some(memory) = memory else {
            return;
        };
        let follow = |part: u64| (memory / part).max(LEAST_FOLLOWED_BYTES);
        let mut lowered = Vec::new();
        if !self.origins.contains_key("max_memory_bytes") {
            let limit = &mut self.config.engine.limits.memory.total_bytes;
            let followed = usize::try_from(follow(MEMORY_PART)).unwrap_or(usize::MAX);
            if followed < *limit {
                *limit = followed;
                lowered.push(format!("max_memory_bytes to {} MiB", followed >> 20));
            }
        }
        if !self.origins.contains_key("max_query_memory_bytes") {
            let limit = &mut self.config.limits.query.max_memory_bytes;
            let followed = follow(QUERY_MEMORY_PART);
            if followed < *limit {
                *limit = followed;
                lowered.push(format!("max_query_memory_bytes to {} MiB", followed >> 20));
            }
        }
        // This isn't a setting, so it isn't in the note either.
        let waiting = &mut self.config.limits.max_waiting_bytes;
        *waiting = (*waiting).min(usize::try_from(follow(WAITING_PART)).unwrap_or(usize::MAX));
        if !lowered.is_empty() {
            self.config.memory_note = Some(format!(
                "Nova lowered {}, because this process can use {} MiB of memory",
                lowered.join(" and "),
                memory >> 20
            ));
        }
    }

    /// Finds variables that look like settings but aren't, such as those with a spelling mistake.
    fn find_unknown(&mut self, settings: &[Setting], variables: &BTreeMap<OsString, OsString>) {
        for name in variables.keys() {
            let name = name.to_string_lossy();
            let is_known = settings.iter().any(|setting| setting.variable() == name)
                || OTHER_VARIABLES.contains(&&*name)
                || OTHER_PREFIXES.iter().any(|prefix| name.starts_with(prefix));
            let retired = RETIRED
                .iter()
                .find(|(setting, _)| format!("NOVA_{}", setting.to_ascii_uppercase()) == name);
            if let Some((_, reason)) = retired {
                let name = name.escape_debug();
                self.warnings.push(format!(
                    "the environment variable {name} no longer has an effect: {reason}"
                ));
            } else if name.starts_with("NOVA_") && !is_known {
                let hint = did_you_mean(&name["NOVA_".len()..], settings, Setting::variable);
                let name = name.escape_debug();
                self.warnings.push(format!(
                    "the environment variable {name} has no effect, because there is no such setting{hint}"
                ));
            }
        }
    }
}

/// Names that other programs use for settings that Nova has too.
const OTHER_NAMES: [(&str, &str); 5] = [
    ("port", "listen"),
    ("host", "listen"),
    ("bind", "listen"),
    ("address", "listen"),
    ("dir", "data_dir"),
];

/// Returns the end of an error about a name that isn't one of a setting, if it resembles one of them.
fn did_you_mean(wrong: &str, settings: &[Setting], show: impl Fn(&Setting) -> String) -> String {
    let wrong = wrong.to_ascii_lowercase().replace('-', "_");
    // Anything longer isn't a spelling mistake, and comparing it takes longer.
    if wrong.len() > 64 {
        return String::new();
    }
    let other = OTHER_NAMES.iter().find(|(name, _)| *name == wrong);
    let closest = settings
        .iter()
        .map(|setting| {
            let is_other = other.is_some_and(|(_, name)| *name == setting.name);
            let distance = if is_other {
                0
            } else {
                distance(&wrong, setting.name)
            };
            (distance, setting)
        })
        .min_by_key(|(distance, _)| *distance);
    match closest {
        // Short names resemble each other by chance.
        Some((distance, setting)) if distance <= 2 && distance * 4 <= setting.name.len() => {
            format!(". Did you mean {}?", show(setting))
        }
        _ => String::new(),
    }
}

/// Returns how many characters have to be added, removed, or replaced to turn one text into another.
fn distance(left: &str, right: &str) -> usize {
    let right: Vec<_> = right.chars().collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (index, left) in left.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = index + 1;
        for (column, right) in right.iter().enumerate() {
            let replaced = diagonal + usize::from(left != *right);
            diagonal = row[column + 1];
            row[column + 1] = replaced.min(diagonal + 1).min(row[column] + 1);
        }
    }
    row[right.len()]
}

/// Returns whether a line of a configuration file sets a password. No setting does: those whose names have the word are
/// about a file with one, or about going without.
fn is_password(line: &str, settings: &[Setting]) -> bool {
    line.split_once('=').is_some_and(|(key, _)| {
        let key = key.trim().trim_matches(['"', '\'']);
        key.to_ascii_lowercase().contains("password")
            && !settings.iter().any(|setting| setting.name == key)
    })
}

#[cfg(test)]
mod tests;
