//! Chunks read as runs of timestamps at a regular interval and of repeated values, which aggregations add up without
//! unpacking them.

use nova_types::{TimeRun, ValueRun};

use crate::{ChunkInfo, TimeRange};

/// A chunk's points as runs, in strictly ascending timestamp order. Both lists cover the same points, and no run is
/// empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Runs {
    pub timestamps: Vec<TimeRun>,
    pub values: Vec<ValueRun>,
}

/// Points that share a value, at a regular interval: `first`, `first + step`, and so on, `len` of them. With one
/// point, `step` means nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub first: i64,
    pub step: i64,
    pub len: u64,
    pub value: f64,
}

impl Segment {
    /// Returns how many of the points come before a timestamp. The first one must.
    pub fn count_before(&self, timestamp: i64) -> u64 {
        if self.len == 1 {
            return 1;
        }
        let distance = i128::from(timestamp) - i128::from(self.first) - 1;
        // The step is positive, so this is at least one.
        let count = distance / i128::from(self.step) + 1;
        u64::try_from(count).map_or(self.len, |count| count.min(self.len))
    }

    /// Returns the timestamp of the last point. Those of verified runs fit.
    pub const fn last(&self) -> i64 {
        self.first.wrapping_add(
            self.step
                .wrapping_mul(self.len.wrapping_sub(1).cast_signed()),
        )
    }

    /// Returns the points after the first `count`, of which there must be fewer than `len`.
    pub const fn after(&self, count: u64) -> Self {
        Self {
            first: self
                .first
                .wrapping_add(self.step.wrapping_mul(count.cast_signed())),
            len: self.len - count,
            ..*self
        }
    }
}

impl Runs {
    /// Returns the number of points.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.timestamps.iter().map(|run| u64::from(run.len)).sum()
    }

    /// Returns the points one segment after the other, each as long as both runs that it is part of allow.
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        let mut times = self.timestamps.iter().copied().map(to_segment);
        let mut values = self.values.iter().copied();
        let (mut time, mut value) = (times.next(), values.next());
        std::iter::from_fn(move || {
            let (current, run) = (time.as_mut()?, value.as_mut()?);
            let len = current.len.min(u64::from(run.len));
            let segment = Segment {
                len,
                value: run.value,
                ..*current
            };
            if len == current.len {
                time = times.next();
            } else {
                *current = current.after(len);
            }
            // At most the length of the run, so it fits.
            run.len -= u32::try_from(len).unwrap_or(u32::MAX);
            if run.len == 0 {
                value = values.next();
            }
            Some(segment)
        })
    }

    /// Returns whether there are no points.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timestamps.iter().all(|run| run.len == 0)
    }

    /// Leaves out the points outside a range, or returns `None` if none is in it.
    #[must_use]
    pub fn within(self, range: TimeRange) -> Option<Self> {
        let before = |timestamp: i64| -> u64 {
            let runs = self.timestamps.iter().copied().map(to_segment);
            runs.map(|run| {
                if run.first >= timestamp {
                    0
                } else {
                    run.count_before(timestamp)
                }
            })
            .sum()
        };
        let skip = before(range.start());
        let end = range
            .end()
            .checked_add(1)
            .map_or_else(|| self.len(), before);
        if end <= skip {
            return None;
        }
        if skip == 0 && end == self.len() {
            return Some(self);
        }
        Some(self.slice(skip..end))
    }

    /// Returns the points with these places.
    fn slice(&self, places: std::ops::Range<u64>) -> Self {
        let mut sliced = Self {
            timestamps: Vec::new(),
            values: Vec::new(),
        };
        let mut start = 0;
        for segment in self.segments() {
            let (from, to) = (start, start + segment.len);
            start = to;
            let (from, to) = (from.max(places.start), to.min(places.end));
            if from >= to {
                continue;
            }
            let part = Segment {
                len: to - from,
                ..segment.after(from - (start - segment.len))
            };
            sliced.push(part);
        }
        sliced
    }

    /// Adds points after the last ones, joining runs where they go on.
    fn push(&mut self, part: Segment) {
        // A part of a run fits.
        let len = u32::try_from(part.len).unwrap_or(u32::MAX);
        match self.timestamps.last_mut() {
            Some(run) if continues(*run, part) => {
                if run.len == 1 {
                    run.step = part.first.wrapping_sub(run.first);
                }
                run.len += len;
            }
            _ => self.timestamps.push(TimeRun {
                first: part.first,
                step: part.step,
                len,
            }),
        }
        match self.values.last_mut() {
            Some(run) if run.value.to_bits() == part.value.to_bits() => run.len += len,
            _ => self.values.push(ValueRun {
                value: part.value,
                len,
            }),
        }
    }
}

/// Returns whether a part goes on at the interval of a run, so that it can join it.
fn continues(run: TimeRun, part: Segment) -> bool {
    let last = to_segment(run).last();
    let gap = part.first.wrapping_sub(last);
    (run.len == 1 || gap == run.step) && (part.len == 1 || part.step == gap)
}

const fn to_segment(run: TimeRun) -> Segment {
    Segment {
        first: run.first,
        step: run.step,
        len: run.len as u64,
        value: 0.0,
    }
}

