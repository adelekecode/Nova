//! Space on the disk that Nova keeps for itself, so that it can still free some once the disk is full.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use nova_storage::{on_disk, sync};
use tracing::info;

const FILE_NAME: &str = "RESERVE";
const UNFINISHED_FILE_NAME: &str = "RESERVE.tmp";
/// How much is written between two checks of whether something else is more important.
const CHUNK_BYTES: usize = if cfg!(test) { 64 } else { 16 * 1024 };

/// A file whose only purpose is its size. Deleting it makes room for steps such as writing the manifest
/// that no longer lists expired segments.
pub struct Reserve {
    path: PathBuf,
    unfinished: PathBuf,
}

impl Reserve {
    pub fn new(directory: &Path) -> Self {
        let reserve = Self {
            path: directory.join(FILE_NAME),
            unfinished: directory.join(UNFINISHED_FILE_NAME),
        };
        // From a crash. There usually is none.
        let _ = on_disk(|| fs::remove_file(&reserve.unfinished));
        reserve
    }

    pub fn exists(&self) -> bool {
        on_disk(|| self.path.exists())
    }

    /// Deletes the file. Returns whether that made room.
    pub fn release(&self) -> bool {
        let is_released = on_disk(|| fs::remove_file(&self.path)).is_ok();
        if is_released {
            info!("the disk is full, so the space that was kept for this is used now");
        }
        is_released
    }

    /// Creates the file. Gives up and leaves nothing if `go_on` returns false.
    pub fn fill(&self, bytes: u64, go_on: impl FnMut() -> bool) -> io::Result<()> {
        let filled = self.write(bytes, go_on);
        if !matches!(filled, Ok(true)) {
            let _ = on_disk(|| fs::remove_file(&self.unfinished));
        }
        filled.map(|_| ())
    }

    fn write(&self, bytes: u64, mut go_on: impl FnMut() -> bool) -> io::Result<bool> {
        let mut file = on_disk(|| File::create(&self.unfinished))?;
        let mut noise = Noise::new();
        let mut chunk = [0; CHUNK_BYTES];
        let mut left = bytes;
        while left > 0 {
            if !go_on() {
                return Ok(false);
            }
            let length = CHUNK_BYTES.min(usize::try_from(left).unwrap_or(CHUNK_BYTES));
            noise.fill(&mut chunk[..length]);
            on_disk(|| file.write_all(&chunk[..length]))?;
            left -= length as u64;
        }
        // Some systems only find the space for it now.
        on_disk(|| sync::file(&file))?;
        on_disk(|| fs::rename(&self.unfinished, &self.path))?;
        Ok(true)
    }
}

/// Bytes that no filesystem can compress, since some store zeros in no space at all. This is `SplitMix64`.
struct Noise(u64);

impl Noise {
    fn new() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        Self(now.map_or(1, |now| now.as_secs() ^ u64::from(now.subsec_nanos())))
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            value ^= value >> 31;
            chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::Reserve;

    #[test]
    fn the_file_is_complete_or_missing_and_frees_space_once() {
        let directory = tempdir().unwrap();
        let reserve = Reserve::new(directory.path());
        assert!(!reserve.exists() && !reserve.release());

        let mut chunks = 0;
        let give_up = || {
            chunks += 1;
            chunks < 3
        };
        reserve.fill(1000, give_up).unwrap();
        assert!(!reserve.exists());
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);

        reserve.fill(1000, || true).unwrap();
        let bytes = std::fs::read(directory.path().join("RESERVE")).unwrap();
        assert_eq!(bytes.len(), 1000);
        // Eight equal bytes in a row would be the start of something that can be compressed.
        assert!(bytes.chunks(8).all(|chunk| chunk != [chunk[0]; 8]));
        assert!(reserve.exists() && reserve.release() && !reserve.release());

        // What a crash left is removed.
        std::fs::write(directory.path().join("RESERVE.tmp"), b"x").unwrap();
        Reserve::new(directory.path());
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);
    }
}
