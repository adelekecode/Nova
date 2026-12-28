//! Lets tests make synchronizations in one directory fail as on a full disk: one of them, or all from one on until there
//! is room again. A synchronization of a file or directory that didn't change since it was last made durable needs no
//! space, so it never fails, as on a real disk; nor does it count.
//!
//! Only synchronizations can fail this way. Creating or writing a file goes to the system directly, and a test that
//! needs those to fail has to fill a real disk.

use std::{
    backtrace::Backtrace,
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    fs,
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use crate::sync::watch::{Synced, Watch, watch};

/// Says whether a synchronization is the one to fail, by what it is about and by the functions of Nova that asked for it,
/// the innermost first. See [`NoSpace::fail_next_where`].
type Condition = Box<dyn Fn(&str, &[String]) -> bool + Send + Sync>;

/// How many failures [`NoSpace::failures`] keeps. A disk that stays full can fail many attempts of the same work.
const MAX_FAILURES: usize = 20;

/// Which synchronizations fail, counting only those that need space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    /// None.
    Never,
    /// The one with this number, from zero.
    Once(usize),
    /// The one with this number and all after it, until [`NoSpace::make_room`].
    From(usize),
}

/// What a synchronization would make durable of a file or directory. A file or directory that was renamed since needs
/// nothing more, only the directories with its names do.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Look {
    File { len: u64, changed: i128 },
    Directory(BTreeSet<(OsString, u64)>),
}

/// Returns the number of a file or directory on the disk, and what it is like now.
fn look(path: &Path) -> Option<(u64, Look)> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.is_dir() {
        let entries = fs::read_dir(path).ok()?;
        let names = entries.filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.file_name(), entry.metadata().ok()?.ino()))
        });
        return Some((metadata.ino(), Look::Directory(names.collect())));
    }
    let changed = i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
    let len = metadata.len();
    Some((metadata.ino(), Look::File { len, changed }))
}

/// Adds what each file and directory in a directory looks like now, by their numbers.
fn look_at_all(directory: &Path, found: &mut HashMap<u64, Look>) {
    found.extend(look(directory));
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            look_at_all(&path, found);
        } else {
            found.extend(look(&path));
        }
    }
}

/// Returns where an open file is now.
#[cfg(target_vendor = "apple")]
fn path_of(file: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let path = rustix::fs::getpath(file)?;
    Ok(OsString::from_vec(path.into_bytes()).into())
}

