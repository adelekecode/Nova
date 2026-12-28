//! Points on disk that can't be read: blocks that may be lost, and the notes that say which are.
//!
//! Nova doesn't change a damaged segment. A read that finds a damaged block reads it once more at once. If that fails
//! too, the block counts as lost, but only in memory, and reads go on without it. The background thread reads it again
//! after one and after ten seconds, and only then writes a note into `GAPS`, which the manifest then requires. Notes
//! are checked again after each start and once a day, and a block that can be read again is back.
//!
//! Other notes are about whole segments that this database never got, because the backup or copy that it came from
//! lacked them. They end once nobody could see the points anymore if they were there.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nova_metrics::Counter;
use nova_storage::{
    BlockFault, BlockPoints, Covered, Gap, GapFault, GapSummary, MAX_GAPS, OpenFiles,
    Segment as DiskSegment, SegmentBlock, SegmentStore, StorageError, damaged, load_gaps,
    repeats_blocks, segment_number, store_gaps,
};
use nova_types::SeriesKey;
use tracing::warn;

use crate::EngineError;

mod end;
mod fit;

pub use fit::{MAX_NARROW, MAX_WIDE, fit, fit_apart};

/// When the background thread reads a block that may be lost again, after it was found and after the last attempt.
pub const CHECKS: [Duration; 2] = if cfg!(test) {
    [Duration::from_millis(10); 2]
} else {
    [Duration::from_secs(1), Duration::from_secs(10)]
};

/// The timestamps and values of a block.
type Columns = (Vec<i64>, Vec<f64>);

/// What is known about lost points.
#[derive(Default)]
pub struct GapBook {
    state: Mutex<State>,
    /// Notes of blocks and blocks that may be lost, so that reads without any don't have to lock.
    count: AtomicUsize,
    /// Whether reads found a block that may be lost since the background thread was last told.
    is_new: AtomicBool,
    /// The number of the last stored notes.
    generation: AtomicU64,
}

#[derive(Default)]
struct State {
    /// What `GAPS` has about blocks.
    notes: Vec<Gap>,
    /// What `GAPS` has about segments that this database never got or that a repair replaced, which reads look up in
    /// [`crate::memory::LeftOut`] instead.
    wide: Vec<Gap>,
    /// Blocks that were found damaged, but have no note yet.
    suspects: Vec<Suspect>,
    /// Where the blocks of `notes` and `suspects` start. Queries take it once, and it changes in place while none
    /// holds it.
    places: Arc<Places>,
}

/// Where blocks start: the offsets in the file of each segment, by its number.
type Places = HashMap<u64, HashSet<u64>>;

/// The blocks that reads had found damaged when a query started, which it looks up without the lock of the book.
#[derive(Clone, Default)]
pub struct Found(Option<Arc<Places>>);

impl Found {
    /// Returns whether a read found a block damaged, whether it has a note yet or not. Before one did, nobody can know.
    pub fn has(&self, block: &SegmentBlock<'_>) -> bool {
        self.offsets(block.segment())
            .is_some_and(|offsets| offsets.contains(&block.file_range().start))
    }

    /// Returns the number of a segment if a read found any of its blocks damaged.
    pub fn damaged_number(&self, segment: &DiskSegment) -> Option<u64> {
        let number = segment_number(segment)?;
        self.0.as_ref()?.contains_key(&number).then_some(number)
    }

    /// Returns whether a read found the block that starts at an offset of a segment damaged.
    pub fn has_at(&self, segment: u64, offset: u64) -> bool {
        let offsets = self.0.as_ref().and_then(|places| places.get(&segment));
        offsets.is_some_and(|offsets| offsets.contains(&offset))
    }

    fn offsets(&self, segment: &DiskSegment) -> Option<&HashSet<u64>> {
        self.0.as_ref()?.get(&segment_number(segment)?)
    }
}

/// A block that a read found damaged, and that may still be read again.
#[derive(Clone, Debug)]
pub struct Suspect {
    /// The note it gets if it stays damaged.
    pub gap: Gap,
    /// How often the background thread read it again.
    pub checks: usize,
    /// When to read it again.
    pub due: Instant,
}

impl Suspect {
    /// Returns the series and where the block starts in its segment.
    pub fn place(&self) -> (u64, u64) {
        (self.gap.segment, self.gap.block.unwrap_or(u64::MAX))
    }
}

