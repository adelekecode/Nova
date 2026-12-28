use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf, time::Duration};

use clap::Command;
use nova_engine::{DiskLimits, Durability, EngineLimits, IndexLimits, MemoryLimits};
use nova_query::Limits;
use nova_types::Retention;

use super::{
    AuditSettings, EngineOptions, IncompleteAnswers, Kind, Loader, ServerConfig, ServerLimits,
    UNITS, add_options, did_you_mean, load_config, load_config_with, settings,
};

type Change = fn(&mut ServerConfig);

/// Every setting, with two values and what the second one does. **Existing files, environments, and options
/// depend on all of this**, so only add to it. A setting that no longer has an effect moves to `RETIRED`, so that
/// files and environments with it still work.
#[rustfmt::skip]
const SETTINGS: [(&str, &str, &str, Change); 34] = [
    ("listen", "a:1", "b:2", |config| config.listen = "b:2".into()),
    ("data_dir", "/a", "/b", |config| config.data_dir = "/b".into()),
    ("backup_dir", "/a", "/b", |config| config.backup_dir = Some("/b".into())),
    ("audit_memory_bytes", "70000", "80000", |config| config.audit.memory_bytes = 80_000),
    ("audit_file", "/a", "/b", |config| config.audit.file = Some("/b".into())),
    ("audit_file_bytes", "70000", "80000", |config| config.audit.file_bytes = 80_000),
    ("status_listen", "a:1", "b:2", |config| config.status_listen = Some("b:2".into())),
    ("http_listen", "a:1", "b:2", |config| config.http_listen = Some("b:2".into())),
    ("http_max_body_bytes", "2000", "3000", |config| config.http_max_body_bytes = 3_000),
    ("password_file", "/a", "/b", |config| config.password_file = Some("/b".into())),
    ("allow_without_password", "false", "true", |config| config.allow_without_password = true),
    ("no_banner", "false", "true", |config| config.no_banner = true),
    ("durability", "always", "fast", |config| config.engine.durability = Durability::Fast),
    ("max_unsynced_ms", "1", "2", |config| config.engine.max_unsynced = millis(2)),
    ("retention", "1d", "2s", |config| config.engine.retention = Some(Retention::from_millis(2_000))),
    ("expiry_delay_ms", "1", "2", |config| config.engine.expiry_delay = millis(2)),
    ("warn_free_disk_bytes", "1", "2", |config| config.engine.disk.warn_free_bytes = Some(2)),
    ("min_free_disk_bytes", "1", "2", |config| config.engine.disk.min_free_bytes = Some(2)),
    ("max_connections", "1", "2", |config| config.limits.max_connections = 2),
    ("max_request_bytes", "10", "20", |config| config.limits.max_request_bytes = 20),
    ("client_idle_timeout_ms", "1", "2", |config| config.limits.client_idle_timeout = millis(2)),
    ("max_series", "1", "2", |config| config.engine.limits.series.series = 2),
    ("max_series_per_metric", "1", "2", |config| config.engine.limits.series.series_per_metric = 2),
    ("max_values_per_label", "1", "2", |config| config.engine.limits.series.values_per_label = 2),
    ("max_memory_bytes", "1", "2", |config| config.engine.limits.memory.total_bytes = 2),
    ("max_segment_points", "1", "2", |config| config.engine.limits.memory.segment_points = 2),
    ("max_segment_bytes", "1", "2", |config| config.engine.limits.memory.segment_bytes = 2),
    ("max_segment_age_ms", "1", "2", |config| config.engine.limits.memory.segment_age = millis(2)),
    ("max_concurrent_queries", "1", "2", |config| config.limits.max_concurrent_queries = Some(2)),
    ("max_query_series", "1", "2", |config| config.limits.query.max_series = 2),
    ("max_query_scanned_points", "1", "2", |config| config.limits.query.max_points_scanned = 2),
    ("max_query_result_points", "1", "2", |config| config.limits.query.max_result_points = 2),
    ("max_query_memory_bytes", "1", "2", |config| config.limits.query.max_memory_bytes = 2),
    ("query_timeout_ms", "1", "2", |config| config.limits.query.timeout = millis(2)),
];

