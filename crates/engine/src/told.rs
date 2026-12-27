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

/// Replaces a path in a text by the name of the file.
fn without_directories(text: &str, path: &Path) -> String {
    let name = match path.file_name() {
        Some(name) if !path.is_dir() => name.to_string_lossy(),
        _ => "a directory of the database".into(),
    };
    text.replace(&path.display().to_string(), &name)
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
        io,
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    use nova_query::{QueryError, SourceError};
    use nova_storage::StorageError;
    use tempfile::tempdir;

    use super::{Logged, MAX_FILES, QUIET, text_for_clients};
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