impl GapBook {
    /// Reads the notes of a database.
    pub fn load(directory: &Path) -> Result<Self, EngineError> {
        let (generation, notes) = load_gaps(directory)?;
        let (notes, wide): (Vec<Gap>, _) = notes.into_iter().partition(|note| note.block.is_some());
        let book = Self::default();
        book.generation.store(generation, Ordering::Relaxed);
        book.count.store(notes.len(), Ordering::Relaxed);
        let mut places = Places::new();
        for (segment, offset) in notes.iter().filter_map(place_of) {
            places.entry(segment).or_default().insert(offset);
        }
        *book.lock() = State {
            notes,
            wide,
            suspects: Vec::new(),
            places: Arc::new(places),
        };
        Ok(book)
    }

    /// Settles the notes with the live segments, also those that can't be read, and those that can, each in ascending
    /// order. Returns all notes if some went.
    ///
    /// Notes of blocks of other segments go, since a repair or a merge replaced them. So do notes without a block that
    /// only repeat what notes of blocks of a segment that can be read say: a repair wrote them before it was cut short,
    /// before the manifest no longer had the segment, and the next repair notes them again. Kept, they would count twice.
    /// See [`repeats_blocks`] for those that stay.
    pub fn settle(&self, live: &[u64], readable: &[u64]) -> Option<Vec<Gap>> {
        let is_live = |note: &Gap| live.binary_search(&note.segment).is_ok();
        let mut state = self.lock();
        let before = state.notes.len() + state.wide.len();
        state.notes.retain(is_live);
        let blocks = Covered::by(&state.notes);
        state
            .wide
            .retain(|note| !repeats_blocks(note, &blocks, readable));
        self.count
            .store(state.notes.len() + state.suspects.len(), Ordering::Relaxed);
        (state.notes.len() + state.wide.len() < before).then(|| state.all())
    }

    /// Does what [`GapBook::settle`] does with the segments of a store, and stores the notes in a directory if some
    /// went, since the next start would otherwise forget them again. A failure to store them only goes to the log.
    pub fn settle_stored(&self, directory: &Path, store: &SegmentStore) {
        let mut readable = store.numbers();
        readable.sort_unstable();
        let mut live = store.live_numbers().to_vec();
        live.sort_unstable();
        if let Some(notes) = self.settle(&live, &readable)
            && let Err(error) = store_gaps(directory, self.next_generation(), &notes)
        {
            warn!(%error, "failed to forget notes that a repair or a merge made out of date");
        }
    }

    /// Returns whether a block may be lost that the background thread hasn't been told about, and forgets that.
    pub fn take_new(&self) -> bool {
        self.is_new.swap(false, Ordering::Relaxed)
    }

    /// Returns the number for the next notes to store.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Returns whether there is any note of a block, or block that may be lost.
    pub fn has_any(&self) -> bool {
        self.count.load(Ordering::Relaxed) > 0
    }

    /// Returns the blocks whose points are lost now, for now or for good, for a query to look up. Without any, it takes
    /// no lock.
    pub fn found(&self) -> Found {
        if self.count.load(Ordering::Relaxed) == 0 {
            return Found(None);
        }
        Found(Some(Arc::clone(&self.lock().places)))
    }

    /// Notes that a block is lost until the background thread finds out more. Returns whether it is new.
    pub fn suspect(&self, block: &SegmentBlock, fault: GapFault, noticed_ms: i64) -> bool {
        let Some(gap) = gap_of(block, fault, noticed_ms) else {
            return false;
        };
        let Some(place) = place_of(&gap) else {
            return false;
        };
        let mut state = self.lock();
        if !add_place(&mut state.places, place) {
            return false;
        }
        state.suspects.push(Suspect {
            gap,
            checks: 0,
            due: Instant::now() + CHECKS[0],
        });
        self.count.fetch_add(1, Ordering::Relaxed);
        self.is_new.store(true, Ordering::Relaxed);
        true
    }

    /// Returns the blocks that are due to be read again.
    pub fn due(&self, now: Instant) -> Vec<Suspect> {
        let state = self.lock();
        let due = state.suspects.iter().filter(|suspect| suspect.due <= now);
        due.cloned().collect()
    }

    /// Returns when the next block is due to be read again.
    pub fn next_due(&self) -> Option<Instant> {
        self.lock().suspects.iter().map(|suspect| suspect.due).min()
    }