const fn millis(number: u64) -> Duration {
    Duration::from_millis(number)
}

/// Loads a configuration from the contents of a file, environment variables, and options.
fn load(
    file: Option<&str>,
    variables: &[(&str, &str)],
    options: &[&str],
) -> anyhow::Result<ServerConfig> {
    load_all(file, variables, options).map(|(config, _)| config)
}

/// Does the same as [`load`], and also returns the warnings.
fn load_all(
    file: Option<&str>,
    variables: &[(&str, &str)],
    options: &[&str],
) -> anyhow::Result<(ServerConfig, Vec<String>)> {
    load_on(file, variables, options, None)
}

/// Does the same as [`load_all`] on a machine with this much memory.
fn load_on(
    file: Option<&str>,
    variables: &[(&str, &str)],
    options: &[&str],
    memory: Option<u64>,
) -> anyhow::Result<(ServerConfig, Vec<String>)> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nova.toml");
    if let Some(file) = file {
        std::fs::write(&path, file).unwrap();
    }
    let program = Command::new("test").no_binary_name(true);
    let program = program.subcommands(["check-config", "other"].map(Command::new));
    let program = add_options(program);
    let options = program.try_get_matches_from(options)?;
    let variables = variables.iter();
    let variables = variables.map(|(name, value)| (name.into(), value.into()));
    load_config_with(file.map(|_| &*path), &variables.collect(), &options, memory)
}

/// Returns the names of a setting as an environment variable and as an option.
fn names(setting: &str) -> (String, String) {
    (
        format!("NOVA_{}", setting.to_uppercase()),
        format!("--{}", setting.replace('_', "-")),
    )
}

/// Returns the line that gives a setting a value in a file. Only numbers and switches need no quotes.
fn line(setting: &str, value: &str) -> String {
    if value.parse::<u64>().is_ok() || value.parse::<bool>().is_ok() {
        format!("{setting} = {value}")
    } else {
        format!("{setting} = {value:?}")
    }
}

#[test]
fn defaults_stay_the_same() {
    let defaults = ServerConfig {
        listen: "127.0.0.1:7422".into(),
        data_dir: "./nova-data".into(),
        backup_dir: None,
        audit: AuditSettings {
            memory_bytes: 1_048_576,
            file: None,
            file_bytes: 67_108_864,
        },
        status_listen: None,
        http_listen: None,
        http_max_body_bytes: 4_194_304,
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
        limits: ServerLimits {
            max_connections: 10_000,
            max_request_bytes: 262_144,
            client_idle_timeout: millis(60_000),
            shutdown_grace: millis(5_000),
            max_concurrent_queries: None,
            query: Limits {
                max_series: 10_000,
                max_points_scanned: 50_000_000,
                max_result_points: 1_000_000,
                max_memory_bytes: 268_435_456,
                timeout: millis(30_000),
            },
            incomplete_answers: IncompleteAnswers::Answer,
            max_waiting_bytes: 134_217_728,
        },
        engine: EngineOptions {
            limits: EngineLimits {
                series: IndexLimits {
                    series: 1_000_000,
                    series_per_metric: 100_000,
                    values_per_label: 100_000,
                },
                memory: MemoryLimits {
                    total_bytes: 2_147_483_648,
                    segment_points: 1_000_000,
                    segment_bytes: 67_108_864,
                    segment_age: millis(10_000),
                },
            },
            durability: Durability::Fast,
            max_unsynced: millis(1_000),
            retention: None,
            expiry_delay: millis(600_000),
            disk: DiskLimits {
                warn_free_bytes: None,
                min_free_bytes: None,
            },
            replication: None,
            is_following: false,
            give_up_hours: Some(168),
        },
        memory_note: None,
        replication: crate::ReplicationSettings::default(),
    };
    assert_eq!(load(None, &[], &[]).unwrap(), defaults);
    assert_eq!(load(Some(""), &[], &[]).unwrap(), defaults);
}

