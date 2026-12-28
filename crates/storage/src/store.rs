//! A directory of segments and the manifest that says which of them are live.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::ErrorKind,
    mem,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_types::{Keep, ShareKeys};
use nova_wal::sync;

use crate::{
    RollupProgress, Segment, SegmentMerge, SegmentWriter, StorageError,
    files::{TEMPORARY_SUFFIX, with_suffix},
    index_copy,
    manifest::{Manifest, RequiredFiles},
    segment::is_damage,
    times::{SegmentTimes, Times},
};

const SEGMENT_SUFFIX: &str = ".seg";
/// Segment numbers are padded to the length of the largest one, so names sort by age.
const NUMBER_DIGITS: usize = 20;

/// The live segments of a database, and how much of the write-ahead log they replace.
///
/// The directory must not be used by two stores at once. The caller has to ensure that, for example
/// with the lock the engine holds on its data directory.
#[derive(Debug)]
pub struct SegmentStore {
    directory: PathBuf,
    manifest: Manifest,
    segments: Vec<Arc<Segment>>,
    /// Live segments that can't be read. They keep their place in the manifest.
    unusable: Vec<UnusableSegment>,
    orphans: Vec<PathBuf>,
    /// Files named like segments, with numbers that this store never gives, or far above those it gives now. They are
    /// left alone.
    foreign: Vec<PathBuf>,
    /// Live segments whose index had no copy when the store was opened.
    without_copy: Vec<u64>,
    next_number: u64,
    /// What the next manifest needs, besides what this one does.
    required_next: RequiredFiles,
    /// How far the rollups are. Times can be later than in the manifest, until another change replaces it.
    rollups: Vec<RollupProgress>,
    /// When the points of each live segment are, if that is known, and of others that may become live next.
    times: BTreeMap<u64, SegmentTimes>,
    /// The last attempt to replace the manifest failed, so the one on disk may be that one.
    is_uncertain: bool,
}

impl SegmentStore {
    /// Opens the store in a directory, creating both if needed. All names next to the directory are durable
    /// afterwards.
    ///
    /// Files that the manifest does not list are never read. They are the traces of interrupted
    /// work, and [`SegmentStore::orphans`] lists them.
    ///
    /// # Errors
    ///
    /// A live segment that is missing, or whose index is damaged in the file and in its copy, or that the disk can't
    /// read, doesn't stop this. [`SegmentStore::unusable`] lists it, and it keeps its place in the manifest, so that
    /// it can be used again if a later start can read it.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is damaged, or is missing although there are segments, or if a live segment
    /// has a newer version or can't be opened for another reason than damage, such as missing rights.
    pub fn open(directory: impl Into<PathBuf>) -> Result<Self, StorageError> {
        Self::open_sharing(directory, Keep(Arc::new))
    }

