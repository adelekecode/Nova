//! A backup's POSITION must be read exactly as it was written, or count as damaged. A wrong position would carry out
//! logs that don't fit the backup.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::position::{self, LogStart, Noted};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    let version = [1, 1, 1, 2][usize::from(input.byte() % 4)];

    // Three in four files have the layout of the documentation and a correct checksum.
    let file = if kind % 4 == 3 {
        input.0.to_vec()
    } else {
        let checksum = crc32fast::hash(input.0).to_le_bytes();
        [&layout::header(*b"NPOS", version), input.0, &checksum].concat()
    };
    let path = write_file(position::FILE_NAME, &file);
    let directory = path.parent().expect("a file has a directory");
    let noted = position::read(directory).expect("an existing file can be read");
    assert_eq!(contents(&path), file, "reading never changes the file");
    let expected = expected(&file);
    match (noted, expected) {
        (Noted::At(start), Some(expected)) => {
            assert_eq!(start, expected);
            // Written again, it is the same file.
            position::write(directory, &start).expect("write the file");
            assert_eq!(contents(&path), file);
        }
        (Noted::Damaged(_), None) => {}
        (noted, expected) => panic!("{noted:?}, but expected {expected:?}"),
    }
});

/// Reads the file by its documentation: the header, the stream, the term, the position, and a checksum of them.
fn expected(file: &[u8]) -> Option<LogStart> {
    let header = layout::header(*b"NPOS", 1);
    let body = file.strip_prefix(header.as_slice())?;
    if body.len() != 16 + 8 + 16 + 8 + 4 {
        return None;
    }
    let (fields, checksum) = body.split_at(body.len() - 4);
    if crc32fast::hash(fields).to_le_bytes() != checksum {
        return None;
    }
    let array = |at: usize| -> [u8; 16] { fields[at..at + 16].try_into().expect("16 bytes") };
    let number = |at: usize| u64::from_le_bytes(fields[at..at + 8].try_into().expect("8 bytes"));
    Some(LogStart {
        stream: array(0),
        term: (number(16), array(24)),
        position: number(40),
    })
}