/// Returns the two limits for memory, and the note, on a machine with this much memory.
fn memory_limits(file: &str, memory: Option<u64>) -> (usize, u64, Option<String>) {
    let (config, warnings) = load_on(Some(file), &[], &[], memory).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    let total = config.engine.limits.memory.total_bytes;
    (
        total,
        config.limits.query.max_memory_bytes,
        config.memory_note,
    )
}

#[test]
fn limits_for_memory_follow_a_machine_with_little() {
    const MIB: u64 = 1 << 20;
    let defaults = (2_147_483_648, 268_435_456, None);
    // Nothing changes where Nova doesn't know the memory, and limits are never raised.
    assert_eq!(memory_limits("", None), defaults);
    assert_eq!(memory_limits("", Some(64 << 30)), defaults);
    assert_eq!(memory_limits("", Some(8 << 30)), defaults);

    let note = |text: &str| Some(format!("Nova lowered {text}"));
    assert_eq!(
        memory_limits("", Some(1 << 30)),
        (
            268_435_456,
            32 * MIB,
            note(
                "max_memory_bytes to 256 MiB and max_query_memory_bytes to 32 MiB, because this process can use 1024 MiB of memory"
            )
        )
    );
    // Below 8 GiB, both are lowered, so that all limits together stay within half of the memory.
    assert_eq!(
        memory_limits("", Some(6 << 30)),
        (
            1_610_612_736,
            192 * MIB,
            note(
                "max_memory_bytes to 1536 MiB and max_query_memory_bytes to 192 MiB, because this process can use 6144 MiB of memory"
            )
        )
    );
    // Never below 16 MiB, which can hardly work.
    let (total, query, _) = memory_limits("", Some(32 * MIB));
    assert_eq!((total, query), (16 << 20, 16 * MIB));

    // Answers that wait for clients, and requests over HTTP, follow too.
    let waiting = |memory| {
        load_on(None, &[], &[], memory)
            .unwrap()
            .0
            .limits
            .max_waiting_bytes
    };
    assert_eq!(waiting(None), 128 << 20);
    assert_eq!(waiting(Some(64 << 30)), 128 << 20);
    assert_eq!(waiting(Some(1 << 30)), 64 << 20);
    assert_eq!(waiting(Some(32 * MIB)), 16 << 20);

    // A number that was set always counts, also if it is the default.
    assert_eq!(
        memory_limits("max_memory_bytes = \"2GiB\"", Some(1 << 30)),
        (
            2_147_483_648,
            32 * MIB,
            note(
                "max_query_memory_bytes to 32 MiB, because this process can use 1024 MiB of memory"
            )
        )
    );
    let file = "max_memory_bytes = \"4GiB\"\nmax_query_memory_bytes = \"1GiB\"";
    assert_eq!(memory_limits(file, Some(1 << 30)), (4 << 30, 1 << 30, None));
}

/// Options win over the environment, which wins over the file.
#[test]
fn every_setting_keeps_its_names_and_the_order_of_places() {
    for (setting, other, value, change) in SETTINGS {
        let mut expected = ServerConfig::default();
        change(&mut expected);
        let (variable, option) = names(setting);
        let (ignored, used) = (line(setting, other), line(setting, value));
        let is_switch = value == "true";
        let options = if is_switch {
            vec![&*option]
        } else {
            vec![&*option, value]
        };
        for (places, file, variables, options) in [
            ("file", &used, vec![], vec![]),
            ("variable", &ignored, vec![(&*variable, value)], vec![]),
            ("option", &ignored, vec![(&*variable, other)], options),
        ] {
            let found = load(Some(file), &variables, &options).unwrap();
            assert_eq!(found, expected, "{setting} from the {places}");
        }
    }
}

