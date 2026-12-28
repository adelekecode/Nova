//! The header and the index of segments of version 2, as described in RFC 0014.
//!
//! The index consists of four sections: every name and label once, the series as references to them, a
//! directory, and pages with what is known about each block. The directory says where each page is and
//! whether it is intact, so that one can be read without the others. Nothing does that yet.

use std::{collections::HashMap, iter, mem, sync::Arc};

use nova_compression::{
    compress_block, decode_timestamps, decode_values, decompress_block, encode_timestamps,
    encode_values, read_varint, write_varint,
};
use nova_types::{
    InvalidSeries, MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, SeriesKey, ShareKeys, StoredText,
};

use crate::{
    BlockStats,
    format::{self, ByteReader},
    index::{self, BlockEntry, Checksums, SeriesEntry},
    segment::MAGIC,
};

pub const VERSION: u32 = 2;
/// Length of the header, which starts with the one that all files have.
pub const HEADER_BYTES: usize = 88;
/// Most bytes in a part of a section, before compression.
const MAX_PART_BYTES: usize = 1 << 20;
/// How many blocks are described together.
const PAGE_BLOCKS: usize = 512;
/// Length of a row of the directory.
const PAGE_ROW_BYTES: usize = 32;
/// Most bytes that the names of all series can have together, as [`SeriesKey::stored_bytes`] counts them.
/// The file has each name once, but every series that uses it has a copy in memory. Version 1 could not have
/// more either, as its index has a length with 32 bits.
const MAX_NAMES_BYTES: u64 = if cfg!(test) { 1 << 20 } else { u32::MAX as u64 };

const TOO_LONG: &str = "a number in the index is too large";

/// How long a section or a page is, and how to tell that it is intact.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Section {
    len: u32,
    checksum: u32,
}

impl Section {
    fn of(bytes: &[u8]) -> Option<Self> {
        Some(Self {
            len: u32::try_from(bytes.len()).ok()?,
            checksum: crc32fast::hash(bytes),
        })
    }

    /// Takes these bytes, and checks that they are intact.
    fn read<'a>(self, reader: &mut ByteReader<'a>) -> Result<&'a [u8], &'static str> {
        let bytes = reader.bytes(usize::try_from(self.len).map_err(|_| TOO_LONG)?)?;
        if crc32fast::hash(bytes) == self.checksum {
            Ok(bytes)
        } else {
            Err("index checksum mismatch")
        }
    }
}

/// How much of the sections is read at once to check them, before they are read into memory.
const CHECK_PART_BYTES: u64 = 1 << 20;

/// Checks the sections of a file that follow its blocks, a part at a time, before they are read into memory: that each
/// and each page is intact, and that the file ends where the last page does. Then a damaged or foreign file takes no
/// more memory than a part, whatever its header says. `read_at` reads the bytes of the file at an offset.
///
/// # Errors
///
/// Returns what `read_at` returns, or what `damaged` makes of a reason.
pub fn check_sections<E>(
    header: &Header,
    mut read_at: impl FnMut(&mut [u8], u64) -> Result<(), E>,
    damaged: impl Fn(&'static str) -> E,
) -> Result<(), E> {
    let tail = header.file_bytes.saturating_sub(header.blocks_end);
    let mut part = vec![0; tail.min(CHECK_PART_BYTES) as usize];
    let mut offset = header.blocks_end;
    for section in [header.strings, header.series, header.pages] {
        if checksum_of(&mut read_at, &mut part, offset, u64::from(section.len))? != section.checksum
        {
            return Err(damaged("index checksum mismatch"));
        }
        offset += u64::from(section.len);
    }
    // The pages follow, as the rows of the directory say, which are intact now.
    let directory = offset - u64::from(header.pages.len);
    let rows = u64::from(header.pages.len) / PAGE_ROW_BYTES as u64;
    let mut row = [0; PAGE_ROW_BYTES];
    for number in 0..rows {
        read_at(&mut row, directory + number * PAGE_ROW_BYTES as u64)?;
        let page = Page::decode(&row).map_err(&damaged)?;
        let end = offset.checked_add(u64::from(page.stored.len));
        if end.is_none_or(|end| end > header.file_bytes) {
            return Err(damaged("directory does not match the length of the file"));
        }
        if checksum_of(&mut read_at, &mut part, offset, u64::from(page.stored.len))?
            != page.stored.checksum
        {
            return Err(damaged("index checksum mismatch"));
        }
        offset += u64::from(page.stored.len);
    }
    if offset != header.file_bytes {
        return Err(damaged("directory does not match the length of the file"));
    }
    Ok(())
}

/// Returns the checksum of `len` bytes from `start`, which are read a part at a time.
fn checksum_of<E>(
    read_at: &mut impl FnMut(&mut [u8], u64) -> Result<(), E>,
    part: &mut [u8],
    start: u64,
    len: u64,
) -> Result<u32, E> {
    let mut hasher = crc32fast::Hasher::new();
    let mut offset = 0;
    while offset < len {
        let count = usize::try_from(len - offset).map_or(part.len(), |left| left.min(part.len()));
        read_at(&mut part[..count], start + offset)?;
        hasher.update(&part[..count]);
        offset += count as u64;
    }
    Ok(hasher.finalize())
}

/// A row of the directory, about one page of up to [`PAGE_BLOCKS`] blocks.
#[derive(Clone, Copy, Debug)]
struct Page {
    /// The page as it is stored. Pages follow each other.
    stored: Section,
    /// Where its first block is in the file. Its last one ends where those of the next page start.
    offset: u64,
    /// The earliest and the latest timestamp in all of its blocks.
    span: (i64, i64),
}

impl Page {
    fn encode(&self) -> Vec<u8> {
        let mut row = Vec::with_capacity(PAGE_ROW_BYTES);
        row.extend(self.stored.len.to_le_bytes());
        row.extend(self.stored.checksum.to_le_bytes());
        row.extend(self.offset.to_le_bytes());
        row.extend(self.span.0.to_le_bytes());
        row.extend(self.span.1.to_le_bytes());
        row
    }

    fn decode(row: &[u8]) -> Result<Self, &'static str> {
        let mut reader = ByteReader::new(row);
        Ok(Self {
            stored: read_section(&mut reader)?,
            offset: reader.u64()?,
            span: (reader.i64()?, reader.i64()?),
        })
    }
}

