//! What servers send each other for replication and failover, and the files in which a server keeps its role and its
//! votes, are read exactly as they were written, or not at all.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, check_message};
use nova_replication::{
    ReplicationState, StateError, decode, encode,
    failover::{Votes, decode_voter, encode_voter},
};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    // Three in four inputs have a correct length and checksums, so that the fields behind them are read.
    let intact = kind % 16 < 12;
    match kind % 4 {
        0 => stream(&framed(input.0, intact)),
        1 => voter(&framed(input.0, intact)),
        2 => {
            let version = u32::from(input.byte() % 3);
            let bytes = file(*b"NVVT", version, input.0, intact);
            read_file(&bytes, Votes::decode, Votes::encode);
        }
        _ => {
            let version = u32::from(input.byte() % 3);
            let bytes = file(*b"NVRP", version, input.0, intact);
            read_file(&bytes, ReplicationState::decode, ReplicationState::encode);
        }
    }
});

/// A message with its length and checksum, as both kinds of messages have them.
fn framed(body: &[u8], intact: bool) -> Vec<u8> {
    if !intact {
        return body.to_vec();
    }
    let len = u32::try_from(body.len()).expect("inputs are short");
    let mut bytes = [&len.to_le_bytes()[..], body].concat();
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

/// A file with a header, its version, and both checksums.
fn file(magic: [u8; 4], version: u32, body: &[u8], intact: bool) -> Vec<u8> {
    if !intact {
        return body.to_vec();
    }
    let mut bytes = [&magic[..], &version.to_le_bytes()].concat();
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes.extend_from_slice(body);
    let checksum = crc32fast::hash(&bytes[12..]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

/// A message between a primary and a replica is written again exactly as it was read.
fn stream(bytes: &[u8]) {
    match decode(bytes) {
        Ok(Some((message, used))) => {
            assert!(used <= bytes.len());
            let mut written = Vec::new();
            encode(&message, &mut written);
            assert_eq!(written, bytes[..used], "{message:?}");
        }
        Ok(None) => assert!(bytes.len() < 4 || framed_len(bytes) > bytes.len()),
        Err(error) => check_message(&error),
    }
}

/// A message between voters is written again exactly as it was read.
fn voter(bytes: &[u8]) {
    match decode_voter(bytes) {
        Ok(Some((envelope, message, used))) => {
            assert!(used <= bytes.len());
            let mut written = Vec::new();
            encode_voter(&envelope, &message, &mut written);
            assert_eq!(written, bytes[..used], "{envelope:?} {message:?}");
        }
        Ok(None) => assert!(bytes.len() < 4 || framed_len(bytes) > bytes.len()),
        Err(error) => check_message(&error),
    }
}

/// How long a message says that it is, with its length and checksum.
fn framed_len(bytes: &[u8]) -> usize {
    let len = u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"));
    usize::try_from(len).expect("a message fits in memory") + 8
}

/// A file is written again exactly as it was read, and a newer version is told apart from damage.
fn read_file<T: std::fmt::Debug>(
    bytes: &[u8],
    read: impl Fn(&[u8]) -> Result<T, StateError>,
    write: impl Fn(&T) -> Vec<u8>,
) {
    match read(bytes) {
        Ok(value) => assert_eq!(write(&value), bytes, "{value:?}"),
        Err(StateError::Newer(version)) => {
            assert_ne!(version, 1);
            assert_eq!(bytes.get(4..8), Some(&version.to_le_bytes()[..]));
        }
        Err(error) => check_message(&error),
    }
}
