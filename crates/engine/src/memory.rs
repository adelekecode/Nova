//! Recent points in memory, divided into segments of bounded size.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use nova_index::{IndexError, IndexLimits, SeriesIndex};
use nova_storage::WalRecord;
use nova_types::{Point, SeriesId};

/// What a point can add to memory while its buffer has unused space from growing.
const POINT_BYTES: usize = 2 * size_of::<(i64, f64)>();
/// What a late point takes on average, as a tree's nodes are partly empty.
const LATE_POINT_BYTES: usize = 32;

/// How much memory an engine uses for its data.
///
/// Sizes are estimates that don't include the allocator's own overhead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimits {
    /// Bytes for all points and series. Writes that would need more are refused. A growing buffer
    /// can exceed this by up to the size of one segment.
    pub total_bytes: usize,
    /// Points after which a segment is sealed.
    pub segment_points: usize,
    /// Bytes after which a segment is sealed.
    pub segment_bytes: usize,
}

impl Default for MemoryLimits {
    /// 1 GiB in total, in segments of one million points or 64 MiB.
    fn default() -> Self {
        Self {
            total_bytes: 1024 * 1024 * 1024,
            segment_points: 1_000_000,
            segment_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Every series and its points.
///
/// Writes go to the active segment. Once that is full it is sealed: it never changes again, so
/// reads can use it without holding a lock. A point in a later segment replaces one with the same
/// series and timestamp in an earlier segment.
pub struct Memory {
    pub index: SeriesIndex,
    active: Segment,
    /// Oldest first.
    sealed: Vec<Arc<Segment>>,
    limits: MemoryLimits,
}

impl Memory {
    /// Creates an empty memory that accepts any number of series.
    pub fn new(limits: MemoryLimits) -> Self {
        Self {
            index: SeriesIndex::new(IndexLimits::NONE),
            active: Segment::default(),
            sealed: Vec::new(),
            limits,
        }
    }

    /// Finds or creates the series of every record, adding those it creates to `created`.
    pub fn resolve(
        &mut self,
        records: Vec<WalRecord>,
        created: &mut Vec<SeriesId>,
    ) -> Result<Vec<(SeriesId, Point)>, IndexError> {
        records
            .into_iter()
            .map(|WalRecord { series, point }| {
                let id = if let Some(id) = self.index.id(&series) {
                    id
                } else {
                    let id = self.index.get_or_create(&series)?;
                    created.push(id);
                    id
                };
                Ok((id, point))
            })
            .collect()
    }

    /// Removes series that were created for writes that did not happen.
    pub fn forget(&mut self, created: impl IntoIterator<Item = SeriesId>) {
        for id in created {
            self.index.remove(id);
        }
    }

    /// Returns whether there is room for a number of points that were not inserted yet.
    pub fn has_room_for(&self, points: usize) -> bool {
        self.bytes() + points * POINT_BYTES <= self.limits.total_bytes
    }

    /// Inserts points in order, then seals the active segment if it is full.
    pub fn insert(&mut self, points: impl IntoIterator<Item = (SeriesId, Point)>) {
        for (id, point) in points {
            self.active.insert(id, &point);
        }
        if self.active.points >= self.limits.segment_points
            || self.active.bytes() >= self.limits.segment_bytes
        {
            let mut full = std::mem::take(&mut self.active);
            full.release_unused();
            self.sealed.push(Arc::new(full));
        }
    }

    /// Returns the sealed segments, oldest first.
    pub fn sealed(&self) -> Vec<Arc<Segment>> {
        self.sealed.clone()
    }

    /// Returns the segment that takes new points.
    pub const fn active(&self) -> &Segment {
        &self.active
    }

    /// Returns the number of points in all segments.
    pub fn points(&self) -> usize {
        self.segments().map(|segment| segment.points).sum()
    }

    /// Estimates the memory used by all series and points, in bytes.
    pub fn bytes(&self) -> usize {
        self.index.approximate_bytes() + self.segments().map(Segment::bytes).sum::<usize>()
    }

    fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.sealed.iter().map(Arc::as_ref).chain([&self.active])
    }
}

/// The points of many series that were written during one period.
#[derive(Default)]
pub struct Segment {
    series: HashMap<SeriesId, Buffer>,
    points: usize,
    buffer_bytes: usize,
}

impl Segment {
    fn insert(&mut self, id: SeriesId, point: &Point) {
        let buffer = self.series.entry(id).or_default();
        let bytes_before = buffer.bytes();
        if buffer.insert(point) {
            self.points += 1;
        }
        self.buffer_bytes += buffer.bytes() - bytes_before;
    }

    /// Adds the points of one series from `start` to `end` to `output`. They can be out of order,
    /// but no timestamp occurs twice.
    pub fn read(&self, id: SeriesId, start: i64, end: i64, output: &mut Vec<Point>) {
        if let Some(buffer) = self.series.get(&id) {
            buffer.read(start, end, output);
        }
    }

    /// Gives back the space that was reserved for more points.
    fn release_unused(&mut self) {
        for buffer in self.series.values_mut() {
            buffer.timestamps.shrink_to_fit();
            buffer.values.shrink_to_fit();
        }
        self.series.shrink_to_fit();
        self.buffer_bytes = self.series.values().map(Buffer::bytes).sum();
    }

    fn bytes(&self) -> usize {
        // A hash table leaves an eighth of its slots empty and keeps a byte of metadata for each.
        let slots = self.series.capacity() * 8 / 7;
        slots * (size_of::<(SeriesId, Buffer)>() + 1) + self.buffer_bytes
    }
}

/// The points of one series in a segment, stored as separate columns.
#[derive(Default)]
struct Buffer {
    /// Strictly ascending.
    timestamps: Vec<i64>,
    /// The value at each timestamp.
    values: Vec<f64>,
    /// Points that arrived after a newer one. Keeping them apart means that a late point never has
    /// to move all the points after it. Their timestamps are not in `timestamps`.
    late: BTreeMap<i64, f64>,
}

impl Buffer {
    /// Adds a point or replaces the one with its timestamp. Returns whether the timestamp is new.
    fn insert(&mut self, point: &Point) -> bool {
        let &Point { timestamp, value } = point;
        if self.timestamps.last().is_none_or(|&last| last < timestamp) {
            self.timestamps.push(timestamp);
            self.values.push(value);
            return true;
        }
        if let Ok(position) = self.timestamps.binary_search(&timestamp) {
            self.values[position] = value;
            return false;
        }
        self.late.insert(timestamp, value).is_none()
    }

    fn read(&self, start: i64, end: i64, output: &mut Vec<Point>) {
        let from = self.timestamps.partition_point(|&time| time < start);
        let until = self.timestamps.partition_point(|&time| time <= end);
        let timestamps = &self.timestamps[from..until];
        let in_order = timestamps.iter().zip(&self.values[from..until]);
        output.extend(
            in_order
                .chain(self.late.range(start..=end))
                .map(|(&timestamp, &value)| Point::new(timestamp, value)),
        );
    }

    fn bytes(&self) -> usize {
        self.timestamps.capacity() * size_of::<i64>()
            + self.values.capacity() * size_of::<f64>()
            + self.late.len() * LATE_POINT_BYTES
    }
}

/// Sorts points that were read from several segments, oldest segment first. Of those with the same
/// timestamp, only the one from the newest segment remains.
pub fn merge(points: &mut Vec<Point>) {
    let is_merged = |pair: &[Point]| pair[0].timestamp < pair[1].timestamp;
    if points.windows(2).all(is_merged) {
        return;
    }
    // This sort keeps the order of equal timestamps, and is fast when its input is mostly sorted.
    points.sort_by_key(|point| point.timestamp);
    points.dedup_by(|newer, kept| {
        let is_same = newer.timestamp == kept.timestamp;
        if is_same {
            kept.value = newer.value;
        }
        is_same
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nova_types::{Point, SeriesId};
    use proptest::prelude::*;

    use super::{Memory, MemoryLimits, merge};

    fn read(memory: &Memory, id: SeriesId, start: i64, end: i64) -> Vec<Point> {
        let mut points = Vec::new();
        for segment in memory.sealed() {
            segment.read(id, start, end, &mut points);
        }
        memory.active().read(id, start, end, &mut points);
        merge(&mut points);
        points
    }

    fn timestamp() -> impl Strategy<Value = i64> {
        prop_oneof![
            8 => 0_i64..60,
            1 => Just(i64::MIN),
            1 => Just(i64::MAX),
        ]
    }

    proptest! {
        /// Whatever the order of writes and wherever segments are sealed, reads return what one
        /// ordered map per series would.
        #[test]
        fn matches_an_ordered_map(
            writes in prop::collection::vec((0_u64..3, timestamp(), -9_i32..9), 0..300),
            segment_points in 1_usize..80,
            ranges in prop::collection::vec((timestamp(), timestamp()), 1..20),
        ) {
            let limits = MemoryLimits { segment_points, ..MemoryLimits::default() };
            let mut memory = Memory::new(limits);
            let mut expected: BTreeMap<(u64, i64), f64> = BTreeMap::new();
            for (id, timestamp, value) in writes {
                let value = f64::from(value);
                memory.insert([(SeriesId(id), Point::new(timestamp, value))]);
                expected.insert((id, timestamp), value);
                prop_assert!(memory.active().points < segment_points);
            }
            for id in 0..3 {
                for &(start, end) in &ranges {
                    let (start, end) = (start.min(end), start.max(end));
                    let points: Vec<_> = expected
                        .range((id, start)..=(id, end))
                        .map(|(&(_, timestamp), &value)| Point::new(timestamp, value))
                        .collect();
                    prop_assert_eq!(read(&memory, SeriesId(id), start, end), points);
                }
            }
        }
    }

    #[test]
    fn a_sealed_segment_does_not_change() {
        let limits = MemoryLimits {
            segment_points: 2,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        let id = SeriesId(0);
        let point = |timestamp, value| (id, Point::new(timestamp, value));
        memory.insert([point(1, 1.0), point(2, 1.0)]);
        let sealed = memory.sealed();
        assert_eq!(sealed.len(), 1);

        memory.insert([point(1, 9.0)]);
        let mut before = Vec::new();
        sealed[0].read(id, 0, 9, &mut before);
        assert_eq!(before, [Point::new(1, 1.0), Point::new(2, 1.0)]);
        assert_eq!(
            read(&memory, id, 0, 9),
            [Point::new(1, 9.0), Point::new(2, 1.0)]
        );
    }

    #[test]
    fn segments_are_sealed_by_size() {
        let limits = MemoryLimits {
            segment_bytes: 64 * 1024,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        for timestamp in 0..100_000 {
            // Half of the points arrive late.
            let timestamp = if timestamp % 2 == 0 {
                timestamp
            } else {
                -timestamp
            };
            memory.insert([(SeriesId(0), Point::new(timestamp, 1.0))]);
            // A buffer that doubles can pass the limit by as much again.
            assert!(memory.active().bytes() < 2 * limits.segment_bytes);
        }
        assert!(memory.sealed().len() > 20);
        assert_eq!(memory.points(), 100_000);
        assert!(memory.bytes() >= 100_000 * 16);
    }

    #[test]
    fn sealed_segments_have_no_unused_space() {
        let limits = MemoryLimits {
            segment_bytes: 64 * 1024,
            ..MemoryLimits::default()
        };
        let mut memory = Memory::new(limits);
        for timestamp in 0..100_000 {
            memory.insert([(SeriesId(0), Point::new(timestamp, 1.0))]);
        }
        // 16 bytes for each point, and a little for each segment and the active one.
        assert!(memory.bytes() < 1_800_000, "{}", memory.bytes());
    }
}