/// Returns the earliest and the latest timestamp, or `None` if there are no blocks.
fn span(blocks: &[BlockEntry]) -> Option<(i64, i64)> {
    let start = blocks.iter().map(BlockEntry::start).min();
    start.zip(blocks.iter().map(BlockEntry::end).max())
}

/// What a file says about itself at its start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    file_bytes: u64,
    /// Where the blocks end and the sections start.
    blocks_end: u64,
    strings: Section,
    series: Section,
    /// The directory. The pages that it describes take the rest of the file.
    pages: Section,
    points: u64,
    start: i64,
    end: i64,
    series_count: u32,
    block_count: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_BYTES] {
        let mut header = Vec::with_capacity(HEADER_BYTES);
        header.extend(format::header(MAGIC, VERSION));
        header.extend(self.file_bytes.to_le_bytes());
        header.extend(self.blocks_end.to_le_bytes());
        for section in [self.strings, self.series, self.pages] {
            header.extend(section.len.to_le_bytes());
            header.extend(section.checksum.to_le_bytes());
        }
        header.extend(self.points.to_le_bytes());
        header.extend(self.start.to_le_bytes());
        header.extend(self.end.to_le_bytes());
        header.extend(self.series_count.to_le_bytes());
        header.extend(self.block_count.to_le_bytes());
        header.extend(crc32fast::hash(&header).to_le_bytes());
        header.try_into().expect("the fields have fixed lengths")
    }

    /// Reads a header whose magic and version were checked. Afterwards, the sections are known to be in
    /// the file, which has this length.
    pub fn decode(header: &[u8; HEADER_BYTES], file_bytes: u64) -> Result<Self, &'static str> {
        let (fields, checksum) = header.split_at(HEADER_BYTES - 4);
        if crc32fast::hash(fields).to_le_bytes() != checksum {
            return Err("header checksum mismatch");
        }
        let mut reader = ByteReader::new(&fields[format::HEADER_BYTES..]);
        let found = Self {
            file_bytes: reader.u64()?,
            blocks_end: reader.u64()?,
            strings: read_section(&mut reader)?,
            series: read_section(&mut reader)?,
            pages: read_section(&mut reader)?,
            points: reader.u64()?,
            start: reader.i64()?,
            end: reader.i64()?,
            series_count: reader.u32()?,
            block_count: reader.u32()?,
        };
        // Comparing this first means that nothing else is believed about a file that lost its end.
        if found.file_bytes != file_bytes {
            return Err("file does not have the length it was written with");
        }
        let end = found.blocks_end.checked_add(found.sections_len());
        let is_in_file = end.is_some_and(|end| end <= file_bytes);
        if found.blocks_end < HEADER_BYTES as u64 || !is_in_file {
            return Err("index does not match the length of the file");
        }
        let pages = u64::from(found.block_count).div_ceil(PAGE_BLOCKS as u64);
        if u64::from(found.pages.len) != pages * PAGE_ROW_BYTES as u64 {
            return Err("directory does not match the number of blocks");
        }
        Ok(found)
    }

    /// Where the sections start. They take the rest of the file.
    pub const fn blocks_end(&self) -> u64 {
        self.blocks_end
    }

    /// How many series the file has.
    pub const fn series_count(&self) -> u32 {
        self.series_count
    }

    /// The length of everything before the pages.
    fn sections_len(&self) -> u64 {
        let sections = [self.strings, self.series, self.pages];
        sections.iter().map(|section| u64::from(section.len)).sum()
    }
}

