//! Chooses which segments on disk to merge.

use std::{
    collections::BTreeSet,
    ops::Range,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

/// How many segments are merged into one. More would mean that points are rewritten less often, but
/// also that reads have more segments to look at.
pub const FAN_OUT: usize = if cfg!(test) { 3 } else { 8 };
/// Segments of at least this many bytes are not merged again. This limits a merge, and the disk
/// space it needs for a while, to `FAN_OUT` times as much.
pub const FINISHED_BYTES: u64 = 512 * 1024 * 1024;

/// Returns the positions of the segments to merge next, or `None` if there are few enough.
///
/// `sizes` are the segments' sizes in bytes, oldest first. Only neighbors are ever merged, because
/// the order of segments decides which of two points with the same timestamp is newer.
///
/// Sizes fall into levels, each `FAN_OUT` times as large as the one below. A merge takes segments
/// of one level, and any smaller ones between them, so that a point moves up about one level every
/// time it is rewritten. What remains is fewer than `FAN_OUT` segments for each level.
pub fn next_merge(sizes: &[u64]) -> Option<Range<usize>> {
    let level = |size: u64| size.max(1).ilog(FAN_OUT as u64);
    let mut next = None;
    let mut start = 0;
    while start < sizes.len() {
        let unfinished = sizes[start..].iter();
        let unfinished = unfinished.take_while(|&&size| size < FINISHED_BYTES);
        let levels: Vec<_> = unfinished.map(|&size| level(size)).collect();
        // Everything up to the last segment of the highest level. Only lower ones follow.
        let highest = levels.iter().max();
        let Some(last) = levels.iter().rposition(|level| Some(level) == highest) else {
            start += 1;
            continue;
        };
        if last + 1 >= FAN_OUT {
            // The last ones found are the smallest, and take the least time.
            next = Some(start..start + FAN_OUT);
        }
        start += last + 1;
    }
    next
}

/// The merges that [`next_merge`] chooses one after the other if no new segments come.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Waiting {
    pub merges: usize,
    /// The bytes that all of them read. This is the work that waits: a number that keeps rising means that merges
    /// don't keep up.
    pub bytes: u64,
    /// The positions of the segments that end up in the same one, for each that is left afterwards.
    pub joined: Vec<Range<usize>>,
}

/// Goes through the merges of segments with these sizes.
pub fn waiting(sizes: &[u64]) -> Waiting {
    let mut sizes = sizes.to_vec();
    let mut origins: Vec<_> = (0..sizes.len())
        .map(|position| position..position + 1)
        .collect();
    let mut waiting = Waiting::default();
    // Every merge leaves fewer segments, so this ends.
    while let Some(range) = next_merge(&sizes) {
        let output: u64 = sizes[range.clone()].iter().sum();
        waiting.merges += 1;
        waiting.bytes += output;
        let origin = origins[range.start].start..origins[range.end - 1].end;
        origins.splice(range.clone(), [origin]);
        sizes.splice(range, [output]);
    }
    origins.retain(|origin| origin.len() > 1);
    waiting.joined = origins;
    waiting
}

/// What merging would do now. See [`Engine::preview_merge`](crate::Engine::preview_merge).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MergePreview {
    /// The merges that would run one after the other if no new segments came.
    pub merges: usize,
    /// The segments that are on disk now, and that those merges would replace.
    pub segments: usize,
    /// The points in those segments.
    pub points: u64,
    /// The bytes that the merges would read. What one of them writes and a later one reads counts again.
    pub bytes: u64,
}

/// The merges that wait, as the thread that merges last counted them, for anyone to read without a lock.
#[derive(Debug, Default)]
pub struct WaitingMerges {
    merges: AtomicUsize,
    segments: AtomicUsize,
    points: AtomicU64,
    bytes: AtomicU64,
}

impl WaitingMerges {
    /// Counts what waits among segments of these sizes, with [`FINISHED_BYTES`] for those that can't be merged now.
    /// `points` returns the points of the segment at a position.
    pub fn count(&self, divided: &Divided, points: impl Fn(usize) -> u64) {
        let waiting = waiting(&divided.sizes);
        // No merge crosses a place without a segment, so each of these has some.
        let joined = waiting.joined.iter();
        let joined = joined.filter_map(|range| divided.segments(range));
        let (mut segments, mut all_points) = (0, 0);
        for position in joined.flatten() {
            segments += 1;
            all_points += points(position);
        }
        self.merges.store(waiting.merges, Relaxed);
        self.segments.store(segments, Relaxed);
        self.points.store(all_points, Relaxed);
        self.bytes.store(waiting.bytes, Relaxed);
    }

    /// Returns what waits. The numbers can be from counts just after each other.
    pub fn get(&self) -> MergePreview {
        MergePreview {
            merges: self.merges.load(Relaxed),
            segments: self.segments.load(Relaxed),
            points: self.points.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
        }
    }
}