#[test]
fn values_can_be_written_in_the_usual_ways() {
    for (text, value) in [
        ("YES", true),
        ("on", true),
        ("1", true),
        ("No", false),
        ("off", false),
        ("0", false),
    ] {
        let found = load(Some("no_banner = true"), &[("NOVA_NO_BANNER", text)], &[]).unwrap();
        assert_eq!(found.no_banner, value, "{text}");
    }
    let largest = u64::MAX.to_string();
    for (text, value) in [
        ("+5", 5),
        ("0x1F", 31),
        ("0o17", 15),
        ("0b11", 3),
        ("1_000", 1_000),
        (&largest, u64::MAX),
    ] {
        let found = load(Some(&format!("expiry_delay_ms = {text}")), &[], &[]).unwrap();
        assert_eq!(found.engine.expiry_delay, millis(value), "{text}");
    }
    for (text, value) in [("+5", 5), ("007", 7), (&largest, u64::MAX)] {
        let found = load(None, &[("NOVA_EXPIRY_DELAY_MS", text)], &[]).unwrap();
        assert_eq!(found.engine.expiry_delay, millis(value), "{text}");
        let found = load(None, &[], &["--expiry-delay-ms", text]).unwrap();
        assert_eq!(found.engine.expiry_delay, millis(value), "{text}");
    }
    let found = load(None, &[("NOVA_RETENTION", "Forever")], &[]).unwrap();
    assert_eq!(found.engine.retention, Some(Retention::FOREVER));
}

#[test]
fn sizes_can_have_a_unit() {
    let bytes = |config: ServerConfig| config.engine.limits.memory.total_bytes;
    for (text, expected) in [
        ("1000", 1_000),
        ("64KiB", 65_536),
        ("3MiB", 3 << 20),
        ("2 GiB", 2 << 30),
        ("1kb", 1_000),
        ("5MB", 5_000_000),
        ("1GB", 1_000_000_000),
    ] {
        let file = format!("max_memory_bytes = {text:?}");
        assert_eq!(bytes(load(Some(&file), &[], &[]).unwrap()), expected);
        let variable = [("NOVA_MAX_MEMORY_BYTES", text)];
        assert_eq!(bytes(load(None, &variable, &[]).unwrap()), expected);
        let options = ["--max-memory-bytes", text];
        assert_eq!(bytes(load(None, &[], &options).unwrap()), expected);
    }
    for text in [
        "",
        "GiB",
        "1G",
        "1g",
        "1 B",
        "-1KB",
        "1.5GiB",
        "1  KB",
        " 1KB",
        "1KB ",
        "1_0KB",
        "1KBKB",
        "99999999999GiB",
    ] {
        let option = format!("--max-memory-bytes={text}");
        let file = format!("max_memory_bytes = {text:?}");
        for result in [load(None, &[], &[&option]), load(Some(&file), &[], &[])] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("also with a unit: KiB, MiB"), "{error}");
        }
    }
    // The number is what counts for the checks.
    assert!(load(None, &[], &["--max-request-bytes", "0KiB"]).is_err());
    // Other numbers have no units.
    assert!(load(None, &[], &["--max-series", "1KB"]).is_err());
    assert!(load(Some("max_series = \"1\""), &[], &[]).is_err());
}

#[test]
fn paths_can_start_in_the_home_directory() {
    let home = tempfile::tempdir().unwrap();
    let variables = [("HOME", home.path().to_str().unwrap())];
    let path = |path: &str| {
        let options = ["--data-dir", path, "--password-file", path];
        let config = load(None, &variables, &options).unwrap();
        assert_eq!(config.password_file.as_ref(), Some(&config.data_dir));
        config.data_dir
    };
    assert_eq!(path("~/nova/data"), home.path().join("nova/data"));
    assert_eq!(path("~"), home.path());
    for other in ["./~/nova", "a/~", "~other/nova", "/a"] {
        assert_eq!(path(other), PathBuf::from(other));
    }
    // The file can be there as well.
    std::fs::write(home.path().join("nova.toml"), "data_dir = \"~/a\"").unwrap();
    let options = add_options(Command::new("test")).get_matches_from(["test"]);
    let variables = variables.map(|(name, value)| (name.into(), value.into()));
    let file = Some("~/nova.toml".as_ref());
    let (config, _) = load_config(file, &variables.into(), &options).unwrap();
    assert_eq!(config.data_dir, home.path().join("a"));
}

