//! Says at the start whether the databases are likely to outlive the next deploy.
//!
//! Every deploy replaces the container with everything in it. Only what is on a volume stays, and nothing else would
//! tell that there is none: the console works, and after the next deploy every database is empty.

use std::{fs, path::Path};

use serde::Serialize;
use tracing::{error, info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// On a disk of its own, such as a volume.
    Volume,
    /// On the disk of a machine that isn't a container.
    Machine,
    /// In the container, which ends with the next deploy.
    Container,
    /// In memory, which is empty after every start.
    Memory,
    /// Only Linux says what is mounted where.
    Unknown,
}

/// Where the databases are.
pub fn find(folder: &Path) -> Place {
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    // Docker and Podman leave these files, and in a container this is mostly the first process.
    let is_container = std::process::id() == 1
        || ["/.dockerenv", "/run/.containerenv"]
            .iter()
            .any(|file| Path::new(file).exists());
    place(&mounts, folder, is_container)
}

/// Logs where the databases are, as loudly as they are in danger, and returns whether they are likely to stay. The
/// console starts in any case.
pub fn tell(place: Place, folder: &Path, has_backups: bool) -> bool {
    let folder = folder.display();
    let lost = match place {
        Place::Container => "are inside of the container, and the next deploy removes them",
        Place::Memory => "are only in memory, and the next start removes them",
        Place::Volume | Place::Machine | Place::Unknown => {
            if has_backups {
                info!(%folder, ?place, "the databases are backed up every night");
            } else {
                warn!(%folder, ?place, "nothing is backed up, as BACKUP_URL is not set: this folder is the only copy of all databases");
            }
            return true;
        }
    };
    if has_backups {
        error!(%folder, "THE DATABASES ARE LIKELY TO BE LOST: they {lost}. Only the backup of the last night stays. Mount a volume at DATA_DIR");
    } else {
        error!(%folder, "THE DATABASES ARE LIKELY TO BE LOST: they {lost}. There are no backups either. Mount a volume at DATA_DIR, and set BACKUP_URL");
    }
    false
}

/// Where a folder is, from `/proc/self/mountinfo`.
fn place(mounts: &str, folder: &Path, is_container: bool) -> Place {
    // The deepest one holds the folder, and the last one of several at the same place.
    let mount = mounts
        .lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let point = unescaped(before.split(' ').nth(4)?);
            let kind = after.split(' ').next()?;
            folder.starts_with(&point).then_some((point, kind))
        })
        .max_by_key(|(point, _)| Path::new(point).components().count());
    match mount {
        None => Place::Unknown,
        Some((_, "tmpfs" | "ramfs")) => Place::Memory,
        Some((point, _)) if point != "/" => Place::Volume,
        // The layers of an image are put together by one of these.
        Some((_, "overlay" | "aufs" | "fuse-overlayfs" | "fuse.fuse-overlayfs")) => {
            Place::Container
        }
        Some(_) if is_container => Place::Container,
        Some(_) => Place::Machine,
    }
}

/// Spaces, tabs, line breaks, and backslashes are written as `\` with three octal digits.
fn unescaped(point: &str) -> String {
    [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\134", "\\"),
    ]
    .iter()
    .fold(point.to_owned(), |point, (code, letter)| {
        point.replace(code, letter)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERLAY: &str = "612 540 0:52 / / ro,relatime master:1 - overlay overlay rw,lowerdir=/a\n\
                           613 612 0:55 / /proc rw,nosuid - proc proc rw\n";
    const DISK: &str = "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n";

    fn at(mounts: &str, folder: &str, is_container: bool) -> Place {
        place(mounts, Path::new(folder), is_container)
    }

    #[test]
    fn a_folder_without_a_volume_ends_with_its_container() {
        assert_eq!(at(OVERLAY, "/data", false), Place::Container);
        // Some hosts give a container a whole disk as `/`.
        assert_eq!(at(DISK, "/data", true), Place::Container);
        assert_eq!(at(DISK, "/srv/nova", false), Place::Machine);
        assert_eq!(at("", "/data", true), Place::Unknown);
    }

    #[test]
    fn a_volume_stays_and_memory_does_not() {
        let volume = "614 612 8:1 /volumes/databases /data rw master:1 - ext4 /dev/sda1 rw\n";
        let mounts = format!("{OVERLAY}{volume}");
        assert_eq!(at(&mounts, "/data", true), Place::Volume);
        assert_eq!(at(&mounts, "/data/console", true), Place::Volume);
        // Another folder that only begins with the same letters isn't on it.
        assert_eq!(at(&mounts, "/database", true), Place::Container);
        let memory = format!("{mounts}615 614 0:60 / /data rw - tmpfs tmpfs rw\n");
        assert_eq!(at(&memory, "/data", true), Place::Memory);
        let spaced = format!("{OVERLAY}616 612 8:1 / /my\\040data rw - xfs /dev/sda1 rw\n");
        assert_eq!(at(&spaced, "/my data", true), Place::Volume);
    }
}
