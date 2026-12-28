//! Makes files and their names durable.
//!
//! Everything in Nova's data directory that has to survive a loss of power goes through here, and through
//! nothing else. This way, a test knows what would survive at any moment.

use std::{
    fs::{self, File},
    io::{
        self,
        ErrorKind::{InvalidInput, PermissionDenied, ReadOnlyFilesystem, Unsupported},
    },
    path::{Path, absolute},
};

/// Makes the contents of a file durable, but not its name.
///
/// # Errors
///
/// Returns an error if that is uncertain. A later success doesn't make it certain, because some systems drop
/// what they failed to write and then report success.
pub fn file(file: &File) -> io::Result<()> {
    #[cfg(feature = "watch-sync")]
    if let Some(result) = watch::ask(watch::Synced::File(file)) {
        return result;
    }
    #[expect(clippy::disallowed_methods, reason = "this is the only place for it")]
    file.sync_data()
}

/// Starts writing a range of a file to the disk, without waiting for it. It makes nothing durable.
///
/// A large file that is written this way, piece by piece, doesn't keep much of itself in the system's memory until
/// it is synchronized, so a synchronization of another file, such as the log, doesn't queue behind all of it on the
/// disk. Only Linux does something: it is asked to drop the range from its cache, which starts writing back what is
/// dirty there and keeps the pages that are still being written. Asking can fail without harm, since the next
/// synchronization of the file writes whatever this didn't, so failures are ignored.
pub fn start_write_back(file: &File, offset: u64, len: u64) {
    #[cfg(feature = "watch-sync")]
    if watch::ask_write_back(file, offset, len) {
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(len) = std::num::NonZeroU64::new(len) {
        let _ = rustix::fs::fadvise(file, offset, Some(len), rustix::fs::Advice::DontNeed);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, offset, len);
}

/// Makes the names in a directory durable, including that some are gone.
///
/// # Errors
///
/// Returns an error if that is uncertain.
pub fn directory(path: &Path) -> io::Result<()> {
    let path = or_current(path);
    #[cfg(feature = "watch-sync")]
    if let Some(result) = watch::ask(watch::Synced::Directory(path)) {
        return result;
    }
    #[cfg(unix)]
    {
        #[expect(clippy::disallowed_methods, reason = "this is the only place for it")]
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Creates a file to write, in place of any file or link that has its name. It never follows a link, so what is
/// written can't end up in a file elsewhere. Its name isn't durable yet.
///
/// # Errors
///
/// Returns an error if what has the name can't be removed, or the file can't be created, also when something took the
/// name meanwhile.
pub fn create_replacing(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let file = File::options().write(true).create_new(true).open(path)?;
    step(path);
    Ok(file)
}

/// Opens a file that exists only if it is a regular file, or a link to one. Anything else, such as a pipe or a device,
/// can make opening or reading it wait for ever, so it is refused before anything is read.
///
/// # Errors
///
/// Returns an error of the kind [`io::ErrorKind::IsADirectory`] for a directory, of the kind
/// [`io::ErrorKind::InvalidData`] for anything else that isn't a regular file, and any error opening it.
pub fn open_regular(options: &mut fs::OpenOptions, path: impl AsRef<Path>) -> io::Result<File> {
    // Opening a pipe would wait for the other side. This changes nothing for a regular file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NONBLOCK.bits();
        options.custom_flags(i32::try_from(flags).unwrap_or(0));
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "is not a regular file",
        ));
    }
    Ok(file)
}

/// Makes the names in a file's directory durable.
///
/// # Errors
///
/// Returns an error if that is uncertain.
pub fn parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), directory)
}