    /// Like [`SegmentStore::open`], but segments keep what `share` returns for each of their keys. Without this,
    /// a series that is in many segments takes up the memory for its key in each of them.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentStore::open`]. `share` can have been called by then.
    pub fn open_sharing(
        directory: impl Into<PathBuf>,
        mut share: impl ShareKeys,
    ) -> Result<Self, StorageError> {
        let directory = directory.into();
        fs::create_dir_all(&directory)
            .and_then(|()| sync::parent(&directory))
            .map_err(|error| StorageError::io(&directory, error))?;
        let (files, foreign): (Vec<_>, Vec<_>) = list_segment_files(&directory)?
            .into_iter()
            .partition(|file| file.number <= MAX_SEGMENT_NUMBER);
        let foreign: Vec<_> = foreign.into_iter().map(|file| file.path).collect();
        let manifest = match Manifest::load(&directory)? {
            Some(manifest) => {
                // It can be new, and the process can have ended before its name was durable. Files are
                // deleted because of it, and the one before it needs them.
                sync::directory(&directory).map_err(|error| StorageError::io(&directory, error))?;
                manifest
            }
            // The manifest is written before any segment can be, so it can only be missing next to
            // one if it was lost. Starting empty would then hide data.
            None if files.iter().any(|file| !file.temporary) => {
                return Err(StorageError::MissingManifest(directory));
            }
            None => {
                let manifest = Manifest::default();
                manifest.store(&directory)?;
                manifest
            }
        };

        let stored = Times::read(&directory);
        let mut times = BTreeMap::new();
        let mut segments = Vec::new();
        let mut unusable = Vec::new();
        for &number in &manifest.segments {
            let path = segment_path(&directory, number);
            let known = match open_live(path.clone(), &mut share) {
                Ok(segment) => {
                    let known = SegmentTimes::of(&segment);
                    segments.push(segment);
                    known
                }
                Err(error)
                    if is_damage(&error) || matches!(error, StorageError::MissingSegment(_)) =>
                {
                    // An earlier build may have changed the manifest since, and used the number of another segment.
                    let stored = stored
                        .as_ref()
                        .filter(|stored| stored.generation == manifest.generation);
                    let segment = UnusableSegment::find(number, path, error, stored, &mut share);
                    let known = segment.times;
                    unusable.push(segment);
                    known
                }
                Err(error) => return Err(error),
            };
            times.extend(known.map(|known| (number, known)));
        }
        // The manifest and `TIMES` set the numbering, since only a store writes them, and neither has a number above
        // `MAX_START_NUMBER`. `TIMES` knows the numbers of segments that are gone.
        let listed = manifest
            .segments
            .iter()
            .max()
            .map_or(1, |highest| highest + 1);
        let base = listed.max(stored.as_ref().map_or(0, |stored| stored.next_number));
        // Segments that were written but never became live, such as after a crash, have numbers just above. A file far
        // above came from somewhere else: it would only use up numbers, so it is left alone.
        let (files, far): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|file| file.number < base.saturating_add(NEAR_NUMBERS));
        let mut foreign: Vec<_> = foreign;
        foreign.extend(far.into_iter().map(|file| file.path));
        let next_number = files
            .iter()
            .map(|file| file.number + 1)
            .fold(base, u64::max);
        let live: HashSet<_> = manifest.segments.iter().collect();
        let mut orphans: Vec<_> = files
            .iter()
            .filter(|file| file.temporary || !live.contains(&file.number))
            .map(|file| file.path.clone())
            .collect();
        orphans.sort_unstable();
        let copies: HashSet<_> = files
            .iter()
            .filter(|file| file.is_copy && !file.temporary)
            .map(|file| file.number)
            .collect();
        let without_copy = manifest
            .segments
            .iter()
            .filter(|number| !copies.contains(number))
            .copied()
            .collect();
        let store = Self {
            directory,
            rollups: manifest.rollups.clone(),
            manifest,
            segments,
            unusable,
            orphans,
            foreign,
            without_copy,
            next_number,
            required_next: RequiredFiles::default(),
            times,
            is_uncertain: false,
        };
        // It is missing if an earlier build wrote the database, and can be out of date for several reasons.
        if stored.unwrap_or_default() != store.known_times() {
            store.store_times();
        }
        Ok(store)
    }

    /// Returns the number of the first log that has to be replayed, without opening or creating
    /// anything else. It is zero for a database that has no store yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is damaged or cannot be read.
    pub fn read_first_log(directory: &Path) -> Result<u64, StorageError> {
        Ok(Manifest::load(directory)?.map_or(0, |manifest| manifest.first_log))
    }

    /// Returns the files that a database needs next to the store in a directory, without opening it.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is damaged or cannot be read.
    pub fn read_required_files(directory: &Path) -> Result<RequiredFiles, StorageError> {
        let manifest = Manifest::load(directory)?;
        Ok(manifest.map_or_else(RequiredFiles::default, |manifest| manifest.required))
    }

    /// Returns how many rollups the manifest of a directory knows, without opening anything. Only the rules have their
    /// names.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is damaged or cannot be read.
    pub fn count_rollups(directory: &Path) -> Result<usize, StorageError> {
        Ok(Manifest::load(directory)?.map_or(0, |manifest| manifest.rollups.len()))
    }

    /// Forgets every rollup of the database in a directory, because the rules that say what they calculate are lost.
    /// Their values stay as series. The database must not be open.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is damaged, or can't be read or replaced.
    pub fn forget_rollups(directory: &Path) -> Result<(), StorageError> {
        let Some(mut manifest) =
            Manifest::load(directory)?.filter(|found| !found.rollups.is_empty())
        else {
            return Ok(());
        };
        let before = manifest.generation;
        manifest.generation = manifest.next_generation()?;
        manifest.rollups.clear();
        manifest.store(directory)?;
        // The times of segments that can't be read are only used if they belong to the same manifest.
        if let Some(mut times) = Times::read(directory).filter(|times| times.generation == before) {
            times.generation = manifest.generation;
            let _ = times.store(directory);
        }
        Ok(())
    }

    /// Returns the live segments that can be read. Where they hold a point for the same series and timestamp, the
    /// later segment wins.
    #[must_use]
    pub fn segments(&self) -> &[Arc<Segment>] {
        &self.segments
    }

    /// Returns the numbers of the live segments that can be read, in the same order. The names of their files have
    /// them.
    #[must_use]
    pub fn numbers(&self) -> Vec<u64> {
        let usable = self.manifest.segments.iter();
        usable
            .filter(|number| {
                !self
                    .unusable
                    .iter()
                    .any(|segment| segment.number == **number)
            })
            .copied()
            .collect()
    }

    /// Returns the live segments that can't be read, oldest first.
    #[must_use]
    pub fn unusable(&self) -> &[UnusableSegment] {
        &self.unusable
    }

    /// Returns all live segments, oldest first, with what is known about those that can't be read.
    #[must_use]
    pub fn listed(&self) -> Vec<ListedSegment> {
        let mut usable = self.segments.iter();
        let listed = self.manifest.segments.iter().filter_map(|&number| {
            let mut unusable = self.unusable.iter();
            let Some(unusable) = unusable.find(|segment| segment.number == number) else {
                return usable.next().cloned().map(ListedSegment::Readable);
            };
            Some(match &unusable.index {
                Some(index) => ListedSegment::Indexed(Arc::clone(index)),
                None => ListedSegment::Unlisted {
                    number,
                    times: unusable.times,
                },
            })
        });
        listed.collect()
    }

    /// Returns the numbers of all live segments, oldest first, also of those that can't be read.
    /// [`SegmentStore::rollups`] counts these.
    #[must_use]
    pub fn live_numbers(&self) -> &[u64] {
        &self.manifest.segments
    }

    /// Makes room on a disk that is too full for a new manifest, without writing anything: the file of a live segment
    /// is deleted once nothing uses it anymore, before the manifest stops listing the segment. Only for a segment whose
    /// points have all expired, so that nothing needs them anymore.
    ///
    /// The copy of its index stays. Until [`SegmentStore::remove`] removes the segment, it is one that can't be read,
    /// also after a restart, and what the copy says it had tells whether its points have expired.
    ///
    /// Returns false, and changes nothing, if the copy of its index can't be read.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the segment is not one that can be read.
    pub fn release(&mut self, segment: &Arc<Segment>) -> Result<bool, StorageError> {
        let number = self.number_of(segment)?;
        let position = self
            .segments
            .iter()
            .position(|live| Arc::ptr_eq(live, segment));
        let position = position.ok_or(StorageError::InvalidInput("the segment can't be read"))?;
        let path = segment.path().to_owned();
        let Ok(index) = Segment::open_index_copy(path.clone(), Keep(Arc::new)) else {
            return Ok(false);
        };
        let segment = self.segments.remove(position);
        segment.release_when_unused();
        self.unusable.push(UnusableSegment {
            number,
            error: StorageError::MissingSegment(path.clone()),
            path,
            times: SegmentTimes::of(&index),
            index: Some(Arc::new(index)),
            is_released: true,
        });
        let order = &self.manifest.segments;
        self.unusable
            .sort_by_key(|segment| order.iter().position(|number| *number == segment.number));
        Ok(true)
    }

    /// Tries again to open the live segments that couldn't be read. Returns those that can be read now. They take
    /// their places among [`SegmentStore::segments`], and keep what [`Segment::uses_index_copy`] says.
    ///
    /// This reads the disk while it has the store. [`SegmentStore::unusable_to_try`], [`UnusableTry::open`], and
    /// [`SegmentStore::put_reopened`] do the same in three steps, of which only the first and the last need the store.
    pub fn retry_unusable(&mut self, share: impl ShareKeys) -> Vec<Arc<Segment>> {
        let tries = self.unusable_to_try();
        let reopened = tries.into_iter().map(UnusableTry::open).collect();
        self.put_reopened(reopened, share)
    }

    /// Returns the live segments that can't be read and are worth trying again, oldest first: all but those whose files
    /// go on purpose, which may still be there for those that use them.
    #[must_use]
    pub fn unusable_to_try(&self) -> Vec<UnusableTry> {
        let order = self.manifest.segments.iter();
        let unusable = order.filter_map(|&number| {
            let mut unusable = self.unusable.iter();
            unusable.find(|segment| segment.number == number && !segment.is_released)
        });
        let tries = unusable.map(|segment| UnusableTry {
            number: segment.number,
            path: segment.path.clone(),
        });
        tries.collect()
    }

    /// Puts in place what [`UnusableTry::open`] found, for each segment that is still the one that was tried: live, not
    /// read again meanwhile, and with its file in the same place. Numbers are never used twice, so one that was
    /// merged, deleted, or given up meanwhile is no longer among those that can't be read, and what was found about it
    /// is left out. Returns the segments that can be read now, which take their places among
    /// [`SegmentStore::segments`].
    pub fn put_reopened(
        &mut self,
        reopened: Vec<Reopened>,
        mut share: impl ShareKeys,
    ) -> Vec<Arc<Segment>> {
        let mut opened = Vec::new();
        for Reopened { tried, result } in reopened {
            let Some(index) = self.unusable.iter().position(|segment| {
                segment.number == tried.number && segment.path == tried.path && !segment.is_released
            }) else {
                continue;
            };
            let mut segment = match result {
                Ok(segment) => segment,
                Err(error) => {
                    self.unusable[index].error = error;
                    continue;
                }
            };
            segment.share_keys(&mut share);
            let live = Arc::new(segment);
            let number = self.unusable.remove(index).number;
            // Among those that can be read, after all that are older.
            let older = self
                .manifest
                .segments
                .iter()
                .take_while(|&&live| live != number);
            let position = older.filter(|&&older| !self.is_unusable(older)).count();
            self.times
                .extend(SegmentTimes::of(&live).map(|times| (number, times)));
            self.segments.insert(position, Arc::clone(&live));
            opened.push(live);
        }
        opened
    }

    /// Returns where the segments that can't be read belong among [`SegmentStore::segments`]: for each of them, how many
    /// of those are older. A merge of segments from both sides of such a place could change which of two values of a
    /// point is newer once it can be read again, and [`SegmentStore::replace`] refuses it.
    pub fn unusable_places(&self) -> impl Iterator<Item = usize> {
        let mut older = 0;
        let live = self.manifest.segments.iter();
        live.filter_map(move |number| {
            if self.is_unusable(*number) {
                return Some(older);
            }
            older += 1;
            None
        })
    }

    /// Returns the number of the first log that has to be replayed. Everything in the logs before
    /// it is in the live segments.
    #[must_use]
    pub const fn first_log(&self) -> u64 {
        self.manifest.first_log
    }

    /// Returns how many times the manifest has been replaced.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.manifest.generation
    }

    /// Returns the files that the database can't be used without.
    #[must_use]
    pub const fn required_files(&self) -> RequiredFiles {
        self.manifest.required
    }

    /// Records that the database can't be used without some files, which must be durable already. Builds that don't
    /// know one of them then refuse to open it. This can't be undone.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest cannot be written. The next one that is written records it then.
    pub fn require(&mut self, files: RequiredFiles) -> Result<(), StorageError> {
        self.require_next(files);
        if self.manifest.required.contains(files) {
            return Ok(());
        }
        self.store_again()
    }

    /// Does the same as [`SegmentStore::require`], but only once another change replaces the manifest.
    pub fn require_next(&mut self, files: RequiredFiles) {
        self.required_next = self.required_next.with(files);
    }

    /// Returns the number of the next segment. Every segment that is started from now on has at least this
    /// number, and every one that was started before has a lower one.
    #[must_use]
    pub const fn next_segment(&self) -> u64 {
        self.next_number
    }

    /// Makes sure that new segments have at least a certain number, even if no file has one that high. A number that
    /// no store gives comes from a file that Nova didn't write, and is ignored.
    pub fn skip_segments_before(&mut self, number: u64) {
        if number <= MAX_START_NUMBER + 1 {
            self.next_number = self.next_number.max(number);
        }
    }

    /// Starts a new segment. It can be written without holding on to the store.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created.
    pub fn create_segment(&mut self) -> Result<SegmentWriter, StorageError> {
        loop {
            let number = self.next_number;
            if number > MAX_SEGMENT_NUMBER {
                return Err(StorageError::InvalidInput("segment numbers are used up"));
            }
            self.next_number = number + 1;
            let path = segment_path(&self.directory, number);
            // A file that is in the way came from somewhere else, as the numbering is above every file of this store.
            // It is left alone, and so is its number.
            let names = [
                with_suffix(&path, TEMPORARY_SUFFIX),
                index_copy::copy_path(&path),
                with_suffix(&index_copy::copy_path(&path), TEMPORARY_SUFFIX),
            ];
            let is_taken = |path: &Path| fs::symlink_metadata(path).is_ok();
            if is_taken(&path) || names.iter().any(|name| is_taken(name)) {
                continue;
            }
            return SegmentWriter::create(path);
        }
    }

    /// Makes finished segments live and records that they, with the segments already live, hold
    /// everything in the logs before `first_log`.
    ///
    /// Once this returns, and not before, those logs can be deleted.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if `first_log` is lower than before, or a segment is
    /// already live or not from this store. Otherwise returns an error if the manifest cannot be
    /// written. This store is then unchanged and the call can be repeated, but after a restart the
    /// segments might turn out to be live, so the logs have to be kept.
    pub fn commit(
        &mut self,
        segments: &[Arc<Segment>],
        first_log: u64,
    ) -> Result<(), StorageError> {
        if first_log < self.manifest.first_log {
            return Err(StorageError::InvalidInput(
                "the first log cannot move backwards",
            ));
        }
        let mut numbers = self.manifest.segments.clone();
        for segment in segments {
            let number = self.number_of(segment)?;
            if numbers.contains(&number) {
                return Err(StorageError::InvalidInput("the segment is already live"));
            }
            self.times
                .extend(SegmentTimes::of(segment).map(|times| (number, times)));
            numbers.push(number);
        }
        self.store_manifest(first_log, numbers, self.rollups.clone())?;
        self.segments.extend(segments.iter().cloned());
        self.adopt(segments);
        Ok(())
    }

    /// Starts to write the points of several segments to a new one. Where the inputs hold a point for
    /// the same series and timestamp, only the one from the latest input is kept. A single input can be
    /// used to leave out points that are too old, see [`SegmentMerge::step`].
    ///
    /// The inputs must be in the order of [`SegmentStore::segments`].
    ///
    /// # Errors
    ///
    /// Returns an error if an input cannot be opened or the file cannot be created.
    pub fn start_merge(&mut self, inputs: &[Arc<Segment>]) -> Result<SegmentMerge, StorageError> {
        SegmentMerge::new(inputs, self.create_segment()?)
    }

    /// Makes a segment live in the place of those it was merged from.
    ///
    /// The files of the replaced segments are deleted once nothing uses them anymore. If the process
    /// ends before that, they are orphans.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] unless the replaced segments are live and follow each
    /// other, every rollup is done with all or none of them, and the new one is not live but from this store. Otherwise returns an error if the
    /// manifest cannot be written. This store is then unchanged and the call can be repeated, but
    /// after a restart either side might turn out to be live, so every file has to be kept.
    pub fn replace(
        &mut self,
        replaced: &[Arc<Segment>],
        merged: &Arc<Segment>,
    ) -> Result<(), StorageError> {
        let numbers = self.numbers_of(replaced)?;
        let mut live = self.manifest.segments.clone();
        let start = numbers
            .first()
            .and_then(|first| live.iter().position(|number| number == first))
            .filter(|&start| live[start..].starts_with(&numbers))
            .ok_or(StorageError::InvalidInput(
                "the replaced segments are not live or do not follow each other",
            ))?;
        let number = self.number_of(merged)?;
        if live.contains(&number) {
            return Err(StorageError::InvalidInput("the segment is already live"));
        }
        let range = start..start + numbers.len();
        let mut rollups = self.rollups.clone();
        for rollup in &mut rollups {
            if rollup.done_segments >= range.end as u64 {
                rollup.done_segments -= numbers.len() as u64 - 1;
            } else if rollup.done_segments > range.start as u64 {
                return Err(StorageError::InvalidInput(
                    "a rollup is done with only some of the replaced segments",
                ));
            }
        }
        live.splice(range, [number]);
        // Where they are among the segments that can be read. They follow each other there too.
        let first = self
            .segments
            .iter()
            .position(|segment| Arc::ptr_eq(segment, &replaced[0]));
        let first = first.ok_or(StorageError::InvalidInput(
            "the replaced segments are not live",
        ))?;
        self.times
            .extend(SegmentTimes::of(merged).map(|times| (number, times)));
        self.store_manifest(self.manifest.first_log, live, rollups)?;
        for segment in self
            .segments
            .splice(first..first + numbers.len(), [Arc::clone(merged)])
        {
            segment.remove_when_unused();
        }
        self.adopt(std::slice::from_ref(merged));
        Ok(())
    }

    /// Removes live segments with all of their points, in one step. Those that can't be read are given as the copies of
    /// their indexes, as [`SegmentStore::listed`] returns them.
    ///
    /// Their files are deleted as with [`SegmentStore::replace`]. Of a segment that can't be read, the copy of its index
    /// is deleted at once, and its file as well unless [`SegmentStore::release`] already takes care of it.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if a segment is not live. Otherwise returns an error if the
    /// manifest cannot be written, which means the same as for [`SegmentStore::replace`].
    pub fn remove(&mut self, removed: &[Arc<Segment>]) -> Result<(), StorageError> {
        self.remove_with_unlisted(removed, &[])
    }

    /// Does the same as [`SegmentStore::remove`], and removes segments in the same step that can't be read, and whose
    /// copies of their indexes can't be read either. These are given by their numbers.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`SegmentStore::remove`], and [`StorageError::InvalidInput`] if one of the numbers is
    /// that of another segment.
    pub fn remove_with_unlisted(
        &mut self,
        removed: &[Arc<Segment>],
        unlisted: &[u64],
    ) -> Result<(), StorageError> {
        let is_unlisted = |number: &u64| {
            let mut unusable = self.unusable.iter();
            unusable.any(|segment| segment.number == *number && segment.index.is_none())
        };
        if !unlisted.iter().all(is_unlisted) {
            return Err(StorageError::InvalidInput(
                "the segment can be read, or what it has is known",
            ));
        }
        let numbers: HashSet<_> = self
            .numbers_of(removed)?
            .into_iter()
            .chain(unlisted.iter().copied())
            .collect();
        let mut live = self.manifest.segments.clone();
        live.retain(|number| !numbers.contains(number));
        if self.manifest.segments.len() - live.len() != removed.len() + unlisted.len() {
            return Err(StorageError::InvalidInput(
                "the removed segments are not live or not distinct",
            ));
        }
        let mut rollups = self.rollups.clone();
        for rollup in &mut rollups {
            let done = self.manifest.segments.iter().zip(0..rollup.done_segments);
            let removed = done.filter(|(number, _)| numbers.contains(number)).count();
            rollup.done_segments -= removed as u64;
        }
        self.store_manifest(self.manifest.first_log, live, rollups)?;
        let paths: HashSet<_> = removed.iter().map(|segment| segment.path()).collect();
        for segment in self
            .segments
            .extract_if(.., |segment| paths.contains(segment.path()))
        {
            segment.remove_when_unused();
        }
        for segment in self
            .unusable
            .extract_if(.., |segment| numbers.contains(&segment.number))
        {
            // If this fails, they are orphans that the next start removes.
            if !segment.is_released {
                let _ = crate::watch::on_disk(|| fs::remove_file(&segment.path));
            }
            index_copy::remove(&segment.path);
        }
        Ok(())
    }

    /// Gives up on replacing or removing live segments, also after an attempt that failed. A merged
    /// segment that was meant to take their place is deleted once nothing uses it anymore.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if the merged segment is live. Otherwise returns an error if
    /// the manifest has to be written again and that fails. After a restart, either side might then turn
    /// out to be live, so the call has to be repeated.
    pub fn abandon(&mut self, merged: Option<&Arc<Segment>>) -> Result<(), StorageError> {
        let number = merged.map(|merged| self.number_of(merged)).transpose()?;
        if number.is_some_and(|number| self.manifest.segments.contains(&number)) {
            return Err(StorageError::InvalidInput("the segment is live"));
        }
        if self.is_uncertain {
            self.store_again()?;
        }
        if let Some(merged) = merged {
            merged.remove_when_unused();
        }
        Ok(())
    }

    /// Returns how far each rollup is, in the order of their numbers.
    #[must_use]
    pub fn rollups(&self) -> &[RollupProgress] {
        &self.rollups
    }

    /// Returns how far each rollup is among the segments that can be read, as [`SegmentStore::numbers`] lists them.
    /// [`RollupProgress::done_segments`] then only counts those of them that it is done with.
    #[must_use]
    pub fn readable_rollups(&self) -> Vec<RollupProgress> {
        let mut rollups = self.rollups.clone();
        for rollup in &mut rollups {
            rollup.done_segments = self.readable_before(rollup.done_segments) as u64;
        }
        rollups
    }

    /// Returns how many of the first `position` live segments can be read. Those that can't keep their places among
    /// the live segments, and [`RollupProgress::done_segments`] counts them too.
    #[must_use]
    pub fn readable_before(&self, position: u64) -> usize {
        let live = self.manifest.segments.iter().zip(0..position);
        live.filter(|(number, _)| !self.is_unusable(**number))
            .count()
    }

    /// Returns the segments that can be read and follow the first `position` live segments, up to the first that can't
    /// be read. A rollup that is done with `position` segments can only be done with these next.
    #[must_use]
    pub fn readable_after(&self, position: u64) -> &[Arc<Segment>] {
        let start = self.readable_before(position);
        let skipped = usize::try_from(position).unwrap_or(usize::MAX);
        let next = self.manifest.segments.iter().skip(skipped);
        let len = next
            .take_while(|number| !self.is_unusable(**number))
            .count();
        self.segments.get(start..start + len).unwrap_or_default()
    }

    fn is_unusable(&self, number: u64) -> bool {
        self.unusable.iter().any(|segment| segment.number == number)
    }

    /// Adds a rollup that isn't done with any segment. The manifest gets it with the next change, so its rule must be
    /// durable already, and the file of rules is required from then on.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if there is one with this number.
    pub fn add_rollup(&mut self, number: u64) -> Result<(), StorageError> {
        let position = self.position_of_rollup(number);
        let Err(position) = position else {
            return Err(StorageError::InvalidInput("the rollup exists already"));
        };
        self.rollups.insert(position, RollupProgress::new(number));
        self.require_next(RequiredFiles::RULES);
        Ok(())
    }

    /// Notes the time before which every point is in a rollup, and the time before which its values never change
    /// anymore. Neither can go back. The manifest gets them with the next change.
    ///
    /// Before points are removed that a rollup would need to calculate a value again, the second one has to be noted.
    /// The change that removes them then records it, so a crash can't lead to one without the other.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if there is no such rollup.
    pub fn note_rollup_times(
        &mut self,
        number: u64,
        complete: i64,
        frozen: i64,
    ) -> Result<(), StorageError> {
        let position = self.find_rollup(number)?;
        let rollup = &mut self.rollups[position];
        rollup.complete = rollup.complete.max(complete);
        rollup.frozen = rollup.frozen.max(frozen);
        Ok(())
    }

    /// Records that a rollup is done with more segments, which must be the first that it wasn't done with. Its values
    /// must be durable already.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidInput`] if there is no such rollup, or the segments are others. Otherwise returns
    /// an error if the manifest cannot be written. The call can then be repeated. After a restart, the rollup might be
    /// done with the segments or not.
    pub fn finish_rollup_round(
        &mut self,
        number: u64,
        segments: &[Arc<Segment>],
    ) -> Result<(), StorageError> {
        let position = self.find_rollup(number)?;
        let numbers = self.numbers_of(segments)?;
        let mut rollups = self.rollups.clone();
        let done = &mut rollups[position].done_segments;
        let live = self.manifest.segments.iter().zip(0..);
        let mut next = live
            .filter(|(_, index)| index >= done)
            .map(|(next, _)| next);
        if !numbers.iter().all(|number| next.next() == Some(number)) {
            return Err(StorageError::InvalidInput(
                "these are not the next segments of the rollup",
            ));
        }
        *done += numbers.len() as u64;
        let segments = self.manifest.segments.clone();
        self.store_manifest(self.manifest.first_log, segments, rollups)
    }

    /// Forgets how far a rollup is. Its rule can be removed afterwards, but not before.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest cannot be written. The call can then be repeated. After a restart, the rollup
    /// might be there or not.
    pub fn remove_rollup(&mut self, number: u64) -> Result<(), StorageError> {
        let is_recorded = |rollup: &RollupProgress| rollup.number == number;
        if !self.is_uncertain && !self.manifest.rollups.iter().any(is_recorded) {
            self.rollups.retain(|rollup| !is_recorded(rollup));
            return Ok(());
        }
        let mut rollups = self.rollups.clone();
        rollups.retain(|rollup| !is_recorded(rollup));
        let segments = self.manifest.segments.clone();
        self.store_manifest(self.manifest.first_log, segments, rollups)
    }

    fn position_of_rollup(&self, number: u64) -> Result<usize, usize> {
        self.rollups
            .binary_search_by_key(&number, |rollup| rollup.number)
    }

    fn find_rollup(&self, number: u64) -> Result<usize, StorageError> {
        self.position_of_rollup(number)
            .map_err(|_| StorageError::InvalidInput("there is no such rollup"))
    }

    /// Replaces the manifest with one that has the same segments.
    fn store_again(&mut self) -> Result<(), StorageError> {
        let segments = self.manifest.segments.clone();
        self.store_manifest(self.manifest.first_log, segments, self.rollups.clone())
    }

    /// Replaces the manifest, here only if that succeeds on disk.
    fn store_manifest(
        &mut self,
        first_log: u64,
        segments: Vec<u64>,
        rollups: Vec<RollupProgress>,
    ) -> Result<(), StorageError> {
        let manifest = Manifest {
            generation: self.manifest.next_generation()?,
            first_log,
            segments,
            required: self.manifest.required.with(self.required_next),
            rollups,
        };
        // The manifest on disk stays the one here as long as no copy of the new one can be in place. If one can, or
        // could after an earlier attempt, only a manifest that was written in full says which is.
        let mut may_be_in_place = false;
        let stored = manifest.store_noting(&self.directory, &mut may_be_in_place);
        self.is_uncertain |= may_be_in_place;
        stored?;
        self.is_uncertain = false;
        self.rollups.clone_from(&manifest.rollups);
        self.manifest = manifest;
        let live: HashSet<_> = self.manifest.segments.iter().collect();
        self.times.retain(|number, _| live.contains(number));
        self.store_times();
        Ok(())
    }

    /// Returns what the file with the times of all segments has to say now.
    fn known_times(&self) -> Times {
        Times {
            generation: self.manifest.generation,
            next_number: self.next_number,
            segments: self.times.clone(),
        }
    }

    /// Replaces the file with the times of all segments. The next change of the manifest does it again, so a failure
    /// changes nothing but what is known about a segment that can't be read by then.
    fn store_times(&self) {
        let _ = self.known_times().store(&self.directory);
    }

    /// Protects segments that became live, and the copies of their indexes, from [`SegmentStore::remove_orphans`].
    fn adopt(&mut self, segments: &[Arc<Segment>]) {
        let is_of = |segment: &Arc<Segment>, orphan: &PathBuf| {
            segment.path() == orphan || index_copy::copy_path(segment.path()) == *orphan
        };
        self.orphans
            .retain(|orphan| !segments.iter().any(|segment| is_of(segment, orphan)));
    }

    /// Returns the segment files that were not live when the store was opened, complete or not.
    ///
    /// Segments created since are not included, even if they were never committed. That keeps
    /// [`SegmentStore::remove_orphans`] away from work in progress.
    #[must_use]
    pub fn orphans(&self) -> &[PathBuf] {
        &self.orphans
    }

    /// Returns files that are named like segments, but with a number above [`MAX_SEGMENT_NUMBER`], which no store
    /// gives. They aren't from Nova, so they are neither used nor removed.
    #[must_use]
    pub fn foreign_files(&self) -> &[PathBuf] {
        &self.foreign
    }

    /// Returns the live segments whose index has no copy, and forgets them. An older version can have written
    /// them, or the copy was lost. [`Segment::write_index_copy`] writes it.
    pub fn take_without_index_copy(&mut self) -> Vec<Arc<Segment>> {
        let numbers: HashSet<_> = mem::take(&mut self.without_copy).into_iter().collect();
        let live = self.segments.iter();
        live.filter(|segment| {
            segment_number(segment).is_some_and(|number| numbers.contains(&number))
        })
        .cloned()
        .collect()
    }

    /// Deletes the files listed by [`SegmentStore::orphans`].
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be deleted. The files that are left stay listed.
    pub fn remove_orphans(&mut self) -> Result<(), StorageError> {
        while let Some(path) = self.orphans.last() {
            match crate::watch::on_disk(|| fs::remove_file(path)) {
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    return Err(StorageError::io(path, error));
                }
                _ => self.orphans.pop(),
            };
        }
        Ok(())
    }

    fn numbers_of(&self, segments: &[Arc<Segment>]) -> Result<Vec<u64>, StorageError> {
        let segments = segments.iter();
        segments.map(|segment| self.number_of(segment)).collect()
    }

    fn number_of(&self, segment: &Segment) -> Result<u64, StorageError> {
        segment_number(segment)
            .filter(|_| segment.path().parent() == Some(&self.directory))
            .ok_or(StorageError::InvalidInput(
                "the segment is not from this store",
            ))
    }
}

