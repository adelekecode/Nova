//! Tests what is left of a database after losing power at any moment.
//!
//! The system can keep changes in memory until they are synchronized. Losing power undoes any of them, in
//! any combination: the contents of files, and their names in a directory. So the tests take the place of the
//! disk and remember what was synchronized. Whenever the engine asks to synchronize something, they work out
//! which states losing power could leave at that moment, and open a database in each of them.
//!
//! The disk can also be full from any of these moments on.

mod no_space_at_start;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    fs::{self, File, OpenOptions},
    hash::{DefaultHasher, Hash as _, Hasher as _},
    io::{self, Read as _, Seek as _, Write as _},
    mem,
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Once,
        atomic::{AtomicUsize, Ordering::Relaxed, Ordering::SeqCst},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(not(target_vendor = "apple"))]
use std::os::fd::AsRawFd;
#[cfg(target_vendor = "apple")]
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use nova_index::Matcher;
use nova_storage::{
    LogEnd, UnclearStart, inspect,
    sync::watch::{Given, LogWatch, Synced, Watch, watch, watch_logs},
};
use nova_types::{Point, Retention, SeriesKey};
use tempfile::{TempDir, tempdir};

use crate::{
    Description, DiskLimits, Durability, Engine, EngineError, EngineOptions, Hook,
    checkpoint::{
        Stage,
        tests::{is_long, keeps, limits},
    },
    retention::Moment,
};

/// Neither directory exists at first.
const DATABASE: &str = "new/database";
/// The file that keeps space for the time when the disk is full.
const RESERVE: &str = "RESERVE";

/// The time in all tests here, in Unix milliseconds.
const WALL_MS: i64 = 1_700_000_000_000;

/// Files and directories by their paths. Directories have no contents.
type Tree = BTreeMap<PathBuf, Option<Bytes>>;

/// The contents of a file. Shared, since most files are the same in thousands of images, which would take gigabytes.
type Bytes = Arc<Vec<u8>>;

/// The images that were there before, by a hash of all of their contents, since the contents themselves take far more
/// memory. Two images with the same hash are so unlikely that no run ever leaves one out.
#[derive(Default)]
struct Known(HashSet<u64>);

impl Known {
    /// Returns whether the image is new.
    fn insert(&mut self, tree: &Tree, progress: Progress) -> bool {
        let mut hasher = DefaultHasher::new();
        (tree, progress).hash(&mut hasher);
        self.0.insert(hasher.finish())
    }
}

/// A share of the steps of [`steps`]. A long run has so many images that several machines divide them.
///
/// Each machine makes all images, and recovers those from its steps, with everything that another loss of power leaves
/// then. The threads of the engine don't always take turns in the same way, so an image that one machine has can differ
/// a little from that of another, for example in the marks of a log. If the contents decided, neither would recover it
/// then. So one machine recovers all that it has from a step.
///
/// The steps of a part follow each other, since recovering the images of two neighbors can leave the same images.
#[derive(Clone, Copy, Debug)]
struct Part {
    /// From 0.
    index: usize,
    count: usize,
}

/// About how many images there are from each step, after those from before the first one. The parts take about equally
/// long as long as this is about right, and nothing else depends on it.
const IMAGES_OF_STEPS: [usize; 21] = [
    32, 7, 52, 142, 67, 7, 205, 661, 72, 129, 571, 73, 61, 61, 7, 619, 341, 72, 798, 101, 539,
];

impl Part {
    /// Returns the share that `NOVA_TEST_PART`, from 0, and `NOVA_TEST_PARTS` say, or everything without them.
    fn from_environment() -> Self {
        let part = Self::read(|name| env::var(name).ok());
        assert!(
            part.count == 1 || is_long(),
            "only a long run has parts, since a short one leaves images out itself"
        );
        part
    }

    fn read(variable: impl Fn(&str) -> Option<String>) -> Self {
        let read = |name| variable(name).map(|value| value.parse::<usize>().expect(name));
        match (read("NOVA_TEST_PART"), read("NOVA_TEST_PARTS")) {
            (None, None) => Self { index: 0, count: 1 },
            (Some(index), Some(count)) if index < count => Self { index, count },
            other => panic!("not a part, counted from 0, and the number of parts: {other:?}"),
        }
    }

    /// Returns whether it has the images from the time when this many steps had begun.
    fn has(self, started: usize) -> bool {
        let all: usize = IMAGES_OF_STEPS.iter().sum();
        let before: usize = IMAGES_OF_STEPS[..started].iter().sum();
        // The part in which the middle of the step is.
        (2 * before + IMAGES_OF_STEPS[started]) * self.count / (2 * all) == self.index
    }

    /// Returns its share of some images, and says how many of them that is.
    fn of(self, what: &str, images: Vec<Image>) -> Vec<Image> {
        let all = images.len();
        let mut images = images;
        images.retain(|image| self.has(image.progress.started));
        let steps = (0..IMAGES_OF_STEPS.len()).filter(|&step| self.has(step));
        say(
            what,
            &format!(
                "part {} of {} has {} of {all} images, from the steps {:?}",
                self.index + 1,
                self.count,
                images.len(),
                steps.collect::<Vec<_>>(),
            ),
        );
        assert!(!images.is_empty(), "{self:?} would check nothing {what}");
        images
    }
}

/// Every step is in exactly one part, so that nothing is left out as long as every part runs.
#[test]
fn the_parts_of_a_long_run_are_everything() {
    assert_eq!(IMAGES_OF_STEPS.len(), steps().len() + 1);
    for count in 1..=12 {
        let part = |index: usize| {
            Part::read(|name| {
                let value = if name == "NOVA_TEST_PART" {
                    index
                } else {
                    count
                };
                Some(value.to_string())
            })
        };
        let parts: Vec<_> = (0..count).map(part).collect();
        for step in 0..IMAGES_OF_STEPS.len() {
            let having = parts.iter().filter(|part| part.has(step)).count();
            assert_eq!(having, 1, "step {step} of {count} parts");
        }
    }
    let part = Part::read(|_| None);
    assert!((0..IMAGES_OF_STEPS.len()).all(|step| part.has(step)));
}

/// What is at a path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Node {
    Directory,
    /// The position in [`State::files`].
    File(usize),
}

#[derive(Clone, Debug, Default)]
struct Contents {
    now: Bytes,
    durable: Bytes,
    /// The part that could not be synchronized, until the file is cut before it. Some systems drop such a part,
    /// but still show it and report success later.
    dropped: Option<Range<usize>>,
}

/// Everything in a directory, and what of it is durable.
#[derive(Clone, Debug, Default)]
struct State {
    files: Vec<Contents>,
    now: BTreeMap<PathBuf, Node>,
    durable: BTreeMap<PathBuf, Node>,
    /// If not zero, unsynchronized contents are lost or kept as whole pages, in this many random mixes. See
    /// [`Unsynced::Pages`].
    mixes: u64,
    /// How many times power was lost, or the process killed, before this.
    losses: u32,
}

/// What became of contents that were not synchronized.
#[derive(Clone, Copy, Debug)]
enum Unsynced {
    Lost,
    Kept,
    /// Half of what was added.
    Half,
    /// The size was kept, but nothing else.
    Zeros,
    /// Each page of [`PAGE`] bytes that was changed has its new contents, its old ones, or zeros if it is beyond the old end.
    /// Any of them can be written while one before it isn't. The size is the old one, the new one, or any page in
    /// between. The number chooses one such mix.
    Pages(u64),
}

/// What a system writes back to the disk as one piece, in any order.
const PAGE: usize = 4096;

/// By the positions in [`State::files`].
type Fates = HashMap<usize, Unsynced>;

impl Unsynced {
    const ALL: [Self; 4] = [Self::Lost, Self::Kept, Self::Half, Self::Zeros];
}

/// Returns whether a file is only a help that nothing depends on: `TIMES`, which is never synchronized. Any of its contents
/// must be harmless, but not in every combination with those of all other files.
fn is_unimportant(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.starts_with("TIMES"))
}

impl State {
    /// A state that losing power doesn't change.
    fn of(tree: &Tree) -> Self {
        let mut state = Self::default();
        for (path, contents) in tree {
            let node = contents.as_ref().map_or(Node::Directory, |contents| {
                state.files.push(Contents {
                    now: Arc::clone(contents),
                    durable: Arc::clone(contents),
                    dropped: None,
                });
                Node::File(state.files.len() - 1)
            });
            state.now.insert(path.clone(), node);
        }
        state.durable.clone_from(&state.now);
        state
    }

    /// Returns what losing power can leave.
    fn after_losing_power(&self) -> HashSet<Tree> {
        let paths: BTreeSet<_> = self.now.keys().chain(self.durable.keys()).collect();
        let (unimportant, changed): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .filter(|path| self.now.get(*path) != self.durable.get(*path))
            .partition(|path| is_unimportant(path));
        let mut kept: Vec<HashSet<&PathBuf>> = Vec::new();
        if changed.len() <= 4 {
            for combination in 0_u32..1 << changed.len() {
                let is_kept = |(index, _): &(usize, _)| combination & (1 << index) != 0;
                let paths = changed.iter().enumerate().filter(is_kept);
                kept.push(paths.map(|(_, path)| *path).collect());
            }
        } else {
            kept.push(HashSet::new());
            kept.push(changed.iter().copied().collect());
            for one in &changed {
                kept.push(HashSet::from([*one]));
                kept.push(changed.iter().copied().filter(|path| path != one).collect());
            }
        }
        let fates = if self.mixes > 0 {
            self.page_fates()
        } else {
            self.fates()
        };
        let ending = self.logs_that_only_end();
        let combinations = kept
            .iter()
            .flat_map(|kept| fates.iter().map(move |fates| (kept, fates)));
        // The files that don't matter take turns, so that they don't multiply the combinations of the others.
        let turns = combinations.zip(self.files.len()..);
        turns
            .map(|((kept, fates), turn)| {
                let (mut kept, mut fates) = (kept.clone(), fates.clone());
                if (turn / Unsynced::ALL.len()).is_multiple_of(2) {
                    kept.extend(&unimportant);
                }
                for file in self.unsynced(true) {
                    let fate = Unsynced::ALL[turn % Unsynced::ALL.len()];
                    fates.entry(file).or_insert(fate);
                }
                for &file in &ending {
                    fates.insert(file, Unsynced::Lost);
                }
                self.tree(&kept, &fates)
            })
            .collect()
    }

    /// Returns the logs that lack only the mark that ends them while no newer log has a write, which can have one fate
    /// for all.
    ///
    /// A switch ends a log with a mark before the next one begins, and the log before is synchronized after that. If
    /// power is lost before, the mark can be there, torn or gone. Whole, the log is complete and the newer one is kept.
    /// Torn or gone, the log is shorter than the newer one says, so a start cuts it where the mark began and removes
    /// the newer one. That one holds only marks, so nothing is lost either way, and the points are the same: the mark
    /// is no write. This keeps the images of a switch from multiplying with every step of the checkpoint while the
    /// mark waits for the sync. Once the newer log has a write, the fates differ, since a start removes it after a torn
    /// end, and each of them is tested.
    ///
    /// With `NOVA_TEST_EVERY_END_MARK_FATE` set, there are none, so that runs with and without it count the images
    /// that this saves.
    fn logs_that_only_end(&self) -> BTreeSet<usize> {
        if env::var_os("NOVA_TEST_EVERY_END_MARK_FATE").is_some() {
            return BTreeSet::new();
        }
        let mut logs: Vec<_> = self
            .now
            .iter()
            .filter_map(|(path, node)| {
                let Node::File(file) = *node else { return None };
                let name = path.file_name()?.to_str()?;
                let is_log = (name == FIRST_LOG || name.starts_with("nova-"))
                    && path.extension().is_some_and(|extension| extension == "wal");
                is_log.then_some((path, file))
            })
            .collect();
        // Names sort by age, but for that of the first log, which has no number.
        logs.sort_by_key(|(path, _)| !path.ends_with(FIRST_LOG));
        let mut ending = BTreeSet::new();
        for (index, &(_, file)) in logs.iter().enumerate() {
            let contents = &self.files[file];
            let added = contents.now.strip_prefix(contents.durable.as_slice());
            if !added.is_some_and(is_lone_end_mark) {
                continue;
            }
            let copies = tempdir().unwrap();
            let has_writes = |&(_, file): &(&PathBuf, usize)| {
                let path = copies.path().join(format!("{file}.wal"));
                fs::write(&path, self.files[file].now.as_slice()).unwrap();
                nova_storage::Wal::has_frames_besides_marks(&path).unwrap()
            };
            if !logs[index + 1..].iter().any(has_writes) {
                ending.insert(file);
            }
        }
        ending
    }

