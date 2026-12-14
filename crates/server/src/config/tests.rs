use std::{ffi::OsString, path::PathBuf, time::Duration};

use clap::{Args, Command, FromArgMatches};
use nova_engine::{Durability, EngineLimits, IndexLimits, MemoryLimits};
use nova_query::Limits;
use nova_types::Retention;

use super::{
    ConfigArguments, EngineOptions, ServerConfig, ServerConfigOverrides, ServerLimits,
    load_server_config, read_config_file, resolve_server_config,
};

type Change = fn(&mut ServerConfig);

/// Every setting, with two values and what the second one does. **Existing files, environments, and options
/// depend on all of this**, so only add to it.
#[rustfmt::skip]
const SETTINGS: [(&str, &str, &str, Change); 25] = [
    ("listen", "a:1", "b:2", |config| config.listen = "b:2".into()),
    ("data_dir", "/a", "/b", |config| config.data_dir = "/b".into()),
    ("status_listen", "a:1", "b:2", |config| config.status_listen = Some("b:2".into())),
    ("password_file", "/a", "/b", |config| config.password_file = Some("/b".into())),
    ("allow_without_password", "false", "true", |config| config.allow_without_password = true),
    ("no_banner", "false", "true", |config| config.no_banner = true),
    ("durability", "always", "unsafe", |config| config.engine.durability = Durability::Unsafe),
    ("max_unsynced_ms", "1", "2", |config| config.engine.max_unsynced = millis(2)),
    ("retention", "1d", "2s", |config| config.engine.retention = Retention::from_millis(2_000)),
    ("expiry_delay_ms", "1", "2", |config| config.engine.expiry_delay = millis(2)),
    ("max_connections", "1", "2", |config| config.limits.max_connections = 2),
    ("max_request_bytes", "10", "20", |config| config.limits.max_request_bytes = 20),
    ("client_idle_timeout_ms", "1", "2", |config| config.limits.client_idle_timeout = millis(2)),
    ("max_series", "1", "2", |config| config.engine.limits.series.series = 2),
    ("max_series_per_metric", "1", "2", |config| config.engine.limits.series.series_per_metric = 2),
    ("max_values_per_label", "1", "2", |config| config.engine.limits.series.values_per_label = 2),
    ("max_memory_bytes", "1", "2", |config| config.engine.limits.memory.total_bytes = 2),
    ("max_segment_points", "1", "2", |config| config.engine.limits.memory.segment_points = 2),
    ("max_segment_bytes", "1", "2", |config| config.engine.limits.memory.segment_bytes = 2),
    ("max_concurrent_queries", "1", "2", |config| config.limits.max_concurrent_queries = 2),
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
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nova.toml");
    if let Some(file) = file {
        std::fs::write(&path, file).unwrap();
    }
    let command = ConfigArguments::augment_args(Command::new("test").no_binary_name(true));
    let matches = command.try_get_matches_from(options)?;
    let options = ConfigArguments::from_arg_matches(&matches)?;
    let variable = |name: &str| {
        let found = variables.iter().find(|(known, _)| *known == name);
        found.map(|(_, value)| OsString::from(value))
    };
    load_server_config(file.map(|_| &*path), options.into(), &variable)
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
        status_listen: None,
        password_file: None,
        allow_without_password: false,
        no_banner: false,
        limits: ServerLimits {
            max_connections: 1_024,
            max_request_bytes: 262_144,
            client_idle_timeout: millis(60_000),
            shutdown_grace: millis(5_000),
            max_concurrent_queries: 4,
            query: Limits {
                max_series: 10_000,
                max_points_scanned: 50_000_000,
                max_result_points: 1_000_000,
                max_memory_bytes: 268_435_456,
                timeout: millis(30_000),
            },
        },
        engine: EngineOptions {
            limits: EngineLimits {
                series: IndexLimits {
                    series: 1_000_000,
                    series_per_metric: 100_000,
                    values_per_label: 100_000,
                },
                memory: MemoryLimits {
                    total_bytes: 1_073_741_824,
                    segment_points: 1_000_000,
                    segment_bytes: 67_108_864,
                },
            },
            durability: Durability::Group,
            max_unsynced: millis(1_000),
            retention: Retention::FOREVER,
            expiry_delay: millis(600_000),
        },
    };
    assert_eq!(load(None, &[], &[]).unwrap(), defaults);
    assert_eq!(load(Some(""), &[], &[]).unwrap(), defaults);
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
    assert_eq!(found.engine.retention, Retention::FOREVER);
}