/// A live segment that couldn't be read, as [`SegmentStore::unusable_to_try`] found it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnusableTry {
    /// Its number in the manifest.
    pub number: u64,
    /// Where its file is.
    pub path: PathBuf,
}

impl UnusableTry {
    /// Opens the segment again, without the store, so that nothing waits for the disk meanwhile.
    ///
    /// Without the store, it can't know which series are known already, so it makes a key for each, and
    /// [`SegmentStore::put_reopened`] drops those that are known. That is a key for every series of the segment until it
    /// is in place, so whoever opens several puts each in place before it opens the next. Reading the index here and
    /// taking it apart only with the store would save them, at the cost of splitting how a segment is opened.
    #[must_use]
    pub fn open(self) -> Reopened {
        let result = Segment::open_sharing(self.path.clone(), Keep(Arc::new));
        let result = missing_if_not_found(self.path.clone(), result);
        Reopened {
            tried: self,
            result,
        }
    }

    /// Returns how many series the segment has, as the start of its file says, so that the memory that opening it
    /// takes can be known first. `None` if the file doesn't say so there, as one of the first version, or can't be
    /// read: opening it finds out.
    #[must_use]
    pub fn series(&self) -> Option<usize> {
        crate::segment::series_count(&self.path)
    }

    /// Says that the segment isn't opened now, because there isn't room in memory for its index. It stays a segment
    /// that can't be read, with this as the reason, until a later try.
    #[must_use]
    pub fn wait_for_memory(self, needed: u64, free: u64) -> Reopened {
        let error = StorageError::NoMemory {
            path: self.path.clone(),
            needed,
            free,
        };
        Reopened {
            tried: self,
            result: Err(error),
        }
    }
}

