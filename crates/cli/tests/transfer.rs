//! Moves points between files and a real server with the real `nova-cli` binary.

mod support;

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::Write as _,
    net::SocketAddr,
    path::Path,
    process::{Output, Stdio},
    thread,
    time::Duration,
};

use nova_server::ServerLimits;
use support::{Server, nova_cli};
use tempfile::tempdir;

const ANY_PORT: &str = "127.0.0.1:0";

fn start(directory: &Path) -> Server {
    Server::start(directory, ANY_PORT.parse().unwrap())
}

fn run(address: SocketAddr, directory: &Path, words: &[&str]) -> Output {
    nova_cli(address)
        .current_dir(directory)
        .args(words)
        .output()
        .unwrap()
}

/// Runs a command that has to work, and returns what it printed.
fn succeed(address: SocketAddr, directory: &Path, words: &[&str]) -> String {
    let output = run(address, directory, words);
    assert!(output.status.success(), "{words:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Runs a command that has to fail, and returns the error.
fn fail(address: SocketAddr, directory: &Path, words: &[&str]) -> String {
    let output = run(address, directory, words);
    assert_eq!(output.status.code(), Some(1), "{words:?}: {output:?}");
    String::from_utf8(output.stderr).unwrap()
}

/// Every pattern of bits that a value can have, without any preference. Kinds of "not a number" are all
/// the same.
fn value(index: u64) -> f64 {
    let bits = index.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let value = f64::from_bits(bits ^ (bits >> 29));
    if value.is_nan() { f64::NAN } else { value }
}

/// Reads an exported CSV file. Commas and quotes only occur where the series are.
fn read_csv(path: &Path) -> BTreeMap<(String, i64), u64> {
    let text = fs::read_to_string(path).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("series,timestamp,value"));
    let points: BTreeMap<_, _> = lines
        .map(|line| {
            let mut fields = line.rsplitn(3, ',');
            let value: f64 = fields.next().unwrap().parse().unwrap();
            let timestamp = fields.next().unwrap().parse().unwrap();
            let series = fields.next().unwrap().to_owned();
            ((series, timestamp), value.to_bits())
        })
        .collect();
    assert_eq!(points.len(), text.lines().count() - 1, "every point once");
    points
}

#[test]
fn points_stay_the_same_bit_for_bit() {
    const POINTS: u64 = 60_000;
    let directory = tempdir().unwrap();
    let files = directory.path();
    let (first, second) = (tempdir().unwrap(), tempdir().unwrap());

    // More points than fit in one page, at both ends of time and in three series.
    let names = [
        "cpu",
        "\"cpu{host=\"\"a, b\"\"}\"",
        "\"cpu{host=\"\"é\"\",z=\"\"1\"\"}\"",
    ];
    let mut csv = "series,timestamp,value\n".to_owned();
    let mut expected = BTreeMap::new();
    for index in 0..POINTS {
        let timestamp = match i64::try_from(index).unwrap() {
            index @ 0..100 => i64::MIN + index,
            index @ 100..200 => i64::MAX - index,
            index => 1_700_000_000_000 + index * 7,
        };
        let name = names[usize::try_from(index % 3).unwrap()];
        writeln!(csv, "{name},{timestamp},{:e}", value(index)).unwrap();
        expected.insert((name.to_owned(), timestamp), value(index).to_bits());
    }
    fs::write(files.join("original.csv"), csv).unwrap();

    let server = start(first.path());
    let imported = succeed(server.address, files, &["IMPORT", "original.csv"]);
    assert!(
        imported.starts_with("60000 points imported in "),
        "{imported}"
    );
    succeed(server.address, files, &["EXPORT", "first.csv", "cpu"]);
    let exported = succeed(server.address, files, &["EXPORT", "first.jsonl", "cpu"]);
    assert_eq!(exported, "60000 points exported to first.jsonl\n");
    server.stop();
    assert!(
        read_csv(&files.join("first.csv")) == expected,
        "points differ"
    );

    let server = start(second.path());
    succeed(server.address, files, &["IMPORT", "first.jsonl"]);
    succeed(server.address, files, &["EXPORT", "second.csv", "cpu"]);
    server.stop();
    assert!(
        read_csv(&files.join("second.csv")) == expected,
        "points differ"
    );
}

/// Batches are on their way at the same time, but the order of the file still decides.
#[test]
fn the_last_line_for_a_timestamp_wins() {
    let directory = tempdir().unwrap();
    let mut csv = "timestamp,value\n".to_owned();
    for value in 0..5000 {
        // A batch has room for several hundred points, so most repeat those of the one before.
        writeln!(csv, "{},{value}", value % 500).unwrap();
    }
    fs::write(directory.path().join("a.csv"), csv).unwrap();
    let data = tempdir().unwrap();
    let server = start(data.path());
    let words = ["IMPORT", "a.csv", "INTO", "cpu{a=\"b c\"}"];
    succeed(server.address, directory.path(), &words);
    let csv = succeed(
        server.address,
        directory.path(),
        &["EXPORT", "-", "cpu", "AS", "csv"],
    );
    let expected: Vec<_> = (0..500)
        .map(|timestamp| format!("\"cpu{{a=\"\"b c\"\"}}\",{timestamp},{}", 4500 + timestamp))
        .collect();
    assert_eq!(csv.lines().skip(1).collect::<Vec<_>>(), expected);
    server.stop();
}

#[test]
fn a_wrong_line_is_reported_with_its_number() {
    let directory = tempdir().unwrap();
    let files = directory.path();
    let data = tempdir().unwrap();
    let server = start(data.path());
    let mut csv = "series,timestamp,value\n".to_owned();
    for timestamp in 2..5000 {
        writeln!(csv, "cpu,{timestamp},1").unwrap();
    }
    csv.push_str("cpu,5000,one\ncpu,5001,1\n");
    fs::write(files.join("a.csv"), &csv).unwrap();

    let error = fail(server.address, files, &["IMPORT", "a.csv"]);
    assert!(
        error.contains("line 5000: \"one\" is not a number"),
        "{error}"
    );
    assert!(error.contains("4998 of its points are stored"), "{error}");
    let count = ["--csv", "QUERY", "cpu", "0", "9999", "COUNT"];
    let counted = succeed(server.address, files, &count);
    assert_eq!(counted.lines().nth(1), Some("cpu,0,4998"));

    // Importing the corrected file again completes it.
    fs::write(files.join("a.csv"), csv.replace("one", "1")).unwrap();
    succeed(server.address, files, &["IMPORT", "a.csv"]);
    let counted = succeed(server.address, files, &count);
    assert_eq!(counted.lines().nth(1), Some("cpu,0,5000"));

    // What the server refuses is reported with its lines, too.
    let mut long = "metric,l,timestamp,value\n".to_owned();
    for index in 0..100_001 {
        writeln!(long, "many,{index},1,1").unwrap();
    }
    fs::write(files.join("b.csv"), long).unwrap();
    let error = fail(server.address, files, &["IMPORT", "b.csv"]);
    assert!(error.contains("LIMIT"), "{error}");
    assert!(
        error.contains("lines ") && error.contains(" to "),
        "{error}"
    );
    server.stop();
}

#[test]
fn reads_the_format_of_influxdb_from_a_pipe() {
    let directory = tempdir().unwrap();
    let server = start(directory.path());
    let mut cli = nova_cli(server.address)
        .args(["--json", "IMPORT", "-", "PRECISION", "s", "AS", "influx"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = "# a comment\ncpu,host=a usage=0.5,idle=99i,note=\"hi\" 1700000000\n";
    let mut input = cli.stdin.take().unwrap();
    input.write_all(lines.as_bytes()).unwrap();
    drop(input);
    let output = cli.wait_with_output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"points": 2, "skipped_text_fields": 1})
    );

    let words = ["EXPORT", "-", "cpu.idle", "-100y", "now", "AS", "jsonl"];
    assert_eq!(
        succeed(server.address, directory.path(), &words),
        "{\"metric\":\"cpu.idle\",\"labels\":{\"host\":\"a\"},\"timestamp\":1700000000000,\"value\":99.0}\n"
    );
    server.stop();
}

