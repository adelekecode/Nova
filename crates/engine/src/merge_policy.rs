//! Chooses which segments on disk to merge.

use std::ops::Range;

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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{FAN_OUT, FINISHED_BYTES, next_merge, next_relief};

    const MIB: u64 = 1024 * 1024;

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
