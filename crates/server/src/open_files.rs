//! Makes room in the system's limit for open files for every connection that Nova allows.
//!
//! Each connection needs one file handle. Many systems let a program open only 1,024 files unless it asks for more,
//! so without this, Nova would fail to accept connections long before it has as many as it allows.
//!
//! Queries need several handles each. If they had to share those of everything else, many at once could leave none for
//! a new log, or for moving points from memory to disk.

use nova_engine::FILES_PER_QUERY;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use tracing::{info, warn};

/// File handles that Nova needs besides those of clients and queries. About 170 can be in use at once: 25 for the
/// listeners, the runtime, the log, and other files that are always open, 64 for connections to the status page, 12 for
/// a merge of 8 segments, 17 for a rollup, 4 for a backup, 24 for copies to 8 replicas, and about 25 for short work
/// such as deletions, rules, the check of the copies of indexes, and connections to a primary and other voters.
const RESERVED_FILES: u64 = 256;

/// By how much the limit is lowered when the system refuses one. macOS, for example, refuses more than
/// `kern.maxfilesperproc`, however high the maximum is.
const STEP: u64 = 16;

/// Asks the system to let Nova open enough files for `connections` and for `queries` at once, and returns how many
/// connections it can allow.
pub fn make_room(connections: usize, queries: usize) -> usize {
    let Rlimit { current, maximum } = getrlimit(Resource::Nofile);
    let reserved = reserved_for(queries);
    let (mut limit, mut allowed) = fit(current, maximum, connections, reserved);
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
        (limit, allowed) = fit(current, lower, connections, reserved);
    }
    if let Some(files) = limit
        && allowed < connections
    {
        warn!(
            "Nova allows {connections} connections, but this system lets it open only {files} files, and {reserved} of \
             them are for its own files and up to {queries} queries at once, so it allows {allowed}. Raise the limit \
             for open files (ulimit -n, or LimitNOFILE for systemd) or lower max_concurrent_queries to allow more"
        );
    }
    allowed
}

/// Returns how many handles aren't for connections if so many queries can run at once.
fn reserved_for(queries: usize) -> u64 {
    let files = queries.saturating_mul(FILES_PER_QUERY);
    RESERVED_FILES.saturating_add(u64::try_from(files).unwrap_or(u64::MAX))
}

/// Returns the limit for open files that `connections` and the reserved ones need, from the current one and the most
/// that the system allows, and how many connections fit into it, at least one. `None` means that there is no limit. The
/// limit is never lowered.
fn fit(
    current: Option<u64>,
    maximum: Option<u64>,
    connections: usize,
    reserved: u64,
) -> (Option<u64>, usize) {
    let needed = u64::try_from(connections)
        .unwrap_or(u64::MAX)
        .saturating_add(reserved);
    if current.is_none_or(|current| current >= needed) {
        return (current, connections);
    }
    let limit = maximum.map_or(needed, |maximum| maximum.min(needed));
    if limit >= needed {
        return (Some(limit), connections);
    }
    let fitting = usize::try_from(limit.saturating_sub(reserved)).unwrap_or(usize::MAX);
    (Some(limit), fitting.max(1))
}

#[cfg(test)]
mod tests {
    use super::reserved_for;

    /// Fits with 256 handles for everything else.
    fn fit(current: Option<u64>, maximum: Option<u64>, connections: usize) -> (Option<u64>, usize) {
        super::fit(current, maximum, connections, 256)
    }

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

    #[test]
    fn each_query_at_once_has_room_for_its_files() {
        assert_eq!([0, 4, 32].map(reserved_for), [256, 324, 800]);
        assert_eq!(reserved_for(usize::MAX), u64::MAX);
        let fit =
            |maximum, queries| super::fit(Some(256), Some(maximum), 10_000, reserved_for(queries));
        assert_eq!(fit(524_288, 32), (Some(10_800), 10_000));
        assert_eq!(fit(1_024, 4), (Some(1_024), 700));
        assert_eq!(fit(1_024, 32), (Some(1_024), 224));
        // Too few even for those. Nova starts nevertheless.
        assert_eq!(fit(700, 32), (Some(700), 1));
    }
}
