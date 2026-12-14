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
