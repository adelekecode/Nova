//! The file of notes about points that can't be read: the gaps of a database.
//!
//! Nova doesn't change a damaged segment. It writes a note that says which of its points are lost, and queries leave
//! them out and say so. After the header, the file holds each note as follows, and a checksum of all notes ends it:
//!
//! | Field | Bytes |
//! | --- | --- |
//! | Number of the segment | 8 |
//! | Where the block starts in the file, or `u64::MAX` if it isn't known | 8 |
//! | What is wrong, see [`GapFault`] | 1 |
//! | Whether the note is for one series, 0 or 1 | 1 |
//! | If so, the metric, the number of labels, and each name and value: each text as a `u32` length and UTF-8 | |
//! | First and last time in milliseconds, as `i64` | 16 |
//! | Most points that can be lost | 8 |
//! | When Nova noticed, in Unix milliseconds | 8 |
//! | Whether the index still says what the block held, 0 or 1 | 1 |
//! | If so, its count as a `u64`, and its sum, minimum, maximum, and last value as `f64` | 40 |

use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nova_types::{LabelSet, MetricName, SeriesKey};

use crate::{
    StorageError,
    files::UnpublishedFile,
    format::{self, ByteReader, HEADER_BYTES},
};

pub const FILE_NAME: &str = "GAPS";
const MAGIC: [u8; 4] = *b"NVGP";
pub(crate) const VERSION: u32 = 1;
/// The most notes that a database keeps. Beyond that, the engine joins notes into wider ones.
pub const MAX_GAPS: usize = 10_000;
/// The longest file of notes, which bounds the memory that reading it can use. [`Gap::stored_bytes`] says how much of
/// it a note takes.
pub const MAX_GAPS_BYTES: u64 = 64 * 1024 * 1024;
/// What the file has besides its notes: the header, the generation, and the checksum.
pub const GAPS_FILE_BYTES: u64 = HEADER_BYTES as u64 + 8 + 4;
const UNKNOWN_BLOCK: u64 = u64::MAX;

/// Points of a segment that can't be read.
#[derive(Clone, Debug, PartialEq)]
pub struct Gap {
    /// The number of the segment.
    pub segment: u64,
    /// Where the block starts in the file, if it is known.
    pub block: Option<u64>,
    pub fault: GapFault,
    /// The series, or `None` for every series of the segment.
    pub series: Option<SeriesKey>,
    /// The first time that can be lost, in milliseconds.
    pub start: i64,
    /// The last time that can be lost, in milliseconds.
    pub end: i64,
    /// The most points that can be lost.
    pub points: u64,
    /// When Nova noticed, in Unix milliseconds.
    pub noticed_ms: i64,
    /// What the index says about a lost block, if it still can.
    pub summary: Option<GapSummary>,
}

/// What is wrong.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GapFault {
    /// The bytes of a block don't match their checksum, or can't be decoded.
    Damaged = 1,
    /// The disk can't read a block.
    Unreadable = 2,
    /// The file ends before a block.
    Missing = 3,
    /// The segment can't be opened, and its index is known only from its copy, if at all.
    Unusable = 4,
}

impl GapFault {
    const ALL: [Self; 4] = [
        Self::Damaged,
        Self::Unreadable,
        Self::Missing,
        Self::Unusable,
    ];

    /// Returns a word for it, for logs and answers.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Damaged => "damaged",
            Self::Unreadable => "unreadable",
            Self::Missing => "missing",
            Self::Unusable => "unusable",
        }
    }
}

/// What the index of a segment says about a block. Sums, counts, minimums, and maximums of whole periods can still
/// be right with it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GapSummary {
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub last: f64,
}

/// Reads the notes in a directory, and the number that their last store gave them. There are none, with the number 0,
/// if the file does not exist.
///
/// # Errors
///
/// Returns an error if the file is damaged, has an unsupported version, or cannot be read. Without its notes, queries
/// would give wrong sums without saying so.
pub fn load_gaps(directory: &Path) -> Result<(u64, Vec<Gap>), StorageError> {
    let path = gaps_path(directory);
    let len = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(error) => return Err(StorageError::io(&path, error)),
    };
    if len > MAX_GAPS_BYTES {
        return Err(StorageError::damaged(&path, "file is too long"));
    }
    let bytes = fs::read(&path).map_err(|error| StorageError::io(&path, error))?;
    decode(&path, &bytes)
}