/// Checks that runs are ordered and match their description.
pub fn verify<C>(info: &ChunkInfo<C>, runs: &Runs) -> Result<(), &'static str> {
    let is_empty = |len: u32| len == 0;
    if runs.timestamps.iter().any(|run| is_empty(run.len))
        || runs.values.iter().any(|run| is_empty(run.len))
    {
        return Err("chunk has an empty run");
    }
    let values: u64 = runs.values.iter().map(|run| u64::from(run.len)).sum();
    if values != runs.len() {
        return Err("chunk has a different number of timestamps and values");
    }
    if values != info.count {
        return Err("chunk has a different number of points than its description");
    }
    let mut previous: Option<i64> = None;
    for run in &runs.timestamps {
        let Some(last) = run.last() else {
            return Err("chunk timestamps are out of range");
        };
        if (run.len > 1 && run.step <= 0) || previous.is_some_and(|previous| previous >= run.first)
        {
            return Err("chunk timestamps are not strictly ascending");
        }
        previous = Some(last);
    }
    if runs.timestamps.first().map(|run| run.first) != Some(info.first_timestamp)
        || previous != Some(info.last_timestamp)
    {
        return Err("chunk covers a different time span than its description");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(timestamps: &[(i64, i64, u32)], values: &[(f64, u32)]) -> Runs {
        Runs {
            timestamps: timestamps
                .iter()
                .map(|&(first, step, len)| TimeRun { first, step, len })
                .collect(),
            values: values
                .iter()
                .map(|&(value, len)| ValueRun { value, len })
                .collect(),
        }
    }

    fn points(runs: &Runs) -> Vec<(i64, f64)> {
        runs.segments()
            .flat_map(|segment| {
                (0..segment.len).map(move |at| (segment.after(at).first, segment.value))
            })
            .collect()
    }

    const fn info(first: i64, last: i64, count: u64) -> ChunkInfo<()> {
        ChunkInfo {
            chunk: (),
            first_timestamp: first,
            last_timestamp: last,
            count,
            statistics: None,
        }
    }

    #[test]
    fn segments_end_where_either_run_ends() {
        let runs = runs(&[(5, 5, 1), (10, 10, 5)], &[(1.0, 3), (2.0, 3)]);
        let segments: Vec<_> = runs
            .segments()
            .map(|segment| (segment.first, segment.len, segment.value))
            .collect();
        assert_eq!(segments, [(5, 1, 1.0), (10, 2, 1.0), (30, 3, 2.0)]);
        let expected = [
            (5, 1.0),
            (10, 1.0),
            (20, 1.0),
            (30, 2.0),
            (40, 2.0),
            (50, 2.0),
        ];
        assert_eq!(points(&runs), expected);
    }

    #[test]
    fn points_outside_a_range_are_left_out() {
        let all = runs(&[(5, 5, 1), (10, 10, 5)], &[(1.0, 3), (2.0, 3)]);
        let expected = points(&all);
        for start in 0..60 {
            for end in start..60 {
                let range = TimeRange::new(start, end).unwrap();
                let within = all.clone().within(range);
                let wanted: Vec<_> = expected
                    .iter()
                    .copied()
                    .filter(|(timestamp, _)| range.contains(*timestamp))
                    .collect();
                let found = within.as_ref().map(points).unwrap_or_default();
                assert_eq!(found, wanted, "{range:?}");
                if let Some(within) = within {
                    let (first, last) = (wanted[0].0, wanted[wanted.len() - 1].0);
                    let described = info(first, last, wanted.len() as u64);
                    assert_eq!(verify(&described, &within), Ok(()), "{within:?}");
                    assert!(within.timestamps.len() <= all.timestamps.len());
                    assert!(within.values.len() <= all.values.len());
                }
            }
        }
        let range = TimeRange::new(i64::MIN, i64::MAX).unwrap();
        assert_eq!(all.clone().within(range), Some(all));
    }

    #[test]
    fn disordered_runs_are_found() {
        let fine = runs(&[(5, 99, 1), (10, 10, 3)], &[(1.0, 4)]);
        assert_eq!(verify(&info(5, 30, 4), &fine), Ok(()));
        assert!(verify(&info(5, 30, 5), &fine).is_err());
        assert!(verify(&info(5, 31, 4), &fine).is_err());
        let backwards = runs(&[(5, 1, 1), (4, 10, 3)], &[(1.0, 4)]);
        assert!(verify(&info(5, 24, 4), &backwards).is_err());
        let still = runs(&[(5, 0, 2)], &[(1.0, 2)]);
        assert!(verify(&info(5, 5, 2), &still).is_err());
        let uneven = runs(&[(5, 5, 2)], &[(1.0, 1)]);
        assert!(verify(&info(5, 10, 2), &uneven).is_err());
        let empty = runs(&[(5, 5, 2), (20, 1, 0)], &[(1.0, 2)]);
        assert!(verify(&info(5, 10, 2), &empty).is_err());
        let overflow = runs(&[(i64::MAX - 1, 2, 2)], &[(1.0, 2)]);
        assert!(verify(&info(i64::MAX - 1, i64::MAX, 2), &overflow).is_err());
    }
}