impl Reopened {
    /// How many series the segment that was opened has, if it was.
    #[must_use]
    pub fn series(&self) -> Option<usize> {
        self.result
            .as_ref()
            .ok()
            .map(|segment| segment.series().len())
    }
}

/// What opening a segment that couldn't be read found, for [`SegmentStore::put_reopened`].
#[derive(Debug)]
pub struct Reopened {
    tried: UnusableTry,
    result: Result<Segment, StorageError>,
}

/// Returns the number in the name of a segment's file, or `None` if it isn't from a store. A segment always has
/// a higher number than all that were started before it, whatever their points are.
#[must_use]
pub fn segment_number(segment: &Segment) -> Option<u64> {
    let name = segment.path().file_name()?.to_str()?;
    parse_segment_name(name)
}

/// A live segment that can't be read.
#[derive(Debug)]
pub struct UnusableSegment {
    /// Its number in the manifest.
    pub number: u64,
    /// Where its file is, or was.
    pub path: PathBuf,
    /// Why it can't be read.
    pub error: StorageError,
    /// What the copy of its index says it has, if that can be read. Only its index can be used, not its points.
    pub index: Option<Arc<Segment>>,
    /// When its points are, also without that copy if the file `TIMES` says so.
    pub times: Option<SegmentTimes>,
    /// Whether its file was deleted on purpose, or will be once nothing uses it anymore. See [`SegmentStore::release`].
    pub is_released: bool,
}

