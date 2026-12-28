//! Offline inspection and repair of the live segments.
//!
//! A repair only leaves out whole blocks, and only finds them through the index, which has a checksum of
//! its own. If the index is wrong about the points of an intact block, it keeps them and describes them
//! again. It never searches damaged bytes for something that looks intact, because clients choose many of
//! the bytes in a segment. If the index can't be read, the segment can't be repaired.

use std::{
    collections::BTreeMap,
    fmt, io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use nova_types::{Keep, Point, SeriesKey};

use crate::{
    BlockFault, BlockStats, Covered, DamagedBlock, Gap, GapFault, OpenFiles, RequiredFiles,
    Segment, SegmentBlock, SegmentStore, StorageError, damaged, files, load_gaps, repeats_blocks,
    segment::Columns,
    segment_copy::{PAUSES, UNREAD_SEGMENTS},
    store, store_gaps, verify_segment,
};

/// Most points in [`EarlierValues::first`].
const MAX_LISTED_VALUES: usize = 10;

/// Points that were deleted, but may still be in some segments.
///
/// A repaired segment gets a new number, which says that all earlier deletions were carried out on it. So they
/// have to be, or the points would be visible again.
#[derive(Clone, Copy)]
pub struct DeletedPoints<'a> {
    /// The lowest number for a new segment. See [`SegmentStore::skip_segments_before`].
    pub next_segment: u64,
    /// Returns what is deleted from one series of one segment, in order and without overlaps.
    pub ranges: &'a dyn Fn(&Segment, &SeriesKey) -> Vec<RangeInclusive<i64>>,
}

impl DeletedPoints<'_> {
    /// For a store without any.
    pub const NONE: Self = Self {
        next_segment: 0,
        ranges: &|_, _| Vec::new(),
    };
}

impl fmt::Debug for DeletedPoints<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeletedPoints")
            .field("next_segment", &self.next_segment)
            .finish_non_exhaustive()
    }
}

/// One entry of the list of live segments.
#[derive(Debug)]
pub struct LiveSegment {
    /// The segment file.
    pub path: PathBuf,
    /// The open segment, or why it can't be opened.
    pub segment: Result<Arc<Segment>, StorageError>,
}

/// A live segment whose blocks were all read.
#[derive(Debug)]
pub struct CheckedSegment {
    /// The segment file.
    pub path: PathBuf,
    /// What was found, or why the segment can't be repaired.
    pub result: Result<SegmentCheck, StorageError>,
}

/// What a check found in a segment.
#[derive(Debug, Default)]
pub struct SegmentCheck {
    /// Number of blocks, intact or not.
    pub blocks: u64,
    /// Points in the intact blocks, including the misdescribed ones.
    pub points: u64,
    /// The blocks whose points are intact although the index is wrong about them, in file order.
    pub misdescribed: Vec<MisdescribedBlock>,
    /// The damaged blocks, in file order.
    pub lost: Vec<LostBlock>,
    /// Whether the index in the file is damaged, so that its copy was read. A repair writes the segment again, so
    /// that it doesn't depend on the copy alone.
    pub index_from_copy: bool,
}

impl SegmentCheck {
    /// Returns whether there is anything to repair.
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.index_from_copy || !(self.misdescribed.is_empty() && self.lost.is_empty())
    }
}

/// An intact block that the index describes wrongly. That can be the number of its points or markers, the
/// smallest, largest, or last value, or the sum.
///
/// Merges treat it as damaged, and so do reads, except if only the sum is wrong. A repair keeps its points and
/// calculates the rest again.
#[derive(Debug)]
pub struct MisdescribedBlock {
    /// Where the block is, and what a read says is wrong with it.
    pub damage: DamagedBlock,
    /// The number of points it really has.
    pub points: u64,
    /// The first and the last timestamp.
    pub span: (i64, i64),
}

