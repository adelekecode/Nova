//! Offline inspection and repair of the segments of a closed database.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{
    CheckedSegment, DeletedPoints, LiveSegment, RepairedSegment, Segment, SegmentStore, WalError,
};
use nova_types::{Retention, SeriesKey};

use crate::{
    EngineError, SEGMENTS_DIRECTORY_NAME,
    deletions::{Deletions, Hidden},
    descriptions::Descriptions,
    lock_data_directory, logs,
    retention::{Cutoffs, SharedRules},
    system_time,
};

/// Opens every live segment of a closed database, oldest first, without reading their points or changing
/// anything.
///
/// # Errors
///
/// Returns [`EngineError::DataDirectoryLocked`] while an engine has the directory open, or another error
/// if there is no database or the list of live segments cannot be read. A segment that cannot be opened is
/// part of the result.
pub fn list_segments(data_directory: impl AsRef<Path>) -> Result<Vec<LiveSegment>, EngineError> {
    let (directory, _lock) = lock_existing(data_directory.as_ref())?;
    Ok(nova_storage::live_segments(&directory)?)
}

/// The segments of a closed database, which stays closed for as long as this exists.
#[derive(Debug)]
pub struct SegmentInspection {
    directory: PathBuf,
    segments: Vec<CheckedSegment>,
    deletions: Deletions,
    _lock: File,
}

/// Reads every live segment of a closed database and finds what is damaged, without changing anything.
///
/// Points that were deleted or have expired don't count as lost. This uses the stored limits of series, the stored rules, and
/// `retention` for series that have neither.
///
/// # Errors
///
/// Returns the same errors as [`list_segments`], or another error if the stored limits, rules, or deletions are
/// damaged. A
/// segment that cannot be repaired is part of the result.
pub fn inspect_segments(
    data_directory: impl AsRef<Path>,
    retention: Retention,
) -> Result<SegmentInspection, EngineError> {
    let data_directory = data_directory.as_ref();
    let (directory, lock) = lock_existing(data_directory)?;
    let descriptions = Arc::new(Descriptions::load_unchangeable(data_directory)?);
    let rules = SharedRules::load(data_directory, retention, descriptions)?;
    let cutoffs = Cutoffs::new(rules.get(), system_time());
    let are_required = SegmentStore::read_requires_deletions(&directory)?;
    let deletions = Deletions::load(data_directory, are_required)?;
    let segments = with_deleted_points(&deletions, |deleted| {
        nova_storage::check_segments(&directory, |key| cutoffs.of(key), deleted)
    })?;
    Ok(SegmentInspection {
        directory,
        segments,
        deletions,
        _lock: lock,
    })
}

impl SegmentInspection {
    /// The live segments, oldest first.
    #[must_use]
    pub fn segments(&self) -> &[CheckedSegment] {
        &self.segments
    }

    /// Replaces every damaged segment with a new one that holds its intact blocks and describes them correctly, and keeps
    /// the originals. Deleted points are left out for good, as far as they are still in there. `on_repaired` is called
    /// after each of them. See [`nova_storage::repair_segments`].
    ///
    /// # Errors
    ///
    /// Returns an error without changing anything if a segment cannot be repaired, or another error if a
    /// file cannot be read or written. Every segment is then either as it was or repaired.
    pub fn repair(self, on_repaired: impl FnMut(RepairedSegment)) -> Result<(), EngineError> {
        with_deleted_points(&self.deletions, |deleted| {
            nova_storage::repair_segments(&self.directory, self.segments, deleted, on_repaired)
        })?;
        Ok(())
    }
}

/// Calls something with the points that deletions hide.
fn with_deleted_points<T>(deletions: &Deletions, call: impl FnOnce(DeletedPoints) -> T) -> T {
    let ranges = |segment: &Segment, key: &SeriesKey| {
        Hidden::on_disk(&deletions.of(key), segment).into_ranges()
    };
    call(DeletedPoints {
        next_segment: deletions.next_segment(),
        ranges: &ranges,
    })
}