fn read_section(reader: &mut ByteReader<'_>) -> Result<Section, &'static str> {
    Ok(Section {
        len: reader.u32()?,
        checksum: reader.u32()?,
    })
}

/// Collects the index of a segment while its blocks are written.
#[derive(Debug, Default)]
pub struct IndexBuilder {
    /// Every name and label, with its position in the order of first use.
    strings: HashMap<Box<str>, usize>,
    /// For each series: the positions of its metric and labels, then its number of blocks.
    series: Vec<(Box<[usize]>, usize)>,
    /// The blocks that are not part of `entries` yet, because their page is not full.
    page: Vec<BlockEntry>,
    /// The pages that are full.
    entries: Vec<u8>,
    /// The row of each of them.
    directory: Vec<u8>,
    /// Bytes in the names of all series, which counts shared ones again.
    names_bytes: u64,
    block_count: usize,
    points: u64,
    span: Option<(i64, i64)>,
}

impl IndexBuilder {
    /// Adds a series whose blocks follow those of the last one.
    pub fn add(&mut self, key: &SeriesKey, blocks: Vec<BlockEntry>) {
        let labels = key.labels.iter().flat_map(|(name, value)| [name, value]);
        let texts = iter::once(key.metric.as_str()).chain(labels);
        let positions = texts.map(|text| self.position_of(text)).collect();
        self.series.push((positions, blocks.len()));
        self.names_bytes += key.stored_bytes() as u64;
        self.block_count += blocks.len();
        for block in blocks {
            self.points += u64::from(block.count());
            let (start, end) = self.span.unwrap_or((block.start(), block.end()));
            self.span = Some((start.min(block.start()), end.max(block.end())));
            self.page.push(block);
            if self.page.len() == PAGE_BLOCKS {
                self.end_page();
            }
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    fn position_of(&mut self, text: &str) -> usize {
        if let Some(position) = self.strings.get(text) {
            return *position;
        }
        let position = self.strings.len();
        self.strings.insert(text.into(), position);
        position
    }

    /// Does nothing if there are no blocks that aren't in a page.
    fn end_page(&mut self) {
        let blocks = mem::take(&mut self.page);
        let Some(span) = span(&blocks) else {
            return;
        };
        let stored = compress_block(&encode_page(&blocks));
        let page = Page {
            stored: Section::of(&stored).expect("a page is much shorter than 4 GiB"),
            offset: blocks[0].bytes().start,
            span,
        };
        self.directory.extend(page.encode());
        self.entries.extend(stored);
    }

    /// Returns the header and the sections of a file whose blocks end at `blocks_end`, or `None` if
    /// there is too much to describe, or nothing.
    pub fn encode(mut self, blocks_end: u64) -> Option<(Header, Vec<u8>)> {
        if self.names_bytes > MAX_NAMES_BYTES {
            return None;
        }
        self.end_page();
        let mut strings: Vec<_> = self.strings.into_iter().collect();
        strings.sort_unstable();
        let mut sorted_positions = vec![0; strings.len()];
        let mut section = Parts::default();
        for (position, (text, first_use)) in strings.iter().enumerate() {
            sorted_positions[*first_use] = position as u64;
            section.add(|part| {
                write_varint(text.len() as u64, part);
                part.extend_from_slice(text.as_bytes());
            });
        }
        let strings = section.finish();

        let mut section = Parts::default();
        for (texts, blocks) in &self.series {
            section.add(|part| {
                write_varint(sorted_positions[texts[0]], part);
                write_varint((texts.len() / 2) as u64, part);
                for text in &texts[1..] {
                    write_varint(sorted_positions[*text], part);
                }
                write_varint(*blocks as u64, part);
            });
        }
        let series = section.finish();
        let [pages, entries] = [self.directory, self.entries];

        let (start, end) = self.span?;
        let header = Header {
            file_bytes: blocks_end
                + (strings.len() + series.len() + pages.len() + entries.len()) as u64,
            blocks_end,
            strings: Section::of(&strings)?,
            series: Section::of(&series)?,
            pages: Section::of(&pages)?,
            points: self.points,
            start,
            end,
            series_count: u32::try_from(self.series.len()).ok()?,
            block_count: u32::try_from(self.block_count).ok()?,
        };
        Some((header, [strings, series, pages, entries].concat()))
    }
}

/// Cuts a section into parts that are compressed by themselves, so that a reader never has to unpack
/// much at once.
#[derive(Debug, Default)]
struct Parts {
    section: Vec<u8>,
    part: Vec<u8>,
}

impl Parts {
    /// Adds something that is never divided between two parts. It must be much shorter than a part.
    fn add(&mut self, write: impl FnOnce(&mut Vec<u8>)) {
        let before = self.part.len();
        write(&mut self.part);
        if self.part.len() > MAX_PART_BYTES {
            let next = self.part.split_off(before);
            self.end_part();
            self.part = next;
        }
    }

    fn end_part(&mut self) {
        let stored = compress_block(&mem::take(&mut self.part));
        let len = u32::try_from(stored.len()).expect("a part is at most 1 MiB");
        self.section.extend(len.to_le_bytes());
        self.section.extend(stored);
    }

    fn finish(mut self) -> Vec<u8> {
        if !self.part.is_empty() {
            self.end_part();
        }
        self.section
    }
}

/// Calls `read` with each part of a section in turn.
fn read_parts(
    section: &[u8],
    mut read: impl FnMut(&[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut reader = ByteReader::new(section);
    while !reader.is_empty() {
        let len = usize::try_from(reader.u32()?).map_err(|_| TOO_LONG)?;
        let part = decompress_block(reader.bytes(len)?)
            .map_err(|_| "a part of the index cannot be unpacked")?;
        if part.is_empty() || part.len() > MAX_PART_BYTES {
            return Err("a part of the index has an invalid length");
        }
        read(&part)?;
    }
    Ok(())
}

fn read_number<T: TryFrom<u64>>(part: &mut &[u8]) -> Result<T, &'static str> {
    let number = read_varint(part).map_err(|_| "a number in the index is invalid")?;
    T::try_from(number).map_err(|_| TOO_LONG)
}

fn read_bytes<'a>(part: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
    part.split_off(..len).ok_or("a field is cut short")
}

/// Returns what is known about some blocks, one kind of number after the other.
///
/// A codec that is added later can't be used here without a new version, since earlier builds would call
/// the whole segment damaged.
fn encode_page(blocks: &[BlockEntry]) -> Vec<u8> {
    let mut page = Vec::new();
    let stats: Vec<_> = blocks.iter().map(BlockEntry::stats).collect();
    let spans = stats
        .iter()
        .map(|stats| stats.end.wrapping_sub(stats.start));
    let integers: [Vec<i64>; 6] = [
        stats.iter().map(|stats| stats.start).collect(),
        spans.collect(),
        stats.iter().map(|stats| stats.count.into()).collect(),
        stats
            .iter()
            .filter_map(|stats| stats.markers)
            .map(i64::from)
            .collect(),
        blocks
            .iter()
            .map(|block| block.timestamps_len.into())
            .collect(),
        blocks.iter().map(|block| block.values_len.into()).collect(),
    ];
    let numbers: [Vec<f64>; 4] = [
        stats.iter().map(|stats| stats.min).collect(),
        stats.iter().map(|stats| stats.max).collect(),
        stats.iter().filter_map(|stats| stats.sum).collect(),
        stats.iter().filter_map(|stats| stats.last).collect(),
    ];
    let integers = integers.iter().map(|column| encode_timestamps(column));
    let numbers = numbers.iter().map(|column| encode_values(column));
    for column in integers.chain(numbers) {
        write_varint(column.len() as u64, &mut page);
        page.extend(column);
    }
    let checksums = blocks.iter().map(|block| match block.checksums {
        Checksums::Columns { timestamps, values } => (timestamps, values),
        Checksums::Block(_) => unreachable!("only blocks of version 1 have these"),
    });
    let (timestamps, values): (Vec<_>, Vec<_>) = checksums.unzip();
    page.extend(
        [timestamps, values]
            .concat()
            .iter()
            .flat_map(|checksum| checksum.to_le_bytes()),
    );
    page
}

/// Reads the descriptions of `count` blocks, the first of which starts at `offset`.
fn decode_page(
    mut page: &[u8],
    count: usize,
    mut offset: u64,
) -> Result<Vec<BlockEntry>, &'static str> {
    const INVALID: &str = "a column of the index cannot be decoded";
    fn column<'a>(page: &mut &'a [u8]) -> Result<&'a [u8], &'static str> {
        let len = read_number(page)?;
        read_bytes(page, len)
    }
    let mut integers = || decode_timestamps(column(&mut page)?, count).map_err(|_| INVALID);
    let [first_times, spans] = [integers()?, integers()?];
    let [counts, markers] = [integers()?, integers()?];
    let [timestamps_lens, values_lens] = [integers()?, integers()?];
    let mut numbers = || decode_values(column(&mut page)?, count).map_err(|_| INVALID);
    let [mins, maxs, sums, lasts] = [numbers()?, numbers()?, numbers()?, numbers()?];
    let (timestamps_checksums, _) = read_bytes(&mut page, 4 * count)?.as_chunks();
    let (values_checksums, _) = read_bytes(&mut page, 4 * count)?.as_chunks();
    if !page.is_empty() {
        return Err("a page of the index is too long");
    }

    let to_u32 = |number: i64| u32::try_from(number).map_err(|_| TOO_LONG);
    let mut blocks = Vec::with_capacity(count);
    for position in 0..count {
        let stats = BlockStats {
            start: first_times[position],
            end: first_times[position].wrapping_add(spans[position]),
            count: to_u32(counts[position])?,
            min: mins[position],
            max: maxs[position],
            markers: Some(to_u32(markers[position])?),
            sum: Some(sums[position]),
            last: Some(lasts[position]),
        };
        let timestamps_len = to_u32(timestamps_lens[position])?;
        let values_len = to_u32(values_lens[position])?;
        // Without this, a short file could describe any number of blocks.
        if timestamps_len == 0 || values_len == 0 {
            return Err("a block has an empty column");
        }
        index::check_column_lens(timestamps_len, values_len)?;
        let checksums = Checksums::Columns {
            timestamps: u32::from_le_bytes(timestamps_checksums[position]),
            values: u32::from_le_bytes(values_checksums[position]),
        };
        // Cannot overflow: `offset` is in the file, and these are at most 512 blocks of less than 2^33 bytes.
        let next = offset + u64::from(timestamps_len) + u64::from(values_len);
        blocks.push(BlockEntry::new(
            &stats,
            offset,
            timestamps_len,
            values_len,
            checksums,
        ));
        offset = next;
    }
    Ok(blocks)
}

/// Whether none of these bytes has changed since they were written: the header of a file with this length, and
/// everything after its blocks. It only compares checksums, which needs much less memory than decoding.
pub fn is_intact(header: &[u8; HEADER_BYTES], sections: &[u8], file_bytes: u64) -> bool {
    let compare = || -> Result<bool, &'static str> {
        let header = Header::decode(header, file_bytes)?;
        let mut reader = ByteReader::new(sections);
        header.strings.read(&mut reader)?;
        header.series.read(&mut reader)?;
        for row in header.pages.read(&mut reader)?.chunks_exact(PAGE_ROW_BYTES) {
            Page::decode(row)?.stored.read(&mut reader)?;
        }
        Ok(reader.is_empty())
    };
    compare() == Ok(true)
}