/// Returns the positions of the segments to merge next when memory is short, or `None` if no merge would free
/// at least `least` bytes of it.
///
/// `sizes` are the segments' sizes in bytes, oldest first. `freed` says for each segment but the first how many
/// bytes of memory it frees to merge it with the one before. The result frees the most memory for each byte that
/// is written. It keeps to the same limits as [`next_merge`], and there is one segment less after every merge, so
/// this ends as well.
pub fn next_relief(sizes: &[u64], freed: &[usize], least: usize) -> Option<Range<usize>> {
    let mut best: Option<(Range<usize>, u128, u128)> = None;
    for start in 0..sizes.len() {
        let (mut memory, mut written) = (0, 0);
        let end = sizes.len().min(start + FAN_OUT);
        for position in start..end {
            if sizes[position] >= FINISHED_BYTES {
                break;
            }
            written += u128::from(sizes[position]);
            if position == start {
                continue;
            }
            memory += freed[position - 1] as u128;
            let is_better = best
                .as_ref()
                .is_none_or(|(_, most, cost)| memory * cost > most * written);
            if memory >= least.max(1) as u128 && is_better {
                best = Some((start..position + 1, memory, written));
            }
        }
    }
    best.map(|(range, ..)| range)
}

/// Sizes of segments with places between them that no merge can cross.
pub struct Divided {
    /// Something that is never merged stands for each place.
    pub sizes: Vec<u64>,
    /// For each of these, the position of the segment, or `None`.
    positions: Vec<Option<usize>>,
}

impl Divided {
    /// Divides a list before each of some positions.
    pub fn new(sizes: &[u64], places: &BTreeSet<usize>) -> Self {
        let mut divided = Self {
            sizes: Vec::with_capacity(sizes.len() + places.len()),
            positions: Vec::with_capacity(sizes.len() + places.len()),
        };
        for (position, &size) in sizes.iter().enumerate() {
            if places.contains(&position) {
                divided.sizes.push(FINISHED_BYTES);
                divided.positions.push(None);
            }
            divided.sizes.push(size);
            divided.positions.push(Some(position));
        }
        divided
    }

    /// Returns the positions of the segments on both sides of each place between sizes, unless it is one that no merge
    /// can cross.
    pub fn neighbors(&self) -> impl Iterator<Item = Option<(usize, usize)>> {
        self.positions.windows(2).map(|pair| pair[0].zip(pair[1]))
    }