/// Atomically and durably replaces the notes in a directory. Each store gives them a higher number, its generation,
/// so that of two copies the newer one can be told.
///
/// # Errors
///
/// Returns [`StorageError::InvalidInput`] if there are more than [`MAX_GAPS`] or they are too large, and another error
/// if they cannot be written. The earlier notes are then still in place, unless only the last step failed. In that
/// case, either may be found after a restart.
pub fn store_gaps(directory: &Path, generation: u64, gaps: &[Gap]) -> Result<(), StorageError> {
    if gaps.len() > MAX_GAPS {
        return Err(StorageError::InvalidInput(
            "there are too many notes of gaps",
        ));
    }
    let bytes = encode(generation, gaps)
        .filter(|bytes| bytes.len() as u64 <= MAX_GAPS_BYTES)
        .ok_or(StorageError::InvalidInput(
            "the notes of gaps are too large",
        ))?;
    let mut file = UnpublishedFile::create(gaps_path(directory))?;
    file.write(&bytes)?;
    file.publish()
}

impl Gap {
    /// Returns how many bytes the note takes in the file.
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        let text = |text: &str| 4 + text.len() as u64;
        let series = self.series.as_ref().map_or(0, |series| {
            let labels = series
                .labels
                .iter()
                .map(|(name, value)| text(name) + text(value));
            text(series.metric.as_str()) + 4 + labels.sum::<u64>()
        });
        let summary = if self.summary.is_some() { 40 } else { 0 };
        8 + 8 + 1 + 1 + series + 16 + 8 + 8 + 1 + summary
    }
}

/// What notes say about each series of each segment, to find notes that say nothing more than others.
#[derive(Debug, Default)]
pub struct Covered(HashMap<(u64, SeriesKey), Vec<(i64, i64)>>);

impl Covered {
    /// Collects what these notes say about single series. Notes about all series of a segment count for nothing here.
    pub fn by<'a>(notes: impl IntoIterator<Item = &'a Gap>) -> Self {
        let mut times: HashMap<_, Vec<_>> = HashMap::new();
        for note in notes {
            if let Some(key) = &note.series {
                let entry = times.entry((note.segment, key.clone())).or_default();
                entry.push((note.start, note.end));
            }
        }
        for spans in times.values_mut() {
            spans.sort_unstable();
        }
        Self(times)
    }

    /// Returns whether the notes say at least what this one says: about its segment and its series, in all of its time.
    #[must_use]
    pub fn covers(&self, note: &Gap) -> bool {
        let Some(key) = &note.series else {
            return false;
        };
        self.0
            .get(&(note.segment, key.clone()))
            .is_some_and(|spans| spans_cover(spans, note.start, note.end))
    }
}

/// Returns whether spans of time, in ascending order of their starts, cover all of `start..=end`.
fn spans_cover(spans: &[(i64, i64)], start: i64, end: i64) -> bool {
    // The first time that nothing covers yet.
    let mut next = start;
    for &(from, to) in spans {
        if from > next {
            break;
        }
        match to.checked_add(1) {
            Some(after) => next = next.max(after),
            None => return true,
        }
        if next > end {
            return true;
        }
    }
    next > end
}

/// Returns the notes of `notes` that say that points are lacking which `own` doesn't say are lacking, by series and
/// time, whatever the segments: two databases with the same points keep them in segments of their own. A note about one
/// series is covered by notes about it or about all series, and a note about all series only by notes about all series.
/// Notes of another database, as those of a copy, can be compared with a database's own this way.
#[must_use]
pub fn uncovered<'a>(notes: &'a [Gap], own: &[Gap]) -> Vec<&'a Gap> {
    let mut times: HashMap<Option<&SeriesKey>, Vec<(i64, i64)>> = HashMap::new();
    for note in own {
        let entry = times.entry(note.series.as_ref()).or_default();
        entry.push((note.start, note.end));
    }
    let all = times.remove(&None).unwrap_or_default();
    notes
        .iter()
        .filter(|note| {
            let mut spans = all.clone();
            if let Some(key) = &note.series {
                spans.extend(times.get(&Some(key)).into_iter().flatten());
            }
            spans.sort_unstable();
            !spans_cover(&spans, note.start, note.end)
        })
        .collect()
}