/// Decodes the four sections that follow the blocks. Errors are reasons for a
/// [`crate::StorageError::Damaged`].
///
/// Parts and pages are unpacked one at a time, and no number is trusted before as many bytes are there.
///
/// `share` is called with each key, and returns the one to keep.
pub fn decode(
    header: &Header,
    sections: &[u8],
    share: impl ShareKeys,
) -> Result<Vec<SeriesEntry>, &'static str> {
    // Every series has blocks, so a file can't announce more names than it has bytes for.
    if header.series_count > header.block_count {
        return Err("the file has more series than blocks");
    }
    let mut reader = ByteReader::new(sections);
    let strings = header.strings.read(&mut reader)?;
    let series = header.series.read(&mut reader)?;
    let pages = header.pages.read(&mut reader)?;
    let blocks = decode_entries(header, pages, reader.rest())?;
    let points: u64 = blocks.iter().map(|block| u64::from(block.count())).sum();
    if span(&blocks) != Some((header.start, header.end)) || points != header.points {
        return Err("header does not match the index");
    }
    let series = decode_series(header, series, &decode_strings(strings)?, share)?;
    assign(series, blocks)
}

fn decode_strings(section: &[u8]) -> Result<Vec<Box<str>>, &'static str> {
    let mut strings: Vec<Box<str>> = Vec::new();
    read_parts(section, |mut part| {
        while !part.is_empty() {
            let len = read_number(&mut part)?;
            if len > MAX_STORED_SERIES_BYTES {
                return Err("a name is too long");
            }
            let text =
                str::from_utf8(read_bytes(&mut part, len)?).map_err(|_| "a name is not UTF-8")?;
            if strings.last().is_some_and(|last| **last >= *text) {
                return Err("names are out of order");
            }
            strings.push(text.into());
        }
        Ok(())
    })?;
    Ok(strings)
}

