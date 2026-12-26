//! Files in the data directory, a backup, or a copy from a primary are read with a limit on their length, so a damaged
//! or foreign file can't take all the memory. This finds reads without one in the crates that open those files.

use std::{fs, path::Path};

/// Reads that are allowed, as the file and the start of the line. Each reads a file that doesn't come from a data
/// directory, a backup, or a copy, or one that Nova has just written itself.
const ALLOWED: &[(&str, &str)] = &[
    // The configuration file, which its owner writes.
    (
        "server/src/config.rs",
        "let contents = std::fs::read_to_string(path)?;",
    ),
    // Files of the system that say how much memory and how many processors there are.
    (
        "server/src/concurrency.rs",
        "let total = fs::read_to_string(root.join(\"proc/meminfo\"))",
    ),
    (
        "server/src/concurrency.rs",
        "let groups = fs::read_to_string(root.join(\"proc/self/cgroup\"))",
    ),
    (
        "server/src/concurrency.rs",
        ".filter_map(|group| fs::read_to_string(directory.join(group).join(file))",
    ),
    (
        "engine/src/restore/until.rs",
        "let passwd = std::fs::read_to_string(\"/etc/passwd\")",
    ),
    // The same, about the pressure on memory: every read there is of one.
    ("server/src/pressure.rs", ""),
    // A file that the backup being written has just received.
    (
        "storage/src/backup_writer.rs",
        "let contents = fs::read(&path)",
    ),
    // A file of changes that a person asks to see, and that can be as large as the changes were.
    (
        "server/src/replication/aside.rs",
        "let bytes = fs::read(path)",
    ),
];

const READS: [&str; 4] = [
    "fs::read(",
    "fs::read_to_string(",
    ".read_to_end(",
    ".read_to_string(",
];

#[test]
fn files_are_read_with_a_limit() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    for name in ["storage", "wal", "engine", "server"] {
        scan(crates, &crates.join(name).join("src"), &mut found);
    }
    assert!(
        found.is_empty(),
        "files read without a limit on their length: {found:#?}"
    );
}

fn scan(crates: &Path, directory: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                scan(crates, &path, found);
            }
            continue;
        }
        let is_test =
            name.ends_with("tests.rs") || name == "power_loss.rs" || name.starts_with("test_");
        if is_test || path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let relative = path
            .strip_prefix(crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().map(str::trim_start).collect();
        for (number, code) in lines.iter().enumerate() {
            // A module of tests comes at the end of a file.
            let next = lines.get(number + 1).copied().unwrap_or_default();
            if *code == "#[cfg(test)]" && next.contains("mod ") && next.ends_with('{') {
                break;
            }
            if code.starts_with("//") || !READS.iter().any(|read| code.contains(read)) {
                continue;
            }
            // A read through `take` stops at a limit.
            let before = number.checked_sub(1).map_or("", |before| lines[before]);
            if code.contains(".take(") || before.contains(".take(") {
                continue;
            }
            let is_allowed = ALLOWED
                .iter()
                .any(|(file, start)| relative.ends_with(file) && code.starts_with(start));
            if !is_allowed {
                found.push(format!("{relative}:{}: {code}", number + 1));
            }
        }
    }
}
