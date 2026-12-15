//! Random descriptions: what was stored is read again, and damage never changes what they say.

use std::{fs, ops::Range, slice};

use nova_storage::{DescriptionFile, StoredDescription, read_descriptions};
use proptest::{collection::vec, option, prelude::*, sample::Index};
use tempfile::tempdir;

const HEADER_BYTES: usize = 12;
const RECORD_HEADER_BYTES: usize = 8;
const MAX_BODY_BYTES: usize = 1024 * 1024;

fn text() -> impl Strategy<Value = String> {
    vec(any::<char>(), 0..12).prop_map(String::from_iter)
}

fn description() -> impl Strategy<Value = StoredDescription> {
    let labels = vec((text(), text()), 0..5);
    (text(), option::of(any::<u64>()), labels).prop_map(|(series, retention_ms, labels)| {
        StoredDescription {
            series,
            retention_ms,
            labels,
        }
    })
}

/// Descriptions that are stored together, and whether the file is opened again before that.
fn batches() -> impl Strategy<Value = Vec<(Vec<StoredDescription>, bool)>> {
    vec((vec(description(), 1..4), any::<bool>()), 1..6)
}

/// Returns how long the body of a record with only this description is.
fn body_bytes(description: &StoredDescription) -> usize {
    let labels = description.labels.iter();
    let labels = labels.map(|(name, value)| 8 + name.len() + value.len());
    1 + 8 + 4 + description.series.len() + 4 + labels.sum::<usize>()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn descriptions_round_trip_and_damage_changes_none(
        batches in batches(),
        cut in any::<Index>(),
        // A checksum notices all damage within four consecutive bytes.
        position in any::<Index>(),
        masks in vec(any::<u8>(), 1..=4),
        next in description(),
    ) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("DESCRIPTIONS");
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        let mut stored = Vec::new();
        // Where each record ends, and how many descriptions there are up to there.
        let mut ends = vec![(HEADER_BYTES, 0)];
        for (batch, is_opened_again) in batches {
            if is_opened_again {
                let found;
                (file, found, _) = DescriptionFile::open(directory.path()).unwrap();
                prop_assert_eq!(&found, &stored);
            }
            prop_assert_eq!(file.add(&batch).unwrap(), batch.len());
            stored.extend(batch);
            let body = stored[ends[ends.len() - 1].1..].iter().map(body_bytes);
            let end = ends[ends.len() - 1].0 + RECORD_HEADER_BYTES + body.sum::<usize>();
            ends.push((end, stored.len()));
        }
        drop(file);
        let intact = fs::read(&path).unwrap();
        prop_assert_eq!(intact.len(), ends[ends.len() - 1].0);
        prop_assert_eq!(read_descriptions(directory.path()).unwrap(), stored.clone());

        let position = position.index(intact.len());
        let mut changed = intact.clone();
        for (byte, mask) in changed[position..].iter_mut().zip(masks) {
            *byte ^= mask;
        }
        prop_assume!(changed != intact);
        // The same damage in both copies.
        for damaged in [intact[..cut.index(intact.len())].to_vec(), changed] {
            fs::write(&path, &damaged).unwrap();
            fs::write(directory.path().join("DESCRIPTIONS.2"), &damaged).unwrap();
            let is_intact = |range: Range<usize>| {
                damaged.get(range.clone()) == Some(&intact[range])
            };
            let records = ends.windows(2).map(|ends| is_intact(ends[0].0..ends[1].0));
            let records: Vec<_> = records.collect();
            let first_damaged = records.iter().position(|is_intact| !is_intact);
            let first_damaged = first_damaged.unwrap_or(records.len());

            // Only a record that is the last one can have been left incomplete by a crash.
            if !is_intact(0..HEADER_BYTES) || records[first_damaged..].contains(&true) {
                let error = read_descriptions(directory.path()).unwrap_err();
                prop_assert_eq!(error.code(), "CORRUPT");
                let error = DescriptionFile::open(directory.path()).unwrap_err();
                prop_assert_eq!(error.code(), "CORRUPT");
                prop_assert_eq!(fs::read(&path).unwrap(), damaged);
                continue;
            }
            let (end, count) = ends[first_damaged];
            prop_assert_eq!(&read_descriptions(directory.path()).unwrap(), &stored[..count]);
            prop_assert_eq!(&fs::read(&path).unwrap(), &damaged);
            let (mut file, found, removed) = DescriptionFile::open(directory.path()).unwrap();
            prop_assert_eq!(&found, &stored[..count]);
            prop_assert_eq!(removed, (damaged.len() - end) as u64);
            prop_assert_eq!(&fs::read(&path).unwrap(), &intact[..end]);

            // The next one follows what is left.
            file.add(slice::from_ref(&next)).unwrap();
            let expected = [&stored[..count], slice::from_ref(&next)].concat();
            prop_assert_eq!(read_descriptions(directory.path()).unwrap(), expected);
        }
    }
}

proptest! {
    // Each case writes a few megabytes.
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// As many as fit are stored together, up to the last byte.
    #[test]
    fn a_record_is_filled_up_to_its_limit(
        before in vec(description(), 0..4),
        mut last in description(),
        difference in -2_isize..=2,
    ) {
        let used: usize = before.iter().chain([&last]).map(body_bytes).sum();
        let missing = (MAX_BODY_BYTES - used).checked_add_signed(difference).unwrap();
        last.series.push_str(&"x".repeat(missing));
        let batch = [&before[..], &[last]].concat();

        let directory = tempdir().unwrap();
        let (mut file, _, _) = DescriptionFile::open(directory.path()).unwrap();
        let mut count = 0;
        if difference > 0 {
            if !before.is_empty() {
                count = file.add(&batch).unwrap();
            }
            prop_assert_eq!(count, before.len());
            // The last one fits alone, unless it was alone already.
            let fits = body_bytes(&batch[count]) <= MAX_BODY_BYTES;
            prop_assert_eq!(fits, !before.is_empty());
            prop_assert_eq!(file.add(&batch[count..]).is_ok(), fits);
            count += usize::from(fits);
        } else {
            count = file.add(&batch).unwrap();
            prop_assert_eq!(count, batch.len());
        }
        prop_assert_eq!(&read_descriptions(directory.path()).unwrap(), &batch[..count]);
    }
}