    /// Forgets a block that can be read again, or whose segment is gone. Returns whether it had a note, which then has
    /// to be stored.
    pub fn clear(&self, segment: u64, offset: u64) -> bool {
        let mut state = self.lock();
        let is = |gap: &Gap| gap.segment == segment && gap.block == Some(offset);
        let (notes, suspects) = (state.notes.len(), state.suspects.len());
        state.notes.retain(|gap| !is(gap));
        state.suspects.retain(|suspect| !is(&suspect.gap));
        let removed = notes + suspects - state.notes.len() - state.suspects.len();
        if removed > 0 {
            let places = Arc::make_mut(&mut state.places);
            if let Some(offsets) = places.get_mut(&segment) {
                offsets.remove(&offset);
                if offsets.is_empty() {
                    places.remove(&segment);
                }
            }
        }
        self.count.fetch_sub(removed, Ordering::Relaxed);
        state.notes.len() < notes
    }

    /// Notes that a block is still damaged. Returns the notes to store if it gets one now. It doesn't if there are as
    /// many as can be stored, and then stays lost until the next start. Notes of segments that this database never got
    /// take at most half of the room.
    pub fn still_damaged(&self, segment: u64, offset: u64) -> Option<Vec<Gap>> {
        let mut state = self.lock();
        let is =
            |suspect: &Suspect| suspect.gap.segment == segment && suspect.gap.block == Some(offset);
        let position = state.suspects.iter().position(is)?;
        let suspect = &mut state.suspects[position];
        suspect.checks += 1;
        if let Some(pause) = CHECKS.get(suspect.checks) {
            suspect.due = Instant::now() + *pause;
            return None;
        }
        if state.notes.len() + state.wide.len() >= MAX_GAPS {
            // It isn't read again before the next start.
            state.suspects[position].due =
                Instant::now() + Duration::from_secs(u64::from(u32::MAX));
            return None;
        }
        let suspect = state.suspects.swap_remove(position);
        state.notes.push(suspect.gap);
        Some(state.all())
    }

    /// Returns the notes.
    pub fn notes(&self) -> Vec<Gap> {
        self.lock().all()
    }

    /// Returns the notes of segments that this database never got.
    pub fn wide(&self) -> Vec<Gap> {
        self.lock().wide.clone()
    }

    /// Returns whether there are notes of segments that this database never got.
    pub fn has_wide(&self) -> bool {
        !self.lock().wide.is_empty()
    }

    /// Returns every note as it would be with others of segments that this database never got.
    pub fn notes_with(&self, wide: &[Gap]) -> Vec<Gap> {
        self.lock().notes.iter().chain(wide).cloned().collect()
    }

    /// Replaces the notes of segments that this database never got.
    pub fn set_wide(&self, wide: Vec<Gap>) {
        self.lock().wide = wide;
    }

    /// Returns how many notes and blocks that may be lost there are, and how many points they can have at most.
    pub fn totals(&self) -> (usize, u64) {
        let state = self.lock();
        let gaps = state
            .notes
            .iter()
            .chain(&state.wide)
            .chain(state.suspects.iter().map(|suspect| &suspect.gap));
        let points = gaps
            .clone()
            .fold(0_u64, |sum, gap| sum.saturating_add(gap.points));
        (gaps.count(), points)
    }

    /// Returns how many blocks of these segments can't be read, and how many points they can have at most. Segments
    /// that can't be opened at all aren't counted.
    pub fn damaged_blocks(&self, segments: &[u64]) -> (usize, u64) {
        let state = self.lock();
        let blocks = state
            .notes
            .iter()
            .chain(state.suspects.iter().map(|suspect| &suspect.gap))
            .filter(|gap| gap.block.is_some() && gap.fault != GapFault::Unusable)
            .filter(|gap| segments.contains(&gap.segment));
        blocks.fold((0, 0), |(count, points), gap| {
            (count + 1, points.saturating_add(gap.points))
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// Returns every note, as `GAPS` has them.
    fn all(&self) -> Vec<Gap> {
        self.notes.iter().chain(&self.wide).cloned().collect()
    }
}

/// Where a block starts, if the note is about one.
fn place_of(gap: &Gap) -> Option<(u64, u64)> {
    gap.block.map(|offset| (gap.segment, offset))
}

/// Adds where a block starts, and returns whether it is new. Copies the places only if a query still holds them.
fn add_place(places: &mut Arc<Places>, (segment, offset): (u64, u64)) -> bool {
    let places = Arc::make_mut(places);
    places.entry(segment).or_default().insert(offset)
}

/// Reads a block for a query into the memory of other columns, and reads it once more if it looks damaged. Returns
/// `None` if its points are lost, for now or for good. Other errors say nothing about the data, and fail the read.
pub fn read_block<'a>(
    lost: &Lost<'_>,
    files: &mut OpenFiles<'a>,
    block: &SegmentBlock<'a>,
    spare: Columns,
) -> Result<Option<Columns>, StorageError> {
    let read =
        |block: &SegmentBlock<'a>, files: &mut OpenFiles<'a>| block.read_columns_into(files, spare);
    read_with(lost, files, block, read, |columns| columns)
}

/// Like [`read_block`], but returns runs where the block stores them, as [`SegmentBlock::read_points`] does.
pub fn read_points<'a>(
    lost: &Lost<'_>,
    files: &mut OpenFiles<'a>,
    block: &SegmentBlock<'a>,
) -> Result<Option<BlockPoints>, StorageError> {
    read_with(
        lost,
        files,
        block,
        SegmentBlock::read_points,
        BlockPoints::Columns,
    )
}

/// What a query needs to go on without blocks that can't be read, and where it notes those that it finds.
pub struct Lost<'a> {
    gaps: &'a GapBook,
    /// What reads had found when the query started.
    found: Found,
    /// Counts blocks that were read again.
    repeated: &'a Counter,
    /// When the query started, in Unix milliseconds.
    noticed_ms: i64,
}

