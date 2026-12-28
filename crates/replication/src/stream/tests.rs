use proptest::prelude::*;

use super::*;

fn terms() -> Terms {
    let mut terms = Terms::first(TermId::from_bytes([1; 16]));
    terms
        .begin(TermId::from_bytes([2; 16]), Position::new(48_210))
        .unwrap();
    terms
}

fn file(path: &str) -> CopiedFile {
    CopiedFile {
        path: path.to_owned(),
        len: 4096,
        checksum: 0xDEAD_BEEF,
    }
}

fn every_kind() -> Vec<Message> {
    let join = |last, wants_copy| {
        Message::Join(JoinRequest {
            server: ServerId::from_bytes([3; 16]),
            name: "replica-1".to_owned(),
            stream: StreamId::from_bytes([4; 16]),
            last,
            newest_record: 2,
            wants_copy,
        })
    };
    vec![
        join(None, false),
        join(
            Some(LastChange {
                term: 2,
                term_id: TermId::from_bytes([2; 16]),
                position: Position::new(49_000),
                checksum: 17,
            }),
            true,
        ),
        Message::Confirm(Position::new(12)),
        Message::Have(vec![file("segments/1.seg"), file("RULES")]),
        Message::TakeOver,
        Message::Replaced(terms()),
        Message::Successor {
            stream: StreamId::from_bytes([4; 16]),
            terms: terms(),
            name: "replica 1".to_owned(),
        },
        Message::Continue {
            stream: StreamId::from_bytes([4; 16]),
            terms: terms(),
            after: Position::new(48_300),
        },
        Message::Copy {
            stream: StreamId::from_bytes([4; 16]),
            terms: terms(),
            position: Position::new(77),
            checksum: 0xDEAD_BEEF,
            files: vec![file("MANIFEST")],
        },
        Message::Data {
            file: 1,
            offset: 65_536,
            bytes: vec![1, 2, 3],
        },
        Message::Copied {
            queries_from: Position::new(90),
        },
        Message::Changes {
            before: Position::new(5),
            payloads: vec![vec![0xFF, 0xFF, 1], vec![], vec![9; 100]],
        },
        Message::State(StreamState {
            clock_ms: -5,
            position: Position::new(6),
            last_limit_change: Position::new(2),
            default_limit_ms: 86_400_000,
        }),
        Message::Last(Position::new(1_000)),
        Message::Refused {
            refusal: Refusal::Diverged,
            text: "the histories split after 48,210".to_owned(),
        },
        Message::Refused {
            refusal: Refusal::StillPrimary,
            text: "this server is the primary".to_owned(),
        },
        Message::Refused {
            refusal: Refusal::Other(200),
            text: String::new(),
        },
        Message::Diverged {
            terms: terms(),
            text: "the histories split after 48,210".to_owned(),
        },
    ]
}

#[test]
fn every_kind_of_message_comes_back_as_it_was_sent() {
    let mut bytes = Vec::new();
    let messages = every_kind();
    for message in &messages {
        encode(message, &mut bytes);
    }
    let mut rest = &bytes[..];
    for message in messages {
        let (decoded, len) = decode(rest).unwrap().unwrap();
        assert_eq!(decoded, message);
        rest = &rest[len..];
    }
    assert!(rest.is_empty());
}

#[test]
fn a_message_that_was_cut_short_waits_for_more() {
    let mut bytes = Vec::new();
    encode(&every_kind()[1], &mut bytes);
    for len in 0..bytes.len() {
        assert_eq!(decode(&bytes[..len]), Ok(None), "{len} bytes");
    }
}

#[test]
fn any_damaged_byte_is_noticed() {
    for message in every_kind() {
        let mut bytes = Vec::new();
        encode(&message, &mut bytes);
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 0x10;
            // A damaged length can make it wait for bytes that never come, which a timeout ends.
            if let Ok(Some((decoded, _))) = decode(&damaged) {
                panic!("byte {index} of {message:?} was damaged, and it read {decoded:?}");
            }
        }
    }
}

/// Changes a byte of a message and gives it the checksum that fits.
pub fn changed(bytes: &[u8], index: usize, mask: u8) -> Vec<u8> {
    let mut changed = bytes.to_vec();
    changed[index] ^= mask;
    let end = changed.len() - 4;
    let checksum = crc32fast::hash(&changed[..end]);
    changed[end..].copy_from_slice(&checksum.to_le_bytes());
    changed
}

#[test]
fn a_changed_message_is_read_as_it_would_be_written_or_not_at_all() {
    for message in every_kind() {
        let mut bytes = Vec::new();
        encode(&message, &mut bytes);
        for index in 4..bytes.len() - 4 {
            for mask in [0x01, 0x10, 0x80, 0xFF] {
                let changed = changed(&bytes, index, mask);
                if let Ok(Some((read, len))) = decode(&changed) {
                    let mut written = Vec::new();
                    encode(&read, &mut written);
                    assert_eq!(written, changed[..len], "{message:?} at {index}: {read:?}");
                }
            }
        }
    }
    // Asking for a copy is a flag at the end of a JOIN that is only sent when set.
    let mut bytes = Vec::new();
    encode(&every_kind()[0], &mut bytes);
    let mut longer = bytes[..bytes.len() - 4].to_vec();
    longer.push(0);
    let len = u32::try_from(longer.len() - 4).unwrap();
    longer[..4].copy_from_slice(&len.to_le_bytes());
    longer.extend_from_slice(&[0; 4]);
    let longer = changed(&longer, 4, 0);
    assert!(matches!(decode(&longer), Err(DecodeError::Damaged(_))));
}

#[test]
fn a_length_is_refused_before_its_bytes_arrive() {
    let mut bytes = (MAX_MESSAGE_BYTES + 1).to_le_bytes().to_vec();
    bytes.push(14);
    assert_eq!(
        decode(&bytes),
        Err(DecodeError::TooLong(MAX_MESSAGE_BYTES + 1))
    );
}

#[test]
fn a_count_can_not_make_it_reserve_memory() {
    // A CHANGES that claims four billion payloads.
    let mut body = vec![14];
    body.extend_from_slice(&0_u64.to_le_bytes());
    body.extend_from_slice(&u32::MAX.to_le_bytes());
    let mut bytes = u32::try_from(body.len()).unwrap().to_le_bytes().to_vec();
    bytes.extend_from_slice(&body);
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    assert!(matches!(decode(&bytes), Err(DecodeError::Damaged(_))));
}

#[test]
fn the_longest_changes_fit_a_message() {
    let payload = vec![7; 32 * 1024];
    let payloads = vec![payload; MAX_CHANGES_BYTES / (32 * 1024 + 4)];
    let message = Message::Changes {
        before: Position::new(u64::MAX),
        payloads,
    };
    let mut bytes = Vec::new();
    encode(&message, &mut bytes);
    assert!(bytes.len() <= MAX_MESSAGE_BYTES as usize + 8);
    assert_eq!(decode(&bytes).unwrap().unwrap().0, message);
}

proptest! {
    #[test]
    fn any_bytes_are_read_without_panicking(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        let _ = decode(&bytes);
    }

    #[test]
    fn changes_come_back_as_they_were_sent(
        before in any::<u64>(),
        payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..64), 0..16),
    ) {
        let message = Message::Changes { before: Position::new(before), payloads };
        let mut bytes = Vec::new();
        encode(&message, &mut bytes);
        prop_assert_eq!(decode(&bytes).unwrap().unwrap(), (message, bytes.len()));
    }
}
