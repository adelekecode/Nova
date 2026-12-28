//! Giving up live segments that can't be read, which only a person can decide.
//!
//! A store waits for such a segment, since it may come back. These functions are for a stopped database, in this order:
//! [`find_unusable_segments`], [`keep_lost_files`], and [`remove_lost_segments`]. Each step is durable before the next one
//! begins, and after each of them everything can be done again from the start.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_types::Keep;

use crate::{
    Segment, SegmentStore, SegmentTimes, StorageError, UnusableSegment, files, index_copy,
    manifest::Manifest, store, times::Times,
};

/// What the names of kept files end with, before a number.
const KEPT: &str = "lost";

/// A live segment that can't be opened.
#[derive(Debug)]
pub struct FoundUnusable {
    /// The segment, with what is known about its points.
    pub segment: UnusableSegment,
    /// Whether waiting for it is of no use: its file is missing, or both the file and the copy of its index are damaged.
    /// Missing rights, an error of the disk, or a format of a newer version say nothing about the points.
    pub is_lost: bool,
}

/// Returns the live segments of a directory that can't be opened, oldest first, without changing anything.
///
/// # Errors
///
/// Returns an error if the manifest is damaged, or is missing although there are segments.
pub fn find_unusable_segments(directory: &Path) -> Result<Vec<FoundUnusable>, StorageError> {
    let paths = store::live_paths(directory)?;
    let generation = Manifest::load(directory)?.map(|manifest| manifest.generation);
    // An earlier build may have changed the manifest since.
    let times = Times::read(directory).filter(|times| Some(times.generation) == generation);
    let mut found = Vec::new();
    for path in paths {
        let Err(error) = store::open_live(path.clone(), Keep(Arc::new)) else {
            continue;
        };
        let name = path.file_name().and_then(|name| name.to_str());
        let Some(number) = name.and_then(store::parse_segment_name) else {
            continue;
        };
        let index = Segment::open_index_copy(path.clone(), Keep(Arc::new));
        let is_lost = is_lost_with(&error, index.as_ref().err());
        let index = index.ok().map(Arc::new);
        let times = match &index {
            Some(index) => SegmentTimes::of(index),
            None => times
                .as_ref()
                .and_then(|times| times.segments.get(&number).copied()),
        };
        found.push(FoundUnusable {
            segment: UnusableSegment {
                number,
                path,
                error,
                index,
                times,
                is_released: false,
            },
            is_lost,
        });
    }
    Ok(found)
}

/// Returns whether waiting for a segment that a store can't read is of no use, as [`FoundUnusable::is_lost`] says.
#[must_use]
pub fn is_lost(segment: &UnusableSegment) -> bool {
    if segment.index.is_some() {
        return is_lost_with(&segment.error, None);
    }
    let index = Segment::open_index_copy(segment.path.clone(), Keep(Arc::new));
    is_lost_with(&segment.error, index.err().as_ref())
}

/// Returns whether a segment that fails with `error` is lost, with the error of the copy of its index if that can't be
/// read either.
fn is_lost_with(error: &StorageError, index: Option<&StorageError>) -> bool {
    match (error, index) {
        (StorageError::MissingSegment(_), _) => true,
        // With the copy of its index, blocks of a damaged segment can still be read.
        (StorageError::Damaged { .. }, Some(error)) => is_gone(error),
        _ => false,
    }
}

/// Returns whether a file is missing or damaged, and not only out of reach.
fn is_gone(error: &StorageError) -> bool {
    match error {
        StorageError::Damaged { .. } => true,
        StorageError::Io { source, .. } => source.kind() == ErrorKind::NotFound,
        _ => false,
    }
}

/// Durably gives what is left of a segment names that nothing reads or deletes, which end with `.lost-1` or the next
/// number that isn't in use, and returns them. These are its file and the copy of its index.
///
/// # Errors
///
/// Returns an error if a file can't get another name. All files are then still where they were.
pub fn keep_lost_files(segment: &UnusableSegment) -> Result<Vec<PathBuf>, StorageError> {
    let mut kept = Vec::new();
    for path in [segment.path.clone(), index_copy::copy_path(&segment.path)] {
        let exists = path
            .try_exists()
            .map_err(|error| StorageError::io(&path, error))?;
        if exists {
            kept.push(files::keep_as(&path, KEPT)?);
        }
    }
    Ok(kept)
}

/// Takes segments that can't be read out of the store in a directory, all in one step. What is left of them is deleted
/// under its usual names, so [`keep_lost_files`] has to come first.
///
/// # Errors
///
/// Returns [`StorageError::InvalidInput`] if one of the numbers isn't that of such a segment, and another error if a
/// file can't be read or written. Nothing has changed then, unless only the last step of writing the manifest failed.
pub fn remove_lost_segments(directory: &Path, numbers: &[u64]) -> Result<(), StorageError> {
    let mut store = SegmentStore::open(directory)?;
    let (mut indexed, mut unlisted) = (Vec::new(), Vec::new());
    for number in numbers {
        let mut unusable = store.unusable().iter();
        let segment = unusable.find(|segment| segment.number == *number).ok_or(
            StorageError::InvalidInput("the segment can be read, or isn't live"),
        )?;
        match &segment.index {
            Some(index) => indexed.push(Arc::clone(index)),
            None => unlisted.push(*number),
        }
    }
    store.remove_with_unlisted(&indexed, &unlisted)
}