/// Whoever runs it adds its name to a command that works, wherever that is easiest.
#[test]
fn every_option_can_follow_check_config() {
    for (setting, other, value, change) in SETTINGS {
        let mut expected = ServerConfig::default();
        change(&mut expected);
        let (_, option) = names(setting);
        let is_switch = value == "true";
        let after = if is_switch {
            vec!["check-config", &option]
        } else {
            vec!["check-config", &option, value]
        };
        assert_eq!(load(None, &[], &after).unwrap(), expected, "{setting}");
        if !is_switch {
            let both = [&[&*option, other][..], &after].concat();
            assert_eq!(load(None, &[], &both).unwrap(), expected, "{setting}");
        }
    }
    let wrong = ["check-config", "--max-connections", "0"];
    let error = load(None, &[], &wrong).unwrap_err().to_string();
    assert_eq!(error.lines().count(), 1, "{error}");
    // Options that have no effect on the others stay errors.
    assert!(load(None, &[], &["other", "--max-series", "1"]).is_err());
    assert!(load(None, &[], &["other", "--data-dir", "/a"]).is_ok());
}

#[test]
fn values_that_cannot_work_are_refused() {
    let file = "max_connections = 0\nno_banner = \"true\"\nlisten = 7422\n\nmax_conections = 5";
    let variables = [
        ("NOVA_MAX_REQUEST_BYTES", "4"),
        ("NOVA_MAX_SERIES", "hunter2"),
        ("NOVA_DURABILITY", "safe"),
        ("NOVA_DATA_DIR", ""),
    ];
    let options = [
        "--retention",
        "0d",
        "--max-unsynced-ms",
        "0",
        "--max-memory-bytes=1_000",
    ];
    let error = load(Some(file), &variables, &options).unwrap_err();
    // All at once, so that nobody has to start the server again after every correction.
    let expected = "\
no_banner in line 2 of nova.toml must be true or false
listen in line 3 of nova.toml must be a host and a port, such as 127.0.0.1:7422
\"max_conections\" in line 5 of nova.toml is not a setting. Did you mean max_connections?
NOVA_DATA_DIR must be a path
NOVA_DURABILITY must be always, group, or fast
NOVA_MAX_SERIES must be a whole number of at least 1
--retention must be forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y
--max-memory-bytes must be a whole number of at least 1, also with a unit: KiB, MiB, GiB, KB, MB, or GB
--max-unsynced-ms must be a whole number of at least 1
max_connections in line 1 of nova.toml must be a whole number of at least 1
NOVA_MAX_REQUEST_BYTES must be a whole number of at least 5, also with a unit: KiB, MiB, GiB, KB, MB, or GB";
    // Without the directory, which is another one each time.
    let error = format!("{error:#}");
    let words = error
        .split(' ')
        .map(|word| word.rsplit('/').next().unwrap());
    assert_eq!(words.collect::<Vec<_>>().join(" "), expected);
}

/// Many programs take 0 for "no limit", but Nova would refuse everything. Those that are left out have a use
/// for it: expired points are deleted without a delay, the disk isn't watched, idle clients make room for
/// others at once, and segments that can't be read are never given up.
#[test]
fn zero_is_only_accepted_where_it_has_a_meaning() {
    let settings = settings();
    let numbers = settings
        .iter()
        .filter(|setting| matches!(setting.field.kind(), Kind::Number));
    let accepted = numbers.filter(|setting| {
        let file = format!("{} = 0", setting.name);
        load(Some(&file), &[], &[]).is_ok()
    });
    assert_eq!(
        accepted.map(|setting| setting.name).collect::<Vec<_>>(),
        [
            "expiry_delay_ms",
            "warn_free_disk_bytes",
            "min_free_disk_bytes",
            "client_idle_timeout_ms",
            "max_segment_age_ms",
            "give_up_lost_files_days",
            "replication_log_bytes",
            "log_archive_max_bytes",
            "max_replica_lag_ms"
        ]
    );
}

