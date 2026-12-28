//! The kinds of problems that `/status` can show.

/// Defines the kinds together with the names of their pages, so that none can be left out.
macro_rules! problems {
    ($($(#[$doc:meta])* $name:ident => $page:literal,)*) => {
        /// A kind of problem. Each has a page in `docs/guides/problems` that says what to do.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum Problem {
            $($(#[$doc])* $name,)*
        }

        impl Problem {
            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$name,)*];

            /// Returns the path of the page in the repository.
            pub const fn page(self) -> &'static str {
                match self {
                    $(Self::$name => concat!("docs/guides/problems/", $page, ".md"),)*
                }
            }
        }
    };
}

problems! {
    WriterStopped => "writer-stopped",
    BackgroundStopped => "background-stopped",
    WriteFailed => "write-failed",
    SyncFailed => "sync-failed",
    CheckpointFailed => "checkpoint-failed",
    MergeFailed => "merge-failed",
    DiskUnknown => "disk-unknown",
    MemoryShort => "memory-short",
    ManySeries => "many-series",
    /// Writes can be missing from a log that a start found damaged or missing.
    DamagedLog => "damaged-log",
    /// Blocks of segments in use are damaged, and `nova-server repair` hasn't taken them out yet.
    DamagedBlocks => "damaged-blocks",
    /// Segments on disk can't be read, so answers lack their points.
    SegmentsMissing => "segments-missing",
    /// Merging segments, or removing points from them, needs more space than there is.
    WaitingForRoom => "waiting-for-room",
    DiskFull => "disk-full",
    DiskFillingUp => "disk-filling-up",
    DiskNotAnswering => "disk-not-answering",
    BackupFailed => "backup-failed",
    /// Segments are damaged so that they can't be opened again, which only a backup can find out while the server runs.
    SegmentsUnusable => "segments-unusable",
    BackupDamaged => "backup-damaged",
    /// The certificate for encrypted connections has expired, will soon, or isn't valid yet.
    Certificate => "certificate",
    /// A replica hasn't followed its primary for a while.
    ReplicaNotFollowing => "replica-not-following",
    /// The old primary still accepts writes beside a new one, which took over without it.
    TwoPrimaries => "two-primaries",
    /// The file with the state of replication holds another one than the server keeps.
    StateUnstored => "state-unstored",
    /// Changed passwords, users, or certificates can't be used.
    ReloadFailed => "reload-failed",
    RollupFailed => "rollup-failed",
    /// The file with the record of administrative commands can't be written.
    AuditFileFailed => "audit-file-failed",
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        fs,
        path::{Path, PathBuf},
    };

    use super::Problem;

    const PAGES: &str = "docs/guides/problems/";

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn every_problem_has_a_page_and_every_page_a_problem() {
        let pages: BTreeSet<_> = Problem::ALL
            .iter()
            .map(|problem| problem.page().to_owned())
            .collect();
        assert_eq!(pages.len(), Problem::ALL.len(), "two have the same page");

        let files = fs::read_dir(root().join(PAGES)).unwrap();
        let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        let found: BTreeSet<_> = names
            .filter(|name| name != "README.md")
            .map(|name| format!("{PAGES}{name}"))
            .collect();
        assert_eq!(found, pages);

        let list = fs::read_to_string(root().join(PAGES).join("README.md")).unwrap();
        for page in &pages {
            let text = fs::read_to_string(root().join(page)).unwrap();
            for part in ["## Is data at risk?", "## What to do", "## When it is over"] {
                assert!(text.contains(part), "{page} lacks: {part}");
            }
            let name = page.strip_prefix(PAGES).unwrap();
            assert!(
                list.contains(&format!("]({name})")),
                "the list lacks {name}"
            );
        }
    }

    /// The engine names pages in its log, but doesn't know this list.
    #[test]
    fn the_log_only_names_pages_that_exist() {
        let mut directories = vec![root().join("crates/engine/src")];
        let mut mentioned = 0;
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let text = fs::read_to_string(&path).unwrap();
                    for part in text.split(PAGES).skip(1) {
                        let name = part.split('"').next().unwrap();
                        let page = root().join(PAGES).join(name);
                        assert!(page.is_file(), "{}: {name}", path.display());
                        mentioned += 1;
                    }
                }
            }
        }
        assert!(mentioned > 0);
    }
}