impl UnusableSegment {
    /// Finds out what is known about a segment that can't be read because of `error`. `stored` has times that are up to
    /// date.
    fn find(
        number: u64,
        path: PathBuf,
        error: StorageError,
        stored: Option<&Times>,
        share: impl ShareKeys,
    ) -> Self {
        let index = Segment::open_index_copy(path.clone(), share).ok();
        let index = index.map(Arc::new);
        let times = match &index {
            Some(index) => SegmentTimes::of(index),
            None => stored.and_then(|stored| stored.segments.get(&number).copied()),
        };
        Self {
            number,
            path,
            error,
            index,
            times,
            is_released: false,
        }
    }
}

/// A live segment with what is known about it, see [`SegmentStore::listed`].
#[derive(Clone, Debug)]
pub enum ListedSegment {
    /// It can be read.
    Readable(Arc<Segment>),
    /// It can't, but the copy of its index says what it has.
    Indexed(Arc<Segment>),
    /// Nothing says which series it has.
    Unlisted {
        /// Its number in the manifest.
        number: u64,
        /// When its points are, if that is known.
        times: Option<SegmentTimes>,
    },
}

impl ListedSegment {
    /// Returns the segment or the copy of its index, for what they say about its points.
    #[must_use]
    pub const fn index(&self) -> Option<&Arc<Segment>> {
        match self {
            Self::Readable(segment) | Self::Indexed(segment) => Some(segment),
            Self::Unlisted { .. } => None,
        }
    }