    /// Returns the files whose contents aren't all durable: either those that matter or those that don't, see
    /// [`is_unimportant`].
    fn unsynced(&self, unimportant: bool) -> BTreeSet<usize> {
        let nodes = self.now.iter().chain(&self.durable);
        nodes
            .filter_map(|(path, node)| match node {
                Node::File(file) if is_unimportant(path) == unimportant => Some(*file),
                Node::File(_) | Node::Directory => None,
            })
            .filter(|&file| self.files[file].now != self.files[file].durable)
            .collect()
    }

    /// Returns what can become of the files that are not synchronized, as pages. All are lost or kept, or each has a
    /// mix of its own.
    fn page_fates(&self) -> Vec<Fates> {
        let files = self.unsynced(false);
        let all = |fate| files.iter().map(|&file| (file, fate)).collect();
        let mut fates: Vec<Fates> = vec![all(Unsynced::Lost), all(Unsynced::Kept)];
        for mix in 0..self.mixes {
            let mixed = files
                .iter()
                .map(|&file| (file, Unsynced::Pages(mix * 7_919 + file as u64)));
            fates.push(mixed.collect());
        }
        fates
    }

    /// Returns what can become of the files that are not synchronized. Each one has its own fate.
    fn fates(&self) -> Vec<Fates> {
        let files = self.unsynced(false);
        if files.len() <= 3 {
            return files.iter().fold(vec![Fates::new()], |all, &file| {
                let with = |fates: &Fates| {
                    Unsynced::ALL.map(|fate| {
                        let mut fates = fates.clone();
                        fates.insert(file, fate);
                        fates
                    })
                };
                all.iter().flat_map(with).collect()
            });
        }
        // One differs from all others.
        let mut all = Vec::new();
        for &one in &files {
            for fate in Unsynced::ALL {
                for others in Unsynced::ALL {
                    let mut fates: Fates = files.iter().map(|&file| (file, others)).collect();
                    fates.insert(one, fate);
                    all.push(fates);
                }
            }
        }
        all
    }

    /// Returns what is left if only some names were kept of those that are not durable.
    fn tree(&self, kept: &HashSet<&PathBuf>, fates: &Fates) -> Tree {
        let mut tree = Tree::new();
        // Directories come before what is in them.
        for path in self
            .now
            .keys()
            .chain(self.durable.keys())
            .collect::<BTreeSet<_>>()
        {
            let side = if kept.contains(path) {
                &self.now
            } else {
                &self.durable
            };
            let parent = path.parent().unwrap_or(Path::new(""));
            let is_reachable = parent.as_os_str().is_empty() || tree.contains_key(parent);
            if let Some(node) = side.get(path).filter(|_| is_reachable) {
                // A write to a log that has its size but not its contents needs a repair, as RFC 0007 says. It was
                // never confirmed, but nothing tells it from damage. That is no excuse for what replaces a log.
                let is_replaced = self
                    .durable
                    .get(path)
                    .is_some_and(|durable| durable != node);
                let is_log =
                    !is_replaced && path.extension().is_some_and(|extension| extension == "wal");
                let contents = match node {
                    Node::Directory => None,
                    Node::File(file) => {
                        let fate = fates.get(file).copied().unwrap_or(Unsynced::Lost);
                        Some(self.files[*file].after(fate, is_log))
                    }
                };
                tree.insert(path.clone(), contents);
            }
        }
        tree
    }

    /// Makes the directory hold exactly this state. Returns which file has which number, and all of them opened. See
    /// [`Inner::open`]. In a directory of an image before, files that are the same stay, since creating and deleting
    /// files is most of what a test of an image costs.
    fn write(&self, directory: &Path) -> (HashMap<u64, usize>, Vec<File>) {
        let mut found = BTreeMap::new();
        all_in(directory, Path::new(""), &mut found);
        // Those inside first, so a directory is empty once it goes.
        for (path, is_directory) in found.iter().rev() {
            let is_kept = match self.now.get(path) {
                Some(Node::Directory) => *is_directory,
                Some(Node::File(_)) => !is_directory,
                None => false,
            };
            if !is_kept {
                let path = directory.join(path);
                if *is_directory {
                    fs::remove_dir_all(path).unwrap();
                } else {
                    fs::remove_file(path).unwrap();
                }
            }
        }
        let (mut numbers, mut open) = (HashMap::new(), Vec::new());
        for (path, node) in &self.now {
            let is_there = found.contains_key(path);
            let path = directory.join(path);
            match node {
                Node::Directory if is_there => {}
                Node::Directory => fs::create_dir(path).unwrap(),
                Node::File(file) => {
                    let contents = &self.files[*file].now;
                    let opened = is_there.then(|| same_file(&path, contents)).flatten();
                    let opened = opened.unwrap_or_else(|| {
                        if is_there {
                            fs::remove_file(&path).unwrap();
                        }
                        // Opened once, since creating files is most of what a test of an image does.
                        let mut created = File::create_new(&path).unwrap();
                        created.write_all(contents).unwrap();
                        created
                    });
                    numbers.insert(opened.metadata().unwrap().ino(), *file);
                    open.push(opened);
                }
            }
        }
        // Now and then, nothing of the image before is left.
        if WRITTEN.fetch_add(1, Relaxed).is_multiple_of(32) {
            let mut found = BTreeMap::new();
            all_in(directory, Path::new(""), &mut found);
            let wanted = self
                .now
                .iter()
                .map(|(path, node)| (path.clone(), *node == Node::Directory));
            assert!(
                found.into_iter().eq(wanted),
                "the directory isn't the image"
            );
            for (path, node) in &self.now {
                if let Node::File(file) = node {
                    let contents = fs::read(directory.join(path)).unwrap();
                    assert!(
                        contents == *self.files[*file].now,
                        "{} differs",
                        path.display()
                    );
                }
            }
        }
        (numbers, open)
    }
}

/// How often a state was written, to check now and then that nothing of the one before is left.
static WRITTEN: AtomicUsize = AtomicUsize::new(0);

/// Adds what is in the directory, and whether each is a directory, also the reserve.
fn all_in(root: &Path, directory: &Path, found: &mut BTreeMap<PathBuf, bool>) {
    for entry in fs::read_dir(root.join(directory)).unwrap() {
        let entry = entry.unwrap();
        let path = directory.join(entry.file_name());
        let is_directory = entry.file_type().unwrap().is_dir();
        found.insert(path.clone(), is_directory);
        if is_directory {
            all_in(root, &path, found);
        }
    }
}

/// Returns the file opened, after writing the contents unless it has them already, if nothing else is the same file.
fn same_file(path: &Path, contents: &[u8]) -> Option<File> {
    let mut file = OpenOptions::new().read(true).write(true).open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return None;
    }
    let is_same = metadata.len() == contents.len() as u64 && {
        let mut now = Vec::with_capacity(contents.len());
        file.read_to_end(&mut now).ok()?;
        now == contents
    };
    if !is_same {
        file.set_len(0).ok()?;
        file.rewind().ok()?;
        file.write_all(contents).ok()?;
    }
    Some(file)
}

impl Contents {
    fn needs_space(&self) -> bool {
        !self.durable.starts_with(self.now.as_slice())
    }

    fn set(&mut self, now: Vec<u8>) {
        self.dropped = self.dropped.take().filter(|part| now.len() > part.start);
        // What is the same stays shared with the images before.
        if *self.now != now {
            self.now = Arc::new(now);
        }
    }

    fn sync(&mut self) {
        self.durable.clone_from(&self.now);
        if let Some(part) = &self.dropped {
            let end = part.end.min(self.durable.len());
            Arc::make_mut(&mut self.durable)[part.start..end].fill(0);
        }
    }

    fn fail_to_sync(&mut self) {
        let same = self.now.iter().zip(self.durable.iter());
        let first = same.take_while(|(now, durable)| now == durable).count();
        let start = self
            .dropped
            .as_ref()
            .map_or(first, |part| part.start.min(first));
        self.dropped = Some(start..self.now.len());
    }

    /// A log is only ever added to.
    fn after(&self, unsynced: Unsynced, is_log: bool) -> Bytes {
        let added = self.now.strip_prefix(self.durable.as_slice());
        // The mark that says the log before is durable follows a sync of that log that never failed, so a start finds
        // that log whole whether the mark is there, torn or gone, and keeps this one. Only its writes after the mark
        // would matter, and they make the mark durable too. So one fate stands for all, which keeps the images of a
        // switch to a new log from multiplying with every step of the checkpoint while the mark waits for a sync.
        if is_log && added.is_some_and(is_lone_previous_mark) {
            return Arc::clone(&self.durable);
        }
        match (unsynced, added) {
            (Unsynced::Pages(mix), _) => Arc::new(self.pages(mix)),
            (Unsynced::Kept, _) => Arc::clone(&self.now),
            (Unsynced::Half, Some(added)) => {
                Arc::new([self.durable.as_slice(), &added[..added.len() / 2]].concat())
            }
            (Unsynced::Zeros, Some(added)) if !is_log => {
                Arc::new([self.durable.as_slice(), &vec![0; added.len()]].concat())
            }
            _ => Arc::clone(&self.durable),
        }
    }
}

impl Contents {
    /// See [`Unsynced::Pages`].
    fn pages(&self, mix: u64) -> Vec<u8> {
        let mut random = Random(mix);
        let (now, durable) = (&self.now, &self.durable);
        let longest = now.len().max(durable.len());
        let page = |bytes: &[u8], start: usize| {
            let mut page = bytes.get(start..).unwrap_or_default().to_vec();
            page.resize(PAGE, 0);
            page
        };
        let mut contents = Vec::with_capacity(longest + PAGE);
        for start in (0..longest).step_by(PAGE) {
            let (changed, before) = (page(now, start), page(durable, start));
            let choices = if start >= durable.len() { 3 } else { 2 };
            contents.extend(match random.below(choices) {
                0 if changed != before => changed,
                2 => vec![0; PAGE],
                _ => before,
            });
        }
        // The old size, the new one, or the end of a page between them.
        let (shorter, longer) = (now.len().min(durable.len()), longest);
        let mut sizes = vec![durable.len(), now.len()];
        sizes.extend((shorter.div_ceil(PAGE)..longer.div_ceil(PAGE)).map(|pages| pages * PAGE));
        let size = sizes[random.below(sizes.len())].min(longest);
        contents.truncate(size);
        contents
    }
}

