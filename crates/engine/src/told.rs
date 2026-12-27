//! What clients are told when a file can't be read or written: which one, and why, but not where it is. The log says
//! that.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use nova_query::QueryError;
use nova_storage::StorageError;
use tracing::warn;

use crate::EngineError;

/// How long the log says nothing more about a file. Many clients can ask for the same one.
const QUIET: Duration = Duration::from_secs(60);

/// Most files that are remembered for that. A path has about a hundred bytes.
const MAX_FILES: usize = 4_096;

static LOGGED: Mutex<Logged> = Mutex::new(Logged {
    files: BTreeMap::new(),
});

/// An error whose text can have the path of a file.
pub trait NamesFile: fmt::Display {
    /// Returns the path in the text.
    fn file(&self) -> Option<&Path>;
}

impl NamesFile for EngineError {
    fn file(&self) -> Option<&Path> {
        match self {
            Self::Storage(error) => error.path(),
            Self::NotCreated(error) => error.path(),
            Self::Together(error) => error.file(),
            // Those that keep a database from being opened have paths too, but then there are no clients.
            _ => None,
        }
    }
}

impl NamesFile for QueryError {
    fn file(&self) -> Option<&Path> {
        let Self::Source(error) = self else {
            return None;
        };
        error.cause().downcast_ref::<StorageError>()?.path()
    }
}

/// Returns the text of an error for the answer to a read or a write, with the name of a file instead of its path. The
/// path goes to the log, at most once a minute for each file.
///
/// Every such answer needs this, whatever the protocol. Commands that only administrators have say where files are.
pub fn text_for_clients<E: NamesFile>(error: &E) -> String {
    let text = error.to_string();
    let Some(path) = error.file() else {
        return text;
    };
    let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
    let left_out = logged.note(path, Instant::now());
    drop(logged);
    if let Some(left_out) = left_out {
        warn!(error = %text, left_out, "a read or a write of a client failed because of a file");
    }
    without_directories(&text, path)
}

/// Replaces a path in a text by the name of the file. This doesn't look at the disk, which may not answer.
fn without_directories(text: &str, path: &Path) -> String {
    let name = path.file_name().and_then(|name| name.to_str());
    // Whoever runs the server chose the name of the data directory.
    let name = name
        .filter(|name| is_name_of_nova(name))
        .unwrap_or("a directory of the database");
    text.replace(&path.display().to_string(), name)
}

/// The files that have a name of their own.
const NAMES: [&str; 15] = [
    "BACKUP",
    "DELETIONS",
    "DESCRIPTIONS",
    "GAPS",
    "LAST_CHANGE",
    "LINK-TEST",
    "MANIFEST",
    "MOVING-COPY",
    "NEEDS",
    "POSITION",
    "RESERVE",
    "RESTORING",
    "RULES",
    "TIMES",
    "WAITING",
];

/// What the name of another file ends with if it is written, kept, or replaced. Some have a number after it.
const ENDS: [&str; 7] = [
    "damage",
    "damaged",
    "lost",
    "moved",
    "new",
    "repairing",
    "tmp",
];

/// Returns whether Nova names files like this: `RULES`, `00000000000000000017.seg`, `nova-00000000000000000003.wal`, or
/// one of these with more at its end, such as `RULES.tmp`.
fn is_name_of_nova(name: &str) -> bool {
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|it| it.is_ascii_digit());
    let mut parts = name.split('.');
    let first = parts.next().unwrap_or_default();
    let is_known = NAMES.contains(&first)
        || match parts.next() {
            Some("seg" | "index") => is_number(first),
            Some("wal") => first == "nova" || first.strip_prefix("nova-").is_some_and(is_number),
            Some("lock") => first == "nova",
            _ => false,
        };
    is_known
        && parts.all(|part| {
            let numbered = part.rsplit_once('-').filter(|(_, last)| is_number(last));
            let end = numbered.map_or(part, |(end, _)| end);
            is_number(end) || ENDS.contains(&end)
        })
}