/// A damaged block, and what a repair that leaves it out changes.
#[derive(Debug)]
pub struct LostBlock {
    /// Where the block is, and what is wrong with it.
    pub damage: DamagedBlock,
    /// What the block held, from the intact index.
    pub stats: BlockStats,
    /// The first timestamp of the series that has not expired.
    pub keep_from: i64,
    /// Whether every point of the block was deleted before.
    pub is_deleted: bool,
    /// Whether some of its points may have been deleted before.
    pub has_deleted: bool,
    /// Values that the block may have replaced.
    pub earlier: EarlierValues,
}

impl LostBlock {
    /// Returns the first and the last timestamp that are lost, or `None` if all points had expired or
    /// were deleted.
    #[must_use]
    pub fn span(&self) -> Option<(i64, i64)> {
        let start = self.stats.start.max(self.keep_from);
        (!self.is_deleted && start <= self.stats.end).then_some((start, self.stats.end))
    }
}

/// Points in older segments, in the time of a damaged block and of the same series, that nothing newer
/// replaces.
///
/// Reads return all of them once the block is left out. Which of them the block had replaced is unknown,
/// since its timestamps can't be read.
#[derive(Debug, Default)]
pub struct EarlierValues {
    /// Number of points.
    pub points: u64,
    /// The first few of them.
    pub first: Vec<Point>,
    /// The timestamp of the last one.
    pub last: Option<i64>,
}

/// Where a repair notes the points that it leaves out, so that answers go on saying that they are missing.
#[derive(Clone, Copy, Debug)]
pub struct LossNotes<'a> {
    /// The directory of the database, which has `GAPS`.
    pub directory: &'a Path,
    /// When a block without a note was found lost, in Unix milliseconds.
    pub noticed_ms: i64,
    /// Returns notes that fit into `GAPS` and say at least what the given ones say, without joining those of the given
    /// segment with others.
    pub fit: fn(Vec<Gap>, u64) -> Vec<Gap>,
}

/// A segment that another one has replaced.
#[derive(Debug)]
pub struct RepairedSegment {
    /// Where the segment was.
    pub path: PathBuf,
    /// Where its file was kept.
    pub backup: PathBuf,
    /// The segment in its place, or `None` if no block was intact.
    pub replacement: Option<PathBuf>,
}

/// Opens every live segment of the store in a directory, oldest first. Nothing is created or changed.
///
/// # Errors
///
/// Returns an error if the manifest is damaged, or is missing although there are segments. A segment
/// that can't be opened is part of the result.
pub fn live_segments(directory: &Path) -> Result<Vec<LiveSegment>, StorageError> {
    let paths = store::live_paths(directory)?.into_iter();
    Ok(paths
        .map(|path| LiveSegment {
            segment: store::open_live(path.clone(), Keep(Arc::new)),
            path,
        })
        .collect())
}

/// Reads every live segment of the store in a directory, oldest first, and finds out what a repair would
/// leave out. Nothing is created or changed.
///
/// `keep_from` returns the first timestamp of a series that has not expired, and `deleted` says what else isn't
/// visible.
///
/// # Errors
///
/// Returns the same errors as [`live_segments`]. A segment that can't be repaired is part of the result.
pub fn check_segments(
    directory: &Path,
    keep_from: impl Fn(&SeriesKey) -> i64,
    deleted: DeletedPoints,
) -> Result<Vec<CheckedSegment>, StorageError> {
    check_segments_with(directory, keep_from, deleted, |_| ())
}

