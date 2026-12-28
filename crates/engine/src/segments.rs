//! Offline inspection and repair of the segments of a closed database.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Arc,
};

use nova_storage::{
    CheckedSegment, DeletedPoints, LiveSegment, LossNotes, RepairedSegment, Segment, WalError,
};
use nova_types::{Retention, SeriesKey};

use crate::{
    EngineError, SEGMENTS_DIRECTORY_NAME,
    deletions::{Deletions, Hidden},
    descriptions::Descriptions,
    lock_data_directory, logs, required,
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
    /// The directory of the database, where a repair notes what it leaves out.
    data_directory: PathBuf,
    segments: Vec<CheckedSegment>,
    deletions: Deletions,
    _lock: File,
}

/// Reads every live segment of a closed database and finds what is damaged, without changing anything.
///
/// Points that were deleted or have expired don't count as lost. This uses the stored limits of series, the
/// stored rules, and `retention` for series that have neither, see
/// [`EngineOptions::retention`](crate::EngineOptions::retention).
///
/// # Errors
///
/// Returns the same errors as [`list_segments`], or another error if the stored limits, rules, or deletions are
/// damaged or missing. A segment that cannot be repaired is part of the result.
pub fn inspect_segments(
    data_directory: impl AsRef<Path>,
    retention: Option<Retention>,
) -> Result<SegmentInspection, EngineError> {
    inspect_segments_with(data_directory, retention, |_| ())
}