#[test]
#[expect(clippy::too_many_lines, reason = "it lists every setting")]
fn resolves_config_with_documented_precedence() {
    let config = resolve_server_config(
        ServerConfigOverrides {
            listen: Some("127.0.0.1:7000".to_owned()),
            data_dir: Some(PathBuf::from("/config")),
            status_listen: Some("127.0.0.1:7001".to_owned()),
            password_file: Some(PathBuf::from("/config-password")),
            allow_without_password: Some(true),
            no_banner: Some(true),
            durability: Some(Durability::Always),
            max_unsynced_ms: Some(1),
            retention: Some(Retention::from_millis(1)),
            expiry_delay_ms: Some(1),
            max_connections: Some(10),
            max_request_bytes: Some(100),
            client_idle_timeout_ms: Some(1_000),
            max_series: Some(1),
            max_series_per_metric: Some(2),
            max_values_per_label: Some(3),
            max_memory_bytes: Some(1),
            max_segment_points: Some(2),
            max_segment_bytes: Some(3),
            max_concurrent_queries: Some(1),
            max_query_series: Some(2),
            max_query_scanned_points: Some(3),
            max_query_result_points: Some(4),
            max_query_memory_bytes: Some(5),
            query_timeout_ms: Some(6),
        },
        ServerConfigOverrides {
            listen: Some("127.0.0.1:8000".to_owned()),
            data_dir: Some(PathBuf::from("/env")),
            status_listen: Some("127.0.0.1:8001".to_owned()),
            password_file: Some(PathBuf::from("/env-password")),
            allow_without_password: Some(false),
            no_banner: Some(false),
            durability: Some(Durability::Unsafe),
            max_unsynced_ms: Some(2),
            retention: Some(Retention::from_millis(2)),
            expiry_delay_ms: Some(2),
            max_connections: Some(20),
            max_request_bytes: Some(200),
            client_idle_timeout_ms: Some(2_000),
            max_series: None,
            max_series_per_metric: Some(20),
            max_values_per_label: Some(30),
            max_memory_bytes: None,
            max_segment_points: Some(20),
            max_segment_bytes: Some(30),
            max_concurrent_queries: None,
            max_query_series: Some(20),
            max_query_scanned_points: None,
            max_query_result_points: Some(40),
            max_query_memory_bytes: None,
            query_timeout_ms: Some(60),
        },
        ServerConfigOverrides {
            listen: Some("127.0.0.1:9000".to_owned()),
            data_dir: None,
            status_listen: None,
            password_file: None,
            allow_without_password: None,
            no_banner: Some(true),
            durability: None,
            max_unsynced_ms: Some(3),
            retention: None,
            expiry_delay_ms: Some(3),
            max_connections: None,
            max_request_bytes: Some(300),
            client_idle_timeout_ms: None,
            max_series: None,
            max_series_per_metric: None,
            max_values_per_label: Some(300),
            max_memory_bytes: None,
            max_segment_points: None,
            max_segment_bytes: Some(300),
            max_concurrent_queries: None,
            max_query_series: None,
            max_query_scanned_points: Some(300),
            max_query_result_points: None,
            max_query_memory_bytes: None,
            query_timeout_ms: Some(600),
        },
    );

    assert_eq!(
        config,
        ServerConfig {
            listen: "127.0.0.1:9000".to_owned(),
            data_dir: PathBuf::from("/env"),
            status_listen: Some("127.0.0.1:8001".to_owned()),
            password_file: Some(PathBuf::from("/env-password")),
            allow_without_password: false,
            no_banner: true,
            limits: ServerLimits {
                max_connections: 20,
                max_request_bytes: 300,
                client_idle_timeout: Duration::from_millis(2_000),
                max_concurrent_queries: 1,
                query: Limits {
                    max_series: 20,
                    max_points_scanned: 300,
                    max_result_points: 40,
                    max_memory_bytes: 5,
                    timeout: Duration::from_millis(600),
                },
                ..ServerLimits::default()
            },
            engine: EngineOptions {
                limits: EngineLimits {
                    series: IndexLimits {
                        series: 1,
                        series_per_metric: 20,
                        values_per_label: 300,
                    },
                    memory: MemoryLimits {
                        total_bytes: 1,
                        segment_points: 20,
                        segment_bytes: 300,
                    },
                },
                durability: Durability::Unsafe,
                max_unsynced: Duration::from_millis(3),
                retention: Retention::from_millis(2),
                expiry_delay: Duration::from_millis(3),
            },
        }
    );
}

