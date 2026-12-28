//! Points that were sent in one request, which can be more than one record of the log holds.

use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{BuildHasher, BuildHasherDefault, RandomState},
    ops::Range,
    sync::{Arc, Weak},
};

use nova_engine::PreparedWrite;
use nova_protocol::{ParseError, parse_point};
use nova_types::{IdHasher, Point, SeriesKey};

use super::{
    known::{Known, KnownSeries},
    store::{Piece, Source},
};
use crate::commands::Refusal;

/// Most texts for which the series is remembered while lines are read. The others are read again each time.
const MAX_KNOWN: usize = 4096;

/// Points of several series.
///
/// A series with many short labels would take far more memory than the request had. So there is only its text, until a
/// part with it is stored.
#[derive(Debug, Default)]
pub struct Points {
    /// The names of all series, without anything between them.
    names: String,
    series: Vec<Series>,
    /// Those of a series are next to each other, in the order of their times. No time is there twice.
    all: Vec<(u32, Point)>,
    /// Where series can be found without reading their names again.
    known: Option<Arc<KnownSeries>>,
}

#[derive(Debug)]
struct Series {
    /// Where its name ends. It starts where that of the one before ends.
    end: usize,
    /// How many bytes of a record one of its points takes.
    size: u32,
    /// The series that was read, while the series that recent requests named keep it. So its name isn't read again.
    known: Weak<Known>,
}

/// Estimates how much memory it takes to read points from a text, and to keep them.
pub fn memory_for(text: &str, is_json: bool) -> usize {
    /// What [`Builder::finish`] needs for one, if each is the only one of its series and half of the space of a vector
    /// isn't used. A series that is no longer known still has a little memory until the points are stored.
    const POINT: usize =
        2 * size_of::<(u32, Point)>() + size_of::<Series>() + size_of::<Known>() + 32;
    /// The fewest bytes that a point takes, as in `a 1` and the line after it, or `[1,1],` in JSON.
    const SHORTEST_POINT: usize = 4;
    // There is a comma in each point, and one between two of them.
    let points = if is_json {
        count(text, b',') / 2
    } else {
        count(text, b'\n')
    };
    // Empty lines, or commas alone, have no points.
    let points = points.min(text.len() / SHORTEST_POINT);
    2 * text.len() + (points + 1) * POINT
}

/// Counts a byte in a text, eight bytes at a time.
fn count(text: &str, byte: u8) -> usize {
    const LOW: u64 = u64::from_ne_bytes([0x7f; 8]);
    let pattern = u64::from_ne_bytes([byte; 8]);
    let mut chunks = text.as_bytes().chunks_exact(8);
    let mut count = 0;
    for chunk in &mut chunks {
        let eight: [u8; 8] = chunk.try_into().expect("a chunk has eight bytes");
        let differences = u64::from_ne_bytes(eight) ^ pattern;
        // The highest bit of each byte is set unless the byte is zero, without carrying into the next one.
        let nonzero = ((differences & LOW) + LOW) | differences;
        count += (!nonzero & !LOW).count_ones() as usize;
    }
    let rest = chunks.remainder().iter();
    count + rest.map(|&other| usize::from(other == byte)).sum::<usize>()
}

/// Why nothing of a request can be stored.
#[derive(Debug)]
pub struct Malformed {
    pub refusal: Refusal,
    /// Counted from 1.
    pub line: usize,
}

/// Reads one point from each line. Empty lines are ignored.
pub fn parse_lines(text: &str) -> Result<Points, Malformed> {
    read_lines(text, None)
}

