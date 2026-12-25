//! Accepting that points are lost, which only a person can decide.
//!
//! Nova waits for a segment that can't be read, and answers say that its points may be missing. The notes of a database
//! that was restored without some segments say the same. Accepting a loss ends both.

use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
};

use nova_storage::{
    Covered, Gap, StorageError, UnusableSegment, find_unusable_segments, keep_lost_files,
    live_segment_numbers, load_gaps, remove_lost_segments, repeats_blocks, store_gaps,
};

use crate::{EngineError, backup::left_out_notes, required, segments::lock_existing, system_time};

/// Points that a closed database lacks. The database stays locked while this exists.
#[derive(Debug)]
pub struct Losses {
    data_directory: PathBuf,
    segments_directory: PathBuf,
    segments: BTreeMap<u64, Loss>,
    /// The live segments that can be read, in ascending order. Accepting a loss of one of them ends only the notes that
    /// say what it is, since the segment stays.
    readable: Vec<u64>,
    _lock: File,
}

/// The points that a database lacks of one segment.
#[derive(Debug, Default)]
pub struct Loss {
    /// The segment, if the database has it and waits for it.
    pub waiting: Option<WaitingSegment>,
    /// The notes about points that no segment here has, such as those that the backup or copy it came from lacked.
    pub notes: Vec<Gap>,
}

/// A segment that can't be opened.
#[derive(Debug)]
pub struct WaitingSegment {
    pub segment: UnusableSegment,
    /// Whether its file is missing or damaged. It must not be given up for any other reason, such as missing rights,
    /// since its points may be intact.
    pub is_lost: bool,
    /// What it had, as far as that is known: one note for each series, or one for all of it.
    pub points: Vec<Gap>,
}

impl Loss {
    /// Returns whether waiting is of no use, so that the loss can be accepted.
    #[must_use]
    pub fn can_be_accepted(&self) -> bool {
        self.waiting.as_ref().is_none_or(|waiting| waiting.is_lost)
    }

    /// Returns what is lost, as far as that is known.
    pub fn points(&self) -> impl Iterator<Item = &Gap> {
        let waiting = self.waiting.iter().flat_map(|waiting| &waiting.points);
        waiting.chain(&self.notes)
    }
}

/// Finds out which points a closed database lacks because of whole segments, without changing anything.
///
/// # Errors
///
/// Returns an error if there is no database, it is in use, or its manifest or notes are damaged or missing.
pub fn find_losses(data_directory: impl AsRef<Path>) -> Result<Losses, EngineError> {
    let data_directory = data_directory.as_ref();
    let (segments_directory, lock) = lock_existing(data_directory)?;
    required::check(data_directory)?;
    let mut losses: BTreeMap<u64, Loss> = BTreeMap::new();
    let now = system_time();
    let mut readable = live_segment_numbers(&segments_directory)?;
    for found in find_unusable_segments(&segments_directory)? {
        readable.retain(|&number| number != found.segment.number);
        let loss = losses.entry(found.segment.number).or_default();
        loss.waiting = Some(WaitingSegment {
            points: left_out_notes(&found.segment, now),
            segment: found.segment,
            is_lost: found.is_lost,
        });
    }
    let (_, notes) = load_gaps(data_directory)?;
    // Those of blocks are about segments that can be read otherwise, which a repair writes again. So are notes without a
    // block that only repeat them, which a repair that was cut short left: until one is done, the notes of the blocks
    // count instead.
    readable.sort_unstable();
    let blocks = Covered::by(notes.iter().filter(|note| note.block.is_some()));
    let is_lost = |note: &Gap| note.block.is_none() && !repeats_blocks(note, &blocks, &readable);
    for note in notes.into_iter().filter(is_lost) {
        losses.entry(note.segment).or_default().notes.push(note);
    }
    Ok(Losses {
        data_directory: data_directory.to_owned(),
        segments_directory,
        segments: losses,
        readable,
        _lock: lock,
    })
}

impl Losses {
    /// Returns what is lost by the numbers of the segments.
    #[must_use]
    pub const fn all(&self) -> &BTreeMap<u64, Loss> {
        &self.segments
    }

    /// Gives up the points of some segments for good, so that answers no longer say that they lack something. Returns
    /// the names under which what is left of the segments was kept.
    ///
    /// First the files get these names, then the manifest forgets all of the segments at once, and then the notes end.
    /// If this is interrupted or fails, everything that wasn't forgotten yet is still waited for or has its notes, and
    /// it can be repeated.
    ///
    /// # Errors
    ///
    /// Returns an error without changing anything if a number has no loss that can be accepted, or another error if a
    /// file can't be read or written.
    pub fn accept(&self, numbers: &[u64]) -> Result<Vec<PathBuf>, EngineError> {
        let numbers: HashSet<_> = numbers.iter().copied().collect();
        let can_be_accepted = |number| self.segments.get(number).is_some_and(Loss::can_be_accepted);
        if !numbers.iter().all(can_be_accepted) {
            let error = StorageError::InvalidInput("not all of these segments are lost");
            return Err(error.into());
        }
        let kept = self.keep_files(&numbers)?;
        self.remove_segments(&numbers)?;
        self.end_notes(&numbers)?;
        Ok(kept)
    }

    fn waiting<'a>(&'a self, numbers: &HashSet<u64>) -> impl Iterator<Item = &'a WaitingSegment> {
        let losses = self.segments.iter();
        losses
            .filter(|(number, _)| numbers.contains(number))
            .filter_map(|(_, loss)| loss.waiting.as_ref())
    }

    fn keep_files(&self, numbers: &HashSet<u64>) -> Result<Vec<PathBuf>, EngineError> {
        let mut kept = Vec::new();
        for waiting in self.waiting(numbers) {
            kept.extend(keep_lost_files(&waiting.segment)?);
        }
        Ok(kept)
    }

    fn remove_segments(&self, numbers: &HashSet<u64>) -> Result<(), EngineError> {
        let numbers: Vec<_> = self
            .waiting(numbers)
            .map(|waiting| waiting.segment.number)
            .collect();
        if !numbers.is_empty() {
            remove_lost_segments(&self.segments_directory, &numbers)?;
        }
        Ok(())
    }

    /// Also ends notes of blocks of these segments, if they are gone. The next start would do that too. Of a segment
    /// that can be read and stays, only the notes that say what is lost of it end, such as one that joins those of
    /// several segments that didn't fit into the file and has the highest number of theirs.
    fn end_notes(&self, numbers: &HashSet<u64>) -> Result<(), EngineError> {
        let (generation, mut notes) = load_gaps(&self.data_directory)?;
        let before = notes.len();
        let ends = |note: &Gap| {
            if !numbers.contains(&note.segment) {
                return false;
            }
            if self.readable.binary_search(&note.segment).is_err() {
                return true;
            }
            let loss = self.segments.get(&note.segment);
            loss.is_some_and(|loss| loss.notes.contains(note))
        };
        notes.retain(|note| !ends(note));
        if notes.len() < before {
            store_gaps(&self.data_directory, generation.saturating_add(1), &notes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
