//! How glibc keeps memory for Nova's threads.
//!
//! glibc gives threads up to eight heaps for each core, and each keeps memory that was freed in it. With little
//! memory, that kept memory was most of what Nova used beyond what it counts, so Nova keeps two heaps. Large blocks,
//! from 1 MiB on, get pages of their own from the system, which go back to it as soon as the block is freed. By
//! default glibc raises that limit up to 32 MiB once a large block was freed, and then keeps those blocks in its
//! heaps as well. Under pressure, that difference decided whether the kernel stopped Nova.
//!
//! glibc only reads these variables when the program starts, so Nova starts itself again with them, once, as the same
//! process. It never changes one that the person who started Nova set.

use std::ffi::OsStr;

/// The variable that says how many heaps glibc keeps.
pub const HEAPS_VARIABLE: &str = "MALLOC_ARENA_MAX";
/// How many heaps Nova keeps, unless `MALLOC_ARENA_MAX` says otherwise.
pub const HEAPS: &str = "2";
/// The variable that says from which size on a block gets pages of its own. Setting it also keeps glibc from raising it.
pub const LARGE_VARIABLE: &str = "MALLOC_MMAP_THRESHOLD_";
/// From 1 MiB on, unless `MALLOC_MMAP_THRESHOLD_` says otherwise.
pub const LARGE_BYTES: &str = "1048576";
/// What Nova sets, and to what.
pub const SETTINGS: [(&str, &str); 2] = [(HEAPS_VARIABLE, HEAPS), (LARGE_VARIABLE, LARGE_BYTES)];
/// Set by Nova when it starts itself again, so that it does that only once. It lists the variables that Nova set. It
/// doesn't start with `NOVA_`, which is for settings.
const DONE: &str = "MALLOC_ARENA_MAX_SET_BY_NOVA";

/// The variables that Nova sets when it starts again: those that nobody chose. None if it doesn't start again, because
/// it did already, or because all were chosen.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn to_set(
    chosen: [Option<&OsStr>; 2],
    done: Option<&OsStr>,
) -> Option<Vec<(&'static str, &'static str)>> {
    if done.is_some() {
        return None;
    }
    let missing: Vec<_> = SETTINGS
        .into_iter()
        .zip(chosen)
        .filter_map(|(setting, chosen)| chosen.is_none().then_some(setting))
        .collect();
    (!missing.is_empty()).then_some(missing)
}

/// Starts this process again with the variables of glibc that nobody chose. It keeps its process number and
/// arguments. Returns only if it doesn't start again, or if that fails: then with the reason.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[must_use]
pub fn limit() -> Option<std::io::Error> {
    use std::os::unix::process::CommandExt;

    let chosen = SETTINGS.map(|(variable, _)| std::env::var_os(variable));
    let done = std::env::var_os(DONE);
    let missing = to_set(chosen.each_ref().map(Option::as_deref), done.as_deref())?;
    let mut arguments = std::env::args_os();
    let mut command = std::process::Command::new("/proc/self/exe");
    if let Some(name) = arguments.next() {
        command.arg0(name);
    }
    let names: Vec<_> = missing.iter().map(|(variable, _)| *variable).collect();
    Some(
        command
            .args(arguments)
            .envs(missing)
            .env(DONE, names.join(","))
            .exec(),
    )
}

/// Other systems and allocators don't keep heaps like this.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub const fn limit() -> Option<std::io::Error> {
    None
}

/// Says how glibc keeps memory for Nova, and who chose that.
#[must_use]
pub fn describe() -> String {
    let [heaps, large] = SETTINGS.map(|(variable, _)| std::env::var_os(variable));
    describe_from(
        cfg!(all(target_os = "linux", target_env = "gnu")),
        [heaps.as_deref(), large.as_deref()],
        std::env::var_os(DONE).as_deref(),
    )
}

fn describe_from(is_glibc: bool, chosen: [Option<&OsStr>; 2], done: Option<&OsStr>) -> String {
    if !is_glibc {
        return "as the system's allocator chooses".to_owned();
    }
    let done = done.and_then(OsStr::to_str).unwrap_or_default();
    let by_whom = |variable: &str| {
        if done.split(',').any(|name| name == variable) {
            "set by Nova".to_owned()
        } else {
            format!("from {variable}")
        }
    };
    let heaps = chosen[0].map_or_else(
        || "glibc's own, up to eight for each core".to_owned(),
        |heaps| format!("{}, {}", heaps.display(), by_whom(HEAPS_VARIABLE)),
    );
    let large = chosen[1].map_or_else(
        || "glibc's own limit for large blocks".to_owned(),
        |bytes| {
            let by_whom = by_whom(LARGE_VARIABLE);
            format!(
                "blocks from {} bytes on given back at once, {by_whom}",
                bytes.display()
            )
        },
    );
    format!("{heaps}; {large}")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{describe_from, to_set};

    #[test]
    fn nova_starts_again_only_once_and_never_against_a_choice() {
        let four = Some(OsStr::new("4"));
        let done = Some(OsStr::new("MALLOC_ARENA_MAX"));
        let both = vec![
            ("MALLOC_ARENA_MAX", "2"),
            ("MALLOC_MMAP_THRESHOLD_", "1048576"),
        ];
        assert_eq!(to_set([None, None], None), Some(both));
        // As in a container image that sets the heaps: Nova only adds the other one.
        let large = vec![("MALLOC_MMAP_THRESHOLD_", "1048576")];
        assert_eq!(to_set([four, None], None), Some(large));
        assert_eq!(
            to_set([None, four], None),
            Some(vec![("MALLOC_ARENA_MAX", "2")])
        );
        assert_eq!(to_set([four, four], None), None);
        // If a variable was removed after Nova set it, Nova still doesn't start again and again.
        assert_eq!(to_set([None, None], done), None);
        assert_eq!(to_set([four, None], done), None);
    }

    #[test]
    fn it_says_who_chose_what() {
        let (two, large) = (Some(OsStr::new("2")), Some(OsStr::new("1048576")));
        let both = Some(OsStr::new("MALLOC_ARENA_MAX,MALLOC_MMAP_THRESHOLD_"));
        assert_eq!(
            describe_from(true, [two, large], both),
            "2, set by Nova; blocks from 1048576 bytes on given back at once, set by Nova"
        );
        let one = Some(OsStr::new("MALLOC_MMAP_THRESHOLD_"));
        assert_eq!(
            describe_from(true, [two, large], one),
            "2, from MALLOC_ARENA_MAX; blocks from 1048576 bytes on given back at once, set by Nova"
        );
        assert_eq!(
            describe_from(true, [None, None], None),
            "glibc's own, up to eight for each core; glibc's own limit for large blocks"
        );
        assert_eq!(
            describe_from(false, [None, None], None),
            "as the system's allocator chooses"
        );
    }
}