/// Does what [`inspect_segments`] does. A block that the disk can't read is read again after pauses, and before that
/// `reading_again` gets the path of its segment, once for each segment. See [`nova_storage::check_segments_with`].
///
/// # Errors
///
/// Returns the same errors as [`inspect_segments`].
pub fn inspect_segments_with(
    data_directory: impl AsRef<Path>,
    retention: Option<Retention>,
    reading_again: impl FnMut(&Path),
) -> Result<SegmentInspection, EngineError> {
    let data_directory = data_directory.as_ref();
    let (directory, lock) = lock_existing(data_directory)?;
    required::check(data_directory)?;
    let descriptions = Arc::new(Descriptions::load_unchangeable(data_directory)?);
    let rules = SharedRules::load(data_directory, retention, descriptions)?;
    let cutoffs = Cutoffs::new(rules.get(), system_time());
    let deletions = Deletions::load(data_directory)?;
    let segments = with_deleted_points(&deletions, |deleted| {
        nova_storage::check_segments_with(&directory, |key| cutoffs.of(key), deleted, reading_again)
    })?;
    Ok(SegmentInspection {
        directory,
        data_directory: data_directory.to_owned(),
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
        let notes = LossNotes {
            directory: &self.data_directory,
            noticed_ms: system_time(),
            fit: |notes, number| crate::gaps::fit_apart(notes, Some(number)),
        };
        with_deleted_points(&self.deletions, |deleted| {
            nova_storage::repair_segments(
                &self.directory,
                self.segments,
                deleted,
                notes,
                on_repaired,
            )
        })?;
        Ok(())
    }
}

/// Calls something with the points that deletions hide.
pub(crate) fn with_deleted_points<T>(
    deletions: &Deletions,
    call: impl FnOnce(DeletedPoints) -> T,
) -> T {
    let ranges = |segment: &Segment, key: &SeriesKey| {
        Hidden::on_disk(&deletions.of(key), segment).into_ranges()
    };
    call(DeletedPoints {
        next_segment: deletions.next_segment(),
        ranges: &ranges,
    })
}

/// Locks a data directory only if it holds a database, so a mistyped path never creates a directory.
pub fn lock_existing(data_directory: &Path) -> Result<(PathBuf, File), EngineError> {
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

    use nova_storage::{Gap, GapFault, RepairedSegment, SegmentStore};
    use nova_types::{Point, Retention, SeriesKey};
    use tempfile::tempdir;

    use nova_query::{Cancellation, Incomplete, Limits, Operation, Query, Selection, TimeRange};

    use super::{SegmentInspection, inspect_segments, list_segments};
    use crate::{
        Description, DiskLimits, Engine, EngineError, RestoreOptions, SEGMENTS_DIRECTORY_NAME,
        checkpoint::tests::{damage_block, limits, remove_both, write_both},
        find_losses, restore,
        retention::tests::wait_until,
        system_time,
    };

    const FOREVER: Option<Retention> = Some(Retention::FOREVER);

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
            damage_block(&segment.path, 2);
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

        remove_both(&directory.path().join("DELETIONS"));
        let error = inspect_segments(directory.path(), FOREVER).unwrap_err();
        assert_eq!(error.code(), "MISSING_DELETIONS");
    }

    /// The points of a block that a repair left out stay missing: answers say so after every start, and so does the
    /// status, but the problem of damaged blocks ends, since there is nothing left to repair.
    #[test]
    fn answers_still_lack_what_a_repair_left_out() {
        let directory = tempdir().unwrap();
        let points: Vec<_> = (0..10_000).map(|time| (time, 1.0)).collect();
        add_segment(directory.path(), &points);
        add_segment(directory.path(), &[(20_000, 2.0)]);
        let path = list_segments(directory.path()).unwrap()[0].path.clone();
        // The second block, from 4096 to 8191.
        damage_block(&path, 1);
        let block = i64::try_from(nova_storage::MAX_BLOCK_POINTS).unwrap();
        let lost = (block, 2 * block - 1);
        let points = nova_storage::MAX_BLOCK_POINTS as u64;

        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(lacked(&engine), [(lost, Some(points))]);
        let stored = || nova_storage::load_gaps(directory.path()).unwrap().1;
        wait_until("a note about the block", || stored().len() == 1);
        assert_eq!(engine.status().damaged_blocks, (1, points));
        drop(engine);

        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert_eq!(repair(inspection).len(), 1);
        // Twice, since a start deletes the files that are no longer in use, and checks the notes again.
        for _ in 0..2 {
            let engine = Engine::open(directory.path()).unwrap();
            wait_until("the notes to be checked", || {
                engine.shared.signals.is_waiting()
            });
            assert_eq!(lacked(&engine), [(lost, Some(points))]);
            let status = engine.status();
            assert_eq!(
                (status.gaps, status.missing_points, status.damaged_blocks),
                (1, points, (0, 0))
            );
            assert_eq!(
                engine.range(&cpu(), 0, 30_000).unwrap().len(),
                10_000 - 4096 + 1
            );
        }

        // Also once the segment of the repair is merged with newer ones.
        let repaired = list_segments(directory.path()).unwrap()[0].path.clone();
        let engine = Engine::open_with_limits(directory.path(), limits(100)).unwrap();
        let is_merged = || {
            let memory = engine.shared.read_memory();
            !memory
                .disk()
                .iter()
                .any(|segment| segment.path() == repaired)
        };
        for round in 0..1000 {
            if is_merged() {
                break;
            }
            let start = 30_000 + round * 100;
            let records = (start..start + 100).map(|time| (cpu(), Point::new(time, 3.0)));
            engine.write_batch(records).unwrap();
            // The kept original is a file more than `wait_until_idle` expects.
            wait_until("the background thread", || engine.shared.signals.is_idle());
        }
        assert!(is_merged());
        assert_eq!(lacked(&engine), [(lost, Some(points))]);
        drop(engine);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(lacked(&engine), [(lost, Some(points))]);
        assert_eq!(engine.status().missing_points, points);
        drop(engine);

        // A backup has the note, and so does the database restored from it.
        let engine = Engine::open(directory.path()).unwrap();
        let places = tempdir().unwrap();
        let backup = engine.back_up(places.path(), None).unwrap();
        drop(engine);
        let restored = places.path().join("restored");
        let options = RestoreOptions {
            keep_expired: true,
            disk: DiskLimits {
                warn_free_bytes: Some(0),
                min_free_bytes: Some(0),
            },
            allow_damage: None,
        };
        restore(&backup.path, &restored, options).unwrap();
        let engine = Engine::open(&restored).unwrap();
        assert_eq!(lacked(&engine), [(lost, Some(points))]);
        assert_eq!(engine.status().missing_points, points);
    }

    /// A repair notes what it leaves out before the manifest no longer has the segment. If it stops in between, the
    /// notes of the segment's blocks still count, and the new ones don't, so nothing counts twice, and the loss can't be
    /// accepted yet. A start forgets the new ones, so that they don't count either when a merge or expiry takes the
    /// segment away later. A second repair then notes the same once.
    #[test]
    fn a_repair_cut_short_counts_nothing_twice() {
        let directory = tempdir().unwrap();
        let points: Vec<_> = (0..10_000).map(|time| (time, 1.0)).collect();
        add_segment(directory.path(), &points);
        let path = list_segments(directory.path()).unwrap()[0].path.clone();
        damage_block(&path, 1);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(lacked(&engine).len(), 1);
        let stored = || nova_storage::load_gaps(directory.path()).unwrap();
        wait_until("a note about the block", || stored().1.len() == 1);
        drop(engine);
        let block = nova_storage::MAX_BLOCK_POINTS as u64;
        let first = i64::try_from(block).unwrap();
        let lost = vec![((first, 2 * first - 1), Some(block))];

        // What the repair writes first.
        let (generation, mut notes) = stored();
        let mut carried = notes[0].clone();
        (carried.block, carried.summary) = (None, None);
        notes.push(carried);
        nova_storage::store_gaps(directory.path(), generation + 1, &notes).unwrap();
        let losses = find_losses(directory.path()).unwrap();
        assert!(losses.all().is_empty());
        assert!(losses.accept(&[1]).is_err());
        drop(losses);
        let counted = |engine: &Engine| {
            wait_until("the notes to be checked", || {
                engine.shared.signals.is_waiting()
            });
            let status = engine.status();
            (
                lacked(engine),
                status.gaps,
                status.missing_points,
                status.damaged_blocks.0,
            )
        };
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(counted(&engine), (lost.clone(), 1, block, 1));
        drop(engine);
        let notes = stored().1;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].block.is_some());

        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert_eq!(repair(inspection).len(), 1);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(counted(&engine), (lost, 1, block, 0));
        drop(engine);
        let notes = stored().1;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].block, None);
    }

    /// What a repair left out can be accepted as lost under the number of the damaged segment, once: not before the
    /// repair, since the segment can be read, and not a second time. A second repair doesn't bring it back.
    #[test]
    fn a_loss_that_a_repair_left_can_be_accepted_once() {
        let directory = tempdir().unwrap();
        let points: Vec<_> = (0..10_000).map(|time| (time, 1.0)).collect();
        add_segment(directory.path(), &points);
        let path = list_segments(directory.path()).unwrap()[0].path.clone();
        damage_block(&path, 1);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(lacked(&engine).len(), 1);
        let stored = || nova_storage::load_gaps(directory.path()).unwrap().1;
        wait_until("a note about the block", || stored().len() == 1);
        drop(engine);
        let accept = || {
            let losses = find_losses(directory.path()).unwrap();
            let numbers: Vec<_> = losses.all().keys().copied().collect();
            (numbers, losses.accept(&[1]).is_ok())
        };
        assert_eq!(accept(), (vec![], false));

        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert_eq!(repair(inspection).len(), 1);
        assert_eq!(accept(), (vec![1], true));
        assert!(stored().is_empty());
        assert_eq!(accept(), (vec![], false));
        let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
        assert!(repair(inspection).is_empty());
        assert!(stored().is_empty());
        let engine = Engine::open(directory.path()).unwrap();
        wait_until("the notes to be checked", || {
            engine.shared.signals.is_waiting()
        });
        assert!(lacked(&engine).is_empty());
        let status = engine.status();
        assert_eq!((status.gaps, status.missing_points), (0, 0));
    }

    /// Notes of lost segments, of the series `gone`, more than fit into `GAPS` without joining them.
    fn many_notes() -> Vec<Gap> {
        (1_000..1_000 + crate::gaps::MAX_WIDE as u64 + 100)
            .map(|segment| {
                let start = i64::try_from(segment).unwrap() * 100;
                Gap {
                    segment,
                    block: None,
                    fault: GapFault::Unusable,
                    series: Some("gone".parse().unwrap()),
                    start,
                    end: start + 10,
                    points: 3,
                    noticed_ms: 0,
                    summary: None,
                }
            })
            .collect()
    }

    /// Returns whether a range of `cpu` is within what a query says it lacks.
    fn lacks_all(lacked: &[((i64, i64), Option<u64>)], (start, end): (i64, i64)) -> bool {
        lacked
            .iter()
            .any(|&((first, last), _)| first <= start && end <= last)
    }

    /// A repair of one segment is cut short after it noted what it leaves out, and a second repair replaces both, also
    /// with more notes than fit into `GAPS`. After each start, and in a database restored from a backup, everything lost
    /// is still said to be missing, and where there was room, nothing counts twice.
    #[test]
    fn losses_stay_through_repairs_cut_short_and_notes_that_are_joined() {
        let block = i64::try_from(nova_storage::MAX_BLOCK_POINTS).unwrap();
        let lost = [
            (block, 2 * block - 1),
            (20_000 + block, 20_000 + 2 * block - 1),
        ];
        for with_many in [false, true] {
            let directory = tempdir().unwrap();
            for first in [0, 20_000] {
                let points: Vec<_> = (first..first + 10_000).map(|time| (time, 1.0)).collect();
                add_segment(directory.path(), &points);
            }
            for segment in list_segments(directory.path()).unwrap() {
                damage_block(&segment.path, 1);
            }
            let engine = Engine::open(directory.path()).unwrap();
            assert_eq!(lacked(&engine).len(), 2);
            let stored = || nova_storage::load_gaps(directory.path()).unwrap();
            wait_until("notes about the blocks", || stored().1.len() == 2);
            drop(engine);
            if with_many {
                let (generation, mut notes) = stored();
                notes.extend(many_notes());
                let notes = crate::gaps::fit(notes);
                nova_storage::store_gaps(directory.path(), generation + 1, &notes).unwrap();
            }

            let manifest = directory
                .path()
                .join(SEGMENTS_DIRECTORY_NAME)
                .join("MANIFEST.tmp");
            fs::create_dir(&manifest).unwrap();
            let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
            assert!(inspection.repair(|_| {}).is_err());
            fs::remove_dir(&manifest).unwrap();
            let inspection = inspect_segments(directory.path(), FOREVER).unwrap();
            assert_eq!(repair(inspection).len(), 2);

            let check = |engine: &Engine| {
                wait_until("the notes to be checked", || {
                    engine.shared.signals.is_waiting()
                });
                let found = lacked(engine);
                for range in lost {
                    assert!(
                        lacks_all(&found, range),
                        "{with_many}: {range:?} in {found:?}"
                    );
                }
                let status = engine.status();
                if with_many {
                    let wide = engine.shared.gaps.wide();
                    for note in many_notes() {
                        assert!(crate::gaps::tests::covered(&wide, &note), "{note:?}");
                    }
                } else {
                    let points = 2 * block.unsigned_abs();
                    assert_eq!((status.gaps, status.missing_points), (2, points));
                }
            };
            for _ in 0..2 {
                check(&Engine::open(directory.path()).unwrap());
            }
            let engine = Engine::open(directory.path()).unwrap();
            let places = tempdir().unwrap();
            let backup = engine.back_up(places.path(), None).unwrap();
            drop(engine);
            let restored = places.path().join("restored");
            let options = RestoreOptions {
                keep_expired: true,
                disk: DiskLimits {
                    warn_free_bytes: Some(0),
                    min_free_bytes: Some(0),
                },
                allow_damage: None,
            };
            restore(&backup.path, &restored, options).unwrap();
            for _ in 0..2 {
                check(&Engine::open(&restored).unwrap());
            }
        }
    }

    /// A loss that is joined with others, and has the number of a segment that can be read, can be listed and accepted.
    /// That ends the notes that say what is lost, and nothing of the segment.
    #[test]
    fn a_joined_loss_can_be_accepted() {
        let directory = tempdir().unwrap();
        let live = 1_000 + crate::gaps::MAX_WIDE as u64 + 1_000;
        add_segment_from(directory.path(), live, &[(1, 1.0), (2, 2.0)]);
        let mut notes = many_notes();
        // What didn't fit of the notes of blocks of the live segment.
        notes.push(Gap {
            segment: live,
            series: Some(cpu()),
            start: 0,
            end: 10,
            ..notes[0].clone()
        });
        let notes = crate::gaps::fit(notes);
        nova_storage::store_gaps(directory.path(), 1, &notes).unwrap();
        let joined = |notes: &[Gap]| {
            let joined = notes.iter().filter(|note| note.segment == live);
            joined.count()
        };
        assert_eq!(joined(&notes), 1);
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(joined(&engine.shared.gaps.wide()), 1);
        drop(engine);

        let losses = find_losses(directory.path()).unwrap();
        let loss = &losses.all()[&live];
        assert_eq!(loss.notes.len(), 1);
        assert_eq!(loss.notes[0].series, None);
        losses.accept(&[live]).unwrap();
        drop(losses);
        let (_, left) = nova_storage::load_gaps(directory.path()).unwrap();
        assert_eq!((joined(&left), left.len()), (0, notes.len() - 1));
        let engine = Engine::open(directory.path()).unwrap();
        assert_eq!(engine.range(&cpu(), 0, 10).unwrap().len(), 2);
    }

    /// What a query of all points of `cpu` lacks: the times, and at most how many points.
    fn lacked(engine: &Engine) -> Vec<((i64, i64), Option<u64>)> {
        let range = TimeRange::new(0, 30_000).unwrap();
        let query = Query::new(Selection::Series(vec![cpu()]), range, Operation::Points).unwrap();
        let result = engine.query(&query, &Limits::default(), &Cancellation::new());
        let incomplete = result.unwrap().incomplete;
        let times = |missing: &Incomplete| (missing.range.start(), missing.range.end());
        incomplete
            .iter()
            .map(|missing| (times(missing), missing.points))
            .collect()
    }

    /// Adds a live segment to a closed database, and returns nothing that keeps its file in use.
    fn add_segment(directory: &Path, points: &[(i64, f64)]) {
        add_segment_from(directory, 0, points);
    }

    /// Adds a segment with a number of at least `first`.
    fn add_segment_from(directory: &Path, first: u64, points: &[(i64, f64)]) {
        let mut store = SegmentStore::open(directory.join(SEGMENTS_DIRECTORY_NAME)).unwrap();
        store.skip_segments_before(first);
        let mut writer = store.create_segment().unwrap();
        let points = points.iter().map(|&(time, value)| Point::new(time, value));
        writer.add_series(&Arc::new(cpu()), points).unwrap();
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
        damage_block(&path, 0);
        let damaged = fs::read(&path).unwrap();
        let read = || {
            let engine = Engine::open(directory.path()).unwrap();
            engine.range(&cpu(), 0, 10)
        };
        // The block is left out, so the older value of its first point shows.
        let points =
            [(1, 1.0), (2, 2.0), (4, 40.0)].map(|(timestamp, value)| Point::new(timestamp, value));
        assert_eq!(read().unwrap(), points);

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
            damage_block(&segment.path, 0);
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
        let [Some((start, end)), None] = spans(Some(hour))[..] else {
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

        write_both(&rules, &stored[1..]);
        let descriptions = directory.path().join("DESCRIPTIONS");
        write_both(&descriptions, b"damaged");
        let error = inspect_segments(directory.path(), FOREVER).unwrap_err();
        assert!(error.to_string().contains("DESCRIPTIONS"), "{error}");
        assert_eq!(fs::read(&descriptions).unwrap(), b"damaged");
        remove_both(&descriptions);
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
        damage_block(&path, 0);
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