#[test]
fn a_lone_mark_for_the_log_before_is_told_from_other_marks() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = nova_storage::Wal::create(&path).unwrap();
    let before = fs::read(&path).unwrap().len();
    let previous = nova_storage::Previous {
        number: 1,
        salt: 2,
        len: 3,
    };
    wal.note_previous(previous).unwrap();
    let after = fs::read(&path).unwrap();
    assert!(is_lone_previous_mark(&after[before..]));
    wal.syncer().sync().unwrap();
    wal.mark().unwrap();
    let marked = fs::read(&path).unwrap();
    assert!(marked.len() > after.len());
    assert!(!is_lone_previous_mark(&marked[after.len()..]));
}

#[test]
fn the_writes_of_a_log_end_before_the_marks_that_end_it() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nova.wal");
    let mut wal = nova_storage::Wal::create(&path).unwrap();
    let series: SeriesKey = "cpu".parse().unwrap();
    wal.append(&series, &Point::new(1, 1.0)).unwrap();
    wal.syncer().sync().unwrap();
    wal.mark().unwrap();
    wal.append(&series, &Point::new(2, 1.0)).unwrap();
    let written = fs::read(&path).unwrap();
    assert_eq!(writes_end(&path, &written), written.len());
    wal.syncer().sync().unwrap();
    wal.mark().unwrap();
    wal.end().unwrap();
    let ended = fs::read(&path).unwrap();
    assert!(ended.len() > written.len());
    assert_eq!(writes_end(&path, &ended), written.len());
}

/// A disk that a panic left locked doesn't answer for what isn't on it, so the tests of other disks go on.
#[test]
fn a_disk_that_a_panic_left_locked_doesnt_stop_others() {
    let (disk, _watch) = Disk::new(State::default(), Progress::default(), true, Space::Plenty);
    let panicked = Arc::clone(&disk);
    let _ = thread::spawn(move || {
        let _inner = panicked.lock();
        panic!("a test that failed");
    })
    .join();
    assert!(disk.inner.is_poisoned());
    let other = tempdir().unwrap();
    assert!(disk.sync(Synced::Directory(other.path())).is_none());
    let file = File::create(other.path().join("file")).unwrap();
    assert!(disk.sync(Synced::File(&file)).is_none());
}

/// A log that lacks only the mark that ends it has one fate while the next one holds only marks, and all of them once
/// that one has a write.
#[test]
fn a_log_that_lacks_only_its_end_has_one_fate_until_the_next_has_writes() {
    let directory = tempdir().unwrap();
    let paths = [
        "nova-00000000000000000001.wal",
        "nova-00000000000000000002.wal",
    ]
    .map(PathBuf::from);
    let series: SeriesKey = "cpu".parse().unwrap();
    let mut wal = nova_storage::Wal::create(directory.path().join(&paths[0])).unwrap();
    wal.append(&series, &Point::new(1, 1.0)).unwrap();
    wal.syncer().sync().unwrap();
    let durable = fs::read(directory.path().join(&paths[0])).unwrap();
    wal.end().unwrap();
    let ended = fs::read(directory.path().join(&paths[0])).unwrap();
    assert!(is_lone_end_mark(&ended[durable.len()..]));
    assert!(!is_lone_previous_mark(&ended[durable.len()..]));
    let follows = nova_storage::Previous {
        number: 1,
        salt: wal.salt().unwrap(),
        len: ended.len() as u64,
    };
    let next_path = directory.path().join(&paths[1]);
    let mut next = nova_storage::Wal::create_at(&next_path, None, Some(follows)).unwrap();
    let marks = fs::read(&next_path).unwrap();
    next.append(&series, &Point::new(2, 1.0)).unwrap();
    let written = fs::read(&next_path).unwrap();
    let nodes: BTreeMap<_, _> = paths
        .iter()
        .cloned()
        .zip([Node::File(0), Node::File(1)])
        .collect();
    let state = |next: &[u8]| State {
        losses: 0,
        files: vec![
            Contents {
                now: Arc::new(ended.clone()),
                durable: Arc::new(durable.clone()),
                dropped: None,
            },
            Contents {
                now: Arc::new(next.to_vec()),
                durable: Arc::new(next.to_vec()),
                dropped: None,
            },
        ],
        now: nodes.clone(),
        durable: nodes.clone(),
        mixes: 0,
    };
    assert_eq!(state(&marks).logs_that_only_end(), BTreeSet::from([0]));
    assert_eq!(state(&written).logs_that_only_end(), BTreeSet::new());
    // The first one has a single image then, and otherwise one for each fate of its end.
    assert_eq!(state(&marks).after_losing_power().len(), 1);
    assert!(state(&written).after_losing_power().len() > 1);
}

/// A write in a new log is durable only once that log and the one before it are, in whichever order they are
/// synchronized: a start removes the new log if the end of the one before is torn, and a synchronization of the log
/// before doesn't cover the newer one.
#[test]
fn a_step_is_durable_once_its_log_and_the_one_before_are_whatever_the_order() {
    let logs = [
        "nova-00000000000000000001.wal",
        "nova-00000000000000000002.wal",
    ]
    .map(PathBuf::from);
    let state = State {
        losses: 0,
        files: vec![
            Contents {
                now: Arc::new(vec![1; 100]),
                durable: Arc::new(vec![1; 60]),
                dropped: None,
            },
            Contents {
                now: Arc::new(vec![2; 50]),
                durable: Arc::new(vec![2; 10]),
                dropped: None,
            },
        ],
        now: logs
            .iter()
            .cloned()
            .zip([Node::File(0), Node::File(1)])
            .collect(),
        durable: logs
            .iter()
            .cloned()
            .zip([Node::File(0), Node::File(1)])
            .collect(),
        mixes: 0,
    };
    for new_first in [true, false] {
        let (disk, _watch) = Disk::new(state.clone(), Progress::default(), false, Space::Plenty);
        let mut inner = disk.lock();
        // The write of the step ends at 40 in the new log, and the log before ends at 100.
        inner
            .step_logs
            .insert(0, vec![(logs[0].clone(), 0, 100), (logs[1].clone(), 1, 40)]);
        let order = if new_first { [1, 0] } else { [0, 1] };
        inner.advance_durable();
        assert_eq!(inner.progress.durable, 0);
        inner.state.files[order[0]].sync();
        inner.advance_durable();
        assert_eq!(
            inner.progress.durable,
            0,
            "only log {} is durable",
            order[0] + 1
        );
        inner.state.files[order[1]].sync();
        inner.advance_durable();
        assert_eq!(inner.progress.durable, 1);
    }

    // A log whose name isn't durable is lost with its writes, and one that is gone had them moved to segments.
    let (disk, _watch) = Disk::new(state, Progress::default(), false, Space::Plenty);
    let mut inner = disk.lock();
    inner
        .step_logs
        .insert(0, vec![(logs[0].clone(), 0, 100), (logs[1].clone(), 1, 40)]);
    inner.state.files[1].sync();
    inner.state.durable.remove(&logs[1]);
    inner.state.now.remove(&logs[0]);
    inner.advance_durable();
    assert_eq!(inner.progress.durable, 0);
    inner.state.durable.insert(logs[1].clone(), Node::File(1));
    inner.advance_durable();
    assert_eq!(inner.progress.durable, 1);
}

/// The name of log 0.
const FIRST_LOG: &str = "nova.wal";

/// Returns where the last frame of a salted log with these contents ends that isn't a mark: before the marks that end
/// it. The file can have more by now, such as a mark that the log got since the contents were read.
fn writes_end(path: &Path, bytes: &[u8]) -> usize {
    let report = inspect(path, LogEnd::Open, UnclearStart::Refuse).unwrap();
    let mut end = bytes.len();
    let marks = report
        .marks
        .iter()
        .map(|&(offset, _)| usize::try_from(offset).unwrap());
    for offset in marks.rev().skip_while(|&offset| offset >= bytes.len()) {
        // A salted frame begins with the length of its payload, after which a header of 12 bytes comes.
        let Some(payload) = bytes.get(offset..offset + 4) else {
            break;
        };
        let payload = u32::from_le_bytes(payload.try_into().unwrap());
        if offset + 12 + usize::try_from(payload).unwrap() != end {
            break;
        }
        end = offset;
    }
    end
}

/// Returns whether bytes are one mark that names the log before as durable, and nothing else: a frame header of 12
/// bytes, then the mark of 39 bytes, which begins with its marker and kind 3. See `nova_wal::Mark`.
fn is_lone_previous_mark(bytes: &[u8]) -> bool {
    bytes.len() == 12 + 39 && bytes[12..15] == [0xFA, 0xFF, 3]
}

/// Returns whether bytes are one mark that ends a log, and nothing else: a frame header of 12 bytes, then the mark of 19
/// bytes, which begins with its marker and kind 2. See `nova_wal::Mark`.
fn is_lone_end_mark(bytes: &[u8]) -> bool {
    bytes.len() == 12 + 19 && bytes[12..15] == [0xFA, 0xFF, 2]
}

/// The `SplitMix64` generator, so that each mix is the same every time.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let value = (value ^ (value >> 31)) % u64::try_from(limit).unwrap();
        usize::try_from(value).unwrap()
    }
}

/// How many steps of a test are stored, at least and at most.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
struct Progress {
    confirmed: usize,
    started: usize,
    /// Steps that were confirmed before the log was last synchronized. With [`Durability::Fast`], only these must be
    /// kept.
    durable: usize,
}

/// What a test finds after something went wrong.
struct Image {
    state: State,
    progress: Progress,
    context: String,
}

/// Takes the place of a disk for one directory.
struct Disk {
    /// Always there, until it is taken for the next image.
    directory: Option<TempDir>,
    /// The path of the directory without symbolic links.
    root: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    state: State,
    /// Which file has which number on the disk.
    numbers: HashMap<u64, usize>,
    /// Keeps the numbers of deleted files from being used again, which Linux does at once. A new file would
    /// otherwise get the contents of a deleted one when the power is lost.
    open: Vec<File>,
    progress: Progress,
    /// Whether to collect images.
    images: Option<Images>,
    space: Space,
    /// For each step that was confirmed on this disk, the logs that must be durable for it, with their files and how
    /// much of each. See [`Disk::confirm`].
    step_logs: BTreeMap<usize, Vec<(PathBuf, usize, usize)>>,
    /// The files of segments when the disk became [`Space::FullUntilFreed`].
    segments_when_full: Vec<PathBuf>,
    /// How often deleting one of those made room.
    freed: usize,
}

/// Whether the disk still has space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Space {
    Plenty,
    /// Nothing more fits after synchronizing this many times. Images are only collected from then on.
    UntilSynced(usize),
    /// Deleting the file that Nova keeps for this makes room.
    Full {
        has_reserve: bool,
    },
    /// Nothing more fits after synchronizing this many times, until the file of a segment is deleted.
    UntilSyncedThenFreed(usize),
    /// Deleting the file of one of the segments that existed then makes room. Nothing else does.
    FullUntilFreed,
}

#[derive(Default)]
struct Images {
    after_losing_power: Vec<Image>,
    /// The process was killed, so nothing is lost yet, but nothing more is durable either.
    after_a_crash: Vec<Image>,
    seen: Known,
}

/// What tells a disk what happens to its files, until it is dropped.
#[expect(dead_code, reason = "they only have to be dropped")]
struct Watches(Watch, LogWatch);

/// Decides the salts of logs and the time in their marks. The same number gives the same images again, also on another
/// machine, and another one gives others. `NOVA_TEST_SEED` sets it.
fn seed() -> u64 {
    env::var("NOVA_TEST_SEED").map_or(0, |seed| seed.parse().expect("NOVA_TEST_SEED"))
}

