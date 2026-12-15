//! How many queries run at the same time if no setting says it.
//!
//! Each takes a core while it runs, so more cores can answer more of them. But each can also use as much memory as the
//! limit for one query allows, so the memory of the machine or container limits how many there can be.

use std::{
    fmt::{self, Display, Formatter},
    fs, io,
    path::Path,
    thread,
};

use tokio::{
    runtime::{Builder, Runtime},
    sync::Semaphore,
};

use crate::ServerLimits;

/// Nova never chooses a lower number, since short queries would wait for a few long ones.
const LEAST: usize = 4;
/// Cores that queries leave for writes, for connections, and for moving points to disk.
const CORES_FOR_OTHERS: usize = 1;
/// Queries can use this part of the memory together: one in so many bytes. Points in memory, the index, and the cache
/// for files need the rest.
const PART_OF_MEMORY: u64 = 8;
/// How many threads there can be for short work that blocks, such as storing a deletion, besides those of queries.
const OTHER_THREADS: usize = 512;

/// How many queries run at the same time, and why.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConcurrentQueries {
    /// At least one.
    pub number: usize,
    reason: Reason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reason {
    Setting,
    Cores(usize),
    Memory { total: u64, per_query: u64 },
    UnknownMemory,
    Least,
}

impl Display for ConcurrentQueries {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "Up to {} queries run at once, ", self.number)?;
        match self.reason {
            Reason::Setting => formatter.write_str("as set with max_concurrent_queries"),
            Reason::Cores(cores) => write!(
                formatter,
                "because there are {cores} cores, and one is left for writes"
            ),
            Reason::Memory { total, per_query } => write!(
                formatter,
                "because they can use an eighth of {} MiB of memory, and each up to {} MiB",
                total >> 20,
                per_query >> 20
            ),
            Reason::UnknownMemory => formatter
                .write_str("because Nova can't find out how much memory there is on this system"),
            Reason::Least => formatter.write_str("which is the lowest default"),
        }
    }
}

impl ServerLimits {
    /// Returns how many queries run at the same time: the number that was set, or otherwise one that fits the cores and
    /// the memory that this process can use.
    #[must_use]
    pub fn concurrent_queries(&self) -> ConcurrentQueries {
        if let Some(number) = self.max_concurrent_queries {
            return ConcurrentQueries {
                number: number.clamp(1, Semaphore::MAX_PERMITS),
                reason: Reason::Setting,
            };
        }
        // This also knows the limits of a container.
        let cores = thread::available_parallelism().map_or(1, usize::from);
        choose(
            cores,
            usable_memory(Path::new("/")),
            self.query.max_memory_bytes,
        )
    }
}

fn choose(cores: usize, memory: Option<u64>, per_query: u64) -> ConcurrentQueries {
    let by_cores = cores.saturating_sub(CORES_FOR_OTHERS);
    let least = |reason| ConcurrentQueries {
        number: LEAST,
        reason,
    };
    if by_cores <= LEAST {
        return least(Reason::Least);
    }
    let Some(total) = memory else {
        return least(Reason::UnknownMemory);
    };
    let by_memory = total / PART_OF_MEMORY / per_query.max(1);
    let by_memory = usize::try_from(by_memory).unwrap_or(usize::MAX);
    let (number, reason) = if by_memory < by_cores {
        (by_memory, Reason::Memory { total, per_query })
    } else {
        (by_cores, Reason::Cores(cores))
    };
    if number <= LEAST {
        return least(Reason::Least);
    }
    ConcurrentQueries { number, reason }
}

/// Returns how many bytes of memory this process can use, or `None` if the system isn't Linux. This is the memory of the
/// machine, or less if it runs in a container or another group of processes with a limit.
pub(crate) fn usable_memory(root: &Path) -> Option<u64> {
    let total = fs::read_to_string(root.join("proc/meminfo")).ok()?;
    let total = total
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let total: u64 = total.trim().strip_suffix(" kB")?.parse().ok()?;
    let total = total.saturating_mul(1 << 10);
    let groups = fs::read_to_string(root.join("proc/self/cgroup")).unwrap_or_default();
    let limits = groups.lines().filter_map(|line| group_limit(root, line));
    Some(limits.fold(total, u64::min))
}