    /// Returns the segment if its points can be read.
    #[must_use]
    pub const fn readable(&self) -> Option<&Arc<Segment>> {
        match self {
            Self::Readable(segment) => Some(segment),
            Self::Indexed(_) | Self::Unlisted { .. } => None,
        }
    }
}

/// A file named like a segment, whether or not it is live.
/// The highest number that a segment can have. At a million segments a second, a database would take 36 000 years to
/// get there. A file with a higher number can only be from somewhere else, and so can a file such as `TIMES` or the
/// manifest that has one.
pub const MAX_SEGMENT_NUMBER: u64 = 1 << 60;

/// The highest number that the manifest, `TIMES`, or a log may ask new segments to start at. Anything higher is
/// damaged, so whatever such a file says, a store can always give half of all numbers.
pub const MAX_START_NUMBER: u64 = MAX_SEGMENT_NUMBER / 2;

/// How far above the numbering a segment file that isn't live may be, and still raise it. Segments that were written
/// but never became live, such as after a crash, are just above it: a merge writes a few at once, not a million.
const NEAR_NUMBERS: u64 = 1_000_000;

struct ListedFile {
    path: PathBuf,
    number: u64,
    temporary: bool,
    /// Whether it is the copy of a segment's index.
    is_copy: bool,
}