/// What an option replaces can be out of range, but must still be a number.
#[test]
fn only_numbers_that_are_used_are_checked() {
    let one = ("NOVA_MAX_CONNECTIONS", "1");
    assert!(load(Some("max_connections = 0"), &[one], &[]).is_ok());
    assert!(load(Some("max_connections = -1"), &[one], &[]).is_err());
}

#[test]
fn a_disk_never_reaches_its_lower_limit_before_the_warning() {
    let found = |warn: u64, min: u64| {
        let (warn, min) = (warn.to_string(), min.to_string());
        let min = ("NOVA_MIN_FREE_DISK_BYTES", &*min);
        load(None, &[min], &["--warn-free-disk-bytes", &warn]).map(|config| config.engine.disk)
    };
    for (warn, min) in [(2, 1), (1, 1), (0, 1), (1, 0)] {
        let expected = DiskLimits {
            warn_free_bytes: Some(warn),
            min_free_bytes: Some(min),
        };
        assert_eq!(found(warn, min).unwrap(), expected);
    }
    assert_eq!(
        found(1, 2).unwrap_err().to_string(),
        "--warn-free-disk-bytes must be at least as large as NOVA_MIN_FREE_DISK_BYTES, or 0 for no warning"
    );
}

#[test]
fn every_number_has_a_smallest_one() {
    for setting in settings() {
        if !matches!(setting.field.kind(), Kind::Number) {
            continue;
        }
        let name = setting.name;
        let found = |number: u64| load(Some(&format!("{name} = {number}")), &[], &[]);
        assert!(found(setting.least).is_ok(), "{name}");
        assert!(found(u64::from(u32::MAX)).is_ok(), "{name}");
        if let Some(less) = setting.least.checked_sub(1) {
            assert!(found(less).unwrap_err().to_string().contains(name));
        }
    }
}

#[test]
fn probable_mistakes_are_reported() {
    let warnings = |variables: &[(&str, &str)], options: &[&str]| {
        let (_, warnings) = load_all(None, variables, options).unwrap();
        warnings
    };
    assert_eq!(warnings(&[], &[]), [""; 0]);
    let others = [
        ("NOVA_PASSWORD", "hunter2"),
        ("NOVA_PORT_7422_TCP_ADDR", "10.0.0.1"),
        ("NOVA_SERVICE_HOST", "10.0.0.1"),
        ("NOVA_TEST_DISK", "/mnt"),
        ("NOVA_CLI_HISTORY", "/tmp/history"),
        ("NOVAX", "1"),
        ("PATH", "/bin"),
    ];
    assert_eq!(warnings(&others, &[]), [""; 0]);
    assert_eq!(
        warnings(
            &[
                ("NOVA_PASWORD", "hunter2"),
                ("NOVA_MAX_MEMORY_BYTES", "1MiB")
            ],
            &["--client-idle-timeout-ms", "0"]
        ),
        [
            "--client-idle-timeout-ms is very low: clients with a slow connection can lose it",
            "NOVA_MAX_MEMORY_BYTES is very low: writes can be refused because there is no room for them",
            "the environment variable NOVA_PASWORD has no effect, because there is no such setting",
        ]
    );
}

/// An up-to-date replica is up to a second behind while nothing is written, so a lower limit for `/ready` makes it come
/// and go. 0 sets no limit.
#[test]
fn a_replica_lag_limit_below_a_second_is_reported() {
    let warnings = |value: &str| {
        let (_, warnings) = load_all(None, &[("NOVA_MAX_REPLICA_LAG_MS", value)], &[]).unwrap();
        warnings
    };
    assert_eq!(
        warnings("500"),
        [
            "NOVA_MAX_REPLICA_LAG_MS is very low: a replica that is up to date is up to a second behind while nothing \
             is written, since its primary says where it is once a second, so /ready can answer 503 for part of each \
             second"
        ]
    );
    for value in ["0", "1000", "5000"] {
        assert_eq!(warnings(value), [""; 0], "{value}");
    }
}