/// Returns what a log gets in place of chance and the time. Otherwise, two databases that did the same would never be
/// the same, and each image would be recovered as often as it occurs. A log that is created again, also after another
/// loss of power, gets another salt, as it does outside of tests.
fn given(path: &Path, is_new: bool, losses: u32, created: &Mutex<HashMap<PathBuf, u32>>) -> Given {
    let mut salt = 0;
    if is_new {
        let mut created = created.lock().unwrap();
        let times = created.entry(path.to_owned()).or_default();
        *times += 1;
        let mut hasher = DefaultHasher::new();
        (seed(), path, losses, *times).hash(&mut hasher);
        let hash = hasher.finish().to_le_bytes();
        salt = u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]);
    }
    let mut hasher = DefaultHasher::new();
    seed().hash(&mut hasher);
    let later = i64::try_from(hasher.finish() % YEAR).unwrap();
    Given {
        salt,
        time_ms: WALL_MS + later,
    }
}

impl Disk {
    fn new(state: State, progress: Progress, collect: bool, space: Space) -> (Arc<Self>, Watches) {
        Self::new_in(None, state, progress, collect, space)
    }

    /// Does the same as [`Disk::new`], in the directory of a disk before if there is one.
    fn new_in(
        directory: Option<TempDir>,
        state: State,
        progress: Progress,
        collect: bool,
        space: Space,
    ) -> (Arc<Self>, Watches) {
        let losses = state.losses;
        let directory = directory.unwrap_or_else(|| tempdir().unwrap());
        let (numbers, open) = state.write(directory.path());
        let disk = Arc::new(Self {
            root: directory.path().canonicalize().unwrap(),
            directory: Some(directory),
            inner: Mutex::new(Inner {
                state,
                numbers,
                open,
                progress,
                images: collect.then(Images::default),
                space,
                step_logs: BTreeMap::new(),
                segments_when_full: Vec::new(),
                freed: 0,
            }),
        });
        let watched = Arc::clone(&disk);
        let watch = watch(move |synced| watched.sync(synced));
        let root = disk.path().to_owned();
        let created = Mutex::new(HashMap::new());
        let logs = watch_logs(move |path, is_new| {
            let path = path.strip_prefix(&root).ok()?;
            Some(given(path, is_new, losses, &created))
        });
        (disk, Watches(watch, logs))
    }

    fn path(&self) -> &Path {
        self.directory.as_ref().unwrap().path()
    }

    fn database(&self) -> PathBuf {
        self.path().join(DATABASE)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// Returns how it went if this was about something on this disk.
    fn sync(&self, synced: Synced<'_>) -> Option<io::Result<()>> {
        let root = self.path();
        let is_mine = match synced {
            Synced::Directory(path) => path.starts_with(root),
            // Other tests run at the same time, and some need a synchronization to fail.
            Synced::File(file) => self.has(file),
        };
        // Every synchronization of every test asks every disk. One that a panic left locked must not take others along.
        if !is_mine {
            return None;
        }
        let mut inner = self.lock();
        // Without images, nobody asks what is durable.
        if inner.images.is_none() {
            return Some(Ok(()));
        }
        inner.update(root);
        let event = match synced {
            Synced::Directory(path) => {
                let path = path.strip_prefix(root).unwrap();
                format!("synchronizing directory {}", path.display())
            }
            Synced::File(file) => {
                let number = file.metadata().unwrap().ino();
                let file = inner.numbers.get(&number).map(|file| Node::File(*file));
                let mut now = inner.state.now.iter();
                let path = now.find(|(_, node)| Some(**node) == file);
                format!("synchronizing file {:?}", path.map(|(path, _)| path))
            }
        };
        inner.use_space(&self.database().join(RESERVE));
        inner.collect(&event);
        // What changed since is not covered.
        let is_full = matches!(inner.space, Space::Full { .. } | Space::FullUntilFreed);
        let state = &mut inner.state;
        match synced {
            Synced::Directory(path) => {
                let path = path.strip_prefix(root).unwrap();
                let is_in = |name: &Path| name.parent() == Some(path);
                let mut names = state.now.iter().filter(|(name, _)| is_in(name));
                if is_full && names.any(|(name, node)| state.durable.get(name) != Some(node)) {
                    return Some(Err(io::ErrorKind::StorageFull.into()));
                }
                state.durable.retain(|name, _| !is_in(name));
                let names = state.now.iter().filter(|(name, _)| is_in(name));
                let names: Vec<_> = names.map(|(name, node)| (name.clone(), *node)).collect();
                state.durable.extend(names);
            }
            Synced::File(file) => {
                let number = file.metadata().unwrap().ino();
                // Otherwise it was deleted in the meantime.
                if let Some(&file) = inner.numbers.get(&number) {
                    let contents = &mut inner.state.files[file];
                    if is_full && contents.needs_space() {
                        contents.fail_to_sync();
                        return Some(Err(io::ErrorKind::StorageFull.into()));
                    }
                    contents.sync();
                }
            }
        }
        inner.advance_durable();
        Some(Ok(()))
    }

    /// Notes that a step was confirmed, and what must be durable for it with [`Durability::Fast`]: its write is in the
    /// newest log that has a frame besides marks, and is durable once that log is durable through its last such frame,
    /// and every log before it through its end. A start removes a log whose log before is torn, and a synchronization
    /// of the log before doesn't cover a write in the newer one. Marks are no writes, so the end mark of the step's own
    /// log, or a newer log that a switch began after the write, doesn't matter: a start removes such a log if that end is
    /// torn, and it holds nothing of this step.
    fn confirm(&self, number: usize) {
        let mut inner = self.lock();
        inner.update(self.path());
        inner.progress.confirmed = number + 1;
        let state = &inner.state;
        let mut logs: Vec<_> = state
            .now
            .iter()
            .filter_map(|(path, node)| {
                let Node::File(file) = *node else { return None };
                let name = path.file_name()?.to_str()?;
                let is_log = (name == FIRST_LOG || name.starts_with("nova-"))
                    && path.extension().is_some_and(|extension| extension == "wal");
                is_log.then(|| (path.clone(), file, state.files[file].now.len()))
            })
            .collect();
        // Names sort by age, but for that of the first log, which has no number.
        logs.sort_by_key(|(path, ..)| !path.ends_with(FIRST_LOG));
        // The engine goes on in the meantime, and can write to a log or delete it, so this reads copies of what was read
        // above.
        let copies = tempdir().unwrap();
        let copy = |file: usize| {
            let path = copies.path().join(format!("{file}.wal"));
            fs::write(&path, state.files[file].now.as_slice()).unwrap();
            path
        };
        // What is left of log 0 once its points are in segments is a marker without writes.
        logs.retain(|&(_, file, _)| !nova_storage::Wal::is_moved(copy(file)).unwrap());
        let own = logs.iter().rposition(|&(_, file, _)| {
            nova_storage::Wal::has_frames_besides_marks(copy(file)).unwrap()
        });
        if let Some(own) = own {
            logs.truncate(own + 1);
            let (_, file, len) = &mut logs[own];
            *len = writes_end(&copy(*file), &state.files[*file].now);
        } else {
            logs.clear();
        }
        inner.step_logs.insert(number, logs);
        inner.advance_durable();
    }

    /// Returns whether a file is in the directory. Every synchronization of every test asks this, so it doesn't look at
    /// the whole directory.
    fn has(&self, file: &File) -> bool {
        path_of(file).is_ok_and(|path| {
            let is_reserve = path.file_name() == Some(RESERVE.as_ref());
            // That of a deleted file isn't there anymore.
            path.starts_with(&self.root) && !is_reserve && path.exists()
        })
    }

    /// Returns whether there was none.
    fn make_room(&self) -> bool {
        let before = mem::replace(&mut self.lock().space, Space::Plenty);
        matches!(before, Space::Full { .. } | Space::FullUntilFreed)
    }

    fn collect(&self, event: &str) {
        let mut inner = self.lock();
        inner.update(self.path());
        inner.collect(event);
    }
}

impl Inner {
    /// Counts the steps that a loss of power can't take anymore, with [`Durability::Fast`]: those whose logs, as
    /// [`Disk::confirm`] noted them, are durable as far as needed under names that are durable too, or are gone. A log
    /// is deleted only once its points are in segments.
    fn advance_durable(&mut self) {
        let state = &self.state;
        let is_durable = |(path, file, len): &(PathBuf, usize, usize)| {
            let contents = &state.files[*file];
            let is_gone = state.now.get(path) != Some(&Node::File(*file));
            let is_named = state.durable.get(path) == Some(&Node::File(*file));
            is_gone || is_named && contents.durable.get(..*len) == contents.now.get(..*len)
        };
        while let Some(logs) = self.step_logs.get(&self.progress.durable) {
            if !logs.iter().all(is_durable) {
                break;
            }
            self.progress.durable += 1;
        }
    }

    /// Says which logs keep the first step that isn't durable from being so.
    fn not_durable(&self) -> String {
        let step = self.progress.durable;
        let Some(logs) = self.step_logs.get(&step) else {
            return format!("step {step} wasn't confirmed on this disk");
        };
        let state = &self.state;
        let described: Vec<_> = logs
            .iter()
            .map(|(path, file, len)| {
                let contents = &state.files[*file];
                format!(
                    "{}: now {:?}, named {}, durable {} of {} needed, now {}",
                    path.display(),
                    state.now.get(path),
                    state.durable.get(path) == Some(&Node::File(*file)),
                    contents.durable.len(),
                    len,
                    contents.now.len()
                )
            })
            .collect();
        format!("step {step}: {described:#?}")
    }

    fn use_space(&mut self, reserve: &Path) {
        let has_reserve = reserve.exists();
        self.space = match self.space {
            Space::UntilSynced(0) => Space::Full { has_reserve },
            Space::UntilSynced(times) => Space::UntilSynced(times - 1),
            Space::Full { has_reserve: true } if !has_reserve => Space::Plenty,
            Space::UntilSyncedThenFreed(0) => {
                let segments = reserve.with_file_name("segments");
                let entries = fs::read_dir(segments).into_iter().flatten();
                let paths = entries.map(|entry| entry.unwrap().path());
                let is_segment =
                    |path: &PathBuf| path.extension().is_some_and(|extension| extension == "seg");
                self.segments_when_full = paths.filter(is_segment).collect();
                Space::FullUntilFreed
            }
            Space::UntilSyncedThenFreed(times) => Space::UntilSyncedThenFreed(times - 1),
            Space::FullUntilFreed if self.segments_when_full.iter().any(|path| !path.exists()) => {
                self.freed += 1;
                Space::Plenty
            }
            other => other,
        };
    }

    /// Looks at what is in the directory now.
    fn update(&mut self, root: &Path) {
        let (found, contents) = at_one_moment(|| {
            let found = list(root)?;
            let mut contents = BTreeMap::new();
            for (path, entry) in &found {
                if let Some(number) = entry.number {
                    let file = File::open(root.join(path))?;
                    contents.insert(number, (fs::read(root.join(path))?, file));
                }
            }
            if list(root)? != found {
                return Err(io::ErrorKind::ResourceBusy.into());
            }
            Ok((found, contents))
        });
        for (number, (contents, open)) in contents {
            let file = *self.numbers.entry(number).or_insert_with(|| {
                self.state.files.push(Contents::default());
                self.open.push(open);
                self.state.files.len() - 1
            });
            self.state.files[file].set(contents);
        }
        let node = |entry: Entry| match entry.number {
            Some(number) => Node::File(self.numbers[&number]),
            None => Node::Directory,
        };
        let found = found.into_iter();
        self.state.now = found.map(|(path, entry)| (path, node(entry))).collect();
    }

