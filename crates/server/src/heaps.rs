//! Which allocator keeps Nova's memory.
//!
//! On Linux, Nova uses jemalloc, which it builds with itself. Each thread takes small blocks from a cache of its own,
//! and threads spread over four arenas, so they rarely wait for each other, however many connections write at once.
//! A thread of jemalloc gives pages that were freed back to the system after about a second, also while no requests
//! come. Large blocks start where their pages begin, which saves a page for each.
//!
//! jemalloc would keep freed pages for 10 seconds, in four arenas for each processor. Nova watches how much memory the
//! system says it uses, and in 1 GiB next to another program, the pages kept that way were enough for the kernel to stop
//! Nova. With four arenas and a second, Nova used less memory under pressure than with glibc, and no more processor
//! time. The settings are given when jemalloc is built, in `.cargo/config.toml`.
//!
//! Other systems keep their own allocator, and so does a build with a sanitizer, which has to see every allocation.
//! jemalloc would also start its thread without the sanitizer, which then crashes when that thread allocates.

/// jemalloc's settings, as `.cargo/config.toml` gives them to its build.
pub const SETTINGS: &str = "dirty_decay_ms:1000,narenas:4";

/// The server's own allocator, which `main.rs` makes its global one. Other programs that use this library, such as
/// the client, keep the system's. Its tests use the server's.
#[cfg(all(target_os = "linux", not(sanitized)))]
pub type Allocator = tikv_jemallocator::Jemalloc;

#[cfg(all(target_os = "linux", not(sanitized), test))]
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
#[cfg(all(target_os = "linux", not(sanitized)))]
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
#[cfg(any(not(target_os = "linux"), sanitized))]
#[must_use]
pub const fn allocated() -> Option<Usage> {
    None
}

/// Says which allocator keeps Nova's memory.
#[cfg(all(target_os = "linux", not(sanitized)))]
#[must_use]
pub fn describe() -> String {
    use tikv_jemalloc_ctl::{background_thread, config, version};

    let full = version::read().unwrap_or("of an unknown version");
    // Such as 5.4.0-0-g…, of which the first part is enough.
    let release = full.split('-').next().unwrap_or(full);
    let settings = config::malloc_conf::read().unwrap_or("");
    // jemalloc's build can leave a space or a NUL at the end.
    let settings = settings.trim_matches(|it: char| it.is_whitespace() || it == '\0');
    let returns = if background_thread::read().unwrap_or(false) {
        "a thread of its own gives freed pages back"
    } else {
        "freed pages go back while it allocates"
    };
    format!("jemalloc {release} ({settings}); {returns}")
}

/// Says which allocator keeps Nova's memory.
#[cfg(any(not(target_os = "linux"), sanitized))]
#[must_use]
pub fn describe() -> String {
    "the system's own".to_owned()
}

#[cfg(test)]
mod tests {
    use super::{allocated, describe};

    #[test]
    #[cfg(all(target_os = "linux", not(sanitized)))]
    fn jemalloc_keeps_the_memory_on_linux() {
        use tikv_jemalloc_ctl::{config, opt};

        // A build without .cargo/config.toml, or with other settings there, would keep much more memory.
        let settings = config::malloc_conf::read().unwrap();
        let given: Vec<&str> = settings
            .split(',')
            .map(|it| it.trim_matches(|it: char| it.is_whitespace() || it == '\0'))
            .collect();
        for setting in super::SETTINGS.split(',') {
            assert!(given.contains(&setting), "{setting} isn't in {settings:?}");
        }
        // jemalloc adds an arena of its own for very large blocks, which arenas.narenas would count too.
        assert_eq!(opt::narenas::read().unwrap(), 4);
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
    #[cfg(any(not(target_os = "linux"), sanitized))]
    fn other_systems_keep_their_own_allocator() {
        assert_eq!(describe(), "the system's own");
        assert_eq!(allocated(), None);
    }
}