/// The server is stopped in the middle, so the import can't know what became of the last points.
#[test]
fn an_import_stops_if_the_server_is_gone() {
    let directory = tempdir().unwrap();
    let server = start(directory.path());
    let address = server.address;
    let mut cli = nova_cli(address)
        .args(["IMPORT", "-", "INTO", "cpu", "AS", "csv"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = cli.stdin.take().unwrap();
    writeln!(input, "timestamp,value").unwrap();
    let mut lines = (0..2000).map(|timestamp| format!("{timestamp},1\n"));
    let first: String = lines.by_ref().take(1000).collect();
    input.write_all(first.as_bytes()).unwrap();
    while !succeed(address, directory.path(), &["--raw", "INFO"]).contains(" series=1 ") {
        thread::sleep(Duration::from_millis(5));
    }
    server.stop();
    // The import may end before it has read everything.
    let _ = input.write_all(lines.collect::<String>().as_bytes());
    drop(input);

    let output = cli.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("of its points are stored"), "{error}");
    assert!(error.contains("lines "), "{error}");
}

#[test]
fn a_server_with_few_connections_is_enough() {
    let directory = tempdir().unwrap();
    let limits = ServerLimits {
        max_connections: 3,
        ..ServerLimits::default()
    };
    let server = Server::start_with_limits(directory.path(), ANY_PORT.parse().unwrap(), limits);
    let csv = (0..20_000).fold(
        "series,timestamp,value\n".to_owned(),
        |mut csv, timestamp| {
            writeln!(csv, "cpu,{timestamp},1").unwrap();
            csv
        },
    );
    fs::write(directory.path().join("a.csv"), csv).unwrap();
    let imported = succeed(server.address, directory.path(), &["IMPORT", "a.csv"]);
    assert!(imported.starts_with("20000 points"), "{imported}");
    server.stop();
}

#[test]
fn exports_only_create_complete_files() {
    let directory = tempdir().unwrap();
    let files = directory.path();
    let data = tempdir().unwrap();
    let server = start(data.path());
    succeed(server.address, files, &["WRITE", "cpu", "1", "2"]);
    fs::write(files.join("a.csv"), "precious").unwrap();
    let error = fail(server.address, files, &["EXPORT", "a.csv", "cpu"]);
    assert!(error.contains("exists already"), "{error}");
    assert_eq!(fs::read_to_string(files.join("a.csv")).unwrap(), "precious");

    let invalid = "cpu{a=~\"(\"}";
    let error = fail(server.address, files, &["EXPORT", "b.csv", invalid]);
    assert!(error.contains("INVALID_REGEX"), "{error}");
    for name in ["b.csv", "b.csv.partial"] {
        assert!(!files.join(name).exists(), "{name}");
    }

    // Nothing that matches still gives a file that can be imported.
    succeed(server.address, files, &["EXPORT", "c.csv", "mem"]);
    let imported = succeed(server.address, files, &["IMPORT", "c.csv"]);
    assert!(imported.starts_with("0 points"), "{imported}");
    server.stop();
}

/// Such points are stored again by the next import, because they get another time.
#[test]
fn says_when_importing_again_adds_points() {
    let directory = tempdir().unwrap();
    let files = directory.path();
    let data = tempdir().unwrap();
    let server = start(data.path());
    for (line, expected) in [
        ("cpu value=1 5", "Importing it again is safe"),
        (
            "cpu value=1",
            "stores those without a timestamp a second time",
        ),
    ] {
        fs::write(files.join("a.lp"), format!("{line}\nwrong\n")).unwrap();
        let error = fail(server.address, files, &["IMPORT", "a.lp"]);
        assert!(error.contains("line 2"), "{error}");
        assert!(error.contains(expected), "{error}");
    }
    server.stop();
}