/// Reads one point from each line, and finds series in `known` that recent requests named. Empty lines are ignored.
pub fn read_lines(text: &str, known: Option<Arc<KnownSeries>>) -> Result<Points, Malformed> {
    // Lines are rarely shorter than this, and a little more room costs less than growing.
    let lines = text.len() / 24;
    let mut builder = Builder::with_capacity(lines, text.len());
    // Often, a request has points of a series more than once. The hash of a name is worked out once for both tables.
    let mut written: HashMap<u64, (&str, u32), BuildHasherDefault<IdHasher>> =
        HashMap::with_capacity_and_hasher(lines.min(MAX_KNOWN), BuildHasherDefault::default());
    let hasher = RandomState::new();
    let hash_of = |text: &str| {
        known
            .as_ref()
            .map_or_else(|| hasher.hash_one(text), |known| known.hash(text))
    };
    let hash_of = &hash_of;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let mut read = || -> Result<(), Refusal> {
            // The time and the value are the last two words, and neither can hold a space. So a series that was read
            // before is found without reading its name word by word. Any other line is read in full, which also says
            // what is wrong with it.
            if let Some((text, point)) = read_from_end(line) {
                let hash = hash_of(text);
                let series = match written.get(&hash) {
                    Some(&(other, series)) if other == text => Some(series),
                    _ => known
                        .as_ref()
                        .and_then(|known| {
                            known.with_hashed(hash, text, |found| {
                                builder.known(found, text, hash, hash_of)
                            })
                        })
                        .inspect(|&series| remember(&mut written, hash, text, series)),
                };
                if let Some(series) = series {
                    builder.add(series, point);
                    return Ok(());
                }
            }
            let (text, point) = parse_point(line)?;
            let hash = hash_of(text);
            let series = match written.get(&hash) {
                Some(&(other, series)) if other == text => series,
                _ => {
                    let series = if let Some(known) = &known {
                        known.read_hashed(hash, text, |known| {
                            builder.known(known, text, hash, hash_of)
                        })?
                    } else {
                        let read = Known::read(text)?;
                        let name_hash = hash_of(&read.name);
                        builder.add_series(&read, Weak::new(), name_hash)
                    };
                    remember(&mut written, hash, text, series);
                    series
                }
            };
            builder.add(series, point);
            Ok(())
        };
        read().map_err(|refusal| Malformed {
            refusal,
            line: index + 1,
        })?;
    }
    let mut points = builder.finish();
    points.known = known;
    Ok(points)
}

/// Notes the number of a series that a text named in this request.
fn remember<'a>(
    written: &mut HashMap<u64, (&'a str, u32), BuildHasherDefault<IdHasher>>,
    hash: u64,
    text: &'a str,
    series: u32,
) {
    if written.len() == MAX_KNOWN {
        written.clear();
    }
    written.insert(hash, (text, series));
}

/// Reads the time and the value from the end of a line, and returns what is before them as the name of a series.
/// Returns `None` if they aren't numbers, which reading the line in full then explains.
fn read_from_end(line: &str) -> Option<(&str, Point)> {
    let (rest, value) = line.rsplit_once(|c: char| c.is_ascii_whitespace())?;
    let (text, timestamp) = rest
        .trim_ascii_end()
        .rsplit_once(|c: char| c.is_ascii_whitespace())?;
    let text = text.trim_ascii_end();
    let point = Point::new(timestamp.parse().ok()?, value.parse().ok()?);
    (!text.is_empty()).then_some((text, point))
}

/// Collects points in any order.
#[derive(Default)]
pub struct Builder {
    points: Points,
    /// The hash of the name of each series.
    hashes: Vec<u64>,
    hasher: RandomState,
}

impl Builder {
    /// Has room for about as many points and bytes of names.
    fn with_capacity(points: usize, name_bytes: usize) -> Self {
        let mut builder = Self::default();
        builder.points.names.reserve(name_bytes);
        builder.points.series.reserve(points);
        builder.points.all.reserve(points);
        builder.hashes.reserve(points);
        builder
    }

    /// Returns a number for a series, which can have several. Fails if no point of it can be stored.
    pub fn series(&mut self, key: &SeriesKey) -> Result<u32, Refusal> {
        let known = Known::of(key.clone())?;
        let hash = self.hasher.hash_one(&*known.name);
        Ok(self.add_series(&known, Weak::new(), hash))
    }

    /// Returns a number for a series that recent requests named, which can have several. It was found by a text with
    /// a hash, and `hash_of` gives the hash of any other text.
    fn known(
        &mut self,
        known: &Arc<Known>,
        text: &str,
        hash: u64,
        hash_of: impl Fn(&str) -> u64,
    ) -> u32 {
        let hash = if *known.name == *text {
            hash
        } else {
            hash_of(&known.name)
        };
        self.add_series(known, Arc::downgrade(known), hash)
    }