/// Does what [`check_segments`] does. A block that the disk can't read is read again after pauses, as a copy for a
/// backup does, and only one that it never reads is lost. Before that, `reading_again` gets the path of its segment,
/// once for each segment, so that whoever waits can be told why it takes longer.
///
/// # Errors
///
/// Returns the same errors as [`check_segments`].
pub fn check_segments_with(
    directory: &Path,
    keep_from: impl Fn(&SeriesKey) -> i64,
    deleted: DeletedPoints,
    mut reading_again: impl FnMut(&Path),
) -> Result<Vec<CheckedSegment>, StorageError> {
    let live = live_segments(directory)?;
    let opened: Vec<_> = live
        .iter()
        .map(|live| live.segment.as_ref().ok().cloned())
        .collect();
    let mut files = OpenFiles::default();
    let mut unread_segments = 0;
    let check = |(position, live): (usize, LiveSegment)| {
        let result = match &opened[position] {
            Some(segment) => {
                let older: Vec<_> = opened[..position].iter().flatten().collect();
                let newer: Vec<_> = opened[position + 1..].iter().flatten().collect();
                let mut again = ReadAgain {
                    pauses: if unread_segments >= UNREAD_SEGMENTS {
                        damaged::AT_START
                    } else {
                        PAUSES
                    },
                    is_told: false,
                    has_unread: false,
                    told: &mut reading_again,
                };
                let checked = check_segment(
                    segment, &older, &newer, &keep_from, deleted, &mut files, &mut again,
                );
                unread_segments += u32::from(again.has_unread);
                checked
            }
            None => live.segment.map(|_| SegmentCheck::default()),
        };
        CheckedSegment {
            path: live.path,
            result,
        }
    };
    Ok(live.into_iter().enumerate().map(check).collect())
}

/// How a check reads again a block of a segment that the disk can't read.
struct ReadAgain<'t, T> {
    /// The pauses before each read again. Once a block never read, the others are read again only once, at once.
    pauses: &'static [Duration],
    /// Whether `told` was called.
    is_told: bool,
    /// Whether a block never read.
    has_unread: bool,
    told: &'t mut T,
}

fn check_segment<'a, T: FnMut(&Path)>(
    segment: &'a Segment,
    older: &[&'a Arc<Segment>],
    newer: &[&'a Arc<Segment>],
    keep_from: impl Fn(&SeriesKey) -> i64,
    deleted: DeletedPoints,
    files: &mut OpenFiles<'a>,
    again: &mut ReadAgain<'_, T>,
) -> Result<SegmentCheck, StorageError> {
    let mut check = SegmentCheck {
        index_from_copy: segment.uses_index_copy(),
        ..SegmentCheck::default()
    };
    for series in segment.series() {
        for block in series.blocks(i64::MIN, i64::MAX) {
            check.blocks += 1;
            let stats = block.stats();
            let damage = match read_intact_again(&block, files, again) {
                Ok(((timestamps, _), damage)) => {
                    let points = timestamps.len() as u64;
                    check.points += points;
                    check
                        .misdescribed
                        .extend(damage.map(|damage| MisdescribedBlock {
                            damage,
                            points,
                            span: (stats.start, stats.end),
                        }));
                    continue;
                }
                Err(error) => lost_with(&block, error)?,
            };
            let deleted_ranges = (deleted.ranges)(segment, series.key());
            let mut lost = LostBlock {
                damage,
                stats,
                keep_from: keep_from(series.key()),
                is_deleted: covers(&deleted_ranges, &stats),
                has_deleted: deleted_ranges
                    .iter()
                    .any(|range| *range.start() <= stats.end && *range.end() >= stats.start),
                earlier: EarlierValues::default(),
            };
            if let Some(span) = lost.span() {
                lost.earlier = earlier_values(older, newer, series.key(), span, deleted, files)?;
            }
            check.lost.push(lost);
        }
    }
    Ok(check)
}

/// Reads a block that a repair keeps, and returns what is wrong with its description, if anything is.
fn read_intact<'a>(
    block: &SegmentBlock<'a>,
    files: &mut OpenFiles<'a>,
) -> Result<(Columns, Option<DamagedBlock>), StorageError> {
    match block.check_columns(files) {
        Ok(columns) => Ok((columns, None)),
        Err(error) if error.needs_newer_version() => Err(error),
        Err(StorageError::DamagedBlock(damage)) => match block.recover_columns(files)? {
            Some(columns) => Ok((columns, Some(damage))),
            None => Err(damage.into()),
        },
        Err(error) => Err(error),
    }
}