    fn collect(&mut self, event: &str) {
        let is_early = matches!(
            self.space,
            Space::UntilSynced(_) | Space::UntilSyncedThenFreed(_)
        );
        let Some(images) = self.images.as_mut().filter(|_| !is_early) else {
            return;
        };
        let progress = self.progress;
        let losses = self.state.losses + 1;
        for tree in self.state.after_losing_power() {
            if images.seen.insert(&tree, progress) {
                let context = format!("losing power before {event}");
                images.after_losing_power.push(Image {
                    state: State {
                        losses,
                        ..State::of(&tree)
                    },
                    progress,
                    context,
                });
            }
        }
        images.after_a_crash.push(Image {
            state: State {
                losses,
                ..self.state.clone()
            },
            progress,
            context: format!("a crash before {event}"),
        });
    }
}

/// A file or directory, with what changes when it is written.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Entry {
    /// Not set for directories.
    number: Option<u64>,
    size: u64,
    changed: (i64, i64),
}

fn list(root: &Path) -> io::Result<BTreeMap<PathBuf, Entry>> {
    let mut entries = BTreeMap::new();
    let mut directories = vec![PathBuf::new()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(root.join(&directory))? {
            let entry = entry?;
            // Nothing is ever read from this one.
            if entry.file_name() == RESERVE {
                continue;
            }
            let (path, metadata) = (directory.join(entry.file_name()), entry.metadata()?);
            let is_directory = metadata.is_dir();
            if is_directory {
                directories.push(path.clone());
            }
            let entry = Entry {
                number: (!is_directory).then(|| metadata.ino()),
                size: if is_directory { 0 } else { metadata.len() },
                changed: if is_directory {
                    (0, 0)
                } else {
                    (metadata.mtime(), metadata.mtime_nsec())
                },
            };
            entries.insert(path, entry);
        }
    }
    Ok(entries)
}

/// Returns where an open file is now.
#[cfg(target_vendor = "apple")]
fn path_of(file: &File) -> io::Result<PathBuf> {
    let path = rustix::fs::getpath(file)?;
    Ok(OsString::from_vec(path.into_bytes()).into())
}

#[cfg(not(target_vendor = "apple"))]
fn path_of(file: &File) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Repeats something that fails while another thread changes the directory.
fn at_one_moment<T>(mut look: impl FnMut() -> io::Result<T>) -> T {
    for _ in 0..1_000 {
        if let Ok(found) = look() {
            return found;
        }
    }
    panic!("the directory never stopped changing");
}