/// When the log last said something about each file, and how many errors it has left out since.
struct Logged {
    files: BTreeMap<PathBuf, (Instant, u64)>,
}

impl Logged {
    /// Returns how many errors about the file were left out if it is time to log one again.
    fn note(&mut self, path: &Path, now: Instant) -> Option<u64> {
        let is_quiet = |at: Instant| now.saturating_duration_since(at) < QUIET;
        if let Some((at, left_out)) = self.files.get_mut(path) {
            if is_quiet(*at) {
                *left_out += 1;
                return None;
            }
            *at = now;
            return Some(std::mem::take(left_out));
        }
        if self.files.len() >= MAX_FILES {
            self.files.retain(|_, (at, _)| is_quiet(*at));
        }
        // With that many files in a minute, the log has enough of them to see what is wrong.
        if self.files.len() >= MAX_FILES {
            return None;
        }
        self.files.insert(path.to_owned(), (now, 0));
        Some(0)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs, io,
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    use nova_query::{QueryError, SourceError};
    use nova_storage::StorageError;
    use tempfile::tempdir;

    use super::{Logged, MAX_FILES, QUIET, is_name_of_nova, text_for_clients};
    use crate::EngineError;

    fn error(path: &Path) -> StorageError {
        StorageError::Io {
            path: path.to_owned(),
            source: io::Error::other("too many open files"),
        }
    }

    #[test]
    fn clients_learn_the_name_of_a_file_and_not_where_it_is() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("segments").join("17.seg");
        let expected = "I/O error on 17.seg: too many open files";
        let source = SourceError::new("IO", error(&path));
        assert_eq!(text_for_clients(&QueryError::from(source)), expected);
        assert_eq!(text_for_clients(&EngineError::from(error(&path))), expected);
        let not_created = EngineError::NotCreated(Arc::new(error(&path)));
        assert_eq!(text_for_clients(&not_created), expected);
        let together = EngineError::Together(Arc::new(not_created));
        assert_eq!(text_for_clients(&together), expected);

        let missing = EngineError::from(StorageError::MissingSegment(path));
        let expected = "segment 17.seg is listed in the manifest but missing";
        assert_eq!(text_for_clients(&missing), expected);
        // The name of a directory is chosen by whoever runs the server.
        let whole = EngineError::from(error(directory.path()));
        let expected = "I/O error on a directory of the database: too many open files";
        assert_eq!(text_for_clients(&whole), expected);
        // Others stay as they are.
        let error = EngineError::InvalidRange;
        assert_eq!(text_for_clients(&error), error.to_string());
    }

    #[test]
    fn only_names_that_nova_gives_are_told() {
        for name in [
            "RULES",
            "RULES.2",
            "RULES.2.tmp",
            "NEEDS.new",
            "RULES.1766802000000",
            "RULES.1766802000000-1",
            "nova.lock",
            "nova.wal",
            "nova-00000000000000000003.wal",
            "nova-00000000000000000003.wal.damage.new",
            "nova.wal.damaged-1",
            "nova.wal.new",
            "00000000000000000017.seg",
            "00000000000000000017.seg.tmp",
            "00000000000000000017.index",
            "00000000000000000017.index.tmp",
            "00000000000000000017.seg.lost-12",
        ] {
            assert!(is_name_of_nova(name), "{name}");
        }
        for name in [
            "",
            ".",
            "nova",
            "nova-data",
            "nova.data",
            "nova-customer.wal",
            "DATA",
            "RULES.customer",
            "RULES-1",
            "segments",
            "17",
            "17.customer",
            "customer.seg",
            "17.seg.customer-1",
            "17.seg.",
        ] {
            assert!(!is_name_of_nova(name), "{name}");
        }
    }