/// Reads a block as [`read_intact`] does, and again after each pause while the disk can't read it.
fn read_intact_again<'a, T: FnMut(&Path)>(
    block: &SegmentBlock<'a>,
    files: &mut OpenFiles<'a>,
    again: &mut ReadAgain<'_, T>,
) -> Result<(Columns, Option<DamagedBlock>), StorageError> {
    let mut read = read_intact(block, files);
    for pause in again.pauses {
        if !matches!(&read, Err(StorageError::Io { source, .. }) if is_unreadable(source)) {
            return read;
        }
        let path = block.segment().path();
        if !again.is_told {
            again.is_told = true;
            (again.told)(path);
        }
        thread::sleep(*pause);
        damaged::forget_cache(files.get(block.segment())?, Some(&block.file_range()));
        read = read_intact(block, files);
    }
    if matches!(&read, Err(StorageError::Io { source, .. }) if is_unreadable(source)) {
        again.has_unread = true;
        again.pauses = damaged::AT_START;
    }
    read
}

/// Returns what is wrong with a block that can't be read, or the error if its points may not be lost.
fn lost_with(block: &SegmentBlock<'_>, error: StorageError) -> Result<DamagedBlock, StorageError> {
    match error {
        // The checksum matches, so a newer version wrote it. It is not for this one to drop.
        error if error.needs_newer_version() => Err(error),
        StorageError::DamagedBlock(damage) => Ok(damage),
        StorageError::Io { source, .. } if is_unreadable(&source) => {
            Ok(block.damaged(BlockFault::Unreadable))
        }
        error => Err(error),
    }
}

/// Returns whether the disk can't read what is asked for. That is how many of them, and filesystems with
/// checksums, report damage. Other errors, such as too many open files, say nothing about the data.
pub fn is_unreadable(error: &io::Error) -> bool {
    // `EIO`, and `ERROR_CRC` on Windows. The standard library has no name for them.
    error.raw_os_error() == Some(if cfg!(windows) { 23 } else { 5 })
}

/// Finds the points in older segments that nothing newer replaces, from `start` to `end` inclusive.
fn earlier_values<'a>(
    older: &[&'a Arc<Segment>],
    newer: &[&'a Arc<Segment>],
    key: &SeriesKey,
    (start, end): (i64, i64),
    deleted: DeletedPoints,
    files: &mut OpenFiles<'a>,
) -> Result<EarlierValues, StorageError> {
    let mut earlier = EarlierValues::default();
    let mut next = Some(start);
    while let Some(start) = next {
        let blocks: Vec<_> = older
            .iter()
            .filter_map(|segment| {
                let block = segment.get(key)?.blocks(start, end).next()?;
                Some((segment, block))
            })
            .collect();
        // Going on only to where the first of these blocks ends keeps at most one of each segment in
        // memory.
        let Some(end_of_first) = blocks.iter().map(|(_, block)| block.stats().end).min() else {
            break;
        };
        let window_end = end_of_first.min(end);
        let mut values = BTreeMap::new();
        for (segment, block) in blocks {
            let points = read_if_intact(&block, files)?;
            let deleted = (deleted.ranges)(segment, key);
            values.extend(points.filter(|(time, _)| {
                (start..=window_end).contains(time) && !is_in(&deleted, *time)
            }));
        }
        for series in newer.iter().filter_map(|segment| segment.get(key)) {
            for block in series.blocks(start, window_end) {
                for (timestamp, _) in read_if_intact(&block, files)? {
                    values.remove(&timestamp);
                }
            }
        }

        earlier.points += values.len() as u64;
        earlier.last = values.keys().next_back().copied().or(earlier.last);
        let room = MAX_LISTED_VALUES - earlier.first.len();
        let points = values.into_iter().take(room);
        let points = points.map(|(timestamp, value)| Point::new(timestamp, value));
        earlier.first.extend(points);
        next = window_end.checked_add(1).filter(|&next| next <= end);
    }
    Ok(earlier)
}

/// Returns whether ranges that are in order include all of a block.
fn covers(ranges: &[RangeInclusive<i64>], stats: &BlockStats) -> bool {
    let mut ranges = ranges.iter();
    ranges.any(|range| range.contains(&stats.start) && range.contains(&stats.end))
}

fn is_in(ranges: &[RangeInclusive<i64>], timestamp: i64) -> bool {
    let next = ranges.partition_point(|range| *range.end() < timestamp);
    ranges
        .get(next)
        .is_some_and(|range| range.contains(&timestamp))
}

/// Returns no points if the block is damaged, since it is going to be left out as well.
fn read_if_intact<'a>(
    block: &SegmentBlock<'a>,
    files: &mut OpenFiles<'a>,
) -> Result<impl Iterator<Item = (i64, f64)> + use<>, StorageError> {
    let ((timestamps, values), _) = match read_intact(block, files) {
        Err(StorageError::DamagedBlock(_)) => Default::default(),
        Err(StorageError::Io { source, .. }) if is_unreadable(&source) => Default::default(),
        columns => columns?,
    };
    Ok(timestamps.into_iter().zip(values))
}

