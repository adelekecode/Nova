//! An index snapshot must load completely and be saved again as it was, or be refused.

#![no_main]

use std::fs;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{
    Input, contents,
    layout::{self, key},
    write_file,
};
use nova_index::{IndexLimits, SeriesIndex};
use nova_types::{Counted, MetricName, NameKind, Selector, SeriesId, SeriesKey};

/// The highest value of the next identifier that `FORMAT.md` allows.
const MAX_NEXT_ID: u64 = 1 << 63;

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let edits = input.edits();
    let series = series(&mut input);
    let (mut body, is_valid) = encode(&series, &mut input);
    let is_changed = edits.apply(&mut body);
    let snapshot = with_checksums(&body);
    let path = write_file("index", &snapshot);

    let mut index = match SeriesIndex::load(&path, IndexLimits::NONE) {
        Ok(index) => index,
        Err(error) => {
            assert!(is_changed || !is_valid, "{error}");
            assert_eq!(error.code(), "CORRUPT");
            assert_eq!(contents(&path), snapshot);
            return;
        }
    };
    assert!(is_changed || is_valid, "{series:?}");
    if !is_changed {
        assert_eq!(index.len(), series.len());
        for (id, key) in &series {
            assert_eq!(index.key(SeriesId(*id)), Some(key));
        }
    }
    check_postings(&index);

    // A change can only leave labels in another order. Saving sorts them, and then nothing changes.
    let copy = path.with_extension("copy");
    index.save(&copy).expect("save the index");
    let saved = contents(&copy);
    assert_eq!(saved.len(), snapshot.len());
    assert!(is_changed || saved == snapshot);
    let again = SeriesIndex::load(&copy, IndexLimits::NONE).expect("a saved index is intact");
    again.save(&copy).expect("save the index");
    assert_eq!(contents(&copy), saved);
    fs::remove_file(&copy).expect("remove the copy");

    let next_id = body.first_chunk().map(|id| u64::from_le_bytes(*id));
    let new = key("a.new.series", &[]);
    assert_eq!(index.get_or_create(&new).ok(), next_id.map(SeriesId));
});

/// Takes series from the input. Some lists have repeated series, or identifiers out of order.
fn series(input: &mut Input) -> Vec<(u64, SeriesKey)> {
    const VALUES: [&str; 4] = ["a", "a b", "são", "\u{1F980}"];
    let mut series = Vec::new();
    let mut id = 0_u64;
    while !input.is_empty() {
        id = match input.byte() {
            0xFF => input.number(),
            step => id.wrapping_add(step.into()),
        };
        let name = input.byte();
        let value = |shift: u8| VALUES[usize::from(name >> shift) % VALUES.len()];
        let labels = [("host", value(0)), ("rack", value(2)), ("zone", value(4))];
        let labels = &labels[..usize::from(name >> 6)];
        series.push((id, key(&format!("m{}", input.byte()), labels)));
    }
    series
}

/// Encodes the body as `FORMAT.md` describes it, and returns whether a reader has to accept it.
fn encode(series: &[(u64, SeriesKey)], input: &mut Input) -> (Vec<u8>, bool) {
    let next_id = match series.last() {
        Some((id, _)) => id.wrapping_add(1),
        None => input.number(),
    };
    let mut body = next_id.to_le_bytes().to_vec();
    body.extend((series.len() as u64).to_le_bytes());
    for (id, key) in series {
        body.extend(id.to_le_bytes());
        text(&mut body, key.metric.as_str());
        body.push(u8::try_from(key.labels.len()).expect("there are few labels"));
        for (name, value) in key.labels.iter() {
            text(&mut body, name);
            text(&mut body, value);
        }
    }

    let mut keys: Vec<_> = series.iter().map(|(_, key)| key).collect();
    keys.sort_unstable();
    let is_valid = next_id <= MAX_NEXT_ID
        && series.iter().all(|(id, _)| *id < next_id)
        && series.is_sorted_by(|(earlier, _), (later, _)| earlier < later)
        && keys.is_sorted_by(|earlier, later| earlier < later);
    (body, is_valid)
}

fn text(body: &mut Vec<u8>, text: &str) {
    body.push(u8::try_from(text.len()).expect("the text is short"));
    body.extend(text.as_bytes());
}

fn with_checksums(body: &[u8]) -> Vec<u8> {
    let mut snapshot = layout::header(*b"NVIX", 1);
    snapshot.extend(body);
    snapshot.extend(crc32fast::hash(body).to_le_bytes());
    snapshot
}

/// Every series must be found by its metric, and by nothing else.
fn check_postings(index: &SeriesIndex) {
    let mut found = 0;
    let metrics = index.names_after(&NameKind::Metric, None, usize::MAX);
    for Counted { name, series, .. } in metrics.items {
        let metric = MetricName::new(name).expect("a metric in the index is valid");
        let selector = Selector {
            metric: metric.clone(),
            matchers: Vec::new(),
        };
        let ids = index.select(&selector).expect("there is no pattern");
        assert_eq!(ids.len(), series);
        assert!(ids.is_sorted_by(|earlier, later| earlier < later));
        for id in ids {
            let key = index.key(id).expect("a selected series exists");
            assert_eq!((&key.metric, index.id(key)), (&metric, Some(id)));
            found += 1;
        }
    }
    assert_eq!(found, index.len());
}
