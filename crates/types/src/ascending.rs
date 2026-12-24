//! Checking the order of timestamps, which every read of a block does.

/// Pairs compared at once without stopping in between, which the compiler turns into wide instructions.
const PAIRS: usize = 8;

/// Returns whether each timestamp is later than the one before, as `is_sorted_by(|a, b| a < b)` does.
#[must_use]
pub fn is_strictly_ascending(timestamps: &[i64]) -> bool {
    let Some(pairs) = timestamps.len().checked_sub(1) else {
        return true;
    };
    let (earlier, later) = (&timestamps[..pairs], &timestamps[1..]);
    let (earlier, later) = (earlier.chunks_exact(PAIRS), later.chunks_exact(PAIRS));
    let rest = earlier.remainder().iter().zip(later.remainder());
    earlier.zip(later).all(|(earlier, later)| {
        // Without `all`, which would stop at each pair.
        earlier
            .iter()
            .zip(later)
            .fold(true, |ascending, (earlier, later)| {
                ascending & (earlier < later)
            })
    }) && rest.into_iter().all(|(earlier, later)| earlier < later)
}

#[cfg(test)]
mod tests {
    use super::is_strictly_ascending;

    #[test]
    fn every_pair_counts() {
        for len in 0..40 {
            let ascending: Vec<i64> = (0..len).map(|at| at * 3 - 50).collect();
            assert!(is_strictly_ascending(&ascending), "{len}");
            for at in 1..ascending.len() {
                for change in [0, 1, i64::MAX] {
                    let mut changed = ascending.clone();
                    changed[at] = changed[at - 1].saturating_sub(change);
                    let expected = changed.is_sorted_by(|earlier, later| earlier < later);
                    assert_eq!(is_strictly_ascending(&changed), expected, "{changed:?}");
                    assert!(!expected);
                }
            }
        }
        assert!(is_strictly_ascending(&[i64::MIN, i64::MAX]));
        assert!(!is_strictly_ascending(&[i64::MAX, i64::MIN]));
    }
}