/// Returns whether a note without a block only repeats what notes of blocks say, so that it can go: its segment can be
/// read, and `blocks`, the notes of blocks, cover its series in all of its time. A repair that was cut short leaves
/// such notes, and the next one notes the same again.
///
/// Any other note without a block of a segment that can be read stays. The notes of blocks that didn't fit into the file
/// become such notes, and joined notes take the highest number of those that they join. `readable` is in ascending
/// order.
#[must_use]
pub fn repeats_blocks(note: &Gap, blocks: &Covered, readable: &[u64]) -> bool {
    note.block.is_none() && readable.binary_search(&note.segment).is_ok() && blocks.covers(note)
}

/// Returns where the notes of a database are.
#[must_use]
pub fn gaps_path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

fn encode(generation: u64, gaps: &[Gap]) -> Option<Vec<u8>> {
    let mut bytes = format::header(MAGIC, VERSION).to_vec();
    bytes.extend_from_slice(&generation.to_le_bytes());
    for gap in gaps {
        bytes.extend_from_slice(&gap.segment.to_le_bytes());
        bytes.extend_from_slice(&gap.block.unwrap_or(UNKNOWN_BLOCK).to_le_bytes());
        bytes.push(gap.fault as u8);
        bytes.push(u8::from(gap.series.is_some()));
        if let Some(series) = &gap.series {
            encode_text(&mut bytes, series.metric.as_str())?;
            bytes.extend_from_slice(&u32::try_from(series.labels.len()).ok()?.to_le_bytes());
            for (name, value) in series.labels.iter() {
                encode_text(&mut bytes, name)?;
                encode_text(&mut bytes, value)?;
            }
        }
        for number in [gap.start, gap.end] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        bytes.extend_from_slice(&gap.points.to_le_bytes());
        bytes.extend_from_slice(&gap.noticed_ms.to_le_bytes());
        bytes.push(u8::from(gap.summary.is_some()));
        if let Some(summary) = gap.summary {
            bytes.extend_from_slice(&summary.count.to_le_bytes());
            for value in [summary.sum, summary.min, summary.max, summary.last] {
                bytes.extend_from_slice(&value.to_bits().to_le_bytes());
            }
        }
    }
    let checksum = crc32fast::hash(&bytes[HEADER_BYTES..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    Some(bytes)
}

fn encode_text(bytes: &mut Vec<u8>, text: &str) -> Option<()> {
    bytes.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
    Some(())
}

fn decode(path: &Path, bytes: &[u8]) -> Result<(u64, Vec<Gap>), StorageError> {
    let damaged = |reason| StorageError::damaged(path, reason);
    let (header, rest) = bytes
        .split_first_chunk::<HEADER_BYTES>()
        .ok_or_else(|| damaged("file is too short to hold notes of gaps"))?;
    format::check_header(path, *header, MAGIC, &[VERSION])?;
    let (body, checksum) = rest
        .split_last_chunk::<4>()
        .ok_or_else(|| damaged("file is too short to hold notes of gaps"))?;
    if crc32fast::hash(body) != u32::from_le_bytes(*checksum) {
        return Err(damaged("checksum mismatch"));
    }
    let (generation, body) = body
        .split_first_chunk::<8>()
        .ok_or_else(|| damaged("file is too short to hold notes of gaps"))?;
    let gaps = decode_body(body).map_err(damaged)?;
    Ok((u64::from_le_bytes(*generation), gaps))
}

fn decode_body(body: &[u8]) -> Result<Vec<Gap>, &'static str> {
    let mut reader = ByteReader::new(body);
    let mut gaps = Vec::new();
    while !reader.is_empty() {
        if gaps.len() == MAX_GAPS {
            return Err("there are too many notes of gaps");
        }
        let segment = reader.u64()?;
        let block = Some(reader.u64()?).filter(|&block| block != UNKNOWN_BLOCK);
        let [fault] = reader.array()?;
        let fault = GapFault::ALL
            .into_iter()
            .find(|known| *known as u8 == fault)
            .ok_or("a note has an unknown fault")?;
        let series = match reader.array()? {
            [0] => None,
            [1] => Some(decode_key(&mut reader)?),
            _ => return Err("a note says neither yes nor no about its series"),
        };
        let (start, end) = (reader.i64()?, reader.i64()?);
        if start > end {
            return Err("a note ends before it starts");
        }
        let points = reader.u64()?;
        let noticed_ms = reader.i64()?;
        let summary = match reader.array()? {
            [0] => None,
            [1] => Some(GapSummary {
                count: reader.u64()?,
                sum: f64::from_bits(reader.u64()?),
                min: f64::from_bits(reader.u64()?),
                max: f64::from_bits(reader.u64()?),
                last: f64::from_bits(reader.u64()?),
            }),
            _ => return Err("a note says neither yes nor no about its summary"),
        };
        gaps.push(Gap {
            segment,
            block,
            fault,
            series,
            start,
            end,
            points,
            noticed_ms,
            summary,
        });
    }
    Ok(gaps)
}

fn decode_key(reader: &mut ByteReader<'_>) -> Result<SeriesKey, &'static str> {
    let metric = MetricName::new(decode_text(reader)?).map_err(|_| "invalid metric name")?;
    let count = reader.u32()?;
    let mut labels = Vec::new();
    for _ in 0..count {
        labels.push((decode_text(reader)?, decode_text(reader)?));
    }
    let labels = LabelSet::new(labels).map_err(|_| "invalid labels")?;
    Ok(SeriesKey::new(metric, labels))
}

fn decode_text<'a>(reader: &mut ByteReader<'a>) -> Result<&'a str, &'static str> {
    let len = usize::try_from(reader.u32()?).map_err(|_| "a name is too long")?;
    std::str::from_utf8(reader.bytes(len)?).map_err(|_| "a name is not UTF-8")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nova_types::{LabelSet, MetricName, SeriesKey};
    use tempfile::tempdir;

    use super::{
        FILE_NAME, Gap, GapFault, GapSummary, MAX_GAPS, MAX_GAPS_BYTES, load_gaps, store_gaps,
    };
    use crate::StorageError;

    #[test]
    fn a_file_that_is_too_long_is_refused_without_reading_it() {
        let directory = tempdir().unwrap();
        let file = fs::File::create(directory.path().join(FILE_NAME)).unwrap();
        file.set_len(MAX_GAPS_BYTES + 1).unwrap();
        let error = load_gaps(directory.path()).unwrap_err().to_string();
        assert!(error.contains("file is too long"), "{error}");
    }

    /// Logs and answers tell them apart by these.
    #[test]
    fn each_fault_has_a_word_of_its_own() {
        let words = GapFault::ALL.map(GapFault::as_str);
        assert_eq!(words, ["damaged", "unreadable", "missing", "unusable"]);
    }

    fn gaps() -> Vec<Gap> {
        let labels = LabelSet::new([("host", "wéb 1"), ("dc", "east")]).unwrap();
        let key = SeriesKey::new(MetricName::new("cpu").unwrap(), labels);
        vec![
            Gap {
                segment: 7,
                block: Some(3),
                fault: GapFault::Damaged,
                series: Some(key),
                start: -5,
                end: 4_000,
                points: 4_096,
                noticed_ms: 1_797_000_000_000,
                summary: Some(GapSummary {
                    count: 4_096,
                    sum: 1.5,
                    min: f64::NEG_INFINITY,
                    max: f64::MAX,
                    last: -0.0,
                }),
            },
            Gap {
                segment: u64::MAX,
                block: None,
                fault: GapFault::Unusable,
                series: None,
                start: i64::MIN,
                end: i64::MAX,
                points: u64::MAX,
                noticed_ms: i64::MIN,
                summary: None,
            },
        ]
    }

    /// Notes of another database count as covered by series and time, whatever the segments.
    #[test]
    fn notes_of_another_database_are_compared_by_series_and_time() {
        let key = |name: &str| SeriesKey::new(MetricName::new(name).unwrap(), LabelSet::default());
        let note = |segment, series: Option<&str>, start, end| Gap {
            segment,
            block: None,
            fault: GapFault::Unusable,
            series: series.map(key),
            start,
            end,
            points: 1,
            noticed_ms: 0,
            summary: None,
        };
        let own = [
            note(1, Some("cpu"), 10, 19),
            note(2, Some("cpu"), 20, 29),
            note(3, None, 100, 199),
        ];
        let theirs = [
            // Two notes of other segments here cover it together.
            note(40, Some("cpu"), 12, 25),
            // Beyond them.
            note(41, Some("cpu"), 25, 30),
            // Another series, but notes about all series cover it.
            note(42, Some("mem"), 100, 150),
            note(43, Some("mem"), 50, 60),
            note(44, None, 120, 199),
            // Notes about one series never cover all of them.
            note(45, None, 10, 19),
        ];
        let lacking: Vec<_> = super::uncovered(&theirs, &own)
            .into_iter()
            .map(|note| note.segment)
            .collect();
        assert_eq!(lacking, [41, 43, 45]);
        assert!(super::uncovered(&theirs, &[note(9, None, i64::MIN, i64::MAX)]).is_empty());
        assert_eq!(super::uncovered(&theirs, &[]).len(), theirs.len());
        // A note about all series in all of time, as for a segment that nothing is known about, is covered only by such a
        // note: when in doubt, the comparison decides for keeping.
        let everything = [note(50, None, i64::MIN, i64::MAX)];
        let partly = [
            note(1, Some("cpu"), i64::MIN, i64::MAX),
            note(2, None, i64::MIN, -1),
            note(3, None, 1, i64::MAX),
        ];
        assert_eq!(super::uncovered(&everything, &partly).len(), 1);
        let all = [note(4, None, i64::MIN, 0), note(5, None, 1, i64::MAX)];
        assert!(super::uncovered(&everything, &all).is_empty());
    }

    #[test]
    fn a_note_knows_how_much_of_the_file_it_takes() {
        let notes = gaps();
        let stored: u64 = notes.iter().map(Gap::stored_bytes).sum();
        let bytes = super::encode(1, &notes).unwrap();
        assert_eq!(bytes.len() as u64, super::GAPS_FILE_BYTES + stored);
    }

    #[test]
    fn notes_are_replaced_as_a_whole() {
        let directory = tempdir().unwrap();
        assert_eq!(load_gaps(directory.path()).unwrap(), (0, Vec::new()));
        for (generation, gaps) in [
            (1, gaps()),
            (2, gaps()[1..].to_vec()),
            (u64::MAX, Vec::new()),
        ] {
            store_gaps(directory.path(), generation, &gaps).unwrap();
            assert_eq!(load_gaps(directory.path()).unwrap(), (generation, gaps));
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        let too_many = vec![gaps()[1].clone(); MAX_GAPS + 1];
        let error = store_gaps(directory.path(), 3, &too_many).unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT");
        store_gaps(directory.path(), 3, &too_many[1..]).unwrap();
        assert_eq!(load_gaps(directory.path()).unwrap().1.len(), MAX_GAPS);
    }

    /// The format is part of the database, so it can't change without a new version.
    #[test]
    fn the_layout_is_fixed() {
        let directory = tempdir().unwrap();
        store_gaps(directory.path(), 0x0102, &gaps()[1..]).unwrap();
        let bytes = fs::read(directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(&bytes[..8], b"NVGP\x01\0\0\0");
        let note = [
            // The generation.
            &[2, 1, 0, 0, 0, 0, 0, 0][..],
            &[0xff; 8],
            &[0xff; 8],
            &[4, 0],
            &i64::MIN.to_le_bytes(),
            &i64::MAX.to_le_bytes(),
            &[0xff; 8],
            &i64::MIN.to_le_bytes(),
            &[0],
        ]
        .concat();
        assert_eq!(&bytes[12..bytes.len() - 4], note);
    }

    #[test]
    fn any_damage_is_found() {
        let directory = tempdir().unwrap();
        store_gaps(directory.path(), 1, &gaps()).unwrap();
        let path = directory.path().join(FILE_NAME);
        let intact = fs::read(&path).unwrap();
        for position in 0..intact.len() {
            let mut bytes = intact.clone();
            bytes[position] ^= 1;
            fs::write(&path, &bytes).unwrap();
            let error = load_gaps(directory.path()).unwrap_err();
            assert!(matches!(error, StorageError::Damaged { .. }), "{position}");
            fs::write(&path, &intact[..position]).unwrap();
            assert!(load_gaps(directory.path()).is_err(), "{position}");
        }
    }
}
