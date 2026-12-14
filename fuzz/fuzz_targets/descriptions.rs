//! Descriptions of series must be read exactly as they were stored. Only the last ones can be left out, if a
//! crash could have cut them short. A wrong one could delete data.

#![no_main]

use std::{slice, str};

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{DescriptionFile, StoredDescription, read_descriptions};

const RECORD_HEADER_BYTES: usize = 8;
const MAX_BODY_BYTES: usize = 1024 * 1024;

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let edits = input.edits();
    let mut file = layout::header(*b"NVDS", u32::from(input.byte() % 16 == 15) + 1);
    let is_supported = file[4] == 1;
    let mut stored = Vec::new();
    let mut is_valid = is_supported;
    while !input.is_empty() {
        let kind = input.byte();
        if kind % 8 == 7 {
            // Not a record, such as what is left of one after a crash.
            let part = input.bytes();
            file.extend(part);
            is_valid &= part.is_empty();
            continue;
        }
        let body = if kind % 8 == 6 {
            // A correct checksum in front of anything.
            is_valid = false;
            input.bytes().to_vec()
        } else {
            let descriptions: Vec<_> = (0..=kind % 4).map(|_| description(&mut input)).collect();
            let mut body = descriptions.iter().flat_map(encode).collect::<Vec<_>>();
            if kind % 8 == 5 {
                // The checksum fits the changed bytes, so nothing but their meaning can be wrong.
                is_valid &= !input.edits().apply(&mut body);
            }
            stored.extend(descriptions);
            body
        };
        file.extend(
            u32::try_from(body.len())
                .expect("the input is short")
                .to_le_bytes(),
        );
        file.extend(crc32fast::hash(&body).to_le_bytes());
        file.extend(body);
    }
    let is_changed = edits.apply(&mut file);

    let path = write_file("DESCRIPTIONS", &file);
    let directory = path.parent().expect("a file has a directory");
    let Some((expected, length)) = read(&file) else {
        assert!(is_changed || !is_valid);
        for error in [
            read_descriptions(directory).expect_err("the file is damaged"),
            DescriptionFile::open(directory).expect_err("the file is damaged"),
        ] {
            assert!(
                matches!(error.code(), "CORRUPT" | "UNSUPPORTED_VERSION"),
                "{error}"
            );
        }
        assert_eq!(contents(&path), file);
        return;
    };
    if !is_changed && is_valid {
        assert_eq!((&expected, length), (&stored, file.len()));
    }
    assert_eq!(
        read_descriptions(directory).expect("the file is intact"),
        expected
    );
    assert_eq!(contents(&path), file);

    // Opening it removes what a crash left behind.
    let (mut opened, found, removed) =
        DescriptionFile::open(directory).expect("the file is intact");
    assert_eq!(found, expected);
    assert_eq!(removed, (file.len() - length) as u64);
    assert_eq!(contents(&path), file[..length]);

    // What is stored next follows it, and nothing before it changes.
    let Some(next) = expected.last() else { return };
    opened
        .add(slice::from_ref(next))
        .expect("store a description");
    let body = encode(next);
    let after = contents(&path);
    assert_eq!(after[..length], file[..length]);
    assert_eq!(after[length + RECORD_HEADER_BYTES..], body);
    let (all, end) = read(&after).expect("the file is intact");
    assert_eq!(
        (all.len(), all.last(), end),
        (expected.len() + 1, Some(next), after.len())
    );
});

/// Takes a description from the input. Some of them have no labels, or the same one twice.
fn description(input: &mut Input) -> StoredDescription {
    let kind = input.byte();
    StoredDescription {
        series: text(input),
        retention_ms: match kind % 4 {
            0 => None,
            1 => Some(0),
            2 => Some(u64::from(input.byte())),
            _ => Some(input.number()),
        },
        labels: (0..kind >> 5).map(|_| (text(input), text(input))).collect(),
    }
}

/// Takes a text that is short, or longer than 255 bytes.
fn text(input: &mut Input) -> String {
    const TEXTS: [&str; 8] = [
        "",
        "a",
        "cpu",
        "a b",
        "são",
        "\u{1F980}",
        "\0",
        "x{y=\"1\"}",
    ];
    let choice = input.byte();
    let repeated = if choice < 250 {
        1 + usize::from(choice >> 6)
    } else {
        300
    };
    TEXTS[usize::from(choice % 8)].repeat(repeated)
}

/// Encodes a description as RFC 0009 and the documentation of the file describe it.
fn encode(description: &StoredDescription) -> Vec<u8> {
    let text = |body: &mut Vec<u8>, text: &str| {
        body.extend(
            u32::try_from(text.len())
                .expect("the text is short")
                .to_le_bytes(),
        );
        body.extend(text.as_bytes());
    };
    let mut body = vec![u8::from(description.retention_ms.is_some())];
    body.extend(description.retention_ms.unwrap_or_default().to_le_bytes());
    text(&mut body, &description.series);
    let labels = u32::try_from(description.labels.len()).expect("there are few labels");
    body.extend(labels.to_le_bytes());
    for (name, value) in &description.labels {
        text(&mut body, name);
        text(&mut body, value);
    }
    body
}

/// Returns what the file says and how much of it is intact, or `None` if more is damaged than a crash can explain.
fn read(file: &[u8]) -> Option<(Vec<StoredDescription>, usize)> {
    let header = layout::header(*b"NVDS", 1);
    let mut rest = file.strip_prefix(&header[..])?;
    let mut descriptions = Vec::new();
    while let Some((mut body, following)) = record(rest) {
        while !body.is_empty() {
            let description;
            (description, body) = decode(body)?;
            descriptions.push(description);
        }
        rest = following;
    }
    // An intact record after this shows that something in between was complete once.
    let is_end = (1..rest.len()).all(|start| record(&rest[start..]).is_none());
    is_end.then(|| (descriptions, file.len() - rest.len()))
}

/// Returns the body of the record that some bytes start with, and what follows it.
fn record(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = bytes.split_first_chunk()?;
    let (checksum, rest) = rest.split_first_chunk()?;
    let length = u32::from_le_bytes(*length) as usize;
    let (body, following) = rest.split_at_checked(length)?;
    // The shortest body has a description without a name and labels.
    let is_intact = (17..=MAX_BODY_BYTES).contains(&length)
        && crc32fast::hash(body) == u32::from_le_bytes(*checksum);
    is_intact.then_some((body, following))
}

fn decode(body: &[u8]) -> Option<(StoredDescription, &[u8])> {
    let text = |bytes: &mut &[u8]| {
        let (length, rest) = bytes.split_first_chunk()?;
        let (text, rest) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        *bytes = rest;
        Some(str::from_utf8(text).ok()?.to_owned())
    };
    let (has_retention, rest) = body.split_first()?;
    let (retention, mut rest) = rest.split_first_chunk()?;
    let retention_ms = match has_retention {
        0 => None,
        1 => Some(u64::from_le_bytes(*retention)),
        _ => return None,
    };
    let series = text(&mut rest)?;
    let (count, mut rest) = rest.split_first_chunk()?;
    let mut labels = Vec::new();
    for _ in 0..u32::from_le_bytes(*count) {
        labels.push((text(&mut rest)?, text(&mut rest)?));
    }
    let description = StoredDescription {
        series,
        retention_ms,
        labels,
    };
    Some((description, rest))
}
