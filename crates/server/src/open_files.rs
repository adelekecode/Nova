//! Makes room in the system's limit for open files for every connection that Nova allows.
//!
//! Each connection needs one file handle. Many systems let a program open only 1,024 files unless it asks for more,
//! so without this, Nova would fail to accept connections long before it has as many as it allows.

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use tracing::{info, warn};

/// File handles that Nova needs besides one for each connection: for its listeners, its log, and the files of stored
/// data that queries and background work read and write, often several at once. Redis keeps 32 for this, but it has
/// only a few files of its own.
const RESERVED_FILES: u64 = 256;

/// By how much the limit is lowered when the system refuses one. macOS, for example, refuses more than
/// `kern.maxfilesperproc`, however high the maximum is.
const STEP: u64 = 16;

/// Asks the system to let Nova open enough files for `connections`, and returns how many connections it can allow.
pub fn make_room(connections: usize) -> usize {
    let Rlimit { current, maximum } = getrlimit(Resource::Nofile);
    let (mut limit, mut allowed) = fit(current, maximum, connections);
    while let Some(files) = limit.filter(|_| limit != current) {
        let raised = Rlimit {
            current: Some(files),
            maximum,
        };
        if setrlimit(Resource::Nofile, raised).is_ok() {
            info!(open_files = files, "Nova raised its limit for open files");
            break;
        }
        // Some systems refuse less than the maximum, so less is tried until one is allowed.
        let lower = Some(files.saturating_sub(STEP)).max(current);
        (limit, allowed) = fit(current, lower, connections);
    }
    if let Some(files) = limit
        && allowed < connections
    {
        warn!(
            "Nova allows {connections} connections, but this system lets it open only {files} files, so it allows \
             {allowed}. Raise the limit for open files (ulimit -n, or LimitNOFILE for systemd) to allow more"
        );
    }
    allowed
}

/// Returns the limit for open files that `connections` need, from the current one and the most that the system allows,
/// and how many connections fit into it. `None` means that there is no limit. The limit is never lowered.
fn fit(current: Option<u64>, maximum: Option<u64>, connections: usize) -> (Option<u64>, usize) {
    let needed = u64::try_from(connections)
        .unwrap_or(u64::MAX)
        .saturating_add(RESERVED_FILES);
    if current.is_none_or(|current| current >= needed) {
        return (current, connections);
    }
    let limit = maximum.map_or(needed, |maximum| maximum.min(needed));
    if limit >= needed {
        return (Some(limit), connections);
    }
    let fitting = usize::try_from(limit.saturating_sub(RESERVED_FILES)).unwrap_or(usize::MAX);
    (Some(limit), fitting.max(1))
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn a_limit_that_is_high_enough_stays() {
        assert_eq!(
            fit(Some(10_256), Some(10_256), 10_000),
            (Some(10_256), 10_000)
        );
        assert_eq!(fit(Some(65_536), None, 10_000), (Some(65_536), 10_000));
        assert_eq!(fit(None, None, 10_000), (None, 10_000));
    }

    #[test]
    fn a_low_limit_is_raised_as_far_as_needed() {
        assert_eq!(
            fit(Some(1_024), Some(524_288), 10_000),
            (Some(10_256), 10_000)
        );
        assert_eq!(
            fit(Some(1_024), Some(10_256), 10_000),
            (Some(10_256), 10_000)
        );
    }

    #[test]
    fn fewer_connections_are_allowed_if_the_maximum_is_too_low() {
        assert_eq!(fit(Some(256), Some(1_024), 10_000), (Some(1_024), 768));
        assert_eq!(fit(Some(1_024), Some(1_024), 10_000), (Some(1_024), 768));
        // There is always room for one.
        assert_eq!(fit(Some(64), Some(100), 10_000), (Some(100), 1));
    }

    #[test]
    fn a_limit_without_maximum_is_raised_as_far_as_needed() {
        assert_eq!(fit(Some(256), None, 10_000), (Some(10_256), 10_000));
        assert_eq!(
            fit(Some(256), None, usize::MAX),
            (Some(u64::MAX), usize::MAX)
        );
    }
}