/// Counts the rows of the series section without reading their names.
fn count_series(section: &[u8]) -> Result<usize, &'static str> {
    let mut count = 0;
    read_parts(section, |mut part| {
        while !part.is_empty() {
            let _metric: u64 = read_number(&mut part)?;
            let labels: usize = read_number(&mut part)?;
            if labels > MAX_STORED_LABELS {
                return Err("a series has too many labels");
            }
            for _ in 0..2 * labels {
                let _name: u64 = read_number(&mut part)?;
            }
            let _blocks: u64 = read_number(&mut part)?;
            count += 1;
        }
        Ok(())
    })?;
    Ok(count)
}

/// Returns the key and the number of blocks of each series. [`SeriesKey::from_stored`] says which keys are
/// accepted, which are more than any version wrote so far.
fn decode_series(
    header: &Header,
    section: &[u8],
    strings: &[Box<str>],
    mut share: impl ShareKeys,
) -> Result<Vec<(Arc<SeriesKey>, usize)>, &'static str> {
    let mut series: Vec<(Arc<SeriesKey>, usize)> = Vec::new();
    let mut names_bytes = 0;
    if share.knows_none() {
        // All series are new, so the index of all series gets its room at once. The rows are counted first, as the
        // header's count comes from a file; anything wrong is left to the reading below, which names it.
        if let Ok(count) = count_series(section)
            && count as u64 == u64::from(header.series_count)
        {
            share.reserve(count);
        }
    }
    // The labels of one series at a time, borrowed from `strings`.
    let mut labels: Vec<(&str, &str)> = Vec::new();
    read_parts(section, |mut part| {
        let string = |part: &mut &[u8]| -> Result<&str, &'static str> {
            let position: usize = read_number(part)?;
            let text = strings.get(position).ok_or("a name is missing")?;
            Ok(text)
        };
        while !part.is_empty() {
            // Names take many times more memory here than in the file, so a wrong file must not add more of them.
            if series.len() as u64 == u64::from(header.series_count) {
                return Err("header does not match the index");
            }
            let metric = string(&mut part)?;
            let count: usize = read_number(&mut part)?;
            if count > MAX_STORED_LABELS {
                return Err("a series has too many labels");
            }
            labels.clear();
            for _ in 0..count {
                labels.push((string(&mut part)?, string(&mut part)?));
            }
            // Most series of a segment are known already, from other segments. One is found by its text, which
            // makes no key, if its labels are in the order of a key: names strictly ascending. A key that is known
            // was accepted before, so it is valid. Any other is made a key as it always was, which checks it and
            // sorts its labels.
            let in_order = labels.windows(2).all(|pair| pair[0].0 < pair[1].0);
            let text = StoredText {
                metric,
                labels: &labels,
            };
            let known = if in_order { share.known(&text) } else { None };
            // A new key is shared only once it passed the checks below, as before.
            let key = match known {
                Some(key) => Ok(key),
                None => Err(SeriesKey::from_stored(metric, &labels).map_err(
                    |error| match error {
                        InvalidSeries::Metric(_) => "invalid metric name",
                        InvalidSeries::TooLong => "the names of a series are too long",
                        InvalidSeries::Labels(_) | InvalidSeries::Syntax => "invalid labels",
                    },
                )?),
            };
            let found: &SeriesKey = match &key {
                Ok(known) => known,
                Err(new) => new,
            };
            names_bytes += found.stored_bytes() as u64;
            if names_bytes > MAX_NAMES_BYTES {
                return Err("the names of all series are too long");
            }
            if series
                .last()
                .is_some_and(|(previous, _)| **previous >= *found)
            {
                return Err("series are out of order");
            }
            let key = key.unwrap_or_else(|new| share.share(new));
            series.push((key, read_number(&mut part)?));
        }
        Ok(())
    })?;
    if series.len() as u64 != u64::from(header.series_count) {
        return Err("header does not match the index");
    }
    Ok(series)
}