/// Scripts that also start older versions of Nova still set them.
#[test]
fn settings_that_no_longer_have_an_effect_are_only_a_warning() {
    let file = "listen = \"a:1\"\nmax_new_series_per_second = 0";
    let (config, warnings) = load_all(Some(file), &[], &[]).unwrap();
    assert_eq!(config.listen, "a:1");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    // Without the directory, which is another one each time.
    let (place, reason) = warnings[0]
        .split_once(" no longer has an effect: ")
        .unwrap();
    assert!(
        place.starts_with("max_new_series_per_second in line 2 of "),
        "{place}"
    );
    assert!(place.ends_with("/nova.toml"), "{place}");
    assert_eq!(
        reason,
        "Nova doesn't limit how fast series are created, only the memory that they take (max_memory_bytes, \
         max_series)"
    );
}

#[test]
fn variables_that_no_longer_have_an_effect_are_only_a_warning() {
    let variables = [("NOVA_MAX_NEW_SERIES_PER_SECOND", "0")];
    let (config, warnings) = load_all(None, &variables, &[]).unwrap();
    assert_eq!(config, ServerConfig::default());
    assert_eq!(
        warnings,
        [
            "the environment variable NOVA_MAX_NEW_SERIES_PER_SECOND no longer has an effect: Nova doesn't limit \
             how fast series are created, only the memory that they take (max_memory_bytes, max_series)"
        ]
    );
}

#[test]
fn names_with_a_mistake_are_corrected() {
    let error = load(Some("[server]\nlisten = \"a:1\""), &[], &[]).unwrap_err();
    assert!(format!("{error:#}").contains("don't belong to a section"));
    let (_, warnings) = load_all(None, &[("NOVA_MAX_SERIE", "1")], &[]).unwrap();
    assert!(warnings[0].ends_with("no such setting. Did you mean NOVA_MAX_SERIES?"));
    let hint = |wrong| did_you_mean(wrong, &settings(), |setting| setting.name.to_owned());
    for (wrong, expected) in [
        ("lisen", "listen"),
        ("max-series", "max_series"),
        ("MAX_SERIE", "max_series"),
        ("retention_", "retention"),
        ("statuslisten", "status_listen"),
        ("port", "listen"),
    ] {
        assert_eq!(hint(wrong), format!(". Did you mean {expected}?"));
    }
    for wrong in ["", "x", "lift", "threads", "hunter2", &"listen".repeat(100)] {
        assert_eq!(hint(wrong), "", "{wrong}");
    }
}

/// What `nova-cli` and `nova-bench` read must not look like a mistake in the environment of the server.
#[test]
fn variables_of_other_programs_are_known() {
    let sources = [
        include_str!("../../../cli/src/arguments.rs"),
        include_str!("../../../bench/src/main.rs"),
        include_str!("../../../../Dockerfile"),
        include_str!("../../../../compose.yaml"),
    ];
    let words = sources
        .iter()
        .flat_map(|source| source.split(|letter: char| letter != '_' && !letter.is_alphanumeric()));
    let names: Vec<_> = words.filter(|word| word.starts_with("NOVA_")).collect();
    assert!(
        names.contains(&"NOVA_HOST") && names.contains(&"NOVA_COMMIT"),
        "{names:?}"
    );
    for name in names {
        let mut loader = Loader::default();
        loader.find_unknown(&settings(), &BTreeMap::from([(name.into(), "x".into())]));
        assert_eq!(loader.warnings, [""; 0]);
    }
}