/// Locks a data directory only if it holds a database, so a mistyped path never creates a directory.
fn lock_existing(data_directory: &Path) -> Result<(PathBuf, File), EngineError> {
    let segments = data_directory.join(SEGMENTS_DIRECTORY_NAME);
    // Without segments, there has to be a log. Its absence doesn't prevent saving segments.
    if !segments.is_dir() {
        fs::metadata(logs::path(data_directory, 0)).map_err(WalError::from)?;
    }
    Ok((segments, lock_data_directory(data_directory)?))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, sync::Arc};

    use nova_storage::{RepairedSegment, SegmentStore};
    use nova_types::{Point, Retention, SeriesKey};
    use tempfile::tempdir;

    use super::{SegmentInspection, inspect_segments, list_segments};
    use crate::{Description, Engine, EngineError, SEGMENTS_DIRECTORY_NAME, system_time};

    const FOREVER: Retention = Retention::FOREVER;

    fn cpu() -> SeriesKey {
        "cpu".parse().unwrap()
    }

    /// A repaired segment has a new number, which must not make its deleted points visible again.
    #[test]
    fn deleted_points_stay_away_after_a_repair() {
        let directory = tempdir().unwrap();
        for value in [1.0, 2.0] {
            let points: Vec<_> = (0..10_000).map(|time| (time, value)).collect();
            add_segment(directory.path(), &points);
        }
        let engine = Engine::open(directory.path()).unwrap();
        // A whole block and a part of the next one. The last block is damaged below.
        let first_block = i64::try_from(nova_storage::MAX_BLOCK_POINTS).unwrap();
        let range = (0, first_block + 9);
        engine.delete_series(cpu(), range.0, range.1).unwrap();
        engine.write(cpu(), &Point::new(3, 3.0)).unwrap();
        let newest = [Point::new(3, 3.0)];
        assert_eq!(engine.range(&cpu(), range.0, range.1).unwrap(), newest);
        drop(engine);
        for segment in list_segments(directory.path()).unwrap() {
            let mut contents = fs::read(&segment.path).unwrap();
            let opened = segment.segment.unwrap();
            let blocks = opened.get(&cpu()).unwrap().blocks(i64::MIN, i64::MAX);
            // The third one follows the 12-byte header and the first two.
            let before: u64 = blocks.take(2).map(|block| block.file_bytes()).sum();
            let position = usize::try_from(before).unwrap() + 14;
            contents[position] ^= 1;
            fs::write(&segment.path, contents).unwrap();
        }
        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        let lost = &inspection.segments()[1].result.as_ref().unwrap().lost[0];
        assert!(lost.span().is_some() && lost.earlier.points == 0);
        assert_eq!(repair(inspection).len(), 2);
        for _ in 0..2 {
            let engine = Engine::open(directory.path()).unwrap();
            let found = engine.range(&cpu(), 0, range.1 + 1).unwrap();
            let next = Point::new(range.1 + 1, 2.0);
            assert_eq!(found, [newest[0].clone(), next]);
        }

        fs::remove_file(directory.path().join("DELETIONS")).unwrap();
        let error = inspect_segments(directory.path(), FOREVER).unwrap_err();
        assert_eq!(error.code(), "MISSING_DELETIONS");
    }

    /// Adds a live segment to a closed database, and returns nothing that keeps its file in use.
    fn add_segment(directory: &Path, points: &[(i64, f64)]) {
        let mut store = SegmentStore::open(directory.join(SEGMENTS_DIRECTORY_NAME)).unwrap();
        let mut writer = store.create_segment().unwrap();
        let points = points.iter().map(|&(time, value)| Point::new(time, value));
        writer.add_series(&cpu(), points).unwrap();
        let segment = Arc::new(writer.finish().unwrap());
        store.commit(&[segment], 0).unwrap();
    }

    fn repair(inspection: SegmentInspection) -> Vec<RepairedSegment> {
        let mut repaired = Vec::new();
        inspection.repair(|segment| repaired.push(segment)).unwrap();
        repaired
    }

    #[test]
    fn a_closed_database_is_required() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(list_segments(&missing).is_err());
        assert!(inspect_segments(&missing, FOREVER).is_err());
        assert!(!missing.exists());

        let engine = Engine::open(directory.path()).unwrap();
        let locked = |error| matches!(error, EngineError::DataDirectoryLocked(_));
        assert!(locked(list_segments(directory.path()).unwrap_err()));
        assert!(locked(
            inspect_segments(directory.path(), FOREVER).unwrap_err()
        ));
        drop(engine);
        assert!(list_segments(directory.path()).unwrap().is_empty());
        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert!(inspection.segments().is_empty());
        // It has to stay closed until the repair is done.
        assert!(locked(Engine::open(directory.path()).err().unwrap()));
        assert!(repair(inspection).is_empty());
        assert!(Engine::open(directory.path()).is_ok());
    }

    #[test]
    fn a_repaired_database_is_readable_and_keeps_the_original_segment() {
        let directory = tempdir().unwrap();
        add_segment(directory.path(), &[(1, 1.0), (2, 2.0)]);
        add_segment(directory.path(), &[(2, 20.0), (3, 30.0)]);
        add_segment(directory.path(), &[(4, 40.0)]);
        let path = list_segments(directory.path()).unwrap()[1].path.clone();
        let mut damaged = fs::read(&path).unwrap();
        // The only block follows the 12-byte header.
        damaged[14] ^= 1;
        fs::write(&path, &damaged).unwrap();
        let read = || {
            let engine = Engine::open(directory.path()).unwrap();
            engine.range(&cpu(), 0, 10)
        };
        assert_eq!(read().unwrap_err().code(), "CORRUPT");

        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        let found = inspection.segments()[1].result.as_ref().unwrap();
        assert_eq!(found.lost[0].span(), Some((2, 3)));
        assert_eq!(found.lost[0].earlier.first, [Point::new(2, 2.0)]);
        let repaired = repair(inspection);

        // Twice, since a start deletes the files that are no longer in use.
        for _ in 0..2 {
            let expected = [(1, 1.0), (2, 2.0), (4, 40.0)];
            let expected = expected.map(|(time, value)| Point::new(time, value));
            assert_eq!(read().unwrap(), expected);
            assert_eq!(fs::read(&repaired[0].backup).unwrap(), damaged);
        }
    }

    #[test]
    fn stored_rules_decide_what_is_lost_and_stay_as_they_are() {
        let directory = tempdir().unwrap();
        let recent = system_time();
        add_segment(directory.path(), &[(1, 1.0), (recent, 2.0)]);
        add_segment(directory.path(), &[(1, 3.0), (2, 4.0)]);
        for segment in list_segments(directory.path()).unwrap() {
            let mut contents = fs::read(&segment.path).unwrap();
            contents[14] ^= 1;
            fs::write(&segment.path, contents).unwrap();
        }
        let spans = |retention| -> Vec<_> {
            let inspection = inspect_segments(directory.path(), retention).unwrap();
            let checks = inspection.segments().iter();
            checks
                .map(|segment| segment.result.as_ref().unwrap().lost[0].span())
                .collect()
        };
        assert_eq!(spans(FOREVER), [Some((1, recent)), Some((1, 2))]);
        let hour = Retention::from_millis(60 * 60 * 1000);
        let [Some((start, end)), None] = spans(hour)[..] else {
            panic!("only the recent point counts as lost");
        };
        assert!(start > 2 && end == recent);

        // A stored rule takes precedence over the setting.
        let engine = Engine::open(directory.path()).unwrap();
        engine.set_retention("cpu".parse().unwrap(), hour).unwrap();
        drop(engine);
        let rules = directory.path().join("RULES");
        let stored = fs::read(&rules).unwrap();
        assert!(matches!(spans(FOREVER)[..], [Some(_), None]));
        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert_eq!(repair(inspection).len(), 2);
        assert_eq!(fs::read(&rules).unwrap(), stored);

        fs::write(&rules, &stored[1..]).unwrap();
        let descriptions = directory.path().join("DESCRIPTIONS");
        fs::write(&descriptions, b"damaged").unwrap();
        let error = inspect_segments(directory.path(), FOREVER).unwrap_err();
        assert!(error.to_string().contains("DESCRIPTIONS"), "{error}");
        assert_eq!(fs::read(&descriptions).unwrap(), b"damaged");
        fs::remove_file(&descriptions).unwrap();
        let error = inspect_segments(directory.path(), FOREVER).unwrap_err();
        assert!(error.to_string().contains("RULES"), "{error}");
    }

    #[test]
    fn the_limit_of_a_series_decides_what_is_lost() {
        let directory = tempdir().unwrap();
        let engine = Engine::open(directory.path()).unwrap();
        let description = Description {
            retention: Some(Retention::from_millis(60 * 60 * 1000)),
            labels: Vec::new(),
        };
        engine.create_series(cpu(), description).unwrap();
        drop(engine);
        add_segment(directory.path(), &[(1, 1.0)]);
        let path = list_segments(directory.path()).unwrap()[0].path.clone();
        let mut damaged = fs::read(&path).unwrap();
        damaged[14] ^= 1;
        fs::write(&path, &damaged).unwrap();
        // An incomplete end, which the next start removes, but not a check.
        let descriptions = directory.path().join("DESCRIPTIONS");
        let mut stored = fs::read(&descriptions).unwrap();
        stored.extend([1, 2, 3]);
        fs::write(&descriptions, &stored).unwrap();

        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        let found = inspection.segments()[0].result.as_ref().unwrap();
        assert_eq!(found.lost[0].span(), None);
        assert_eq!(fs::read(&descriptions).unwrap(), stored);
    }
}