#[test]
fn reads_toml_config_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nova.toml");
    std::fs::write(
        &path,
        r#"
listen = "127.0.0.1:7777"
data_dir = "/tmp/nova-test"
no_banner = true
durability = "always"
retention = "30d"
expiry_delay_ms = 60000
max_connections = 64
max_request_bytes = 4096
client_idle_timeout_ms = 1234
max_series = 5000
"#,
    )
    .unwrap();

    let file = read_config_file(&path).unwrap();
    let config = resolve_server_config(
        file.into(),
        ServerConfigOverrides::default(),
        ServerConfigOverrides::default(),
    );

    assert_eq!(config.listen, "127.0.0.1:7777");
    assert_eq!(config.data_dir, PathBuf::from("/tmp/nova-test"));
    assert!(config.no_banner);
    assert_eq!(config.engine.durability, Durability::Always);
    assert_eq!(config.engine.retention, "30d".parse().unwrap());
    assert_eq!(config.engine.expiry_delay, Duration::from_secs(60));
    assert_eq!(config.limits.max_connections, 64);
    assert_eq!(config.limits.max_request_bytes, 4096);
    assert_eq!(config.engine.limits.series.series, 5000);
    assert_eq!(
        config.limits.client_idle_timeout,
        Duration::from_millis(1234)
    );

    std::fs::write(&path, "durability = \"safe\"").unwrap();
    let error = format!("{:#}", read_config_file(&path).unwrap_err());
    assert!(error.contains("always, group, or unsafe"), "{error}");
    std::fs::write(&path, "retention = \"0d\"").unwrap();
    let error = format!("{:#}", read_config_file(&path).unwrap_err());
    assert!(error.contains("a retention must be forever"), "{error}");
    std::fs::write(&path, "durability = \"unsafe\"\nmax_unsynced_ms = 0").unwrap();
    assert!(load_server_config(Some(&path), ServerConfigOverrides::default(), &|_| None).is_err());
}

#[test]
fn a_config_file_names_the_password_file_but_holds_no_password() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nova.toml");
    let settings = "password_file = \"/run/secrets/nova\"\nallow_without_password = true";
    std::fs::write(&path, settings).unwrap();
    let config =
        load_server_config(Some(&path), ServerConfigOverrides::default(), &|_| None).unwrap();
    assert_eq!(
        config.password_file,
        Some(PathBuf::from("/run/secrets/nova"))
    );
    assert!(config.allow_without_password);

    for line in [
        "password = \"hunter2\"",
        "  \"Password\"=hunter2",
        "nova_password = 'hunter2",
    ] {
        std::fs::write(&path, format!("listen = \"127.0.0.1:1\"\n{line}")).unwrap();
        let error = format!("{:#}", read_config_file(&path).unwrap_err());
        assert!(error.contains("password_file"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
}