/// Reads the directory and every page. The header was compared with the number of rows already.
fn decode_entries(
    header: &Header,
    pages: &[u8],
    entries: &[u8],
) -> Result<Vec<BlockEntry>, &'static str> {
    let rows = pages.chunks_exact(PAGE_ROW_BYTES).map(Page::decode);
    let pages = rows.collect::<Result<Vec<_>, _>>()?;
    let stored: u64 = pages.iter().map(|page| u64::from(page.stored.len)).sum();
    if stored != entries.len() as u64 {
        return Err("directory does not match the length of the file");
    }
    // Where the blocks of each page start, and where the last one ends. As each block takes at least two bytes,
    // the file can't describe many more than it has room for.
    let starts = pages.iter().map(|page| page.offset);
    let bounds: Vec<_> = starts.chain([header.blocks_end]).collect();
    if bounds[0] != HEADER_BYTES as u64 || !bounds.is_sorted_by(|start, end| start < end) {
        return Err("directory does not match the length of the blocks");
    }
    let mut entries = ByteReader::new(entries);
    let mut left = header.block_count as usize;
    let mut blocks = Vec::new();
    for (page, end) in pages.iter().zip(&bounds[1..]) {
        let count = left.min(PAGE_BLOCKS);
        left -= count;
        let stored = page.stored.read(&mut entries)?;
        blocks.extend(read_page(page, stored, count, *end)?);
    }
    Ok(blocks)
}

/// Reads one page, whose blocks end at `blocks_end`. This needs nothing but its row and the next one.
fn read_page(
    page: &Page,
    stored: &[u8],
    count: usize,
    blocks_end: u64,
) -> Result<Vec<BlockEntry>, &'static str> {
    let unpacked =
        decompress_block(stored).map_err(|_| "a page of the index cannot be unpacked")?;
    let blocks = decode_page(&unpacked, count, page.offset)?;
    if blocks.last().map(|block| block.bytes().end) != Some(blocks_end) {
        return Err("index does not match the length of the blocks");
    }
    if span(&blocks) != Some(page.span) {
        return Err("directory does not match the times of the blocks");
    }
    Ok(blocks)
}