/// Lists segment files by name. Other files are left alone.
fn list_segment_files(directory: &Path) -> Result<Vec<ListedFile>, StorageError> {
    let read_error = |error| StorageError::io(directory, error);
    let mut files = Vec::new();
    for entry in fs::read_dir(directory).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let complete = name.strip_suffix(TEMPORARY_SUFFIX);
        let name = complete.unwrap_or(name);
        let copy = Path::new(name).with_extension(SEGMENT_SUFFIX.trim_start_matches('.'));
        let is_copy = Path::new(name).extension() == Some(index_copy::EXTENSION.as_ref());
        let copy = copy
            .to_str()
            .filter(|_| is_copy)
            .and_then(parse_segment_name);
        let number = parse_segment_name(name);
        if let Some(number) = number.or(copy) {
            files.push(ListedFile {
                path: entry.path(),
                number,
                temporary: complete.is_some(),
                is_copy: copy.is_some(),
            });
        }
    }
    Ok(files)
}

/// Returns the files of the live segments, oldest first, without creating or opening anything.
pub fn live_paths(directory: &Path) -> Result<Vec<PathBuf>, StorageError> {
    let numbers = live_segment_numbers(directory)?;
    let paths = numbers
        .iter()
        .map(|&number| segment_path(directory, number));
    Ok(paths.collect())
}