    /// Returns a number for a series that can be stored, which can have several.
    fn add_series(&mut self, known: &Known, kept: Weak<Known>, hash: u64) -> u32 {
        let Points { names, series, .. } = &mut self.points;
        let number = u32::try_from(series.len()).unwrap_or(u32::MAX);
        names.push_str(&known.name);
        series.push(Series {
            end: names.len(),
            size: known.size,
            known: kept,
        });
        self.hashes.push(hash);
        number
    }

    /// Adds a point to the series with a number from [`Self::series`].
    pub fn add(&mut self, series: u32, point: Point) {
        self.points.all.push((series, point));
    }

    /// Of several points with the same time, the last one stays.
    pub fn finish(self) -> Points {
        let Self {
            mut points, hashes, ..
        } = self;
        // Each series gets the first of its numbers.
        let numbers = first_numbers(&points, &hashes);
        for (series, _) in &mut points.all {
            *series = numbers[*series as usize];
        }
        let place = |(series, point): &(u32, Point)| (*series, point.timestamp);
        points.all.sort_by_key(place);
        points.all.dedup_by(|later, earlier| {
            let is_same = place(later) == place(earlier);
            if is_same {
                std::mem::swap(later, earlier);
            }
            is_same
        });
        points
    }
}

/// Gives each series the first of the numbers that its name has.
fn first_numbers(points: &Points, hashes: &[u64]) -> Vec<u32> {
    let mut numbers: Vec<u32> = (0..).take(points.series.len()).collect();
    let mut first: HashMap<u64, u32, BuildHasherDefault<IdHasher>> =
        HashMap::with_capacity_and_hasher(numbers.len(), BuildHasherDefault::default());
    for (number, &hash) in (0..).zip(hashes) {
        match first.entry(hash) {
            Entry::Vacant(entry) => {
                entry.insert(number);
            }
            Entry::Occupied(entry) => {
                let earlier = *entry.get();
                // Two names with one hash are so rare that sorting the names then costs nothing that matters.
                if points.name(earlier) != points.name(number) {
                    return sorted_first_numbers(points);
                }
                numbers[number as usize] = earlier;
            }
        }
    }
    numbers
}

/// Does the same as [`first_numbers`] by sorting the names.
fn sorted_first_numbers(points: &Points) -> Vec<u32> {
    let mut numbers: Vec<u32> = (0..).take(points.series.len()).collect();
    let mut order = numbers.clone();
    order.sort_unstable_by_key(|&number| (points.name(number), number));
    for same in order.chunk_by(|&one, &next| points.name(one) == points.name(next)) {
        for &number in same {
            numbers[number as usize] = same[0];
        }
    }
    numbers
}

impl Points {
    /// Returns the name of a series.
    fn name(&self, number: u32) -> &str {
        let number = number as usize;
        let start = number
            .checked_sub(1)
            .map_or(0, |before| self.series[before].end);
        &self.names[start..self.series[number].end]
    }

    /// Returns the metric of each series, as often as there are series.
    pub fn metrics(&self) -> impl Iterator<Item = &str> {
        let numbers = 0..u32::try_from(self.series.len()).unwrap_or(u32::MAX);
        // Nova writes a name with its metric first, which has no braces.
        numbers.map(|number| self.name(number).split('{').next().unwrap_or_default())
    }

    /// Returns what [`parse_lines`] could have read these from.
    pub fn to_lines(&self) -> Vec<String> {
        let all = self.all.iter().map(|(series, point)| {
            let name = self.name(*series);
            format!("{name} {} {}", point.timestamp, point.value)
        });
        all.collect()
    }

    /// Returns the points in parts that can be stored.
    pub fn stored(&self) -> impl Source<Part = Range<usize>> {
        Stored {
            points: self,
            parts: self.parts(),
        }
    }

    /// Panics if these can't be stored, or if reading them from lines would give others.
    pub fn check(&self) {
        let lines = self.to_lines();
        let again = parse_lines(&lines.join("\n")).map(|points| points.to_lines());
        assert_eq!(again.ok(), Some(lines));
        let mut next = 0;
        for part in self.parts() {
            assert_eq!(part.start, next);
            next = part.end;
            assert!(self.prepare(part).is_ok());
        }
        assert_eq!(next, self.all.len());
    }