#[test]
fn the_documentation_has_every_setting() {
    let mut table =
        String::from("| Setting | Default | Values | Meaning |\n| --- | --- | --- | --- |\n");
    let mut defaults = ServerConfig::default();
    for setting in settings() {
        let (name, values, help) = (setting.name, setting.values(), setting.help);
        let mut default = setting.field.show(&mut defaults);
        if setting.is_size
            && let Ok(bytes) = default.parse::<u64>()
            && bytes > 0
        {
            // The largest one that has no fraction.
            let units = UNITS.iter().filter(|(_, size)| bytes.is_multiple_of(*size));
            let (unit, size) = units.max_by_key(|(_, size)| size).unwrap();
            default = format!("{}{unit}", bytes / size);
        }
        // Between these marks, it would look like something that one can write.
        let mark = if default == "not set" { "" } else { "`" };
        let _ = writeln!(
            table,
            "| `{name}` | {mark}{default}{mark} | {values} | {help} |"
        );
    }
    // Nothing more than that, such as a setting that is gone.
    table.push('\n');
    let documentation = include_str!("../../../../docs/OPERATIONS.md");
    assert!(
        documentation.contains(&table),
        "docs/OPERATIONS.md needs this table:\n\n{table}"
    );
}

fn settings_with(part: &str) -> Vec<&'static str> {
    let names = settings().into_iter().map(|setting| setting.name);
    let names: Vec<_> = names.filter(|name| name.contains(part)).collect();
    assert!(names.len() >= 3, "{names:?}");
    names
}

#[test]
fn a_config_file_names_the_password_file_but_holds_no_password() {
    let settings = "password_file = \"/run/secrets/nova\"\nallow_without_password = true";
    let config = load(Some(settings), &[], &[]).unwrap();
    assert_eq!(
        config.password_file,
        Some(PathBuf::from("/run/secrets/nova"))
    );
    assert!(config.allow_without_password);

    // The same goes for every other setting that names such a file, such as those of a replica and a voter.
    for setting in settings_with("password_file") {
        let path = "/run/secrets/nova";
        let by_file = load(Some(&format!("{setting} = \"{path}\"")), &[], &[]).unwrap();
        let variable = format!("NOVA_{}", setting.to_uppercase());
        assert_eq!(by_file, load(None, &[(&variable, path)], &[]).unwrap());
        assert_ne!(by_file, load(None, &[], &[]).unwrap(), "{setting}");
    }

    for line in [
        "password = \"hunter2\"",
        "  \"Password\"=hunter2",
        "nova_password = 'hunter2",
        "primary_password = 'hunter2'",
        "voters_password = 'hunter2'",
    ] {
        let file = format!("listen = \"127.0.0.1:1\"\n{line}");
        let error = format!("{:#}", load(Some(&file), &[], &[]).unwrap_err());
        assert!(error.contains("password_file"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
}

#[test]
fn the_old_name_of_fast_still_works_with_a_warning() {
    let (config, warnings) = load_all(None, &[], &[]).unwrap();
    assert_eq!(
        (config.engine.durability, warnings.len()),
        (Durability::Fast, 0)
    );
    for (variables, options, origin) in [
        (
            &[("NOVA_DURABILITY", "unsafe")][..],
            &[][..],
            "NOVA_DURABILITY",
        ),
        (&[], &["--durability", "unsafe"][..], "--durability"),
    ] {
        let (config, warnings) = load_all(None, variables, options).unwrap();
        assert_eq!(config.engine.durability, Durability::Fast);
        let expected = format!(
            "{origin} is \"unsafe\", the old name of \"fast\", which means the same. Write \"fast\" instead"
        );
        assert_eq!(warnings, [expected]);
    }
    let (config, warnings) = load_all(Some("durability = \"unsafe\""), &[], &[]).unwrap();
    assert_eq!(config.engine.durability, Durability::Fast);
    assert!(
        warnings[0].contains("the old name of \"fast\""),
        "{warnings:?}"
    );
    // Group and always stay as they were.
    let config = load(None, &[("NOVA_DURABILITY", "group")], &[]).unwrap();
    assert_eq!(config.engine.durability, Durability::Group);
}