/// Puts a new segment without the damaged blocks in the place of each segment that has any, or that has
/// blocks which the index describes wrongly. Originals are kept under another name, so each repaired
/// segment needs as much free space again.
///
/// `checked` is the result of [`check_segments`] for the same directory and `deleted`, which nothing may
/// have used since then. The order of the segments doesn't change, as it decides which value of a timestamp is used.
///
/// Each segment is replaced in one step, after the new one was read as a check. `on_repaired` is called after
/// each of them. If this is interrupted or fails, every segment is either as it was or repaired, and the
/// repair can be repeated.
///
/// # Errors
///
/// Returns an error without changing anything if a segment can't be repaired, or another error if a file
/// can't be read or written.
pub fn repair_segments(
    directory: &Path,
    checked: Vec<CheckedSegment>,
    deleted: DeletedPoints,
    notes: LossNotes,
    mut on_repaired: impl FnMut(RepairedSegment),
) -> Result<(), StorageError> {
    let mut damaged = Vec::new();
    for CheckedSegment { path, result } in checked {
        let check = result?;
        if check.is_damaged() {
            damaged.push((path, check.lost));
        }
    }
    // Opening a store creates it if there is none.
    if damaged.is_empty() {
        return Ok(());
    }

    let mut store = SegmentStore::open(directory)?;
    store.skip_segments_before(deleted.next_segment);
    let (mut generation, mut stored) = load_gaps(notes.directory)?;
    for (path, lost) in damaged {
        let mut live = store.segments().iter();
        let segment = live.find(|segment| segment.path() == path).cloned();
        let segment = segment.ok_or(StorageError::InvalidInput("the segment is not live"))?;
        let number = store::segment_number(&segment)
            .ok_or(StorageError::InvalidInput("a live segment has no number"))?;
        let (replacement, _) = write_without(&mut store, &segment, &lost, deleted)?;
        // The original has to have its second name before it stops being live, or the next start would
        // delete it.
        let backup = files::keep_original(&path)?;
        // The notes of what is left out go before the manifest. While it still has the segment, the engine counts the
        // notes of its blocks and forgets these at its start, since this writes them again. So a stop in between
        // neither loses the loss nor counts it twice.
        let carried = carry_notes(number, &lost, &stored, notes.noticed_ms);
        let earlier = stored.len();
        // What a repair that was cut short noted goes, also of other segments that are still in use: notes of their
        // blocks say the same, and a repair notes it again. So does what this notes again of this segment. Notes that
        // say more, such as those that join others, stay, also if they have the number of this segment.
        let mut readable = store.numbers();
        readable.sort_unstable();
        let blocks = Covered::by(stored.iter().filter(|note| note.block.is_some()));
        let again = Covered::by(&carried);
        let is_left = |note: &Gap| {
            repeats_blocks(note, &blocks, &readable) || (note.block.is_none() && again.covers(note))
        };
        stored.retain(|note| !is_left(note));
        if !carried.is_empty() || stored.len() < earlier {
            stored.extend(carried);
            stored = (notes.fit)(stored, number);
            generation += 1;
            store_gaps(notes.directory, generation, &stored)?;
        }
        if !stored.is_empty() {
            store.require_next(RequiredFiles::GAPS);
        }
        match &replacement {
            Some(replacement) => store.replace(&[segment], replacement)?,
            None => store.remove(&[segment])?,
        }
        on_repaired(RepairedSegment {
            path,
            backup,
            replacement: replacement.map(|segment| segment.path().to_owned()),
        });
    }
    Ok(())
}