    /// Divides the points, so that each part fits into a record.
    fn parts(&self) -> impl Iterator<Item = Range<usize>> {
        let mut start = 0;
        std::iter::from_fn(move || {
            let mut left = PreparedWrite::MAX_BATCH_BYTES;
            let rest = self.all[start..].iter();
            let fitting = rest.take_while(|(series, _)| {
                let size = self.series[*series as usize].size as usize;
                let fits = size <= left;
                left = left.saturating_sub(size);
                fits
            });
            let part = start..start + fitting.count();
            start = part.end;
            (!part.is_empty()).then_some(part)
        })
    }

    fn prepare(&self, part: Range<usize>) -> Result<PreparedWrite, Refusal> {
        let mut records = Vec::with_capacity(part.len());
        let mut hints = Vec::new();
        for points in self.all[part].chunk_by(|one, next| one.0 == next.0) {
            let number = points[0].0;
            let shared = |known: &Arc<Known>| (known.key.clone(), Arc::clone(&known.hint));
            let found = self.series[number as usize].known.upgrade();
            let found = found.as_ref().map(shared).or_else(|| {
                let known = self.known.as_ref()?;
                known.with(self.name(number), shared)
            });
            let key: SeriesKey = match found {
                Some((key, hint)) => {
                    hints.push((records.len(), hint));
                    key
                }
                None => self.name(number).parse().map_err(ParseError::from)?,
            };
            let (last, earlier) = points.split_last().expect("a group is never empty");
            records.extend(
                earlier
                    .iter()
                    .map(|(_, point)| (key.clone(), point.clone())),
            );
            records.push((key, last.1.clone()));
        }
        Ok(PreparedWrite::batch(records)?.hinted(hints))
    }
}

struct Stored<'a, I> {
    points: &'a Points,
    parts: I,
}

impl<I: Iterator<Item = Range<usize>>> Source for Stored<'_, I> {
    type Part = Range<usize>;

    fn next(&mut self) -> Option<Piece<Range<usize>>> {
        self.parts.next().map(|part| self.piece(part))
    }

    fn series(&self, part: &Range<usize>) -> Vec<Piece<Range<usize>>> {
        let mut start = part.start;
        let series = self.points.all[part.clone()].chunk_by(|one, next| one.0 == next.0);
        let pieces = series.map(|series| {
            let range = start..start + series.len();
            start = range.end;
            self.piece(range)
        });
        pieces.collect()
    }
}

