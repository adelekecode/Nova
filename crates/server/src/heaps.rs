//! How many heaps glibc keeps for Nova's threads.
//!
//! glibc gives threads up to eight heaps for each core, and each keeps memory that was freed in it. With little
//! memory, that kept memory was most of what Nova used beyond what it counts, so Nova keeps two. glibc only reads
//! `MALLOC_ARENA_MAX` when the program starts, so Nova starts itself again with it, once, as the same process.

use std::ffi::OsStr;

/// The variable that glibc reads.
pub const VARIABLE: &str = "MALLOC_ARENA_MAX";
/// How many heaps Nova keeps, unless `MALLOC_ARENA_MAX` says otherwise.
pub const HEAPS: &str = "2";
/// Set by Nova when it starts itself again, so that it does that only once. It doesn't start with `NOVA_`, which is for
/// settings.
const DONE: &str = "MALLOC_ARENA_MAX_SET_BY_NOVA";

/// What Nova does when it starts.
#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Starts again with `MALLOC_ARENA_MAX`.
    StartAgain,
    /// Leaves it as it is: the person who started Nova chose it, or Nova already set it.
    Keep,
}

#[cfg(any(test, all(target_os = "linux", target_env = "gnu")))]
fn plan(chosen: Option<&OsStr>, done: Option<&OsStr>) -> Plan {
    if chosen.is_some() || done.is_some() {
        Plan::Keep
    } else {
        Plan::StartAgain
    }
}

/// Starts this process again with `MALLOC_ARENA_MAX`, if glibc keeps its heaps and nobody chose how many. It keeps
/// its process number and arguments. Returns only if it doesn't start again, or if that fails: then with the reason.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[must_use]
pub fn limit() -> Option<std::io::Error> {
    use std::os::unix::process::CommandExt;

    let (chosen, done) = (std::env::var_os(VARIABLE), std::env::var_os(DONE));
    if plan(chosen.as_deref(), done.as_deref()) == Plan::Keep {
        return None;
    }
    let mut arguments = std::env::args_os();
    let mut command = std::process::Command::new("/proc/self/exe");
    if let Some(name) = arguments.next() {
        command.arg0(name);
    }
    Some(
        command
            .args(arguments)
            .env(VARIABLE, HEAPS)
            .env(DONE, "1")
            .exec(),
    )
}

/// Other systems and allocators don't keep heaps like this.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[must_use]
pub const fn limit() -> Option<std::io::Error> {
    None
}

/// Says how many heaps glibc keeps for Nova, and who chose that.
#[must_use]
pub fn describe() -> String {
    describe_from(
        cfg!(all(target_os = "linux", target_env = "gnu")),
        std::env::var_os(VARIABLE).as_deref(),
        std::env::var_os(DONE).as_deref(),
    )
}

fn describe_from(is_glibc: bool, chosen: Option<&OsStr>, done: Option<&OsStr>) -> String {
    match (is_glibc, chosen) {
        (false, _) => "as the system's allocator chooses".to_owned(),
        (true, None) => "glibc's own, up to eight for each core".to_owned(),
        (true, Some(heaps)) if done.is_some() => format!("{}, set by Nova", heaps.display()),
        (true, Some(heaps)) => format!("{}, from {VARIABLE}", heaps.display()),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{Plan, describe_from, plan};

    #[test]
    fn nova_starts_again_only_once_and_never_against_a_choice() {
        let four = Some(OsStr::new("4"));
        let done = Some(OsStr::new("1"));
        assert_eq!(plan(None, None), Plan::StartAgain);
        assert_eq!(plan(four, None), Plan::Keep);
        // If glibc's variable was removed after Nova set it, Nova still doesn't start again and again.
        assert_eq!(plan(None, done), Plan::Keep);
        assert_eq!(plan(four, done), Plan::Keep);
    }

    #[test]
    fn it_says_who_chose_the_heaps() {
        let (two, done) = (Some(OsStr::new("2")), Some(OsStr::new("1")));
        assert_eq!(describe_from(true, two, done), "2, set by Nova");
        assert_eq!(describe_from(true, two, None), "2, from MALLOC_ARENA_MAX");
        assert_eq!(
            describe_from(true, None, None),
            "glibc's own, up to eight for each core"
        );
        assert_eq!(
            describe_from(false, None, None),
            "as the system's allocator chooses"
        );
    }
}
