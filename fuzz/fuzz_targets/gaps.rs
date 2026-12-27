//! Notes of gaps are read as they were stored or not at all, and what is read can be stored and read again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_fuzz::{Input, contents, layout, write_file};
use nova_storage::{GAPS_FILE_NAME, MAX_GAPS, load_gaps, store_gaps};

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    let kind = input.byte();
    // Three in four files have correct checksums, and some have a version this build doesn't know.
    let file = if kind % 4 == 3 {
        input.0.to_vec()
    } else {
        let version = if kind % 4 == 2 { 2 } else { 1 };
        let checksum = crc32fast::hash(input.0).to_le_bytes();
        [&layout::header(*b"NVGP", version), input.0, &checksum].concat()
    };
    let path = write_file(GAPS_FILE_NAME, &file);
    let directory = path.parent().expect("a file has a directory");
    let Ok((generation, gaps)) = load_gaps(directory) else {
        // A file that can't be read is left as it is.
        assert_eq!(contents(&path), file);
        return;
    };
    assert!(gaps.len() <= MAX_GAPS);

    // What was read can be stored, is read the same, and is stored the same way again.
    store_gaps(directory, generation, &gaps).expect("store what was read");
    let stored = contents(&path);
    let (again, read) = load_gaps(directory).expect("read what was stored");
    assert_eq!(
        format!("{:?}", (again, &read)),
        format!("{:?}", (generation, &gaps))
    );
    store_gaps(directory, again, &read).expect("store it again");
    assert_eq!(contents(&path), stored);
});