impl<'a> Lost<'a> {
    /// Takes what reads found until now, once for the whole query.
    pub fn new(gaps: &'a GapBook, repeated: &'a Counter, noticed_ms: i64) -> Self {
        Self {
            gaps,
            found: gaps.found(),
            repeated,
            noticed_ms,
        }
    }

    /// Returns whether a read found a block damaged before the query started.
    pub fn has(&self, block: &SegmentBlock<'_>) -> bool {
        self.found.has(block)
    }

    /// Returns the number of a segment if a read found any of its blocks damaged before the query started.
    pub fn damaged_number(&self, segment: &DiskSegment) -> Option<u64> {
        self.found.damaged_number(segment)
    }

    /// Returns whether a read found the block that starts at an offset of a segment damaged before the query started.
    pub fn has_at(&self, segment: u64, offset: u64) -> bool {
        self.found.has_at(segment, offset)
    }
}

/// Reads a block with `read`, and with [`SegmentBlock::read_columns_again`] if it looks damaged.
fn read_with<'a, T>(
    lost: &Lost,
    files: &mut OpenFiles<'a>,
    block: &SegmentBlock<'a>,
    read: impl FnOnce(&SegmentBlock<'a>, &mut OpenFiles<'a>) -> Result<T, StorageError>,
    from_columns: impl FnOnce(Columns) -> T,
) -> Result<Option<T>, StorageError> {
    let Lost {
        gaps,
        repeated,
        noticed_ms,
        ..
    } = *lost;
    if lost.has(block) {
        return Ok(None);
    }
    let error = match read(block, files) {
        Ok(points) => return Ok(Some(points)),
        Err(error) if damaged::is_damage(&error) => error,
        Err(error) => return Err(error),
    };
    repeated.increment();
    match block
        .read_columns_again(files, damaged::AT_START)
        .map(from_columns)
    {
        Ok(columns) => {
            warn!(
                %error,
                "a block that looked damaged could be read when it was read again; the disk may not be reliable"
            );
            Ok(Some(columns))
        }
        Err(again) if damaged::is_damage(&again) => {
            if gaps.suspect(block, fault_of(&again), noticed_ms) {
                warn!(error = %again, "a block can't be read, so reads go on without it");
            }
            Ok(None)
        }
        Err(again) => Err(again),
    }
}

/// Reads a block that may be lost again, for the background thread. Returns whether it is still damaged.
pub fn read_again(segment: &DiskSegment, suspect: &Suspect) -> Result<bool, StorageError> {
    let Some(key) = &suspect.gap.series else {
        return Ok(true);
    };
    let (_, offset) = suspect.place();
    let block = segment.get(key).and_then(|series| {
        let mut blocks = series.blocks(suspect.gap.start, suspect.gap.end);
        blocks.find(|block| block.file_range().start == offset)
    });
    let Some(block) = block else {
        // The index doesn't have it, which can't be.
        return Ok(true);
    };
    match block.read_columns_again(&mut OpenFiles::default(), damaged::AT_START) {
        Ok(_) => Ok(false),
        Err(error) if damaged::is_damage(&error) => Ok(true),
        Err(error) => Err(error),
    }
}