/// Returns the numbers of the live segments in a directory, also of those that can't be read, oldest first, without
/// creating or opening anything.
///
/// # Errors
///
/// Returns an error if the manifest is damaged, or is missing although there are segments.
pub fn live_segment_numbers(directory: &Path) -> Result<Vec<u64>, StorageError> {
    if !directory
        .try_exists()
        .map_err(|error| StorageError::io(directory, error))?
    {
        return Ok(Vec::new());
    }
    match Manifest::load(directory)? {
        Some(manifest) => Ok(manifest.segments),
        None if list_segment_files(directory)?
            .iter()
            .any(|file| !file.temporary) =>
        {
            Err(StorageError::MissingManifest(directory.to_owned()))
        }
        None => Ok(Vec::new()),
    }
}

pub fn open_live(path: PathBuf, share: impl ShareKeys) -> Result<Arc<Segment>, StorageError> {
    let opened = Segment::open_sharing(path.clone(), share);
    missing_if_not_found(path, opened).map(Arc::new)
}

/// Says that a segment is missing if its file wasn't found.
fn missing_if_not_found(
    path: PathBuf,
    opened: Result<Segment, StorageError>,
) -> Result<Segment, StorageError> {
    match opened {
        Err(StorageError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            Err(StorageError::MissingSegment(path))
        }
        opened => opened,
    }
}

fn segment_path(directory: &Path, number: u64) -> PathBuf {
    directory.join(segment_name(number))
}

pub fn segment_name(number: u64) -> String {
    format!("{number:0NUMBER_DIGITS$}{SEGMENT_SUFFIX}")
}

/// Parses exactly what [`segment_name`] returns, so that one number never has two names.
pub fn parse_segment_name(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(SEGMENT_SUFFIX)?;
    if digits.len() != NUMBER_DIGITS || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}
