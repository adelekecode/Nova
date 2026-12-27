//! What the files of a database say about rollups. `docs/rfcs/0019-rollups.md` describes how it is used.
//!
//! The rules are in `RULES`, how far each is in the manifest, and which of their values are deleted in `DELETIONS`.

use std::path::Path;

use crate::{StorageError, format::ByteReader};

/// Why an entry can't be read.
pub enum Unreadable {
    /// It makes no sense, for this reason.
    Damaged(&'static str),
    /// It has something that only newer builds know.
    Unknown,
}

impl Unreadable {
    /// Returns the error for a file with a version.
    pub fn in_file(self, path: &Path, version: u32) -> StorageError {
        match self {
            Self::Damaged(reason) => StorageError::damaged(path, reason),
            Self::Unknown => StorageError::UnsupportedVersion {
                path: path.to_owned(),
                version,
            },
        }
    }
}

impl From<&'static str> for Unreadable {
    fn from(reason: &'static str) -> Self {
        Self::Damaged(reason)
    }
}

/// Which values a rollup keeps for each period.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RollupFunctions(u32);

impl RollupFunctions {
    /// The smallest value.
    pub const MIN: Self = Self(1);
    /// The largest value.
    pub const MAX: Self = Self(2);
    /// The sum of all values.
    pub const SUM: Self = Self(4);
    /// How many values there are.
    pub const COUNT: Self = Self(8);
    /// The sum divided by the count. Only a rollup into one series keeps it, since averages of averages are wrong.
    pub const AVG: Self = Self(16);
    /// All of them except [`Self::AVG`].
    pub const ALL: Self = Self::MIN.with(Self::MAX).with(Self::SUM).with(Self::COUNT);

    /// Returns whether all of some functions are among these.
    #[must_use]
    pub const fn contains(self, functions: Self) -> bool {
        self.0 & functions.0 == functions.0
    }

    /// Returns these functions and others.
    #[must_use]
    pub const fn with(self, functions: Self) -> Self {
        Self(self.0 | functions.0)
    }

    /// Returns whether there are none.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns how many there are.
    #[must_use]
    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }

    fn decode(reader: &mut ByteReader<'_>) -> Result<Self, Unreadable> {
        let functions = Self(reader.u32()?);
        if !Self::ALL.with(Self::AVG).contains(functions) {
            return Err(Unreadable::Unknown);
        }
        if functions.is_empty() {
            return Err(Unreadable::Damaged("a rollup has no functions"));
        }
        Ok(functions)
    }
}

/// What the values of a rollup are.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RollupOutput {
    /// Series whose metric is the name and a function, with the labels of each series that the selector selects.
    #[default]
    Named,
    /// One series, whose key is the name, with the values of one function of one series, whose key is the selector.
    /// `TS.CREATERULE` makes these.
    Series,
}

impl RollupOutput {
    const fn code(self) -> u8 {
        match self {
            Self::Named => 0,
            Self::Series => 1,
        }
    }
}

/// A rule that keeps values per period. What the selector and the name mean is up to the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredRollup {
    /// Its number, which the manifest refers to. Rules are in the order of their numbers.
    pub number: u64,
    /// Whether the rule is being removed. It must not calculate anything anymore.
    pub is_removed: bool,
    /// The length of a period in milliseconds, which is not zero.
    pub width_ms: u64,
    /// How long values are kept in milliseconds, or zero for forever.
    pub retention_ms: u64,
    /// When it was created, in Unix milliseconds. Points that had expired by then may have been removed before.
    pub created: i64,
    /// The position in the stream of replication after the change that added it, which tells it from another one with
    /// the same name. Zero if nobody knows, as for one that was added without replication. It has an entry of its own.
    pub set_at: u64,
    /// What is kept for each period, which is at least one function. [`RollupFunctions::AVG`] only with
    /// [`RollupOutput::Series`], which has exactly one.
    pub functions: RollupFunctions,
    /// What the values are.
    pub output: RollupOutput,
    /// Which series the rule is for.
    pub selector: String,
    /// What the names of its values start with.
    pub name: String,
}

impl StoredRollup {
    pub(crate) fn encode(&self, bytes: &mut Vec<u8>) -> Option<()> {
        bytes.extend_from_slice(&self.number.to_le_bytes());
        bytes.push(u8::from(self.is_removed));
        bytes.extend_from_slice(&self.width_ms.to_le_bytes());
        bytes.extend_from_slice(&self.retention_ms.to_le_bytes());
        bytes.extend_from_slice(&self.created.to_le_bytes());
        bytes.extend_from_slice(&self.functions.0.to_le_bytes());
        bytes.push(self.output.code());
        encode_text(&self.selector, bytes)?;
        encode_text(&self.name, bytes)
    }

