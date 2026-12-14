//! How the real program reports settings that can't work or have no effect.

use std::{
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
        text.contains("NOVA_MAX_SERIES must be a whole number"),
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
    assert_eq!(check("max_series = 5", &[]), (Some(0), good.to_owned()));

    let (code, text) = check("max_series = 0", &[("NOVA_MAX_SERIE", "hunter2")]);
    assert_eq!(code, Some(0));
    assert!(text.contains("warning: max_series in line 1 of "), "{text}");
    assert!(
        text.contains("warning: the environment variable NOVA_MAX_SERIE has no effect"),
        "{text}"
    );
    assert!(text.ends_with(good) && !text.contains("hunter2"), "{text}");

    for (contents, variables, expected) in [
        (
            "max_connections = 0",
            &[][..],
            "must be a whole number of at least 1",
        ),
        ("max_conections = 5", &[], "is not a setting"),
        ("listen = \"nowhere\"", &[], "listen can't be used"),
        (
            "status_listen = \"127.0.0.1\"",
            &[],
            "status_listen can't be used",
        ),
        ("listen = \"0.0.0.0:7422\"", &[], "has no password"),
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