    /// Returns the positions of the segments that some sizes belong to.
    pub fn segments(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let first = self.positions[range.start]?;
        Some(first..first + range.len())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use std::collections::BTreeSet;

    use super::{
        Divided, FAN_OUT, FINISHED_BYTES, MergePreview, WaitingMerges, next_merge, next_relief,
        waiting,
    };

    const MIB: u64 = 1024 * 1024;

    /// Every merge that would run is counted with what it reads, also those that only become possible after others.
    #[test]
    fn waiting_merges_are_all_that_would_run() {
        let waiting = |sizes: &[u64]| {
            let waiting = waiting(sizes);
            (waiting.merges, waiting.bytes)
        };
        assert_eq!(waiting(&[]), (0, 0));
        assert_eq!(waiting(&[MIB; FAN_OUT - 1]), (0, 0));
        assert_eq!(waiting(&[MIB; FAN_OUT]), (1, 3 * MIB));
        // Three merges into segments of 3 MiB, then one of those.
        assert_eq!(waiting(&[MIB; 3 * FAN_OUT]), (4, 18 * MIB));
        // Finished segments aren't merged again, and keep those on either side apart.
        assert_eq!(waiting(&[MIB, MIB, FINISHED_BYTES, MIB, MIB]), (0, 0));
    }

    #[test]
    fn segments_that_would_be_replaced_count_once() {
        let count = |sizes: &[u64], places: &[usize]| {
            let merges = WaitingMerges::default();
            let places = places.iter().copied().collect();
            // Each has other points, so that the sum says which ones they are.
            merges.count(&Divided::new(sizes, &places), |position| 1 << position);
            merges.get()
        };
        assert_eq!(count(&[MIB; FAN_OUT - 1], &[]), MergePreview::default());
        // The last segment stays as it is.
        let all = 3 * FAN_OUT;
        let expected = MergePreview {
            merges: 4,
            segments: all,
            points: (1 << all) - 1,
            bytes: 18 * MIB,
        };
        assert_eq!(count(&[MIB; 3 * FAN_OUT + 1], &[]), expected);
        // Places that no merge can cross aren't segments.
        let expected = MergePreview {
            merges: 1,
            segments: FAN_OUT,
            points: 0b1110,
            bytes: 3 * MIB,
        };
        assert_eq!(count(&[MIB; FAN_OUT + 1], &[1]), expected);
    }

    #[test]
    fn no_merge_crosses_a_division() {
        let sizes = [MIB; 2 * FAN_OUT];
        assert_eq!(next_merge(&sizes), Some(0..FAN_OUT));
        let divided = |places: &[usize]| {
            let divided = Divided::new(&sizes, &places.iter().copied().collect::<BTreeSet<_>>());
            let merge = next_merge(&divided.sizes);
            let relief = next_relief(&divided.sizes, &vec![1; divided.sizes.len()], 1);
            let segments = |range: Option<_>| range.and_then(|range| divided.segments(&range));
            (segments(merge), segments(relief))
        };
        assert_eq!(divided(&[]).0, Some(0..FAN_OUT));
        assert_eq!(divided(&[1]).0, Some(1..1 + FAN_OUT));
        assert_eq!(divided(&[FAN_OUT]).0, Some(FAN_OUT..2 * FAN_OUT));
        assert_eq!(divided(&[FAN_OUT - 1, 2 * FAN_OUT - 2]).0, None);
        let each: Vec<_> = (0..sizes.len()).collect();
        assert_eq!(divided(&each), (None, None));
        assert_eq!(divided(&each[2..]).1, Some(0..2));
    }

    /// Merges until nothing is left to do. Returns how many bytes that wrote.
    fn merge_all(sizes: &mut Vec<u64>) -> u64 {
        let mut written = 0;
        while let Some(range) = next_merge(sizes) {
            assert_eq!(range.len(), FAN_OUT);
            assert!(
                sizes[range.clone()]
                    .iter()
                    .all(|&size| size < FINISHED_BYTES)
            );
            let merged = sizes[range.clone()].iter().sum();
            written += merged;
            sizes.splice(range, [merged]);
        }
        written
    }

    #[test]
    fn few_segments_are_left_alone() {
        assert_eq!(next_merge(&[]), None);
        assert_eq!(next_merge(&[MIB; FAN_OUT - 1]), None);
        assert_eq!(next_merge(&[MIB; FAN_OUT]), Some(0..FAN_OUT));
        assert_eq!(next_merge(&[FINISHED_BYTES; 100]), None);
    }

    #[test]
    fn small_segments_are_merged_before_large_ones() {
        let sizes = [[100 * MIB; FAN_OUT], [MIB; FAN_OUT]].concat();
        assert_eq!(next_merge(&sizes), Some(FAN_OUT..2 * FAN_OUT));
    }

    #[test]
    fn a_small_segment_between_large_ones_is_merged_with_them() {
        let mut sizes = vec![100 * MIB; FAN_OUT];
        sizes[1] = 1;
        assert_eq!(next_merge(&sizes), Some(0..FAN_OUT));
    }

    /// A database that grows to 1,000 times its first segment rewrites each point a few times, and
    /// never has many segments.
    #[test]
    fn steady_writes_are_rewritten_rarely() {
        let mut sizes = Vec::new();
        let mut written = 0;
        for _ in 0..1_000 {
            sizes.push(MIB);
            written += merge_all(&mut sizes);
            assert!(sizes.len() <= 7 * (FAN_OUT - 1), "{sizes:?}");
        }
        // 1,000 is between the sixth and seventh power of three.
        assert!(written <= 7 * 1_000 * MIB, "{}", written / MIB);
    }

    #[test]
    fn relief_frees_the_most_memory_for_what_it_writes() {
        // The large one would have to be written again, and frees no more than the others.
        assert_eq!(next_relief(&[100, 1, 1], &[10, 10], 1), Some(1..3));
        // Two are enough, and more than `FAN_OUT` are never merged at once.
        assert_eq!(next_relief(&[1, 1], &[10], 10), Some(0..2));
        assert_eq!(next_relief(&[1; 10], &[10; 9], 1), Some(0..FAN_OUT));
    }

    #[test]
    fn relief_that_frees_too_little_is_left_alone() {
        assert_eq!(next_relief(&[], &[], 0), None);
        assert_eq!(next_relief(&[1], &[], 0), None);
        assert_eq!(next_relief(&[1, 1], &[0], 0), None);
        assert_eq!(next_relief(&[1, 1], &[9], 10), None);
        // Together they free enough.
        assert_eq!(next_relief(&[1, 1, 1], &[9, 9], 10), Some(0..3));
    }

    #[test]
    fn relief_never_merges_a_finished_segment() {
        let sizes = [1, FINISHED_BYTES, 1, 1];
        assert_eq!(next_relief(&sizes, &[100, 100, 1], 1), Some(2..4));
        assert_eq!(next_relief(&sizes[..3], &[100, 100], 1), None);
    }

    proptest! {
        /// Whatever sizes there are, merging ends and leaves few segments on each level.
        #[test]
        fn merging_ends_with_few_segments(
            mut sizes in prop::collection::vec((0_u32..29, 1_u64..4), 0..200),
        ) {
            let mut sizes: Vec<u64> = sizes.drain(..).map(|(bits, some)| some << bits).collect();
            merge_all(&mut sizes);
            let levels = FINISHED_BYTES.ilog(FAN_OUT as u64) as usize + 1;
            for unfinished in sizes.split(|&size| size >= FINISHED_BYTES) {
                prop_assert!(unfinished.len() <= levels * (FAN_OUT - 1));
            }
        }
    }
}