    pub(crate) fn decode(reader: &mut ByteReader<'_>) -> Result<Self, Unreadable> {
        let number = reader.u64()?;
        let is_removed = match reader.array()? {
            [0] => false,
            [1] => true,
            _ => return Err(Unreadable::Unknown),
        };
        let width_ms = reader.u64()?;
        if width_ms == 0 {
            return Err(Unreadable::Damaged("a rollup has periods without a length"));
        }
        let retention_ms = reader.u64()?;
        let created = reader.i64()?;
        let functions = RollupFunctions::decode(reader)?;
        let output = match reader.array()? {
            [0] => RollupOutput::Named,
            [1] => RollupOutput::Series,
            _ => return Err(Unreadable::Unknown),
        };
        let fits = match output {
            RollupOutput::Named => !functions.contains(RollupFunctions::AVG),
            RollupOutput::Series => functions.len() == 1,
        };
        if !fits {
            return Err(Unreadable::Damaged(
                "a rollup has functions that its output can't have",
            ));
        }
        Ok(Self {
            number,
            is_removed,
            width_ms,
            retention_ms,
            created,
            set_at: 0,
            functions,
            output,
            selector: decode_text(reader)?,
            name: decode_text(reader)?,
        })
    }
}

/// How far a rollup is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RollupProgress {
    /// The number of its rule.
    pub number: u64,
    /// How many of the live segments, from the oldest on, have all of their points in the rollup.
    pub done_segments: u64,
    /// Every point that arrived before this time is in the rollup, in Unix milliseconds. [`i64::MIN`] if there is no
    /// such time yet.
    pub complete: i64,
    /// Values of periods before this time never change anymore, because some of their points were removed.
    /// [`i64::MIN`] if none were.
    pub frozen: i64,
}

impl RollupProgress {
    pub(crate) const BYTES: usize = 32;

    /// Returns the progress of a rule that hasn't done anything yet.
    #[must_use]
    pub const fn new(number: u64) -> Self {
        Self {
            number,
            done_segments: 0,
            complete: i64::MIN,
            frozen: i64::MIN,
        }
    }

    pub(crate) fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.number.to_le_bytes());
        bytes.extend_from_slice(&self.done_segments.to_le_bytes());
        bytes.extend_from_slice(&self.complete.to_le_bytes());
        bytes.extend_from_slice(&self.frozen.to_le_bytes());
    }

    pub(crate) fn decode(reader: &mut ByteReader<'_>) -> Result<Self, &'static str> {
        Ok(Self {
            number: reader.u64()?,
            done_segments: reader.u64()?,
            complete: reader.i64()?,
            frozen: reader.i64()?,
        })
    }
}

/// Values of a rollup that are deleted together with the points they come from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeletedValues {
    /// The name of the rollup.
    pub name: String,
    /// The functions that it has.
    pub functions: RollupFunctions,
    /// The first deleted timestamp of the values.
    pub start: i64,
    /// The last deleted timestamp, which is not before the first one.
    pub end: i64,
    /// Whether the first period still has other points, so that its values have to be calculated again.
    pub recalculate_first: bool,
    /// The same for the last period.
    pub recalculate_last: bool,
    /// What the values are. With [`RollupOutput::Series`], the name is the key of the series that has them.
    pub output: RollupOutput,
}

const RECALCULATE_FIRST: u8 = 1;
const RECALCULATE_LAST: u8 = 2;
/// The rollup is into one series.
const INTO_SERIES: u8 = 4;

impl DeletedValues {
    pub(crate) fn encode(&self, bytes: &mut Vec<u8>) -> Option<()> {
        encode_text(&self.name, bytes)?;
        bytes.extend_from_slice(&self.functions.0.to_le_bytes());
        bytes.extend_from_slice(&self.start.to_le_bytes());
        bytes.extend_from_slice(&self.end.to_le_bytes());
        let first = u8::from(self.recalculate_first) * RECALCULATE_FIRST;
        let last = u8::from(self.recalculate_last) * RECALCULATE_LAST;
        let series = u8::from(self.output == RollupOutput::Series) * INTO_SERIES;
        bytes.push(first | last | series);
        Some(())
    }

    pub(crate) fn decode(reader: &mut ByteReader<'_>) -> Result<Self, Unreadable> {
        let name = decode_text(reader)?;
        let functions = RollupFunctions::decode(reader)?;
        let (start, end) = (reader.i64()?, reader.i64()?);
        if start > end {
            return Err(Unreadable::Damaged("a deletion ends before it starts"));
        }
        let [again] = reader.array()?;
        if again & !(RECALCULATE_FIRST | RECALCULATE_LAST | INTO_SERIES) != 0 {
            return Err(Unreadable::Unknown);
        }
        Ok(Self {
            name,
            functions,
            start,
            end,
            recalculate_first: again & RECALCULATE_FIRST != 0,
            recalculate_last: again & RECALCULATE_LAST != 0,
            output: if again & INTO_SERIES == 0 {
                RollupOutput::Named
            } else {
                RollupOutput::Series
            },
        })
    }
}

fn encode_text(text: &str, bytes: &mut Vec<u8>) -> Option<()> {
    bytes.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
    Some(())
}

fn decode_text(reader: &mut ByteReader<'_>) -> Result<String, &'static str> {
    let len = usize::try_from(reader.u32()?).map_err(|_| "a text is too long")?;
    let text = std::str::from_utf8(reader.bytes(len)?);
    Ok(text
        .map_err(|_| "a name or selector is not text")?
        .to_owned())
}
