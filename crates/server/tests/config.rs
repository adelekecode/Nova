//! How the real program reports settings that can't work or have no effect.

use std::{
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

/// Runs the program with settings that keep it from starting.
fn run(data: &Path, variables: &[(&str, &str)], arguments: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_nova-server"))
        .env_clear()
        .env("NO_COLOR", "1")
        .envs(variables.iter().copied())
        .arg("--data-dir")
        .arg(data)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!data.exists(), "the database must stay untouched");
    output
}

fn text(output: &Output) -> String {
    let text = [&output.stdout[..], &output.stderr].concat();
    String::from_utf8(text).unwrap()
}

#[test]
fn settings_that_cannot_work_stop_the_server() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let variables = [
        ("NOVA_MAX_CONNECTIONS", "0"),
        ("NOVA_MAX_SERIES", "hunter2"),
    ];
    let output = run(&data, &variables, &[]);
    assert_eq!(output.status.code(), Some(1));
    let text = text(&output);
    assert!(
        text.contains("NOVA_MAX_CONNECTIONS must be a whole number of at least 1"),
        "{text}"
    );
    assert!(
        text.contains("NOVA_MAX_SERIES must be a whole number of at least 1"),
        "{text}"
    );
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn the_log_names_variables_without_effect() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let variables = [("NOVA_PASWORD", "hunter2"), ("RUST_LOG", "trace")];
    let output = run(&data, &variables, &["--listen", "nowhere"]);
    assert_eq!(output.status.code(), Some(1));
    let text = text(&output);
    assert!(
        text.contains("the environment variable NOVA_PASWORD has no effect"),
        "{text}"
    );
    assert!(text.contains("listen can't be used"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

/// Whatever keeps the server from starting also fails here, and nothing else does.
#[test]
fn settings_can_be_checked_without_starting() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let file = directory.path().join("nova.toml");
    let check = |contents: &str, variables: &[(&str, &str)]| {
        std::fs::write(&file, contents).unwrap();
        let output = run(
            &data,
            variables,
            &["check-config", "--config", file.to_str().unwrap()],
        );
        (output.status.code(), text(&output))
    };
    let good = "The settings are valid.\n";
    let (code, text) = check("max_series = 5", &[]);
    assert_eq!(code, Some(0));
    // How many depends on the machine.
    let (queries, end) = text.split_once('\n').unwrap();
    assert!(queries.starts_with("Up to "), "{text}");
    assert_eq!(end, good);
    let (code, text) = check("max_concurrent_queries = 7", &[]);
    assert_eq!(code, Some(0));
    assert_eq!(
        text,
        format!("Up to 7 queries run at once, as set with max_concurrent_queries.\n{good}")
    );

    let (code, text) = check("max_segment_points = 1", &[("NOVA_MAX_SERIE", "hunter2")]);
    assert_eq!(code, Some(0));
    assert!(
        text.contains("warning: max_segment_points in line 1 of "),
        "{text}"
    );
    assert!(
        text.contains("warning: the environment variable NOVA_MAX_SERIE has no effect"),
        "{text}"
    );
    assert!(text.ends_with(good) && !text.contains("hunter2"), "{text}");

    let output = run(
        &data,
        &[],
        &["check-config", "--max-memory-bytes=1GiB", "--no-banner"],
    );
    assert_eq!(output.status.code(), Some(0));

    for (contents, variables, expected) in [
        (
            "max_connections = 0",
            &[][..],
            "must be a whole number of at least 1",
        ),
        ("max_conections = 5", &[], "is not a setting"),
        (
            "listen = \"nowhere\"",
            &[],
            "listen can't be used: nowhere is not a host and a port, such as 127.0.0.1:7422",
        ),
        (
            "status_listen = \"127.0.0.1\"",
            &[],
            "status_listen can't be used",
        ),
        ("listen = \"0.0.0.0:7422\"", &[], "has no password"),
        #[cfg(feature = "http")]
        ("http_listen = \"0.0.0.0:7424\"", &[], "has no password"),
        #[cfg(feature = "http")]
        (
            "listen = \"127.0.0.1:7424\"\nhttp_listen = \"127.0.0.1:7424\"",
            &[],
            "http_listen can't be used: 127.0.0.1:7424 is also the address of another setting",
        ),
        #[cfg(not(feature = "http"))]
        (
            "http_listen = \"127.0.0.1:7424\"",
            &[],
            "this program was built without HTTP",
        ),
        (
            "password_file = \"/hunter2\"",
            &[],
            "of its path, only / can be found",
        ),
        (
            "",
            &[("NOVA_PASSWORD", "hunter2")],
            "NOVA_PASSWORD is invalid",
        ),
        (
            "",
            &[("NOVA_PASSWORD_FILE", "hunter2")],
            "which belongs in NOVA_PASSWORD",
        ),
    ] {
        let (code, text) = check(contents, variables);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(expected), "{text}");
        assert!(
            !text.contains("are valid") && !text.contains("hunter2"),
            "{text}"
        );
    }
}

/// Earlier versions created a directory with this name in the working directory.
#[test]
fn data_in_a_directory_with_the_name_of_home_is_not_lost() {
    let directory = tempdir().unwrap();
    let check = || {
        let output = Command::new(env!("CARGO_BIN_EXE_nova-server"))
            .env_clear()
            .env("HOME", directory.path().join("home"))
            .args(["check-config", "--data-dir", "~/data"])
            .current_dir(directory.path())
            .output()
            .unwrap();
        (output.status.code(), text(&output))
    };
    assert_eq!(check().0, Some(0));
    std::fs::create_dir_all(directory.path().join("~/data")).unwrap();
    let (code, text) = check();
    assert_eq!(code, Some(1));
    assert!(text.contains("--data-dir starts with ~"), "{text}");
}

#[test]
fn an_address_that_is_taken_is_explained_and_changes_nothing() {
    let directory = tempdir().unwrap();
    let data = directory.path().join("data");
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = other.local_addr().unwrap().to_string();
    for option in ["--listen", "--status-listen"] {
        // This also checks that there is no new directory.
        let output = run(
            &data,
            &[("NO_COLOR", ""), ("NOVA_MAX_SERIE", "1")],
            &[option, &address],
        );
        assert_eq!(output.status.code(), Some(1));
        let text = text(&output);
        let expected = format!(
            "another program uses {address} already, maybe another Nova server. Stop it, or choose another address \
         with {option}"
        );
        assert!(text.contains(&expected), "{text}");
        // Without a terminal, the log has no colors, even if nobody asked for that.
        assert!(
            text.contains("WARN") && !text.contains('\u{1b}'),
            "{text:?}"
        );
    }
}