/// What a client does.
#[derive(Clone, Debug)]
enum Step {
    Write(Vec<(&'static str, i64, f64)>),
    /// Starts a new log, and writes to it at once, before the log before is durable through its end.
    SwitchThenWrite(Vec<(&'static str, i64, f64)>),
    /// Creates a series with a label.
    Describe(&'static str, &'static str),
    /// Sets a limit for a series. Its length is never reached.
    Keep(&'static str, u64),
    /// Sets a limit for a series, after which its points before the newest point of all have expired.
    Expire(&'static str, u64),
    /// Deletes a range from exactly one series.
    Delete(&'static str, i64, i64),
    /// Deletes everything of some series.
    DeleteMatching(&'static str),
}

/// What a client can see.
#[derive(Clone, Debug, Default, PartialEq)]
struct Seen {
    points: BTreeMap<String, BTreeMap<i64, f64>>,
    labels: BTreeMap<String, String>,
    limits: BTreeMap<String, Retention>,
}

const SERIES: [&str; 4] = ["cpu", "mem.used", r#"cpu{host="web 1"}"#, "described"];
const YEAR: u64 = 365 * 24 * 60 * 60 * 1_000;

fn series(name: &str) -> SeriesKey {
    name.parse().unwrap()
}

/// Enough for several segments, and for merging them, with overwrites and late points. Some deleted points are
/// still in the log, and others in one or several segments. Some are written again at the same time.
fn steps() -> Vec<Step> {
    vec![
        Step::Write(vec![("cpu", 1, 1.0), ("mem.used", 5, 1.0)]),
        Step::Describe("described", "first"),
        Step::Write(vec![("cpu", 9, 2.0), (SERIES[2], 7, 2.0), ("cpu", 3, 2.0)]),
        Step::Keep("cpu", 900),
        Step::Write(vec![("cpu", 1, 3.0), ("cpu", 7, 3.0)]),
        Step::Delete("cpu", 3, 9),
        Step::Write(vec![
            (SERIES[2], 7, 4.0),
            ("mem.used", 2, 4.0),
            ("mem.used", 5, 4.0),
            ("cpu", 12, 4.0),
        ]),
        Step::Write(vec![("cpu", 2, 5.0), ("cpu", 7, 5.0)]),
        Step::Describe("other", "second"),
        Step::Write(vec![("cpu", 9, 6.0), ("cpu", 13, 6.0), (SERIES[2], 8, 6.0)]),
        // Nothing is written between these two.
        Step::DeleteMatching(r#"cpu{host=~"web.*"}"#),
        Step::Delete("mem.used", 5, 5),
        Step::Keep("mem.used", 800),
        Step::Write(vec![
            ("mem.used", 7, 7.0),
            ("cpu", 7, 7.0),
            ("described", 1, 7.0),
        ]),
        Step::Write(vec![
            ("cpu", 1, 8.0),
            (SERIES[2], 3, 8.0),
            ("mem.used", 5, 8.0),
        ]),
        Step::DeleteMatching("described"),
        Step::Write(vec![
            ("cpu", 14, 9.0),
            ("mem.used", 9, 9.0),
            ("cpu", 3, 9.0),
        ]),
        // In the end, a segment is written again, and others are removed, while earlier deletions still wait.
        Step::Delete("cpu", 2, i64::MAX),
        Step::DeleteMatching("mem.used"),
        Step::Delete("cpu", i64::MIN, 1),
    ]
}

/// One of each kind, with a merge and deleted points in the log and in segments. They are repeated for each moment at
/// which the disk can be full, so there are fewer.
fn few_steps() -> Vec<Step> {
    vec![
        Step::Write(vec![("cpu", 1, 1.0), ("mem.used", 5, 1.0)]),
        Step::Describe("described", "first"),
        Step::Write(vec![("cpu", 9, 2.0), ("cpu", 3, 2.0)]),
        Step::Keep("cpu", 900),
        Step::Write(vec![("cpu", 1, 3.0), ("cpu", 7, 3.0), ("mem.used", 6, 3.0)]),
        Step::Delete("cpu", 3, 9),
        Step::Write(vec![("cpu", 7, 4.0), ("cpu", 12, 4.0), ("cpu", 13, 4.0)]),
        Step::DeleteMatching("mem.used"),
    ]
}

impl Step {
    fn apply(&self, engine: &Engine) -> Result<(), EngineError> {
        match self {
            Self::SwitchThenWrite(points) => {
                engine
                    .shared
                    .try_replace_log(&mut engine.shared.lock_log())?;
                Self::Write(points.clone()).apply(engine)
            }
            Self::Write(points) => {
                let points = points.iter();
                let points =
                    points.map(|&(name, time, value)| (series(name), Point::new(time, value)));
                engine.write_batch(points)
            }
            Self::Describe(name, value) => {
                let description = Description {
                    retention: None,
                    labels: vec![("kind".to_owned(), (*value).to_owned())],
                };
                let created = engine.create_many_series(vec![(series(name), description)]);
                created.into_iter().collect()
            }
            Self::Keep(name, years) | Self::Expire(name, years) => {
                let retention = Retention::from_millis(years * YEAR);
                let set = engine.set_retention(name.parse().unwrap(), retention);
                set.map(drop)
            }
            Self::Delete(name, start, end) => engine.delete_series(series(name), *start, *end),
            Self::DeleteMatching(selector) => {
                let selector = selector.parse().unwrap();
                engine.delete_matching(selector, i64::MIN, i64::MAX)
            }
        }
    }

    fn expect(&self, seen: &mut Seen) {
        match self {
            Self::Write(points) | Self::SwitchThenWrite(points) => {
                for &(name, time, value) in points {
                    let points = seen.points.entry(name.to_owned()).or_default();
                    points.insert(time, value);
                }
            }
            Self::Describe(name, value) => {
                seen.labels.insert((*name).to_owned(), (*value).to_owned());
            }
            Self::Keep(name, years) => {
                let retention = Retention::from_millis(years * YEAR);
                seen.limits.insert((*name).to_owned(), retention);
            }
            Self::Expire(name, years) => {
                let retention = Retention::from_millis(years * YEAR);
                seen.limits.insert((*name).to_owned(), retention);
                let newest = seen
                    .points
                    .values()
                    .filter_map(|points| points.keys().last())
                    .max();
                let cutoff =
                    newest.copied().unwrap_or(i64::MIN) - i64::try_from(years * YEAR).unwrap();
                let points = seen.points.entry((*name).to_owned()).or_default();
                points.retain(|&time, _| time >= cutoff);
                seen.points.retain(|_, points| !points.is_empty());
            }
            Self::Delete(name, start, end) => {
                let points = seen.points.entry((*name).to_owned()).or_default();
                points.retain(|time, _| !(start..=end).contains(&time));
                seen.points.retain(|_, points| !points.is_empty());
            }
            Self::DeleteMatching(selector) => {
                let selector = Matcher::compile(selector.parse().unwrap()).unwrap();
                seen.points
                    .retain(|name, _| !selector.matches(&series(name)));
            }
        }
    }
}

fn look(engine: &Engine) -> Seen {
    let mut seen = Seen::default();
    for name in SERIES {
        let points = engine.range(&series(name), i64::MIN, i64::MAX).unwrap();
        if !points.is_empty() {
            let points = points.iter().map(|point| (point.timestamp, point.value));
            seen.points.insert(name.to_owned(), points.collect());
        }
    }
    for name in ["described", "other"] {
        if let Some(description) = engine.description(&series(name)) {
            let (_, label) = &description.labels[0];
            seen.labels.insert(name.to_owned(), label.clone());
        }
    }
    for rule in engine.retention_rules() {
        seen.limits
            .insert(rule.selector.to_string(), rule.retention);
    }
    seen
}

/// How long [`wait_until_idle`] waits. A database of a few points settles within a second here, but eight of them
/// recover at once, each synchronization makes images of the whole database, and a run with a sanitizer on four cores,
/// beside other tests, is many times slower. One that never settles still ends the test, only later.
const IDLE_LIMIT: Duration = Duration::from_secs(60);

/// Waits until the background thread has nothing left to do, not even to remove deleted points from files, or only
/// to try again what failed.
///
/// It looks for a moment in which the thread rests. While something is due again before a round ends, such as the
/// look for expired points every few milliseconds that limits bring, the thread doesn't rest: its wait ends at once,
/// without letting go of the lock of its signals in between, so no other thread can see it waiting. That happens
/// only while rounds are slow, and ends with them, so this can wait longer in a slow run than the work alone takes.
fn wait_until_idle(engine: &Engine) {
    let signals = &engine.shared.signals;
    let started = Instant::now();
    let has_failed = || {
        let status = engine.status();
        status.checkpoint_failure.is_some() || status.merge_failure.is_some()
    };
    let wait_until = |is_true: &dyn Fn() -> bool| {
        while !is_true() && !has_failed() {
            assert!(started.elapsed() < IDLE_LIMIT);
            thread::sleep(Duration::from_millis(1));
        }
    };
    wait_until(&|| signals.is_waiting());
    // It looks for them now and then. The first time can have begun before the last deletion.
    let sweeps = signals.sweeps();
    wait_until(&|| engine.shared.deletions().is_empty() || signals.sweeps() >= sweeps + 2);
    wait_until(&|| signals.is_waiting());
}

/// The same as [`wait_until_idle`], but says what the background thread still does instead of ending the test.
fn settle(engine: &Engine) -> Result<(), String> {
    let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wait_until_idle(engine)));
    let signals = engine.shared.signals.describe();
    waited.map_err(|_| format!("never idle: {signals}, {:?}", engine.status()))
}

struct Test {
    options: EngineOptions,
    steps: Vec<Step>,
    /// What can be seen after each number of steps.
    expected: Vec<Seen>,
    /// Whether every segment must be readable once a start has gone on, since what can't be read has expired.
    leaves_all_readable: bool,
    /// How often a merged segment was given up for room.
    given_up: Arc<AtomicUsize>,
    /// How often a switch to a new log had to make the old one durable at once, after a failure.
    synced_switches: Arc<AtomicUsize>,
    /// How often a start removed newer logs after a torn one.
    removed_newer_logs: AtomicUsize,
    /// How often the log gets a mark while no writes follow, if it isn't the usual period.
    mark_period: Option<Duration>,
}

impl Test {
    fn new(steps: Vec<Step>) -> Self {
        static SAID: Once = Once::new();
        // Shown if the test fails. A long run also says it at once.
        let setting = format!("NOVA_TEST_SEED={}", seed());
        println!("{setting}");
        SAID.call_once(|| say("power_loss", &setting));
        let mut seen = Seen::default();
        let mut expected = vec![seen.clone()];
        for step in &steps {
            step.expect(&mut seen);
            expected.push(seen.clone());
        }
        Self {
            options: EngineOptions {
                limits: limits(4),
                // The disk that this test runs on may be almost full.
                disk: DiskLimits::OFF,
                ..EngineOptions::default()
            },
            steps,
            expected,
            leaves_all_readable: false,
            given_up: Arc::default(),
            synced_switches: Arc::default(),
            removed_newer_logs: AtomicUsize::new(0),
            mark_period: None,
        }
    }

    fn open(&self, disk: &Disk) -> Result<Engine, String> {
        // The time of a deletion is stored. If it passed, every state would be a new one.
        let now = Moment {
            wall: WALL_MS,
            steady: Duration::ZERO,
        };
        let given_up = Arc::clone(&self.given_up);
        let hook = Hook {
            call: Some(Box::new(move |stage| {
                if stage == Stage::MergeGivenUp {
                    given_up.fetch_add(1, SeqCst);
                }
                Ok(())
            })),
            clock: Some(Box::new(move || now)),
            mark_period: self.mark_period,
            ..Hook::default()
        };
        let opened = Engine::open_with_hook(&disk.database(), self.options, hook);
        if let Ok(engine) = &opened {
            let removed = engine.shared.hook.removed_newer_logs.load(SeqCst);
            self.removed_newer_logs.fetch_add(removed, SeqCst);
        }
        opened.map_err(|error| error.to_string().replace(disk.path().to_str().unwrap(), ""))
    }

    /// Does one step, which only counts as stored once it is confirmed.
    fn step(&self, engine: &Engine, disk: &Disk, number: usize) {
        disk.lock().progress.started = number + 1;
        while let Err(error) = self.steps[number].apply(engine) {
            disk.collect("the next attempt");
            assert!(error.is_disk_full(), "{error}");
            // After a failed synchronization of the log before, writes are refused until its points are in segments,
            // which the background thread does once there is room. It can be done by now.
            if !disk.make_room() {
                let is_previous = error
                    .to_string()
                    .contains("synchronization of the log before failed");
                assert!(is_previous, "{error}");
                thread::sleep(Duration::from_millis(1));
            }
        }
        if self.options.durability == Durability::Fast {
            disk.confirm(number);
        } else {
            let mut disk = disk.lock();
            disk.progress.confirmed = number + 1;
            disk.progress.durable = number + 1;
        }
    }

    /// Opens a database in some state, and checks that everything confirmed is there. Then goes on
    /// with the next step. Returns what went wrong, and further images of what can go wrong until then.
    /// Uses the directory of an image before if there is one, and returns that of this one if it can be used again.
    fn recover(
        &self,
        image: &Image,
        collect: bool,
        directory: Option<TempDir>,
    ) -> (Option<String>, Images, Option<TempDir>) {
        let state = image.state.clone();
        let (disk, watch) = Disk::new_in(directory, state, image.progress, collect, Space::Plenty);
        let result = check_marks(&disk.database()).and_then(|()| self.open(&disk));
        let result = result.and_then(|engine| {
            let seen = look(&engine);
            let Progress {
                started, durable, ..
            } = image.progress;
            let found = (durable..=started).find(|&steps| self.expected[steps] == seen);
            if found.is_none() && self.is_mix(durable, started, &seen) {
                return Ok(());
            }
            let found = found.ok_or_else(|| {
                let older = self.expected.iter().position(|expected| *expected == seen);
                format!("after {durable} to {started} steps, {older:?} are left")
            })?;
            // From now on, it has to stay like this.
            disk.lock().progress = Progress {
                confirmed: found,
                started: found,
                durable: found,
            };
            settle(&engine)?;
            disk.collect("going on");
            if found < self.steps.len() {
                self.step(&engine, &disk, found);
                settle(&engine)?;
                disk.collect("going on");
                if look(&engine) != self.expected[found + 1] {
                    return Err("the next step is not visible".to_owned());
                }
            }
            // The background thread already looks for expired points while the log is replayed, and only knows the
            // newest point afterwards. Then it looks again soon.
            let started = Instant::now();
            while self.leaves_all_readable && engine.status().unusable_segments > 0 {
                if started.elapsed() > Duration::from_secs(10) {
                    return Err("segments that can't be read are left".to_owned());
                }
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        drop(watch);
        let problem = result.err();
        let problem = problem.map(|problem| format!("{}: {problem}", image.context));
        let images = disk.lock().images.take();
        // Unless something still holds it, such as an engine that wouldn't close.
        let directory = Arc::into_inner(disk).and_then(|mut disk| disk.directory.take());
        (problem, images.unwrap_or_default(), directory)
    }

    /// Returns whether some changes after the last synchronization of the log are there, and others not. With
    /// [`Durability::Fast`], writes can be lost while changes to other files that came later are kept. The writes that
    /// are kept must still be the first ones, without a gap.
    fn is_mix(&self, durable: usize, started: usize, seen: &Seen) -> bool {
        let later = &self.steps[durable..started];
        if self.options.durability != Durability::Fast || later.len() > 10 {
            return false;
        }
        (0_u32..1 << later.len()).any(|kept| {
            let is_kept = |index: usize| kept & (1 << index) != 0;
            let mut writes = (0..later.len())
                .filter(|&index| matches!(later[index], Step::Write(_) | Step::SwitchThenWrite(_)));
            let kept_writes = writes.clone().take_while(|&index| is_kept(index)).count();
            if writes.nth(kept_writes).is_some() && writes.any(is_kept) {
                return false;
            }
            let mut mixed = self.expected[durable].clone();
            for (_, step) in later
                .iter()
                .enumerate()
                .filter(|(index, _)| is_kept(*index))
            {
                step.expect(&mut mixed);
            }
            mixed == *seen
        })
    }

    /// Recovers all images. Returns the problems with how often each occurred.
    fn recover_all(&self, images: &[Image]) -> BTreeMap<String, usize> {
        self.recover_with(images, None)
    }

    /// Recovers all images, and also what losing power during each recovery leaves. That is recovered at once, and not
    /// collected first, since a long run has so many of these images that they would take tens of gigabytes.
    fn recover_with(
        &self,
        images: &[Image],
        further: Option<&Mutex<Further>>,
    ) -> BTreeMap<String, usize> {
        let name = thread::current().name().unwrap_or_default().to_owned();
        let next = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let problems = Mutex::new(BTreeMap::new());
        let note = |problem: Option<String>| {
            recovered.fetch_add(1, SeqCst);
            if let Some(problem) = problem {
                let mut problems = problems.lock().unwrap();
                let times = problems.entry(problem.clone()).or_insert(0);
                *times += 1;
                if *times == 1 {
                    say(&name, &format!("PROBLEM: {problem}"));
                }
            }
        };
        let progress = || {
            let further = further.map_or(0, |further| further.lock().unwrap().count);
            format!(
                "{} of {} images begun, {further} more left by another loss, {} recovered, {} problems",
                next.load(SeqCst).min(images.len()),
                images.len(),
                recovered.load(SeqCst),
                problems.lock().unwrap().values().sum::<usize>(),
            )
        };
        let (working, is_over) = mpsc::channel::<()>();
        thread::scope(|scope| {
            scope.spawn(|| {
                let is_over = is_over;
                while is_over.recv_timeout(REPORT_PERIOD) == Err(RecvTimeoutError::Timeout) {
                    say(&name, &progress());
                }
            });
            // Most of the time, each waits for the background thread of its database.
            for _ in 0..8 {
                let working = working.clone();
                scope.spawn(|| {
                    let _working = working;
                    let mut directory = None;
                    while let Some(image) = images.get(next.fetch_add(1, SeqCst)) {
                        let (problem, found, left) =
                            self.recover(image, further.is_some(), directory);
                        directory = left;
                        note(problem);
                        let Some(further) = further else { continue };
                        for image in found.after_losing_power {
                            if further.lock().unwrap().is_wanted(&image) {
                                let (problem, _, left) = self.recover(&image, false, directory);
                                directory = left;
                                note(problem);
                            }
                        }
                    }
                });
            }
            drop(working);
        });
        say(&name, &progress());
        problems.into_inner().unwrap()
    }
}

/// How often a long run says how far it is.
const REPORT_PERIOD: Duration = Duration::from_secs(60);

/// Tells whoever watches a long run something at once. What a test prints is only shown once it has failed.
fn say(name: &str, text: &str) {
    if is_long() {
        let _ = writeln!(io::stderr(), "{name}: {text}");
    }
}

/// The images that losing power during a recovery left.
#[derive(Default)]
struct Further {
    known: Known,
    kinds: HashSet<Progress>,
    /// How many different ones there were, also of those that weren't wanted.
    count: usize,
}

impl Further {
    /// Returns whether to recover an image: every new one in a long run, and otherwise the first of each kind.
    fn is_wanted(&mut self, image: &Image) -> bool {
        // Nothing is lost a second time, so this says everything about it.
        let tree = image.state.tree(&HashSet::new(), &Fates::new());
        if !self.known.insert(&tree, image.progress) {
            return false;
        }
        self.count += 1;
        keeps(&mut self.kinds, image.progress)
    }
}

/// Checks that every mark that is left in a log is true: everything before the position that it names is intact.
fn check_marks(database: &Path) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(database) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "wal") {
            continue;
        }
        // Whether the rest is as it should be is up to a start.
        let Ok(report) = inspect(&path, LogEnd::Open, UnclearStart::Refuse) else {
            continue;
        };
        let unfinished = report.unfinished.clone().into_iter();
        let damage = report.damage.iter().map(|damage| damage.bytes.clone());
        let first = damage.chain(unfinished).map(|bytes| bytes.start).min();
        for (offset, mark) in &report.marks {
            if mark.synced > *offset || first.is_some_and(|first| first < mark.synced) {
                let name = path.file_name().unwrap().to_string_lossy();
                return Err(format!(
                    "{name} has a mark at {offset} for {}, but is damaged from {first:?}",
                    mark.synced
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn nothing_confirmed_is_lost_with_the_power_at_any_moment() {
    let part = Part::from_environment();
    let test = Test::new(steps());
    let (disk, watch) = Disk::new(State::default(), Progress::default(), true, Space::Plenty);
    let mut engine = test.open(&disk).unwrap();
    for number in 0..test.steps.len() {
        test.step(&engine, &disk, number);
        wait_until_idle(&engine);
        disk.collect("the next step");
        if number == test.steps.len() / 2 {
            drop(engine);
            engine = test.open(&disk).unwrap();
        }
    }
    assert_eq!(look(&engine), test.expected[test.steps.len()]);
    // Otherwise, this would not test everything.
    assert!(engine.metrics().checkpoint_seconds.count() > 0);
    assert!(engine.metrics().merge_seconds.count() > 0);
    assert!(engine.metrics().deleted_points.get() > 0);
    assert!(engine.shared.deletions().is_empty());
    drop(engine);
    drop(watch);

    let images = disk.lock().images.take().unwrap();
    assert!(images.after_losing_power.len() > 100);
    let further = Mutex::default();
    let again = Some(&further);
    let after_losing_power = part.of("after losing power", images.after_losing_power);
    let after_a_crash = part.of("after a crash", images.after_a_crash);
    let mut problems = test.recover_with(&of_each_kind(after_losing_power), again);
    // A process that is killed leaves things that can be seen but are not durable. Then the power is lost
    // while the next one recovers the database, or after that.
    for (problem, times) in test.recover_with(&of_each_kind(after_a_crash), again) {
        *problems.entry(problem).or_default() += times;
    }
    let count = further.into_inner().unwrap().count;
    println!("{count} images after losing power while recovering");
    let least = if is_long() { 300 / part.count } else { 20 };
    assert!(count > least, "{count}");
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Returns all images in a long run, and otherwise the first for each number of steps that can be stored.
fn of_each_kind(images: Vec<Image>) -> Vec<Image> {
    let mut seen = HashSet::new();
    let images = images.into_iter();
    images
        .filter(|image| keeps(&mut seen, image.progress))
        .collect()
}

#[test]
fn a_disk_only_answers_for_its_own_files() {
    let new = || Disk::new(State::default(), Progress::default(), false, Space::Plenty);
    let ((mine, _mine), (other, _other)) = (new(), new());
    let path = mine.path().join("file");
    let file = File::create(&path).unwrap();
    assert!(mine.has(&file) && !other.has(&file));
    let renamed = path.with_file_name("renamed");
    fs::rename(&path, &renamed).unwrap();
    assert!(mine.has(&file) && !other.has(&file));
    fs::remove_file(&renamed).unwrap();
    assert!(!mine.has(&file) && !other.has(&file));
    let reserve = File::create(mine.path().join(RESERVE)).unwrap();
    assert!(!mine.has(&reserve) && !other.has(&reserve));
}

/// Runs all steps on a disk that is full from some moment on, until a client notices it. Returns the images from
/// then on, or `None` if the disk was never full, and adds what failed in the background and whether Nova used the
/// space that it keeps.
fn fill_up(
    test: &Test,
    synced: usize,
    has_reserve: bool,
    counts: &mut [u64; 3],
) -> Option<Vec<Image>> {
    let space = Space::UntilSynced(synced);
    let (disk, watch) = Disk::new(State::default(), Progress::default(), true, space);
    let engine = test.open(&disk).or_else(|_| {
        assert!(disk.make_room());
        test.open(&disk)
    });
    let engine = engine.unwrap();
    let reserve = disk.database().join(RESERVE);
    if has_reserve {
        fs::write(&reserve, "space").unwrap();
    }
    for number in 0..test.steps.len() {
        test.step(&engine, &disk, number);
        wait_until_idle(&engine);
        disk.collect("the next step");
    }
    let was_full = !matches!(disk.lock().space, Space::UntilSynced(_));
    disk.make_room();
    let started = Instant::now();
    while engine.status().checkpoint_failure.is_some() {
        assert!(started.elapsed() < Duration::from_secs(30));
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(look(&engine), test.expected[test.steps.len()]);
    counts[0] += engine.metrics().checkpoint_failures.get();
    counts[1] += u64::from(has_reserve && !reserve.exists());
    counts[2] += engine.shared.hook.synced_switches.load(SeqCst) as u64;
    drop(engine);
    drop(watch);
    let images = disk.lock().images.take().unwrap();
    was_full.then_some(images.after_losing_power)
}

/// A step that fails because the disk is full leaves things that are not durable, and is repeated later.
#[test]
fn nothing_confirmed_is_lost_with_the_power_after_the_disk_was_full() {
    let test = Test::new(few_steps());
    let (mut images, mut seen) = (Vec::new(), Known::default());
    let mut counts = [0; 3];
    // A disk that is full after any number of synchronizations, or after every fifth.
    let every = if is_long() { 1 } else { 5 };
    for has_reserve in [false, true] {
        for synced in (0..).step_by(every) {
            let Some(found) = fill_up(&test, synced, has_reserve, &mut counts) else {
                // Otherwise, this would not test everything.
                assert!(synced > 30, "only {synced}");
                break;
            };
            images.extend(found.into_iter().filter(|image| {
                let tree = image.state.tree(&HashSet::new(), &Fates::new());
                seen.insert(&tree, image.progress)
            }));
        }
    }
    let least = if is_long() { 10 } else { 2 };
    assert!(counts[..2].iter().all(|&count| count > least), "{counts:?}");
    // A switch after a failed write has to make the old log durable at once, and mark the new one at once.
    assert!(
        counts[2] > 0,
        "no switch synchronized the old log at once: {counts:?}"
    );
    println!("{} images, {counts:?}", images.len());
    assert!(
        images.len() > if is_long() { 500 } else { 100 },
        "{}",
        images.len()
    );
    let problems = test.recover_all(&of_each_kind(images));
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Two segments whose points expire, while the disk can be full, and a point that stays.
fn expiry_steps() -> Vec<Step> {
    let later = i64::try_from(2 * YEAR).unwrap();
    let four = |start: i64| {
        (start..start + 4)
            .map(|time| ("mem.used", time, 1.0))
            .collect()
    };
    vec![
        Step::Write(four(1)),
        Step::Write(four(5)),
        Step::Write(vec![("cpu", later, 2.0)]),
        Step::Expire("mem.used", 1),
        Step::Write(vec![("cpu", later + 1, 3.0)]),
    ]
}

/// Runs all steps on a disk without the space that Nova keeps, which is full from some moment on until the file of a
/// segment is deleted. Returns the images from then on, or `None` if the disk was never full, and adds how often
/// deleting a file made room.
fn fill_up_until_freed(test: &Test, synced: usize, freed: &mut usize) -> Option<Vec<Image>> {
    let space = Space::UntilSyncedThenFreed(synced);
    let (disk, watch) = Disk::new(State::default(), Progress::default(), true, space);
    let engine = test.open(&disk).or_else(|_| {
        assert!(disk.make_room());
        test.open(&disk)
    });
    let engine = engine.unwrap();
    for number in 0..test.steps.len() {
        test.step(&engine, &disk, number);
        wait_until_idle(&engine);
        disk.collect("the next step");
    }
    let was_full = !matches!(disk.lock().space, Space::UntilSyncedThenFreed(_));
    *freed += disk.lock().freed;
    disk.make_room();
    let started = Instant::now();
    loop {
        let status = engine.status();
        if status.checkpoint_failure.is_none()
            && status.merge_failure.is_none()
            && status.unusable_segments == 0
        {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "{status:?}");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(look(&engine), test.expected[test.steps.len()]);
    let switches = engine.shared.hook.synced_switches.load(SeqCst);
    test.synced_switches.fetch_add(switches, SeqCst);
    drop(engine);
    drop(watch);
    let images = disk.lock().images.take().unwrap();
    was_full.then_some(images.after_losing_power)
}

/// The same, with a third segment, so that the three are merged. Once the merged segment is written, the manifest may
/// not fit anymore.
fn merged_expiry_steps() -> Vec<Step> {
    let mut steps = expiry_steps();
    let later = i64::try_from(2 * YEAR).unwrap();
    let points = (1..4).map(|index| ("cpu", later - index, 1.0));
    steps.insert(2, Step::Write(points.collect()));
    steps
}

/// Without the space that Nova keeps, the files of segments whose points have all expired make room for the manifest
/// that no longer lists them. Losing power before or after it must leave a database that starts, removes what is left
/// by itself, and keeps everything else.
///
/// Each of four tests runs every fourth number of synchronizations after which the disk becomes full, and recovers the
/// images of its runs, so that they run side by side and none takes long. Different runs hardly ever leave the same
/// image.
fn expired_segments_make_room(part: Option<usize>) -> Runs {
    let part = part.map(|part| (part, 4));
    // The log gets its marks at once, and not only if the test happens to be slow. A mark isn't synchronized by itself. If
    // the disk is full for the write after it, the system can drop the mark too, and what is confirmed later must not
    // end up behind the hole.
    room_is_made_with_the_power(&expiry_steps(), Some(Duration::from_millis(1)), part)
}

/// Checks what no part sees on its own: deleting files makes room in some of the runs.
#[test]
fn files_of_expired_segments_make_room_in_some_runs() {
    assert!(expired_segments_make_room(None).freed > 0);
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_files_of_expired_segments_make_room_1() {
    expired_segments_make_room(Some(0));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_files_of_expired_segments_make_room_2() {
    expired_segments_make_room(Some(1));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_files_of_expired_segments_make_room_3() {
    expired_segments_make_room(Some(2));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_files_of_expired_segments_make_room_4() {
    expired_segments_make_room(Some(3));
}

/// A merged segment that the manifest can't list takes the room that it needs. Giving it up makes room again, also when
/// power is lost before, after, or between the two copies of the manifest. Split as above, in eight, since giving up
/// a segment leaves about twice as many images, most of them in the last runs, which eight parts share.
fn merged_segment_is_given_up(part: Option<usize>) -> Runs {
    let part = part.map(|part| (part, 8));
    room_is_made_with_the_power(&merged_expiry_steps(), None, part)
}

/// Giving up a segment whose file stays missing takes three steps, each durable before the next: its notes, a second
/// name for what is left of its files, and a manifest without it. Losing power at any moment must leave the segment in
/// the manifest, or its notes and its files under their second names, and the database must start.
#[test]
fn nothing_kept_is_lost_with_the_power_when_a_lost_file_is_given_up() {
    use crate::{
        give_up_tests::{Loss, create, lose, number},
        retention::tests::Setup,
    };
    let made = Setup {
        retention: "forever",
        give_up_hours: Some(1),
        ..Setup::default()
    };
    let (directory, paths) = create(&made, 2);
    let lost = number(&paths[0]);
    lose(&paths[0], Loss::File);
    let mut tree = Tree::from([
        (PathBuf::from("new"), None),
        (PathBuf::from(DATABASE), None),
    ]);
    let mut directories = vec![PathBuf::new()];
    while let Some(inner) = directories.pop() {
        for entry in fs::read_dir(directory.path().join(&inner)).unwrap() {
            let entry = entry.unwrap();
            let path = inner.join(entry.file_name());
            if entry.file_name() == RESERVE {
                continue;
            }
            let contents = if entry.metadata().unwrap().is_dir() {
                directories.push(path.clone());
                None
            } else {
                Some(Arc::new(fs::read(entry.path()).unwrap()))
            };
            tree.insert(Path::new(DATABASE).join(path), contents);
        }
    }
    let (disk, watch) = Disk::new(State::of(&tree), Progress::default(), true, Space::Plenty);
    let engine = made.open(&disk.database());
    made.clock.advance(60 * 60 * 1_000);
    let started = Instant::now();
    while engine.status().given_up_segments.is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "never given up"
        );
        thread::sleep(Duration::from_millis(1));
    }
    drop(engine);
    drop(watch);
    let images = disk.lock().images.take().unwrap().after_losing_power;

    let next = AtomicUsize::new(0);
    let (problems, given_up) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(image) = images.get(next.fetch_add(1, SeqCst)) {
                    match check_given_up(image, lost) {
                        Ok(true) => _ = given_up.fetch_add(1, SeqCst),
                        Ok(false) => {}
                        Err(problem) => {
                            let problem = format!("{}: {problem}", image.context);
                            problems.lock().unwrap().push(problem);
                        }
                    }
                }
            });
        }
    });
    let problems = problems.into_inner().unwrap();
    let given_up = given_up.into_inner();
    println!(
        "{} images, {given_up} with the segment given up",
        images.len()
    );
    assert!(problems.is_empty(), "{problems:#?}");
    assert!(given_up > 0 && given_up < images.len());
}

/// Starts a database that losing power left while a segment was given up. Returns whether it was given up, or what is
/// wrong.
fn check_given_up(image: &Image, lost: u64) -> Result<bool, String> {
    use crate::{
        give_up_tests::notes_of,
        retention::tests::{Setup, read},
    };
    let (disk, watch) = Disk::new(image.state.clone(), image.progress, false, Space::Plenty);
    let database = disk.database();
    let setup = Setup {
        retention: "forever",
        give_up_hours: None,
        ..Setup::default()
    };
    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let engine = setup.open(&database);
        let status = engine.status();
        let segments = fs::read_dir(database.join("segments")).unwrap();
        let names: Vec<_> = segments
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let is_kept = names.iter().any(|name| name.contains(".lost-"));
        let has_notes = !notes_of(&database, lost).is_empty();
        let is_listed = status.unusable_segments == 1;
        let is_given_up = is_kept && has_notes && status.missing_points > 0;
        (
            is_listed,
            is_given_up,
            read(&engine, "cpu") == [20, 21, 22, 23],
        )
    }));
    drop(watch);
    match opened {
        Err(_) => Err("doesn't start".to_owned()),
        Ok((false, false, _)) => Err("neither listed nor noted and kept".to_owned()),
        Ok((_, _, false)) => Err("lacks points of other segments".to_owned()),
        Ok((is_listed, _, true)) => Ok(!is_listed),
    }
}

/// Checks what no part sees on its own: some of the runs give up a merged segment, and deleting files makes room.
#[test]
fn a_merged_segment_is_given_up_in_some_runs() {
    let runs = merged_segment_is_given_up(None);
    assert!(runs.given_up > 0 && runs.freed > 0, "{runs:?}");
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_1() {
    merged_segment_is_given_up(Some(0));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_2() {
    merged_segment_is_given_up(Some(1));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_3() {
    merged_segment_is_given_up(Some(2));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_4() {
    merged_segment_is_given_up(Some(3));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_5() {
    merged_segment_is_given_up(Some(4));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_6() {
    merged_segment_is_given_up(Some(5));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_7() {
    merged_segment_is_given_up(Some(6));
}

#[test]
fn nothing_kept_is_lost_with_the_power_when_a_merged_segment_is_given_up_8() {
    merged_segment_is_given_up(Some(7));
}

/// What the runs of a test that makes room did.
#[derive(Debug)]
struct Runs {
    /// How often deleting a file made room.
    freed: usize,
    /// How often a merged segment was given up.
    given_up: usize,
}

/// How many runs the test that checks what all of them did has going at the same time. Each mostly waits for the
/// disk.
const RUNS_AT_ONCE: usize = 8;

/// Runs the steps once for each number of synchronizations after which the disk becomes full, until it never does.
/// With a part and the number of parts, only the numbers that leave the part when divided by the number of parts, and
/// then recovers every image that differs from the others. Without one, all of them, several at once and without recovering.
fn room_is_made_with_the_power(
    steps: &[Step],
    mark_period: Option<Duration>,
    part: Option<(usize, usize)>,
) -> Runs {
    let new_test = || {
        let mut test = Test::new(steps.to_vec());
        test.mark_period = mark_period;
        test.options.expiry_delay = Duration::ZERO;
        test.leaves_all_readable = true;
        test
    };
    let Some((part, parts)) = part else {
        return all_runs(&new_test);
    };
    let test = new_test();
    let (mut images, mut seen) = (Vec::new(), Known::default());
    let mut freed = 0;
    for synced in (part..).step_by(parts) {
        let Some(found) = fill_up_until_freed(&test, synced, &mut freed) else {
            // Otherwise, this would not test everything.
            assert!(synced > 10, "only {synced}");
            break;
        };
        images.extend(found.into_iter().filter(|image| {
            let tree = image.state.tree(&HashSet::new(), &Fates::new());
            seen.insert(&tree, image.progress)
        }));
    }
    let given_up = test.given_up.load(SeqCst);
    let switches = test.synced_switches.load(SeqCst);
    println!(
        "{} images, made room {freed} times, gave up {given_up} merged segments, {switches} switches synchronized the \
         old log at once",
        images.len()
    );
    let problems = test.recover_all(&images);
    assert!(problems.is_empty(), "{problems:#?}");
    Runs { freed, given_up }
}

/// Counts what all runs did, up to the first that never fills the disk. Each run has a test of its own, so that runs
/// after that one, which only ran because they were started at the same time, count for nothing.
fn all_runs(new_test: &(dyn Fn() -> Test + Sync)) -> Runs {
    let mut runs = Runs {
        freed: 0,
        given_up: 0,
    };
    for first in (0..).step_by(RUNS_AT_ONCE) {
        let batch: Vec<_> = thread::scope(|scope| {
            let started: Vec<_> = (first..first + RUNS_AT_ONCE)
                .map(|synced| {
                    scope.spawn(move || {
                        let test = new_test();
                        let mut freed = 0;
                        let filled = fill_up_until_freed(&test, synced, &mut freed).is_some();
                        (synced, filled, freed, test.given_up.load(SeqCst))
                    })
                })
                .collect();
            started.into_iter().map(|run| run.join().unwrap()).collect()
        });
        for (synced, filled, freed, given_up) in batch {
            if !filled {
                // Otherwise, this would not test everything.
                assert!(synced > 10, "only {synced}");
                println!("{runs:?}");
                return runs;
            }
            runs.freed += freed;
            runs.given_up += given_up;
        }
    }
    unreachable!("the runs end once one never fills the disk")
}

/// Writes that are larger than a page, so that what wasn't synchronized can be in several of them.
fn large_steps() -> Vec<Step> {
    let large = |name, start: i64| {
        let points = (start..start + 400)
            .map(move |time| (name, time, f64::from(i32::try_from(time).unwrap()) / 7.0));
        Step::Write(points.collect())
    };
    let mut steps = steps();
    steps.insert(2, large("cpu", 100));
    steps.insert(7, large("mem.used", 1_000));
    steps.insert(13, large(SERIES[2], 2_000));
    steps.push(large("cpu", 3_000));
    // So that a loss of power can take the end of a log while the next one has writes.
    steps.insert(4, Step::SwitchThenWrite(vec![("cpu", 4_000, 1.5)]));
    steps.push(Step::SwitchThenWrite(vec![("mem.used", 4_001, 2.5)]));
    steps
}

/// Loses power the way real systems do: of what wasn't synchronized, whole pages are kept or not, in any order, and the
/// size of a file may be right or wrong. Nova must start by itself, keep everything that was synchronized, and show the
/// state after some number of steps, so nothing that was never written. Private until the log recovers by itself.
fn lose_pages(durability: Durability) -> BTreeMap<String, usize> {
    let mut test = Test::new(large_steps());
    test.options.durability = durability;
    // Each large write fills a few segments, and not a hundred.
    test.options.limits = limits(150);
    // The log is synchronized now and then while steps run.
    test.options.max_unsynced = Duration::from_millis(5);
    let state = State {
        mixes: 12,
        ..State::default()
    };
    let (disk, watch) = Disk::new(state, Progress::default(), true, Space::Plenty);
    let engine = test.open(&disk).unwrap();
    for number in 0..test.steps.len() {
        test.step(&engine, &disk, number);
        let is_write = matches!(
            test.steps[number],
            Step::Write(_) | Step::SwitchThenWrite(_)
        );
        // Once Nova counts a write as durable, as the promise of max_unsynced, replicas, and the answer after a change
        // to a durable mode rely on, the disk must have it: its log, and every log before it through its end.
        if durability == Durability::Fast && is_write {
            let started = Instant::now();
            while engine.shared.unsynced_for() > Duration::ZERO {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "Nova never counted step {number} as durable"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let disk = disk.lock();
            assert!(
                disk.progress.durable > number,
                "Nova counts step {number} as durable, but the disk doesn't have it: {}",
                disk.not_durable()
            );
        }
        // Only synchronizations of the logs make a write durable. Without them, losing power could take everything, and
        // this would test nothing. They come within max_unsynced, which is short, so the long limit doesn't depend on
        // the speed of the machine.
        let started = Instant::now();
        while is_write && disk.lock().progress.durable <= number {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the logs never became durable: {}",
                disk.lock().not_durable()
            );
            thread::sleep(Duration::from_millis(1));
        }
        wait_until_idle(&engine);
        disk.collect("the next step");
    }
    assert_eq!(look(&engine), test.expected[test.steps.len()]);
    assert!(engine.metrics().merge_seconds.count() > 0);
    drop(engine);
    drop(watch);
    let images = disk.lock().images.take().unwrap();
    let removed = test.removed_newer_logs.load(SeqCst);
    let problems = test.recover_all(&images.after_losing_power);
    let removed = test.removed_newer_logs.load(SeqCst) - removed;
    println!(
        "{durability}: {} images, {} problems, newer logs removed {removed} times",
        images.after_losing_power.len(),
        problems.values().sum::<usize>(),
    );
    // Otherwise, a torn log with writes in the next one would not be tested. With fast, the background makes the log
    // before durable only after the write that follows the switch.
    if durability == Durability::Fast {
        assert!(removed > 0);
    }
    problems
}

#[test]
fn nothing_synchronized_is_lost_whatever_pages_the_disk_kept_in_group_mode() {
    let problems = lose_pages(Durability::Group);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn nothing_synchronized_is_lost_whatever_pages_the_disk_kept_in_fast_mode() {
    let problems = lose_pages(Durability::Fast);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn pages_are_kept_or_lost_as_a_whole() {
    let contents = Contents {
        now: Arc::new(vec![1; 3 * PAGE + 10]),
        durable: Arc::new(vec![1; PAGE + 5]),
        dropped: None,
    };
    let mut seen = HashSet::new();
    for mix in 0..200 {
        let after = contents.pages(mix);
        // What was synchronized is always there.
        assert!(
            after.len() >= PAGE + 5 && after[..PAGE + 5] == contents.durable[..],
            "{mix}"
        );
        for page in after[PAGE..].chunks(PAGE) {
            assert!(
                page.iter().all(|&byte| byte == page[0]) || page.starts_with(&[1; 5]),
                "{mix}"
            );
        }
        seen.insert(after);
    }
    // Several sizes, and pages that are kept after one that isn't.
    assert!(seen.len() > 10, "{}", seen.len());
    assert!(
        seen.iter().any(|after| after.len() == 3 * PAGE + 10
            && after[2 * PAGE] == 0
            && after[3 * PAGE] == 1)
    );
}