/// Creates a directory, and those it is in, unless they exist. Then makes the names of all of them durable,
/// because whoever created them can have ended before that.
///
/// `first_file` is the name of what the caller creates in it next. Once that exists, all of this has happened
/// before, and only the name of `path` itself is synchronized again. All of them can take 50 ms.
///
/// Some names can't be made durable, although everything else works, and that is ignored. This process may not be
/// allowed to list the directory that a name is in, or that can be on a file system that nobody can change, or on
/// one that has no such function, as with some network file systems. For directories that existed and are further
/// up, other errors are ignored too, because it is only a precaution there: most are as old as the system.
///
/// # Errors
///
/// Returns an error if one of them can't be created, or if making the name of a new one or of `path` itself
/// durable fails for another reason.
pub fn create_directory(path: &Path, first_file: &str) -> io::Result<()> {
    // Those that a relative path is in count too.
    let path = absolute(or_current(path))?;
    let is_missing = |path: &&Path| !path.exists();
    let new = path.ancestors().take_while(is_missing).count();
    fs::create_dir_all(&path)?;
    let is_known = path.join(first_file).exists();
    let levels = if is_known { 1 } else { usize::MAX };
    for (level, directory) in path.ancestors().enumerate().take(levels) {
        match parent(directory) {
            Err(error) if level < new.max(1) && !is_impossible(&error) => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Returns whether an error says that the names in a directory can never be synchronized, and not that it failed.
fn is_impossible(error: &io::Error) -> bool {
    /// Apple's `ENOTSUP`. Rust has no kind for it, only for `EOPNOTSUPP`, which is the same on Linux.
    const APPLE_ENOTSUP: i32 = 45;
    matches!(
        error.kind(),
        PermissionDenied | InvalidInput | ReadOnlyFilesystem | Unsupported
    ) || cfg!(target_vendor = "apple") && error.raw_os_error() == Some(APPLE_ENOTSUP)
}

/// A relative path with one part is in the current directory.
fn or_current(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

/// Marks the end of one change to the names of files, such as creating, renaming or deleting one. A test may stop the
/// work there, as a process can stop at any moment.
pub fn step(path: &Path) {
    #[cfg(feature = "watch-sync")]
    watch::ask_step(path);
    #[cfg(not(feature = "watch-sync"))]
    let _ = path;
}

/// Deletes a file, or a directory with all that it holds, as `fs::remove_dir_all` does, one name at a time, each a
/// [`step`]. A link is deleted, and not what it leads to.
///
/// # Errors
///
/// Returns the first error, such as `NotFound` if there is nothing at `path`.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        fs::remove_file(path)?;
        step(path);
        return Ok(());
    }
    let mut names = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    #[cfg(feature = "watch-sync")]
    let in_order = watch::deletes_in_order();
    #[cfg(not(feature = "watch-sync"))]
    let in_order = false;
    if !in_order {
        names.reverse();
    }
    for name in names {
        match remove_tree(&path.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    fs::remove_dir(path)?;
    step(path);
    Ok(())
}

/// Lets tests take the place of the disk.
#[cfg(feature = "watch-sync")]
pub mod watch {
    use std::{
        fs::File,
        io,
        path::Path,
        sync::{Arc, PoisonError, RwLock},
    };

    /// What is made durable.
    #[derive(Clone, Copy, Debug)]
    pub enum Synced<'a> {
        /// The contents of a file.
        File(&'a File),
        /// The names in a directory.
        Directory(&'a Path),
    }

    /// Returns how it went if it took care of something itself. The disk isn't asked then.
    type Watcher = dyn Fn(Synced<'_>) -> Option<io::Result<()>> + Send + Sync;

    static WATCHERS: RwLock<Vec<Arc<Watcher>>> = RwLock::new(Vec::new());

    /// Calls a function before anything is made durable, until the returned value is dropped. Dropping it doesn't wait
    /// for a call that is still running on another thread, which can still answer once it is dropped: a test that
    /// looks at what its function recorded ends what synchronizes first, such as its engine or server.
    pub fn watch(
        watcher: impl Fn(Synced<'_>) -> Option<io::Result<()>> + Send + Sync + 'static,
    ) -> Watch {
        let watcher: Arc<Watcher> = Arc::new(watcher);
        let mut watchers = WATCHERS.write().unwrap_or_else(PoisonError::into_inner);
        watchers.push(Arc::clone(&watcher));
        Watch(watcher)
    }

    /// Ends what [`watch`] started when it is dropped.
    #[must_use]
    pub struct Watch(Arc<Watcher>);

    impl Drop for Watch {
        fn drop(&mut self) {
            let mut watchers = WATCHERS.write().unwrap_or_else(PoisonError::into_inner);
            watchers.retain(|watcher| !Arc::ptr_eq(watcher, &self.0));
        }
    }

    /// Takes the place of [`super::start_write_back`]: a file, the first byte, and how many bytes.
    type WriteBackWatcher = dyn Fn(&File, u64, u64) + Send + Sync;

    static WRITE_BACK_WATCHERS: RwLock<Vec<Arc<WriteBackWatcher>>> = RwLock::new(Vec::new());

    /// Calls a function in place of starting a write-back, until the returned value is dropped. The system isn't
    /// asked then.
    pub fn watch_write_back(
        watcher: impl Fn(&File, u64, u64) + Send + Sync + 'static,
    ) -> WriteBackWatch {
        let watcher: Arc<WriteBackWatcher> = Arc::new(watcher);
        let mut watchers = WRITE_BACK_WATCHERS
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        watchers.push(Arc::clone(&watcher));
        WriteBackWatch(watcher)
    }

    /// Ends what [`watch_write_back`] started when it is dropped.
    #[must_use]
    pub struct WriteBackWatch(Arc<WriteBackWatcher>);

    impl Drop for WriteBackWatch {
        fn drop(&mut self) {
            let mut watchers = WRITE_BACK_WATCHERS
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            watchers.retain(|watcher| !Arc::ptr_eq(watcher, &self.0));
        }
    }

    /// Returns whether a watcher took the place of the system.
    pub(super) fn ask_write_back(file: &File, offset: u64, len: u64) -> bool {
        let watchers = WRITE_BACK_WATCHERS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for watcher in &watchers {
            watcher(file, offset, len);
        }
        !watchers.is_empty()
    }

    /// What a log otherwise gets from chance and from the clock of the system.
    #[derive(Clone, Copy, Debug)]
    pub struct Given {
        /// The salt of a log that is created.
        pub salt: u32,
        /// The time in all marks, in Unix milliseconds.
        pub time_ms: i64,
    }

    /// Is called with the path of a log, and whether it is being created.
    type LogWatcher = dyn Fn(&Path, bool) -> Option<Given> + Send + Sync;

    static LOG_WATCHERS: RwLock<Vec<Arc<LogWatcher>>> = RwLock::new(Vec::new());

    /// Calls a function whenever a log is created or opened, until the returned value is dropped. Logs for which it
    /// returns something have the same bytes after the same writes.
    pub fn watch_logs(
        watcher: impl Fn(&Path, bool) -> Option<Given> + Send + Sync + 'static,
    ) -> LogWatch {
        let watcher: Arc<LogWatcher> = Arc::new(watcher);
        let mut watchers = LOG_WATCHERS.write().unwrap_or_else(PoisonError::into_inner);
        watchers.push(Arc::clone(&watcher));
        LogWatch(watcher)
    }

    /// Ends what [`watch_logs`] started when it is dropped.
    #[must_use]
    pub struct LogWatch(Arc<LogWatcher>);

    impl Drop for LogWatch {
        fn drop(&mut self) {
            let mut watchers = LOG_WATCHERS.write().unwrap_or_else(PoisonError::into_inner);
            watchers.retain(|watcher| !Arc::ptr_eq(watcher, &self.0));
        }
    }

    pub(crate) fn given(path: &Path, is_new: bool) -> Option<Given> {
        let watchers = LOG_WATCHERS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        watchers.iter().find_map(|watcher| watcher(path, is_new))
    }

    /// Is called after each [`super::step`]: with the path that changed.
    type StepWatcher = dyn Fn(&Path) + Send + Sync;

    static STEP_WATCHERS: RwLock<Vec<Arc<StepWatcher>>> = RwLock::new(Vec::new());

    /// Calls a function after each step of changes to the names of files, until the returned value is dropped.
    pub fn watch_steps(watcher: impl Fn(&Path) + Send + Sync + 'static) -> StepWatch {
        let watcher: Arc<StepWatcher> = Arc::new(watcher);
        let mut watchers = STEP_WATCHERS
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        watchers.push(Arc::clone(&watcher));
        StepWatch(watcher)
    }

    /// Ends what [`watch_steps`] started when it is dropped.
    #[must_use]
    pub struct StepWatch(Arc<StepWatcher>);

    impl Drop for StepWatch {
        fn drop(&mut self) {
            let mut watchers = STEP_WATCHERS
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            watchers.retain(|watcher| !Arc::ptr_eq(watcher, &self.0));
        }
    }

    pub(super) fn ask_step(path: &Path) {
        let watchers = STEP_WATCHERS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for watcher in &watchers {
            watcher(path);
        }
    }

    thread_local! {
        static IN_ORDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Makes [`super::remove_tree`] on this thread delete names in the order of their bytes, and not the other way round,
    /// so that tests see both.
    pub fn delete_in_order(in_order: bool) {
        IN_ORDER.with(|cell| cell.set(in_order));
    }

    pub(super) fn deletes_in_order() -> bool {
        IN_ORDER.with(std::cell::Cell::get)
    }

    pub(super) fn ask(synced: Synced<'_>) -> Option<io::Result<()>> {
        // Not while the list is locked: a slow watcher, which some tests have, would hold up synchronizations of all
        // others, and every test that starts or ends watching.
        let watchers = WATCHERS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // All of them are called, even if the first one took care of it.
        let answers: Vec<_> = watchers
            .iter()
            .filter_map(|watcher| watcher(synced))
            .collect();
        answers.into_iter().reduce(io::Result::and)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::*;

    /// A pipe is refused without waiting for anything to write to it, and a link to a regular file is followed, as some
    /// people link files of their data on purpose.
    #[test]
    fn only_regular_files_are_opened() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, b"data").unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let pipe = directory.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        for path in [&file, &link] {
            let mut opened = open_regular(File::options().read(true).append(true), path).unwrap();
            io::Write::write_all(&mut opened, b"!").unwrap();
        }
        assert_eq!(fs::read(&file).unwrap(), b"data!!");
        for options in [File::options().read(true), File::options().append(true)] {
            let error = open_regular(options, &pipe).unwrap_err();
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::Other
                ) || error.raw_os_error().is_some(),
                "{error}"
            );
        }
        let error = open_regular(File::options().read(true), directory.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
    }

    #[test]
    fn directories_are_created_once() {
        let root = tempdir().unwrap();
        let path = root.path().join("new/database");
        create_directory(&path, "file").unwrap();
        create_directory(&path, "file").unwrap();
        assert!(path.is_dir());

        fs::write(path.join("file"), "").unwrap();
        create_directory(&path.join("file"), "file").unwrap_err();
        create_directory(&path.join("file/below"), "file").unwrap_err();
    }

    #[test]
    fn a_name_without_a_directory_is_in_the_current_one() {
        parent(Path::new("Cargo.toml")).unwrap();
    }

    #[test]
    fn only_impossible_synchronizations_are_ignored() {
        // EPERM, EACCES, EINVAL, and EROFS, then what a file system without the function answers.
        let unsupported: &[i32] = if cfg!(target_vendor = "apple") {
            &[45, 78, 102]
        } else if cfg!(target_os = "linux") {
            &[38, 95]
        } else {
            &[]
        };
        for &number in [1, 13, 22, 30].iter().chain(unsupported) {
            assert!(
                is_impossible(&io::Error::from_raw_os_error(number)),
                "{number}"
            );
        }
        // EIO and ENOSPC.
        for number in [5, 28] {
            assert!(
                !is_impossible(&io::Error::from_raw_os_error(number)),
                "{number}"
            );
        }
    }

    #[test]
    fn the_directory_around_it_does_not_have_to_be_readable() {
        let root = tempdir().unwrap();
        let outer = root.path().join("outer");
        fs::create_dir(&outer).unwrap();

        // Files can be created in it, but not listed.
        fs::set_permissions(&outer, fs::Permissions::from_mode(0o300)).unwrap();
        let first = create_directory(&outer.join("new/database"), "file");
        let second = create_directory(&outer.join("new/database"), "file");
        fs::set_permissions(&outer, fs::Permissions::from_mode(0o700)).unwrap();
        first.unwrap();
        second.unwrap();
    }
}
