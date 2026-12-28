//! Fitting notes into the room that `GAPS` has. Notes without a block say what a segment had that a database never
//! got, because the backup or copy that it came from couldn't read it. Their detail can go, but never the notes: too
//! many are joined into wider ones, which say that more points may be missing than were.

use std::{cmp::Reverse, collections::BTreeMap};

use nova_storage::{GAPS_FILE_BYTES, Gap, GapFault, MAX_GAPS, MAX_GAPS_BYTES};

/// Most notes without a block. Notes of blocks keep the rest of the room, so that a database that begins with many of
/// these can still note new damage.
pub const MAX_WIDE: usize = MAX_GAPS / 2;
/// Most bytes that notes without a block take in the file.
const MAX_WIDE_BYTES: u64 = (MAX_GAPS_BYTES - GAPS_FILE_BYTES) / 2;
/// Most notes of blocks that a backup keeps as they are.
pub const MAX_NARROW: usize = MAX_GAPS - MAX_WIDE;
/// Most bytes that they take.
const MAX_NARROW_BYTES: u64 = MAX_GAPS_BYTES - GAPS_FILE_BYTES - MAX_WIDE_BYTES;

/// Returns notes that fit into `GAPS` and say at least what these say. Notes of blocks come first and stay as they are
/// while there is room. Those that don't fit lose their block, and notes without a block are joined until they fit.
pub fn fit(notes: Vec<Gap>) -> Vec<Gap> {
    fit_apart(notes, None)
}

/// Does what [`fit`] does, but never joins notes without a block of one segment with those of others.
///
/// A repair notes what it leaves out of a segment before the manifest no longer has the segment, and until then those
/// notes don't count. Joined with others, they would take their segment's number or give it theirs, so that the others
/// wouldn't count either, or these would count twice.
pub fn fit_apart(notes: Vec<Gap>, apart: Option<u64>) -> Vec<Gap> {
    let (mut narrow, mut wide): (Vec<_>, Vec<_>) =
        notes.into_iter().partition(|note| note.block.is_some());
    let mut bytes = 0;
    let kept = narrow
        .iter()
        .take(MAX_NARROW)
        .take_while(|note| {
            bytes += note.stored_bytes();
            bytes <= MAX_NARROW_BYTES
        })
        .count();
    wide.extend(narrow.drain(kept..).map(|note| Gap {
        block: None,
        summary: None,
        ..note
    }));
    narrow.extend(join(wide, MAX_WIDE, MAX_WIDE_BYTES, apart));
    narrow
}

/// Joins notes without a block until there are at most `most`, of at most `most_bytes`: first all notes of the
/// segments that have the most, each into one for the whole segment, and if that isn't enough, notes of neighboring
/// segments, but not those of `apart`.
fn join(notes: Vec<Gap>, most: usize, most_bytes: u64, apart: Option<u64>) -> Vec<Gap> {
    let mut count = notes.len();
    let mut bytes: u64 = notes.iter().map(Gap::stored_bytes).sum();
    let fits = |count: usize, bytes: u64| count <= most && bytes <= most_bytes;
    if fits(count, bytes) {
        return notes;
    }
    let mut segments: BTreeMap<u64, Vec<Gap>> = BTreeMap::new();
    for note in notes {
        segments.entry(note.segment).or_default().push(note);
    }
    let size = |notes: &[Gap]| notes.iter().map(Gap::stored_bytes).sum::<u64>();
    let mut largest: Vec<_> = segments
        .iter()
        .map(|(&number, notes)| (Reverse((notes.len(), size(notes))), number))
        .collect();
    largest.sort_unstable();
    for (_, number) in largest {
        if fits(count, bytes) {
            break;
        }
        let Some(notes) = segments.get_mut(&number) else {
            continue;
        };
        if notes.len() == 1 && count > most {
            // Neither this nor the rest make fewer, but notes of several segments do.
            break;
        }
        let (before, before_bytes) = (notes.len(), size(notes));
        let joined = joined(notes);
        count = count - before + 1;
        bytes = bytes - before_bytes + joined.stored_bytes();
        *notes = vec![joined];
    }
    let notes: Vec<_> = segments.into_values().flatten().collect();
    if fits(count, bytes) {
        return notes;
    }
    // Each note is for a whole segment now, and all take the same number of bytes.
    let (mut alone, notes): (Vec<_>, Vec<_>) = notes
        .into_iter()
        .partition(|note| Some(note.segment) == apart);
    let per = notes
        .len()
        .div_ceil(most.saturating_sub(alone.len()).max(1));
    alone.extend(notes.chunks(per).map(joined));
    alone
}

/// Returns one note for every series that these notes are about, in all the time that they cover. Its segment is the
/// highest of theirs, which keeps new segments from getting any of their numbers.
fn joined(notes: &[Gap]) -> Gap {
    let first = notes.first();
    Gap {
        segment: notes.iter().map(|note| note.segment).max().unwrap_or(0),
        block: None,
        fault: first.map_or(GapFault::Unusable, |note| note.fault),
        series: None,
        start: notes
            .iter()
            .map(|note| note.start)
            .min()
            .unwrap_or(i64::MIN),
        end: notes.iter().map(|note| note.end).max().unwrap_or(i64::MAX),
        // Unknown is the most.
        points: notes
            .iter()
            .fold(0_u64, |sum, note| sum.saturating_add(note.points)),
        noticed_ms: notes.iter().map(|note| note.noticed_ms).min().unwrap_or(0),
        summary: None,
    }
}

#[cfg(test)]
mod tests {
    use nova_storage::{Gap, GapFault, MAX_GAPS, MAX_GAPS_BYTES, store_gaps};
    use nova_types::{LabelSet, MetricName, SeriesKey};
    use tempfile::tempdir;

