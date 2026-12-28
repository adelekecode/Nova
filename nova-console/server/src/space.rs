//! Room on the disk for copies and backups, which must not take it from the databases that are running.

use std::{
    io,
    path::Path,
    sync::{Mutex, PoisonError},
};

/// Stays free on the disk, for the databases that are running already.
const ROOM: u64 = 64 * 1024 * 1024;

/// What all backups and restores together have room for and may not have written yet.
static TAKEN: Mutex<u64> = Mutex::new(0);

/// Room that nobody else gets while this exists. It also counts what is written already, so what is left is rather
/// told too small than too large.
#[derive(Debug)]
pub struct Taken(u64);

impl Drop for Taken {
    fn drop(&mut self) {
        *TAKEN.lock().unwrap_or_else(PoisonError::into_inner) -= self.0;
    }
}

/// Why there is no room.
#[derive(Debug)]
pub struct NoRoom {
    pub needed: u64,
    /// Without what others have taken.
    pub free: u64,
}

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { needed, free } = self;
        write!(f, "it needs {needed} bytes, and the disk has {free} left")
    }
}

impl std::error::Error for NoRoom {}

/// Takes room for as many bytes on the disk of a folder, if enough stays free for everybody else.
pub fn take(folder: &Path, needed: u64) -> io::Result<Result<Taken, NoRoom>> {
    take_of(|| free_bytes(folder), needed)
}

/// Asks for the free bytes only while nobody else can take or give back room. Otherwise somebody could write their part
/// and give back its room in between, and it would seem to be free still.
fn take_of(
    free_bytes: impl FnOnce() -> io::Result<u64>,
    needed: u64,
) -> io::Result<Result<Taken, NoRoom>> {
    let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
    let free = free_bytes()?.saturating_sub(*taken);
    if free < needed.saturating_add(ROOM) {
        return Ok(Err(NoRoom { needed, free }));
    }
    *taken += needed;
    Ok(Ok(Taken(needed)))
}

/// The bytes that this program can still write.
fn free_bytes(folder: &Path) -> io::Result<u64> {
    // For tests, which can't fill a disk. A program that is built for use doesn't have it.
    #[cfg(debug_assertions)]
    if let Some(free) = std::env::var("TEST_FREE_BYTES")
        .ok()
        .and_then(|free| free.parse().ok())
    {
        return Ok(free);
    }
    let about = rustix::fs::statvfs(folder)?;
    Ok(about.f_bavail.saturating_mul(about.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_is_only_given_once() {
        let folder = std::env::temp_dir();
        let half = free_bytes(&folder).unwrap() / 2;
        let first = take(&folder, half).unwrap().unwrap();
        let refused = take(&folder, half).unwrap().unwrap_err();
        assert!(refused.free < half + ROOM, "{refused}");
        drop(first);
        drop(take(&folder, half).unwrap().unwrap());

        let is_locked = || TAKEN.try_lock().is_err();
        let asked = take_of(|| Ok(if is_locked() { ROOM + 1 } else { 0 }), 1);
        drop(
            asked
                .unwrap()
                .expect("the free space is asked for under the lock"),
        );
        assert_eq!(*TAKEN.lock().unwrap(), 0);
    }
}
