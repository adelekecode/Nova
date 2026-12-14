//! Runs the real `nova-bench` binary against the temporary server it starts.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};
use tempfile::tempdir;

fn nova_bench(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nova-bench"))
        .current_dir(directory)
        .args(arguments)
        .output()
        .expect("run nova-bench")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn measures_a_scheduled_load_with_reads_and_compares_results() {
    let directory = tempdir().unwrap();
    let result_path = directory.path().join("result.json");
    let output = nova_bench(
        directory.path(),
        &[
            "--data-dir=databases",
            "--clients=2",
            "--batch-sizes=5",
            "--seconds=1",
            "--warmup-seconds=0",
            "--dataset=infrastructure",
            "--order=out-of-order",
            "--rate=50",
            "--burst=10",
            "--readers=1",
            "--json=result.json",
            "--longest-waits=waits.csv",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let waits = fs::read_to_string(directory.path().join("waits.csv")).unwrap();
    let (header, rows) = waits.split_once('\n').unwrap();
    assert_eq!(header, "clients,batch_size,unix_seconds,longest_ms");
    assert!(
        rows.starts_with("2,5,") && rows.lines().count() == 1,
        "{waits}"
    );
    // Temporary databases are deleted.
    assert_eq!(
        fs::read_dir(directory.path().join("databases"))
            .unwrap()
            .count(),
        0
    );

    let mut report = read_json(&result_path);
    assert_eq!(report["workload"]["rate"], 50);
    assert_eq!(report["workload"]["order"], "out-of-order");
    let result = &report["results"][0];
    let usage = &result["server_usage"];
    for figure in [
        &result["requests"],
        &result["p50_ms"],
        &result["reads"]["requests"],
        &result["reads"]["points_per_second"],
        &usage["memory_bytes"],
        &usage["database_bytes"],
        &usage["restart_ms"],
    ] {
        assert!(figure.as_f64().unwrap() > 0.0, "{report}");
    }
    assert!(usage["cpu_seconds"].is_f64(), "{report}");

    let compare = |candidate: &str| {
        nova_bench(directory.path(), &["compare", "result.json", candidate])
            .status
            .code()
    };
    assert_eq!(compare("result.json"), Some(0));
    assert_eq!(compare("missing.json"), Some(1));

    report["results"][0]["points_per_second"] = json!(0.1);
    fs::write(
        directory.path().join("slower.json"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    assert_eq!(compare("slower.json"), Some(2));
}

#[test]
fn back_to_back_load_remains_the_default() {
    let directory = tempdir().unwrap();
    let output = nova_bench(
        directory.path(),
        &[
            "--clients=1",
            "--batch-sizes=1",
            "--seconds=1",
            "--warmup-seconds=0",
            "--json=result.json",
        ],
    );
    assert!(output.status.success(), "{output:?}");

    let report = read_json(&directory.path().join("result.json"));
    assert_eq!(report["workload"]["dataset"], "constant");
    assert_eq!(report["workload"]["rate"], Value::Null);
    assert_eq!(report["results"][0]["unsent_requests"], 0);
    assert!(report["results"][0]["reads"].is_null());
}

#[test]
fn unsafe_durability_and_shards_are_recorded() {
    let directory = tempdir().unwrap();
    let output = nova_bench(
        directory.path(),
        &[
            "--clients=3",
            "--batch-sizes=1",
            "--seconds=1",
            "--warmup-seconds=0",
            "--durability=unsafe",
            "--max-unsynced-ms=50",
            "--shards=2",
            "--json=result.json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let report = read_json(&directory.path().join("result.json"));
    assert_eq!(report["shards"], 2);
    let durability = report["durability"].as_str().unwrap();
    assert!(durability.starts_with("unsafe: acknowledged up to 50 ms"));
    let server = report["server"].as_str().unwrap();
    assert!(server.contains("durability=unsafe"), "{server}");
}

#[test]
fn bursts_need_a_rate() {
    let directory = tempdir().unwrap();
    let output = nova_bench(directory.path(), &["--burst=10"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--rate"));
}

#[test]
fn a_running_server_keeps_its_own_settings() {
    let directory = tempdir().unwrap();
    let arguments = ["--address=127.0.0.1:1", "--durability=unsafe"];
    let output = nova_bench(directory.path(), &arguments);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}