    use super::{MAX_WIDE, fit, fit_apart};

    fn note(segment: u64, block: Option<u64>, series: Option<SeriesKey>, start: i64) -> Gap {
        Gap {
            segment,
            block,
            fault: GapFault::Unusable,
            series,
            start,
            end: start + 10,
            points: 5,
            noticed_ms: 1_000,
            summary: None,
        }
    }

    fn key(name: &str) -> SeriesKey {
        SeriesKey::new(MetricName::new(name).unwrap(), LabelSet::default())
    }

    /// Returns whether some note says that points of a series may be missing at a time.
    fn covers(notes: &[Gap], series: &SeriesKey, time: i64) -> bool {
        notes.iter().any(|note| {
            note.series.as_ref().is_none_or(|other| other == series)
                && note.start <= time
                && time <= note.end
        })
    }

    fn stores(notes: &[Gap]) {
        store_gaps(tempdir().unwrap().path(), 1, notes).unwrap();
    }

    #[test]
    fn notes_that_fit_stay_as_they_are() {
        let notes = vec![
            note(1, Some(0), Some(key("a")), 0),
            note(2, None, Some(key("b")), 20),
            note(3, None, None, 40),
        ];
        assert_eq!(fit(notes.clone()), notes);
    }

    /// A full book of notes of blocks and several segments that can't be read: the notes of the largest segments are
    /// joined first, and what the notes say stays true.
    #[test]
    fn too_many_notes_are_joined_until_they_fit() {
        let mut notes: Vec<_> = (0..MAX_GAPS as u64)
            .map(|block| note(100, Some(block), Some(key("blocks")), 0))
            .collect();
        let series: Vec<_> = (0..3_000).map(|n| key(&format!("s{n}"))).collect();
        for segment in [7, 8, 9] {
            for (n, key) in series.iter().enumerate() {
                notes.push(note(
                    segment,
                    None,
                    Some(key.clone()),
                    i64::try_from(n).unwrap(),
                ));
            }
        }
        notes.push(note(10, None, Some(key("alone")), -50));
        let fitted = fit(notes.clone());
        assert!(fitted.len() <= MAX_GAPS);
        let wide = fitted.iter().filter(|note| note.block.is_none()).count();
        assert!(wide <= MAX_WIDE, "{wide}");
        // The segment with fewest notes keeps them.
        assert!(fitted.contains(&note(10, None, Some(key("alone")), -50)));
        for note in &notes {
            let series = note.series.as_ref().unwrap();
            assert!(covers(&fitted, series, note.start) && covers(&fitted, series, note.end));
        }
        stores(&fitted);
    }

    /// Many segments that can't be read, each with one note: notes of neighboring segments are joined, under the
    /// highest number.
    #[test]
    fn notes_of_many_segments_are_joined_across_them() {
        let notes: Vec<_> = (0..(3 * MAX_WIDE) as u64)
            .map(|segment| note(segment, None, None, i64::try_from(segment).unwrap() * 100))
            .collect();
        let fitted = fit(notes.clone());
        assert!(fitted.len() <= MAX_WIDE);
        assert_eq!(
            fitted.iter().map(|note| note.segment).max(),
            Some(notes.len() as u64 - 1)
        );
        assert!(fitted.iter().all(|note| note.points == 15));
        for note in &notes {
            assert!(covers(&fitted, &key("any"), note.start));
        }
        stores(&fitted);
    }

    /// Notes of the segment that a repair replaces are joined only with each other, so that they keep its number, and
    /// no other note gets it.
    #[test]
    fn notes_of_a_segment_kept_apart_are_joined_only_with_each_other() {
        let apart = MAX_WIDE as u64;
        let mut notes: Vec<_> = (0..(3 * MAX_WIDE) as u64)
            .map(|segment| note(segment, None, None, i64::try_from(segment).unwrap() * 100))
            .collect();
        for name in ["a", "b"] {
            notes.push(note(apart, None, Some(key(name)), 7));
        }
        let fitted = fit_apart(notes.clone(), Some(apart));
        assert!(fitted.len() <= MAX_WIDE);
        let kept: Vec<_> = fitted.iter().filter(|note| note.segment == apart).collect();
        assert_eq!(kept.len(), 1);
        let end = i64::try_from(apart).unwrap() * 100 + 10;
        assert_eq!((kept[0].start, kept[0].end, kept[0].points), (7, end, 15));
        for note in &notes {
            assert!(covers(&fitted, &key("any"), note.start));
        }
        stores(&fitted);
    }

    /// Long names would make the file too long, although there are few notes.
    #[test]
    fn notes_too_large_for_the_file_are_joined() {
        let labels: Vec<_> = (0..32)
            .map(|n| (format!("label{n:02}"), "v".repeat(250)))
            .collect();
        let labels = LabelSet::new(labels.iter().map(|(n, v)| (n.as_str(), v.as_str()))).unwrap();
        let long = SeriesKey::new(MetricName::new("long").unwrap(), labels);
        let size = note(1, None, Some(long.clone()), 0).stored_bytes();
        let many = usize::try_from(MAX_GAPS_BYTES / size).unwrap() + 10;
        assert!(many < MAX_GAPS, "the test needs fewer notes than fit");
        let mut notes: Vec<_> = (0..many as u64)
            .map(|block| note(1, Some(block), Some(long.clone()), 0))
            .collect();
        notes.extend(
            (0..many as u64).map(|segment| note(segment + 2, None, Some(long.clone()), 50)),
        );
        let fitted = fit(notes);
        assert!(covers(&fitted, &long, 0) && covers(&fitted, &long, 50));
        // Notes of blocks that don't fit lose their block, but stay.
        assert!(fitted.iter().filter(|note| note.block.is_some()).count() < many);
        stores(&fitted);
    }
}