#[cfg(not(target_vendor = "apple"))]
fn path_of(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;

    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Watches what is made durable in one directory, and makes some of it fail as on a full disk.
pub struct NoSpace {
    /// The directory as it was given, and without symbolic links.
    roots: [PathBuf; 2],
    fault: Fault,
    /// What each file and directory was like when it was last made durable, or when the watch began, by their numbers.
    durable: Mutex<HashMap<u64, Look>>,
    /// What needed space so far.
    seen: Mutex<Vec<String>>,
    /// What failed, in order, with the thread and the functions that asked for it. At most [`MAX_FAILURES`].
    failed: Mutex<Vec<String>>,
    /// Whether [`Self::make_room`] was called.
    has_room: AtomicBool,
    /// Whether [`Self::stop`] was called.
    is_stopped: AtomicBool,
    /// Whether the next synchronization that needs space fails, as [`Self::fail_next`] says.
    fails_next: AtomicBool,
    /// What the next synchronization to fail has to be, as [`Self::fail_next_where`] says.
    fails_next_where: Mutex<Option<Condition>>,
    /// What every synchronization to fail has to be, as [`Self::fail_every_where`] says.
    fails_every_where: Mutex<Option<Condition>>,
}

impl NoSpace {
    /// Starts to watch a directory, until the returned [`Watch`] is dropped. What is in it now counts as durable.
    ///
    /// # Panics
    ///
    /// Panics if the directory can't be found.
    pub fn watch(directory: &Path, fault: Fault) -> (Arc<Self>, Watch) {
        let mut durable = HashMap::new();
        look_at_all(directory, &mut durable);
        let no_space = Arc::new(Self {
            roots: [directory.to_owned(), directory.canonicalize().unwrap()],
            fault,
            durable: Mutex::new(durable),
            seen: Mutex::default(),
            failed: Mutex::default(),
            has_room: AtomicBool::new(false),
            is_stopped: AtomicBool::new(false),
            fails_next: AtomicBool::new(false),
            fails_next_where: Mutex::new(None),
            fails_every_where: Mutex::new(None),
        });
        let watched = Arc::clone(&no_space);
        let watch = watch(move |synced| watched.call(synced));
        (no_space, watch)
    }

    /// Takes nothing as durable, as after the files were copied without synchronizing them: every synchronization of
    /// a file or directory needs space until it succeeded once.
    pub fn take_nothing_as_durable(&self) {
        lock(&self.durable).clear();
    }

    /// Lets every synchronization succeed from now on.
    pub fn make_room(&self) {
        self.has_room.store(true, SeqCst);
    }

    /// Makes the next synchronization that needs space fail, once, whatever the fault says.
    pub fn fail_next(&self) {
        self.fails_next.store(true, SeqCst);
    }

    /// Makes the next synchronization that needs space and meets `condition` fail, once, whatever the fault says. The
    /// condition gets what it is about, such as `file nova-00000000000000000001.wal` or `directory segments`, and the
    /// functions of Nova that asked for it, the innermost first. Others go on as before, so that other threads, which
    /// can synchronize at any time, don't take the failure that a test means.
    pub fn fail_next_where(
        &self,
        condition: impl Fn(&str, &[String]) -> bool + Send + Sync + 'static,
    ) {
        *lock(&self.fails_next_where) = Some(Box::new(condition));
    }

    /// Makes every synchronization that needs space and meets `condition` fail, whatever the fault says, until
    /// [`Self::make_room`] or [`Self::stop`]. The condition gets the same as that of [`Self::fail_next_where`]. This is a
    /// disk that has no space for one kind of file, which is tried again and again.
    pub fn fail_every_where(
        &self,
        condition: impl Fn(&str, &[String]) -> bool + Send + Sync + 'static,
    ) {
        *lock(&self.fails_every_where) = Some(Box::new(condition));
    }

    /// Lets every synchronization succeed from now on, and counts none.
    pub fn stop(&self) {
        self.make_room();
        self.is_stopped.store(true, SeqCst);
    }

    /// Returns how many synchronizations needed space so far.
    pub fn count(&self) -> usize {
        lock(&self.seen).len()
    }

    /// Returns what each synchronization that needed space was about, in order.
    pub fn seen(&self) -> Vec<String> {
        lock(&self.seen).clone()
    }

    /// Returns which synchronization failed first, if one did, and which functions asked for it.
    pub fn failed(&self) -> Option<String> {
        lock(&self.failed).first().cloned()
    }

    /// Returns all synchronizations that failed, in order, up to [`MAX_FAILURES`] of them. A failure of one thread can be
    /// followed by one of another, such as a start that goes on while the disk stays full.
    pub fn failures(&self) -> Vec<String> {
        lock(&self.failed).clone()
    }

    fn call(&self, synced: Synced<'_>) -> Option<io::Result<()>> {
        if self.is_stopped.load(SeqCst) {
            return None;
        }
        let (kind, path) = match synced {
            Synced::Directory(path) => ("directory", path.to_owned()),
            Synced::File(file) => ("file", path_of(file).ok()?),
        };
        let relative = self
            .roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())?;
        let (number, now) = look(&path)?;
        let mut durable = lock(&self.durable);
        if durable.get(&number) == Some(&now) {
            return None;
        }
        let what = if relative.as_os_str().is_empty() {
            format!("{kind} .")
        } else {
            format!("{kind} {}", relative.display())
        };
        let mut seen = lock(&self.seen);
        let count = seen.len();
        seen.push(what.clone());
        drop(seen);
        let mut chosen = lock(&self.fails_next_where);
        let is_chosen = chosen
            .as_ref()
            .is_some_and(|condition| condition(&what, &own_callers()));
        if is_chosen {
            *chosen = None;
        }
        drop(chosen);
        let is_chosen = is_chosen
            || !self.has_room.load(SeqCst)
                && lock(&self.fails_every_where)
                    .as_ref()
                    .is_some_and(|condition| condition(&what, &own_callers()));
        let fails = is_chosen
            || self.fails_next.swap(false, SeqCst)
            || !self.has_room.load(SeqCst)
                && match self.fault {
                    Fault::Never => false,
                    Fault::Once(at) => count == at,
                    Fault::From(from) => count >= from,
                };
        if !fails {
            durable.insert(number, now);
            return None;
        }
        let mut failed = lock(&self.failed);
        if failed.len() < MAX_FAILURES {
            let thread = std::thread::current();
            let thread = thread.name().unwrap_or("a thread without a name");
            failed.push(format!("{what} on {thread}, from {}", callers()));
        }
        Some(Err(io::ErrorKind::StorageFull.into()))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns the first functions of Nova that asked for a synchronization, the innermost first. There are enough of them
/// to reach the caller of a log, whose own functions are up to six.
fn callers() -> String {
    let names = own_callers();
    names
        .iter()
        .take(8)
        .cloned()
        .collect::<Vec<_>>()
        .join(" < ")
}

/// Returns all functions of Nova that asked for a synchronization, the innermost first.
fn own_callers() -> Vec<String> {
    own_functions(&Backtrace::force_capture().to_string())
}

/// Returns the functions of Nova in a printed backtrace, but not those that watch synchronizations.
///
/// With optimization, a function that became a part of its caller has only its last name there, such as `replay`. The
/// line after it says where its code is, so such a name gets the name of that file, as in `lib.rs::replay`.
fn own_functions(trace: &str) -> Vec<String> {
    let mut lines = trace.lines().map(str::trim).peekable();
    let mut names = Vec::new();
    while let Some(line) = lines.next() {
        let Some((number, name)) = line.split_once(": ") else {
            continue;
        };
        if number.parse::<usize>().is_err() {
            continue;
        }
        let place = lines.next_if(|line| line.starts_with("at "));
        let name = name
            .rsplit_once("::h")
            .filter(|(_, hash)| hash.len() == 16)
            .map_or(name, |(name, _)| name);
        if name.contains("{{closure}}") || name.contains("{closure#") {
            continue;
        }
        // A method can be named after its type, as in `<nova_engine::Engine>::open`, depending on how the names in
        // the program are written. So are those of traits, as in `<nova_engine::Engine as core::ops::Drop>::drop`.
        let path = name.trim_start_matches('<');
        if path.starts_with("nova_") {
            if !path.starts_with("nova_wal::no_space") && !path.starts_with("nova_wal::sync") {
                names.push(name.to_owned());
            }
            continue;
        }
        let last = name.split('<').next().unwrap_or_default();
        if last.is_empty() || last.contains("::") {
            continue;
        }
        // Nova's own files are in the folder of its crates, or relative to that of the crate that is tested.
        let file = place
            .and_then(|place| place.strip_prefix("at "))
            .filter(|file| file.contains("/crates/") || file.starts_with("./"))
            .and_then(|file| file.split(':').next());
        if let Some(file) = file
            && !file.ends_with("wal/src/no_space.rs")
            && !file.ends_with("wal/src/sync.rs")
        {
            let file = file.rsplit('/').next().unwrap_or(file);
            names.push(format!("{file}::{last}"));
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use tempfile::tempdir;

    use super::{Fault, NoSpace, own_functions};

    /// Only what changed since it was last made durable needs space, and each such synchronization is listed once.
    #[test]
    fn synchronizations_of_what_changed_are_listed_in_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("log");
        let (no_space, _watch) = NoSpace::watch(directory.path(), Fault::Never);
        crate::sync::directory(directory.path()).unwrap();
        assert_eq!(no_space.count(), 0);

        fs::write(&path, "one").unwrap();
        let file = File::open(&path).unwrap();
        for _ in 0..2 {
            crate::sync::file(&file).unwrap();
            crate::sync::directory(directory.path()).unwrap();
        }
        assert_eq!(no_space.seen(), ["file log", "directory ."]);
        assert_eq!(no_space.count(), 2);
    }

    /// The names of functions are written in several ways, and those of functions that became a part of their caller
    /// have no path at all.
    #[test]
    fn functions_of_nova_are_found_however_they_are_named() {
        let trace = "\
   0: std::backtrace::Backtrace::create
             at /rustc/7e1d/library/std/src/backtrace.rs:356:13
   1: own_callers
             at /home/me/Nova/crates/wal/src/no_space.rs:280:17
   2: nova_wal::sync::file
   3: file
             at /home/me/Nova/crates/wal/src/sync.rs:23:27
   4: make_durable<&std::path::PathBuf>
             at /home/me/Nova/crates/wal/src/lib.rs:759:9
   5: find_map<nova_wal::sync::watch::Synced>
             at /rustc/7e1d/library/core/src/slice/iter/macros.rs:361:38
   6: replay
             at ./src/lib.rs:2336:36
   7: {closure#0}
             at ./src/lib.rs:2300:1
   8: <nova_engine::Shared>::start_positions
             at ./src/replication.rs:340:1
   9: nova_engine::Engine::open::h0123456789abcdef
  10: <nova_engine::Engine as core::ops::Drop>::drop
  11: nova_engine::tests::{{closure}}
  12: main
note: some details are left out
note: see the documentation";
        assert_eq!(
            own_functions(trace),
            [
                "lib.rs::make_durable",
                "lib.rs::replay",
                "<nova_engine::Shared>::start_positions",
                "nova_engine::Engine::open",
                "<nova_engine::Engine as core::ops::Drop>::drop",
            ]
        );
    }
}