/// Describes the points of a block as a note, or returns `None` if it isn't from a store.
pub(crate) fn gap_of(block: &SegmentBlock, fault: GapFault, noticed_ms: i64) -> Option<Gap> {
    let stats = block.stats();
    let summary = stats.sum.zip(stats.last).map(|(sum, last)| GapSummary {
        count: u64::from(stats.count),
        sum,
        min: stats.min,
        max: stats.max,
        last,
    });
    Some(Gap {
        segment: segment_number(block.segment())?,
        block: Some(block.file_range().start),
        fault,
        series: Some(SeriesKey::clone(block.key())),
        start: stats.start,
        end: stats.end,
        points: u64::from(stats.count),
        noticed_ms,
        summary,
    })
}

/// Returns what kind of damage an error is.
fn fault_of(error: &StorageError) -> GapFault {
    match error {
        StorageError::DamagedBlock(block) if block.fault == BlockFault::Missing => {
            GapFault::Missing
        }
        StorageError::Io { .. } => GapFault::Unreadable,
        StorageError::Damaged { reason, .. } if reason.contains("ends before") => GapFault::Missing,
        _ => GapFault::Damaged,
    }
}

#[cfg(test)]
pub mod tests {
    use nova_storage::{Gap, GapFault, store_gaps};
    use tempfile::tempdir;

    use super::GapBook;

    fn note(segment: u64, block: Option<u64>, series: &str, end: i64) -> Gap {
        Gap {
            segment,
            block,
            fault: GapFault::Damaged,
            series: Some(series.parse().unwrap()),
            start: end - 10,
            end,
            points: 5,
            noticed_ms: 1_000,
            summary: None,
        }
    }

    /// Notes of blocks of segments that are gone go, and so do notes without a block that only repeat notes of blocks of
    /// a segment that can be read, which a repair that was cut short left. Those that say more stay, also with the number
    /// of such a segment, and so do those of segments that are gone or can't be read.
    #[test]
    fn notes_settle_with_the_segments() {
        let directory = tempdir().unwrap();
        let notes = [
            note(1, Some(8), "cpu", 100),
            note(1, None, "cpu", 100),
            note(2, Some(8), "mem", 200),
            note(2, None, "mem", 200),
            note(3, None, "disk", 300),
            note(7, None, "net", 400),
            note(2, None, "mem", 205),
            Gap {
                series: None,
                ..note(2, None, "all", 200)
            },
        ];
        store_gaps(directory.path(), 1, &notes).unwrap();
        let book = GapBook::load(directory.path()).unwrap();
        let segments = |notes: Vec<Gap>| {
            let places = notes.into_iter().map(|note| (note.segment, note.block));
            places.collect::<Vec<_>>()
        };
        // Segment 7 is in use, but can't be read, so a repair can't be replacing it.
        let all = book.settle(&[2, 7], &[2]).unwrap();
        assert_eq!(
            segments(all),
            [
                (2, Some(8)),
                (1, None),
                (3, None),
                (7, None),
                (2, None),
                (2, None)
            ]
        );
        let wide = book.wide();
        assert_eq!(wide[3].end, 205);
        assert_eq!(wide[4].series, None);
        assert_eq!(book.totals(), (6, 30));
        assert!(book.settle(&[2, 7], &[2]).is_none());
    }

    /// Returns whether some note says that points of a note's series may be missing in all of its time.
    pub fn covered(notes: &[Gap], note: &Gap) -> bool {
        notes.iter().any(|other| {
            (other.series.is_none() || other.series == note.series)
                && other.start <= note.start
                && note.end <= other.end
        })
    }

    /// More notes than fit into the file, of lost segments and of one that can be read, are joined, and the joined ones
    /// can have the number of that segment. Starts never forget them.
    #[test]
    fn joined_notes_stay_after_every_start() {
        let directory = tempdir().unwrap();
        let live = 1_000_000;
        let mut notes: Vec<_> = (1..=(super::MAX_WIDE as u64 + 100))
            .map(|segment| note(segment, None, "gone", i64::try_from(segment).unwrap() * 100))
            .collect();
        // Notes of blocks of it that didn't fit into the file.
        notes.push(note(live, None, "cpu", 50));
        notes.push(note(live, None, "mem", 70));
        let fitted = super::fit(notes.clone());
        assert!(
            fitted
                .iter()
                .any(|note| note.segment == live && note.series.is_none())
        );
        store_gaps(directory.path(), 1, &fitted).unwrap();
        for _ in 0..2 {
            let book = GapBook::load(directory.path()).unwrap();
            if let Some(all) = book.settle(&[live], &[live]) {
                store_gaps(directory.path(), book.next_generation(), &all).unwrap();
            }
            let wide = book.wide();
            for note in &notes {
                assert!(covered(&wide, note), "{note:?}");
            }
        }
    }
}