/// Returns notes of what a repair of a segment leaves out, with no block, since the segment that takes its place has
/// none of them. A block whose points had all expired or were deleted needs none. One that had a note keeps its fault and
/// the time it was noticed.
fn carry_notes(number: u64, lost: &[LostBlock], stored: &[Gap], noticed_ms: i64) -> Vec<Gap> {
    let carry = |lost: &LostBlock| {
        let (start, end) = lost.span()?;
        let damage = &lost.damage;
        let noted = stored
            .iter()
            .find(|note| note.segment == number && note.block == Some(damage.bytes.start));
        let fault = match damage.fault {
            BlockFault::Missing => GapFault::Missing,
            BlockFault::Unreadable => GapFault::Unreadable,
            BlockFault::Checksum | BlockFault::Column(_) | BlockFault::Points => GapFault::Damaged,
        };
        Some(Gap {
            segment: number,
            block: None,
            fault: noted.map_or(fault, |note| note.fault),
            series: Some(damage.series.clone()),
            start,
            end,
            points: u64::from(lost.stats.count),
            noticed_ms: noted.map_or(noticed_ms, |note| note.noticed_ms),
            summary: None,
        })
    };
    lost.iter().filter_map(carry).collect()
}

/// What [`migrate_segment`] did with one segment.
#[derive(Debug)]
pub struct MigratedSegment {
    /// The segment that was written again. It is gone once nothing reads it anymore.
    pub path: PathBuf,
    /// The new segment, or `None` if every point of the old one was deleted.
    pub replacement: Option<PathBuf>,
    /// The points in the new segment.
    pub points: u64,
    /// The points that were left out, because they were deleted.
    pub deleted: u64,
}

/// Writes a live segment again, in the format that this build writes, and puts the new one in its place in one step,
/// as a repair does. Deleted points are left out, as always when a segment is written again, and all others stay:
/// the new segment has to have as many points as the old one, less those left out, or nothing is changed. If this is
/// interrupted, the segment is either the old one or the new one.
///
/// # Errors
///
/// Returns an error without changing anything if the segment isn't live or is damaged, or if the points don't add
/// up, or another error if a file can't be read or written.
pub fn migrate_segment(
    directory: &Path,
    path: &Path,
    deleted: DeletedPoints,
) -> Result<MigratedSegment, StorageError> {
    let before = verify_segment(path)?;
    if !before.damage.is_empty() {
        return Err(StorageError::damaged(
            path,
            "the segment has damaged blocks",
        ));
    }
    let mut store = SegmentStore::open(directory)?;
    store.skip_segments_before(deleted.next_segment);
    let mut live = store.segments().iter();
    let segment = live.find(|segment| segment.path() == path).cloned();
    let segment = segment.ok_or(StorageError::InvalidInput("the segment is not live"))?;
    let (replacement, left_out) = write_without(&mut store, &segment, &[], deleted)?;
    let points = replacement.as_ref().map_or(Ok(0), |new| {
        verify_segment(new.path()).map(|report| report.points)
    })?;
    if points + left_out != before.points {
        if let Some(new) = &replacement {
            new.remove_when_unused();
        }
        return Err(StorageError::damaged(
            path,
            "written again, it would have other points than before, so it was left as it was",
        ));
    }
    match &replacement {
        Some(replacement) => store.replace(&[segment], replacement)?,
        None => store.remove(&[segment])?,
    }
    Ok(MigratedSegment {
        path: path.to_owned(),
        replacement: replacement.map(|segment| segment.path().to_owned()),
        points,
        deleted: left_out,
    })
}

