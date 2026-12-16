//! Which allocator keeps Nova's memory.
//!
//! On Linux, Nova uses jemalloc, which it builds with itself. Each thread takes small blocks from a cache of its own,
//! and threads spread over several arenas, so they rarely wait for each other, however many connections write at once.
//! A thread of jemalloc gives pages that were freed back to the system over the following seconds, also while no
//! requests come. Large blocks start where their pages begin, which saves a page for each.
//!
//! Other systems keep their own allocator.

/// The server's own allocator, which `main.rs` makes its global one. Other programs that use this library, such as
/// the client, keep the system's. Its tests use the server's.
#[cfg(target_os = "linux")]
pub type Allocator = tikv_jemallocator::Jemalloc;

#[cfg(all(target_os = "linux", test))]
#[global_allocator]
static ALLOCATOR: Allocator = tikv_jemallocator::Jemalloc;

/// What jemalloc says about the memory it keeps, in bytes. See [`allocated`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    /// In blocks that Nova uses now.
    pub allocated: u64,
    /// In pages that hold such blocks. More than `allocated` by the free room between blocks.
    pub active: u64,
    /// In pages that the system has given, which includes pages that were freed and not given back yet.
    pub resident: u64,
    /// Given back to the system, but kept as addresses for later.
    pub retained: u64,
}

/// Returns what jemalloc keeps now, or `None` on systems where Nova doesn't use it.
#[cfg(target_os = "linux")]
#[must_use]
pub fn allocated() -> Option<Usage> {
    use tikv_jemalloc_ctl::{epoch, stats};

    let bytes =
        |read: tikv_jemalloc_ctl::Result<usize>| read.ok().and_then(|it| u64::try_from(it).ok());
    // jemalloc only counts again when it is asked to.
    epoch::advance().ok()?;
    Some(Usage {
        allocated: bytes(stats::allocated::read())?,
        active: bytes(stats::active::read())?,
        resident: bytes(stats::resident::read())?,
        retained: bytes(stats::retained::read())?,
    })
}

/// Other systems keep their own allocator.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub const fn allocated() -> Option<Usage> {
    None
}

/// Says which allocator keeps Nova's memory.
#[cfg(target_os = "linux")]
#[must_use]
pub fn describe() -> String {
    use tikv_jemalloc_ctl::{arenas, background_thread, version};

    let full = version::read().unwrap_or("of an unknown version");
    // Such as 5.4.0-0-g…, of which the first part is enough.
    let release = full.split('-').next().unwrap_or(full);
    let arenas = match arenas::narenas::read() {
        Ok(count) => count.to_string(),
        Err(_) => "?".to_owned(),
    };
    let returns = if background_thread::read().unwrap_or(false) {
        "a thread of its own gives freed pages back"
    } else {
        "freed pages go back while it allocates"
    };
    format!("jemalloc {release}, {arenas} arenas; {returns}")
}

/// Says which allocator keeps Nova's memory.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn describe() -> String {
    "the system's own".to_owned()
}

#[cfg(test)]
mod tests {
    use super::{allocated, describe};

    #[test]
    #[cfg(target_os = "linux")]
    fn jemalloc_keeps_the_memory_on_linux() {
        assert!(describe().starts_with("jemalloc 5."), "{}", describe());
        assert!(describe().contains("a thread of its own"), "{}", describe());
        let kept: Vec<u8> = vec![1; 1 << 20];
        let usage = allocated().unwrap();
        assert!(usage.allocated >= 1 << 20, "{usage:?}");
        assert!(usage.active >= usage.allocated, "{usage:?}");
        assert!(usage.resident >= usage.active, "{usage:?}");
        drop(kept);
    }

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn other_systems_keep_their_own_allocator() {
        assert_eq!(describe(), "the system's own");
        assert_eq!(allocated(), None);
    }
}