    /// Looks at the code for the names of files, so that a new kind of file can't be forgotten in the list above.
    #[test]
    fn every_name_in_the_code_is_known() {
        // The name of a durability, and what only a directory for backups has.
        const OTHERS: [&str; 3] = ["unsafe", ".lock", ".partial"];
        let begins = ["1", "1.seg", "nova", "nova.wal", "RULES"];
        let is_known_end = |end: &str| {
            let ends = [end.to_owned(), format!("{end}1"), format!(".{end}")];
            let mut names = begins
                .iter()
                .flat_map(|begin| ends.iter().map(move |end| format!("{begin}{end}")));
            names.any(|name| is_name_of_nova(&name))
        };
        let (mut names, mut ends) = (0, 0);
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut directories = ["storage", "engine", "wal"]
            .map(|it| crates.join(it).join("src"))
            .to_vec();
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                    continue;
                }
                let text = fs::read_to_string(&path).unwrap();
                let place = path.display();
                for line in text.lines() {
                    let constant = line.split_once("const ").and_then(|(_, rest)| {
                        let (name, value) = rest.split_once(" = \"")?;
                        let (name, _) = name.split_once(": &")?;
                        Some((name, value.split_once('"')?.0))
                    });
                    let Some((constant, value)) = constant.filter(|(_, it)| !OTHERS.contains(it))
                    else {
                        continue;
                    };
                    if constant.contains("DIRECTORY") {
                        assert!(!is_name_of_nova(value), "{place}: {value}");
                    } else if constant.ends_with("_NAME") {
                        assert!(is_name_of_nova(value), "{place}: {value} isn't in NAMES");
                        names += 1;
                    } else if constant.ends_with("SUFFIX") || constant.ends_with("EXTENSION") {
                        assert!(is_known_end(value), "{place}: {value} isn't in ENDS");
                        ends += 1;
                    }
                }
                // Those that are written where they are used.
                for used in text.split("with_suffix(").skip(1) {
                    let arguments = used.split(';').next().unwrap_or_default();
                    let end = arguments.split('"').nth(1).unwrap_or_default();
                    if let Some(end) = end.strip_prefix('.') {
                        let end = end.replace("{word}", "lost").replace("{number}", "1");
                        assert!(
                            is_known_end(&format!(".{end}")),
                            "{place}: .{end} isn't in ENDS"
                        );
                        ends += 1;
                    }
                }
            }
        }
        // It would find nothing if the code were written in another way.
        assert!(
            names >= 14 && ends >= 9,
            "found {names} names and {ends} ends"
        );
    }

    #[test]
    fn the_log_names_a_file_once_a_minute_and_counts_the_rest() {
        let mut logged = Logged {
            files: BTreeMap::new(),
        };
        let start = Instant::now();
        let (one, other) = (Path::new("1.seg"), Path::new("2.seg"));
        assert_eq!(logged.note(one, start), Some(0));
        assert_eq!(logged.note(one, start), None);
        assert_eq!(logged.note(other, start), Some(0));
        let just_before = start + Duration::from_secs(59);
        assert_eq!(logged.note(one, just_before), None);
        assert_eq!(logged.note(one, start + QUIET), Some(2));
        assert_eq!(logged.note(one, start + QUIET), None);
        assert_eq!(logged.note(one, start + QUIET * 2), Some(1));
        assert_eq!(logged.note(one, start + QUIET * 3), Some(0));
    }

    #[test]
    fn a_limited_number_of_files_is_remembered() {
        let mut logged = Logged {
            files: BTreeMap::new(),
        };
        let start = Instant::now();
        for number in 0..MAX_FILES {
            let path = number.to_string();
            assert_eq!(logged.note(Path::new(&path), start), Some(0));
        }
        let more = Path::new("more");
        assert_eq!(logged.note(more, start), None);
        assert_eq!(logged.files.len(), MAX_FILES);
        assert_eq!(logged.note(more, start + QUIET), Some(0));
        assert_eq!(logged.files.len(), 1);
    }
}