/// Writes every block of a segment except the lost ones, which are in file order, to a new one. Deleted points are
/// left out as well. Returns `None` if there are no others, and how many points of intact blocks were deleted.
fn write_without(
    store: &mut SegmentStore,
    segment: &Segment,
    lost: &[LostBlock],
    deleted: DeletedPoints,
) -> Result<(Option<Arc<Segment>>, u64), StorageError> {
    let mut writer = store.create_segment()?;
    let mut files = OpenFiles::default();
    let mut lost = lost.iter().map(|lost| &lost.damage).peekable();
    let (mut points, mut left_out) = (0, 0);
    for series in segment.series() {
        let mut blocks: Vec<_> = series.blocks(i64::MIN, i64::MAX).enumerate().collect();
        let deleted = (deleted.ranges)(segment, series.key());
        blocks.retain(|(position, block)| {
            let is_lost = |damage: &&DamagedBlock| {
                damage.block == *position && damage.series == *series.key()
            };
            if lost.next_if(is_lost).is_some() {
                return false;
            }
            let is_deleted = covers(&deleted, &block.stats());
            if is_deleted {
                left_out += u64::from(block.stats().count);
            }
            !is_deleted
        });
        let mut has_points = false;
        for (_, block) in blocks {
            let ((timestamps, values), _) = read_intact(&block, &mut files)?;
            let columns = timestamps.into_iter().zip(values);
            let mut kept: Vec<_> = columns
                .map(|(timestamp, value)| Point::new(timestamp, value))
                .collect();
            let read = kept.len();
            kept.retain(|point| !is_in(&deleted, point.timestamp));
            left_out += (read - kept.len()) as u64;
            if kept.is_empty() {
                continue;
            }
            if !has_points {
                writer.start_series(series.shared_key())?;
                has_points = true;
            }
            points += kept.len() as u64;
            writer.add_points(kept)?;
        }
        if has_points {
            writer.end_series()?;
        }
    }
    if points == 0 {
        return Ok((None, left_out));
    }
    let written = writer.finish()?;
    expect_intact(written.path(), points)?;
    Ok((Some(Arc::new(written)), left_out))
}

/// Reads a new segment back, before anything relies on it.
fn expect_intact(path: &Path, points: u64) -> Result<(), StorageError> {
    let report = verify_segment(path)?;
    if !report.damage.is_empty() || report.points != points {
        return Err(StorageError::damaged(
            path,
            "the new segment does not hold what was written",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{io, path::Path, sync::Arc};

    use nova_compression::CodecError;
    use nova_types::{MetricName, Point};
    use tempfile::tempdir;

    use super::{expect_intact, lost_with};
    use crate::{BlockFault, SegmentStore, StorageError};

    #[test]
    fn a_new_segment_is_read_back() {
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let mut writer = store.create_segment().unwrap();
        let key = Arc::new(MetricName::new("cpu").unwrap().into());
        writer.add_series(&key, [Point::new(1, 1.0)]).unwrap();
        let segment = writer.finish().unwrap();
        expect_intact(segment.path(), 1).unwrap();
        assert!(expect_intact(segment.path(), 2).is_err());
    }

    #[test]
    fn only_errors_that_the_data_causes_mean_that_a_block_is_lost() {
        let directory = tempdir().unwrap();
        let mut store = SegmentStore::open(directory.path()).unwrap();
        let mut writer = store.create_segment().unwrap();
        let key = Arc::new(MetricName::new("cpu").unwrap().into());
        writer.add_series(&key, [Point::new(1, 1.0)]).unwrap();
        let segment = writer.finish().unwrap();
        let block = segment.get(&key).unwrap().blocks(0, 1).next().unwrap();
        let fault = |error| lost_with(&block, error).map(|damage| damage.fault);

        let io = |source| StorageError::io(Path::new("1.seg"), source);
        let unreadable = io::Error::from_raw_os_error(if cfg!(windows) { 23 } else { 5 });
        assert_eq!(fault(io(unreadable)).unwrap(), BlockFault::Unreadable);
        // No permission, and too many open files.
        for code in [1, 24] {
            let error = fault(io(io::Error::from_raw_os_error(code))).unwrap_err();
            assert_eq!(error.code(), "IO");
        }

        let damaged = |fault| StorageError::from(block.damaged(fault));
        let checksum = BlockFault::Checksum;
        assert_eq!(fault(damaged(checksum)).unwrap(), checksum);
        let newer = damaged(BlockFault::Column(CodecError::UnknownCodec));
        assert!(fault(newer).unwrap_err().needs_newer_version());
    }
}