/// Returns the lowest memory limit of a group and those around it, from its line in `/proc/self/cgroup`.
fn group_limit(root: &Path, line: &str) -> Option<u64> {
    // The number of the hierarchy, what it controls, and the path. Version 2 has one hierarchy, which controls everything.
    let mut parts = line.splitn(3, ':').skip(1);
    let (controls, group) = (parts.next()?, parts.next()?);
    let (directory, file) = if controls.is_empty() {
        ("sys/fs/cgroup", "memory.max")
    } else if controls.split(',').any(|name| name == "memory") {
        ("sys/fs/cgroup/memory", "memory.limit_in_bytes")
    } else {
        return None;
    };
    let directory = root.join(directory);
    // In a container, the path can be that of the machine, which doesn't exist inside. The limit is then in the directory
    // itself, which comes last. Without a limit, the file has the word `max` or a number beyond any memory.
    Path::new(group.trim_start_matches('/'))
        .ancestors()
        .filter_map(|group| fs::read_to_string(directory.join(group).join(file)).ok())
        .filter_map(|limit| limit.trim().parse().ok())
        .min()
}

/// Starts the threads of a server.
///
/// Queries take threads from the same pool as other work that blocks. By default it has 512, so that a higher number of
/// queries could make deletions wait until one of them ends.
///
/// # Errors
///
/// Returns an error if the system refuses to start a thread.
pub fn start_runtime(limits: &ServerLimits) -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(limits.concurrent_queries().number + OTHER_THREADS)
        .build()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::{Arc, Barrier},
        time::Duration,
    };

    use nova_query::Limits;
    use tempfile::{TempDir, tempdir};
    use tokio::{task, time::timeout};

    use super::{OTHER_THREADS, choose, start_runtime, usable_memory};
    use crate::ServerLimits;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_default_follows_cores_and_memory() {
        let per_query = Limits::default().max_memory_bytes;
        for (cores, memory, expected) in [
            // As before on small machines, however little memory they have.
            (1, 64 * GIB, 4),
            (4, 64 * GIB, 4),
            (5, 64 * GIB, 4),
            (64, GIB, 4),
            (64, 0, 4),
            // One core is left for writes.
            (6, 64 * GIB, 5),
            (16, 64 * GIB, 15),
            (32, 64 * GIB, 31),
            (256, 1_024 * GIB, 255),
            // An eighth of the memory has to be enough.
            (64, 64 * GIB, 32),
            (16, 16 * GIB, 8),
            (64, 32 * GIB, 16),
            (64, 126 * GIB, 63),
            (64, 124 * GIB, 62),
        ] {
            let chosen = choose(cores, Some(memory), per_query);
            assert_eq!(chosen.number, expected, "{cores} cores, {memory} bytes");
            let used = chosen.number as u64 * per_query;
            assert!(expected == 4 || used <= memory / 8, "{used} of {memory}");
        }
        // Queries that can use more memory are fewer.
        assert_eq!(choose(64, Some(64 * GIB), GIB).number, 8);
        assert_eq!(choose(64, Some(64 * GIB), 0).number, 63);
        assert_eq!(choose(64, None, per_query).number, 4);
        assert_eq!(choose(0, None, per_query).number, 4);
    }

    #[test]
    fn it_says_why() {
        let show = |cores, memory| choose(cores, memory, GIB / 4).to_string();
        assert_eq!(
            show(16, Some(64 * GIB)),
            "Up to 15 queries run at once, because there are 16 cores, and one is left for writes"
        );
        assert_eq!(
            show(16, Some(16 * GIB)),
            "Up to 8 queries run at once, because they can use an eighth of 16384 MiB of memory, and each up to 256 MiB"
        );
        assert_eq!(
            show(16, None),
            "Up to 4 queries run at once, because Nova can't find out how much memory there is on this system"
        );
        assert_eq!(
            show(2, None),
            "Up to 4 queries run at once, which is the lowest default"
        );
    }

    #[test]
    fn a_number_that_was_set_wins() {
        let chosen = |number| {
            let limits = ServerLimits {
                max_concurrent_queries: Some(number),
                ..ServerLimits::default()
            };
            limits.concurrent_queries()
        };
        for number in [1, 2, 1_000] {
            assert_eq!(chosen(number).number, number);
        }
        assert_eq!(
            chosen(2).to_string(),
            "Up to 2 queries run at once, as set with max_concurrent_queries"
        );
        assert_eq!(chosen(0).number, 1);
        assert!(chosen(usize::MAX).number < usize::MAX - OTHER_THREADS);
        assert!(ServerLimits::default().concurrent_queries().number >= 4);
    }

    /// Returns a directory with these files, as the root of a system would have them.
    fn system(files: &[(&str, &str)]) -> TempDir {
        let root = tempdir().unwrap();
        for (path, contents) in files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        root
    }

    #[test]
    fn the_lowest_limit_of_memory_counts() {
        let machine = (
            "proc/meminfo",
            "MemTotal:        1000 kB\nMemFree:          10 kB\n",
        );
        let whole = 1_000 << 10;
        let group = |line| ("proc/self/cgroup", line);
        for (expected, files) in [
            (whole, &[][..]),
            // Version 2: directly in a container, in a service, and in a group around it.
            (
                5_000,
                &[group("0::/\n"), ("sys/fs/cgroup/memory.max", "5000\n")],
            ),
            (
                5_000,
                &[
                    group("0::/system.slice/nova.service\n"),
                    (
                        "sys/fs/cgroup/system.slice/nova.service/memory.max",
                        "5000\n",
                    ),
                    ("sys/fs/cgroup/system.slice/memory.max", "max\n"),
                ],
            ),
            (
                4_000,
                &[
                    group("0::/system.slice/nova.service\n"),
                    (
                        "sys/fs/cgroup/system.slice/nova.service/memory.max",
                        "5000\n",
                    ),
                    ("sys/fs/cgroup/system.slice/memory.max", "4000\n"),
                ],
            ),
            (
                whole,
                &[group("0::/\n"), ("sys/fs/cgroup/memory.max", "max\n")],
            ),
            // Version 1: the path is that of the machine, and doesn't exist in the container.
            (
                6_000,
                &[
                    group("5:cpu,cpuacct:/docker/ab\n4:memory:/docker/ab\n0::/docker/ab\n"),
                    ("sys/fs/cgroup/memory/memory.limit_in_bytes", "6000\n"),
                    ("sys/fs/cgroup/cpu/memory.limit_in_bytes", "1\n"),
                ],
            ),
            // No limit in version 1.
            (
                whole,
                &[
                    group("4:memory:/\n"),
                    (
                        "sys/fs/cgroup/memory/memory.limit_in_bytes",
                        "9223372036854771712\n",
                    ),
                ],
            ),
            (whole, &[group("nonsense\n4\n4:memory\n")]),
        ] {
            let root = system(files);
            assert_eq!(usable_memory(root.path()), None);
            fs::create_dir_all(root.path().join("proc")).unwrap();
            fs::write(root.path().join(machine.0), machine.1).unwrap();
            assert_eq!(usable_memory(root.path()), Some(expected), "{files:?}");
        }
        let damaged = system(&[("proc/meminfo", "MemTotal: many kB\n")]);
        assert_eq!(usable_memory(damaged.path()), None);
        assert_eq!(
            usable_memory(Path::new("/")).is_some(),
            cfg!(target_os = "linux")
        );
    }

    /// Otherwise, deletions and large writes would wait for queries.
    #[test]
    fn many_queries_leave_threads_for_other_work() {
        let limits = ServerLimits {
            max_concurrent_queries: Some(OTHER_THREADS + 1),
            ..ServerLimits::default()
        };
        let queries = limits.concurrent_queries().number;
        start_runtime(&limits).unwrap().block_on(async move {
            let all = Arc::new(Barrier::new(queries + 1));
            for _ in 0..queries {
                let all = Arc::clone(&all);
                task::spawn_blocking(move || all.wait());
            }
            let other = task::spawn_blocking(|| ());
            let result = timeout(Duration::from_secs(60), other).await;
            // Before any check, as the runtime waits for these threads when it ends.
            let end = task::spawn_blocking(move || all.wait());
            assert!(result.is_ok());
            end.await.unwrap();
        });
    }
}