/// Gives each series its blocks, which have to be in order.
fn assign(
    series: Vec<(Arc<SeriesKey>, usize)>,
    blocks: Vec<BlockEntry>,
) -> Result<Vec<SeriesEntry>, &'static str> {
    let mut left = blocks.into_iter();
    let mut entries = Vec::with_capacity(series.len());
    for (key, count) in series {
        if count == 0 || count > left.len() {
            return Err("a series has an invalid number of blocks");
        }
        let mut blocks: Vec<BlockEntry> = Vec::with_capacity(count);
        for block in left.by_ref().take(count) {
            index::check_order(blocks.last(), &block.stats())?;
            blocks.push(block);
        }
        entries.push(SeriesEntry { key, blocks });
    }
    if left.len() > 0 {
        return Err("a block belongs to no series");
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use nova_types::{Keep, SeriesKey, SeriesText, ShareKeys};

    use super::{
        CHECK_PART_BYTES, Checksums, Header, IndexBuilder, MAX_NAMES_BYTES,
        MAX_STORED_SERIES_BYTES, Parts, Section, check_sections, decode_series, write_varint,
    };
    use crate::{BlockStats, index::BlockEntry};

    /// Each of these series is valid, and the file has their long value only once.
    #[test]
    fn the_names_of_all_series_have_a_limit_together() {
        let value = "v".repeat(MAX_STORED_SERIES_BYTES - "m000".len() - "n".len() - 2);
        let most = usize::try_from(MAX_NAMES_BYTES).unwrap() / MAX_STORED_SERIES_BYTES;
        for (count, fits) in [(most, true), (most + 1, false)] {
            let metrics: Vec<_> = (0..count).map(|number| format!("m{number:03}")).collect();
            let mut index = IndexBuilder::default();
            for metric in &metrics {
                let key = SeriesKey::from_stored(metric, &[("n", &value)]).unwrap();
                index.add(&key, vec![block()]);
            }
            assert_eq!(index.encode(0).is_some(), fits);

            let names = metrics.iter().map(String::as_str).chain(["n", &value]);
            let names: Vec<Box<str>> = names.map(Into::into).collect();
            let mut section = Parts::default();
            for metric in 0..count as u64 {
                let row = [metric, 1, count as u64, count as u64 + 1, 1];
                section.add(|part| row.iter().for_each(|number| write_varint(*number, part)));
            }
            let found = decode_series(&header(count), &section.finish(), &names, Keep(Arc::new));
            let expected = "the names of all series are too long";
            assert_eq!(
                found.map(|series| series.len()),
                fits.then_some(count).ok_or(expected)
            );
        }
    }

    /// Series are sorted, which is how a reader finds one. A file in another order is damaged.
    #[test]
    fn series_in_the_wrong_order_are_refused() {
        let names: Vec<Box<str>> = ["a", "b"].into_iter().map(Into::into).collect();
        for (order, expected) in [([0, 1], Ok(2)), ([1, 0], Err("series are out of order"))] {
            let mut section = Parts::default();
            for metric in order {
                // The metric, no labels, and one block.
                let row: [u64; 3] = [metric, 0, 1];
                section.add(|part| row.iter().for_each(|number| write_varint(*number, part)));
            }
            let found = decode_series(&header(2), &section.finish(), &names, Keep(Arc::new));
            assert_eq!(found.map(|series| series.len()), expected, "{order:?}");
        }
    }

    /// Knows some series, as the index of all series does, and adds those it is given.
    #[derive(Default)]
    struct Known(HashSet<Arc<SeriesKey>>, Option<usize>);

    impl ShareKeys for Known {
        fn knows_none(&self) -> bool {
            self.0.is_empty()
        }

        fn reserve(&mut self, series: usize) {
            self.1 = Some(series);
        }

        fn known(&mut self, text: &dyn SeriesText) -> Option<Arc<SeriesKey>> {
            self.0.get(text).cloned()
        }

        fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
            if let Some(known) = self.0.get(&key) {
                return Arc::clone(known);
            }
            let key = Arc::new(key);
            self.0.insert(Arc::clone(&key));
            key
        }
    }

    /// Decodes rows of the series section, each the positions of a metric, of the number of labels, of their names
    /// and values, and the number of blocks, once with nothing known and once knowing `known`. Both must give the
    /// same: the same keys, or the same error. Known series keep the key that was known.
    fn decode_both(names: &[&str], rows: &[&[u64]], known: &[&str]) -> Result<usize, &'static str> {
        let names: Vec<Box<str>> = names.iter().map(|&name| name.into()).collect();
        let mut section = Parts::default();
        for row in rows {
            section.add(|part| row.iter().for_each(|number| write_varint(*number, part)));
        }
        let section = section.finish();
        let alone = decode_series(&header(rows.len()), &section, &names, Keep(Arc::new));
        let known: Vec<Arc<SeriesKey>> = known
            .iter()
            .map(|key| Arc::new(key.parse().unwrap()))
            .collect();
        let mut sharing = Known(known.iter().cloned().collect(), None);
        let shared = decode_series(&header(rows.len()), &section, &names, &mut sharing);
        let keys = |found: &Result<Vec<(Arc<SeriesKey>, usize)>, &'static str>| {
            found.clone().map(|series| {
                let keys = series
                    .into_iter()
                    .map(|(key, blocks)| ((*key).clone(), blocks));
                keys.collect::<Vec<_>>()
            })
        };
        assert_eq!(keys(&alone), keys(&shared));
        // Room is made only for the series of a file that has as many as its header says, and only if all are new.
        let room = (known.is_empty() && shared.is_ok()).then_some(rows.len());
        assert_eq!(sharing.1, room);
        if let Ok(series) = &shared {
            for (key, _) in series {
                let same = known.iter().find(|known| **known == *key);
                assert!(same.is_none_or(|same| Arc::ptr_eq(same, key)), "{key}");
                assert!(sharing.0.contains(key), "{key}");
            }
        }
        shared.map(|series| series.len())
    }

    /// Series that are known already are found by their text, and give the same index as when they are made keys.
    #[test]
    fn known_series_give_the_same_index() {
        // Sorted, as a file has them.
        let names = ["", " m", "a", "b", "host", "m", "x", "y", "zone"];
        let (empty, bad, name_a, name_b, host, name_m, name_x, name_y, zone) =
            (0, 1, 2, 3, 4, 5, 6, 7, 8);
        let known = [
            r#"m{host="x"}"#,
            r#"m{host="y"}"#,
            r#"x{host="b",zone="a"}"#,
            "y",
        ];
        // Known, new, known, a known one with its labels in another order, which is sorted as before, and a new one
        // without labels.
        let rows: [&[u64]; 5] = [
            &[name_m, 1, host, name_x, 1],
            &[name_m, 2, host, name_x, zone, name_y, 2],
            &[name_m, 1, host, name_y, 3],
            &[name_x, 2, zone, name_a, host, name_b, 1],
            &[name_y, 0, 1],
        ];
        assert_eq!(decode_both(&names, &rows, &known), Ok(5));
        assert_eq!(decode_both(&names, &rows, &[]), Ok(5));

        // Damaged rows give the same error as before, whether their series is known or not.
        let damaged: [(&[&[u64]], &str); 8] = [
            (
                &[&[name_m, 1, host, name_x, 1], &[name_m, 1, host, name_x, 1]],
                "series are out of order",
            ),
            (
                &[&[name_m, 1, host, name_y, 1], &[name_m, 1, host, name_x, 1]],
                "series are out of order",
            ),
            (
                &[&[name_m, 2, host, name_x, host, name_y, 1]],
                "invalid labels",
            ),
            (&[&[name_m, 1, host, empty, 1]], "invalid labels"),
            (&[&[name_m, 1, empty, name_x, 1]], "invalid labels"),
            (&[&[bad, 1, host, name_x, 1]], "invalid metric name"),
            (&[&[empty, 0, 1]], "invalid metric name"),
            (&[&[name_m, 1, host, 99, 1]], "a name is missing"),
        ];
        for (rows, expected) in damaged {
            assert_eq!(decode_both(&names, rows, &known), Err(expected), "{rows:?}");
        }
    }

    /// A header that says that a file has more series than it has makes no room for them, and is named as before.
    #[test]
    fn a_wrong_count_makes_no_room() {
        let names: Vec<Box<str>> = ["a", "b"].into_iter().map(Into::into).collect();
        let mut section = Parts::default();
        for metric in [0, 1] {
            let row: [u64; 3] = [metric, 0, 1];
            section.add(|part| row.iter().for_each(|number| write_varint(*number, part)));
        }
        let section = section.finish();
        for (count, room) in [(2, Some(2)), (1_000_000, None)] {
            let mut sharing = Known::default();
            let found = decode_series(&header(count), &section, &names, &mut sharing);
            assert_eq!(sharing.1, room);
            let expected = if room.is_some() {
                Ok(2)
            } else {
                Err("header does not match the index")
            };
            assert_eq!(found.map(|series| series.len()), expected);
        }
    }

    /// The sections of a file are checked before they are read, and only a part is read at once, whatever the header
    /// says. The file has to end where they do.
    #[test]
    fn sections_are_checked_a_part_at_a_time() {
        let mut index = IndexBuilder::default();
        for metric in ["a", "b"] {
            index.add(&metric.parse().unwrap(), vec![block()]);
        }
        let (header, sections) = index.encode(64).unwrap();
        let file = [vec![0; 64], sections].concat();
        let read = |file: &[u8], header: &Header| {
            let read_at = |bytes: &mut [u8], offset: u64| {
                let start = usize::try_from(offset).unwrap();
                let part = file.get(start..start + bytes.len()).ok_or("past the end")?;
                bytes.copy_from_slice(part);
                Ok(())
            };
            check_sections(header, read_at, |reason| reason)
        };
        assert_eq!(read(&file, &header), Ok(()));
        let longer = [&file[..], &[0]].concat();
        let claims_longer = Header {
            file_bytes: header.file_bytes + 1,
            ..header
        };
        let expected = Err("directory does not match the length of the file");
        assert_eq!(read(&longer, &claims_longer), expected);
        let mut damaged = file.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(read(&damaged, &header), Err("index checksum mismatch"));

        // A file that says that it is huge, and has nothing but zeros.
        let huge = Header {
            file_bytes: 1 << 40,
            strings: Section {
                len: 64 << 20,
                checksum: 1,
            },
            ..header
        };
        let (mut largest, mut total) = (0, 0);
        let read_at = |bytes: &mut [u8], _| {
            largest = bytes.len().max(largest);
            total += bytes.len();
            bytes.fill(0);
            Ok(())
        };
        let checked = check_sections(&huge, read_at, |reason| reason);
        assert_eq!(checked, Err("index checksum mismatch"));
        assert_eq!(
            (u64::try_from(largest).unwrap(), total),
            (CHECK_PART_BYTES, 64 << 20)
        );
    }

    fn block() -> BlockEntry {
        let stats = BlockStats {
            start: 1,
            end: 1,
            count: 1,
            min: 1.0,
            max: 1.0,
            markers: Some(0),
            sum: Some(1.0),
            last: Some(1.0),
        };
        let checksums = Checksums::Columns {
            timestamps: 0,
            values: 0,
        };
        BlockEntry::new(&stats, 0, 1, 1, checksums)
    }

    fn header(series: usize) -> Header {
        Header {
            file_bytes: 0,
            blocks_end: 0,
            strings: super::Section::default(),
            series: super::Section::default(),
            pages: super::Section::default(),
            points: 0,
            start: 0,
            end: 0,
            series_count: u32::try_from(series).unwrap(),
            block_count: 0,
        }
    }
}