impl<I> Stored<'_, I> {
    fn piece(&self, part: Range<usize>) -> Piece<Range<usize>> {
        Piece {
            points: part.len(),
            write: self.points.prepare(part.clone()),
            part,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_lines;

    #[test]
    fn the_last_value_of_a_time_stays() {
        let text = "\ncpu 5 1\r\n mem{b=\"2\",a=\"1\"}  5 2 \n\n  \ncpu 4 3\ncpu 5 4\nmem{a=\"1\",b=\"2\"} 5 NaN\ncpu 5 6";
        let points = parse_lines(text).unwrap();
        let expected = ["cpu 4 3", "cpu 5 6", "mem{a=\"1\",b=\"2\"} 5 NaN"];
        assert_eq!(points.to_lines(), expected);
        assert!(parse_lines("\n \n").unwrap().all.is_empty());
    }

    /// Names are only remembered for some time, and their labels can be in any order.
    #[test]
    fn many_series_stay_apart() {
        let lines = |value: usize| {
            (0..2 * super::MAX_KNOWN).map(move |number| match value {
                0 => format!("cpu{{a=\"{number}\",b=\"1\"}} {number} 0\n"),
                _ => format!("cpu{{b=\"1\",a=\"{number}\"}} {number} {value}\n"),
            })
        };
        let text: String = lines(0).chain(lines(1)).chain(lines(2)).collect();
        let points = parse_lines(&text).unwrap();
        points.check();
        let expected = (0..2 * super::MAX_KNOWN)
            .map(|number| format!("cpu{{a=\"{number}\",b=\"1\"}} {number} 2"));
        assert!(points.to_lines().into_iter().eq(expected));
    }

    /// Otherwise, many requests could take far more memory than is meant for them.
    #[test]
    fn the_memory_for_points_is_estimated() {
        let labels: Vec<_> = ('a'..='z').map(|name| format!("{name}=\"1\"")).collect();
        let labels = labels.join(",");
        let lines = |count: usize, line: &dyn Fn(usize) -> String| -> String {
            let lines: Vec<_> = (0..count).map(line).collect();
            lines.join("\n")
        };
        let texts = [
            lines(10_000, &|number| format!("m{number} 1 1")),
            lines(1_000, &|number| format!("m{number}{{{labels}}} 1 1")),
            lines(10_000, &|time| format!("m {time} 1")),
            String::new(),
        ];
        for text in texts {
            let points = parse_lines(&text).unwrap();
            let memory = points.names.capacity()
                + points.series.capacity() * size_of::<super::Series>()
                + points.all.capacity() * size_of::<(u32, super::Point)>();
            let expected = super::memory_for(&text, false);
            assert!(memory <= expected, "{memory} {expected}");
            assert!(expected <= 2 * text.len() + 200 * (text.lines().count() + 1));
        }
        // A text without points takes no more than one with as many as can be in it.
        let most = super::memory_for(&"a 1\n".repeat(1 << 16), false);
        for (text, is_json) in [("\n", false), (" \n", false), (",", true)] {
            let text = text.repeat((1 << 18) / text.len());
            assert!(
                super::memory_for(&text, is_json) <= most,
                "{:?}",
                &text[..1]
            );
        }
    }

    /// Two names can have one hash, and then they are still told apart.
    #[test]
    fn names_with_one_hash_are_told_apart() {
        let mut builder = super::Builder::default();
        let names = ["b", "a", "b", "c", "a"];
        let numbers: Vec<u32> = names
            .iter()
            .map(|name| {
                let known = super::Known::read(name).unwrap();
                builder.add_series(&known, std::sync::Weak::new(), 7)
            })
            .collect();
        for (&number, time) in numbers.iter().zip(1..) {
            builder.add(number, super::Point::new(time, 1.0));
        }
        let points = builder.finish();
        let firsts: Vec<_> = points.all.iter().map(|(series, _)| *series).collect();
        assert_eq!(firsts, [0, 0, 1, 1, 3]);
    }

    #[test]
    fn bytes_are_counted() {
        let text = "a\nbb\n\n\u{e9}\u{2028}\n,0\n\n\n\n\n\nx";
        for start in 0..text.len() {
            let Some(text) = text.get(start..) else {
                continue;
            };
            for byte in [b'\n', b',', 0x80, 0xa8, 0] {
                let expected = text.bytes().filter(|&other| other == byte).count();
                assert_eq!(super::count(text, byte), expected, "{text:?} {byte}");
            }
        }
    }

    #[test]
    fn errors_name_the_line() {
        for (text, code, line) in [
            ("cpu 1 2\n\ncpu 1", "WRONG_ARITY", 3),
            ("cpu 1 2 3", "WRONG_ARITY", 1),
            ("cpu now 2", "INVALID_NUMBER", 1),
            ("cpu 1 2\ncpu 1 x", "INVALID_NUMBER", 2),
            ("a/b 1 2", "INVALID_METRIC", 1),
            ("cpu{a=1} 1 2", "INVALID_LABELS", 1),
            ("cpu{__name__=\"a\"} 1 2", "INVALID_LABELS", 1),
        ] {
            let error = parse_lines(text).unwrap_err();
            assert_eq!((error.refusal.code, error.line), (code, line), "{text}");
        }
    }

    #[test]
    fn every_part_fits_into_a_record() {
        let long = "x".repeat(200);
        let labels: Vec<_> = ('a'..='z')
            .map(|name| format!("{name}=\"{long}\""))
            .collect();
        let many =
            (0..10_000).map(|time| format!("cpu {time} 1\nm{{host=\"{}\"}} {time} 2", time % 7));
        let large = (0..9).map(|time| format!("large{{{}}} {time} 3", labels.join(",")));
        let text: Vec<_> = many.chain(large).collect();
        let points = parse_lines(&text.join("\n")).unwrap();
        points.check();
        assert_eq!(points.all.len(), 20_009);
        assert!(points.parts().count() > 10);
    }
}
