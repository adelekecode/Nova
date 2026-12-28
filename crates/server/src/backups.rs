//! Backups that clients ask for, and what the server says about them.

use std::{
    fmt::Display,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::ensure;
use nova_engine::{BackupStatus, UtcTime};
use nova_metrics::Exposition;
use nova_protocol::{
    BackupCommand, CompleteBackup, resp::Reply, write_backup, write_backup_status,
};
use tokio::task;

use crate::{SharedEngine, commands::Refusal, problems::Problem};

/// Carries out a `BACKUP` command. The answer to `START` comes once the backup is complete.
pub async fn execute(command: BackupCommand, engine: &SharedEngine) -> Result<Reply, Refusal> {
    if engine.backup_directory().is_none() {
        return Err(Refusal::new(
            "NO_BACKUP_DIRECTORY",
            "this server has no directory for backups. Set backup_dir, and start it again",
        ));
    }
    let BackupCommand::Start { name } = command else {
        return Ok(Reply::Bulk(show(&engine.backup_status())));
    };
    let engine = Arc::clone(engine);
    // Nothing ends this if the connection is lost, so that a backup of several hours isn't given up then.
    let report = task::spawn_blocking(move || {
        let directory = engine.backup_directory().unwrap_or(Path::new(""));
        engine.back_up(directory, name.as_deref())
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    .map_err(Refusal::for_admin)?;
    let name = report.path.file_name().unwrap_or_default();
    Ok(Reply::Bulk(write_backup(&CompleteBackup {
        name: name.to_string_lossy().into_owned(),
        points: report.contents.points,
        bytes: report.contents.bytes(),
        damaged_blocks: report.contents.damaged_blocks(),
        unusable_segments: report.unusable.len() as u64,
        left_out_segments: report.contents.left_out_segments,
    })))
}

/// Writes the answer to `BACKUP STATUS`. Fields that make no sense are left out.
fn show(status: &BackupStatus) -> String {
    let mut fields = Vec::new();
    let mut add = |name: &'static str, value: &dyn Display| fields.push((name, value.to_string()));
    let none = "none";
    if let Some(running) = &status.running {
        add("running", &running.name);
        add("running_since", &running.started);
        add("copied_bytes", &running.copied_bytes);
        add("total_bytes", &running.total_bytes);
    } else {
        add("running", &none);
    }
    if let Some(waiting) = &status.waiting {
        add("waiting", &waiting.name);
        add("waiting_since", &waiting.since);
        // The only thing that a backup waits for.
        add("waiting_for", &"replica_copy");
    }
    if let Some(last) = &status.last {
        add("last", &last.name);
        add("last_ended", &last.ended);
        add("last_took_ms", &last.took.as_millis());
        if let Some(failure) = &last.failure {
            add("last_result", &failure.code);
        } else {
            add("last_result", &"complete");
            add("last_unusable_segments", &last.unusable);
        }
    } else {
        add("last", &none);
    }
    if let Some(newest) = &status.newest {
        add("newest", &newest.name);
        add("newest_time", &newest.timestamp);
        add("newest_points", &newest.points);
        add("newest_bytes", &newest.bytes);
        add("newest_damaged_blocks", &newest.damaged_blocks);
        add("newest_left_out_segments", &newest.left_out_segments);
    } else {
        add("newest", &none);
    }
    let failure = status.last.as_ref().and_then(|last| last.failure.as_ref());
    let message = failure.map(|failure| failure.message.replace('\n', " "));
    write_backup_status(&fields, message.as_deref())
}

/// Returns names and values for people who look at the state of the server.
pub fn describe(status: &BackupStatus) -> Vec<(&'static str, String)> {
    let mut lines = Vec::new();
    if let Some(running) = &status.running {
        let progress = format!(
            "{}, {} of {} bytes copied",
            running.name, running.copied_bytes, running.total_bytes
        );
        lines.push(("backup_running", progress));
    }
    if let Some(waiting) = &status.waiting {
        let text = format!("{}, until the copy for a replica is made", waiting.name);
        lines.push(("backup_waiting", text));
    }
    let newest = status.newest.as_ref().map_or_else(
        || "none".to_owned(),
        |newest| {
            format!(
                "{} from {}, {} points, {} bytes",
                newest.name,
                UtcTime::from_millis(newest.timestamp),
                newest.points,
                newest.bytes
            )
        },
    );
    lines.push(("newest_backup", newest));
    lines
}

/// Returns what somebody has to do something about.
pub fn problems(status: &BackupStatus) -> Vec<(Problem, String)> {
    let mut problems = Vec::new();
    if let Some(last) = &status.last {
        if let Some(failure) = &last.failure {
            let text = format!(
                "the last backup failed: {}",
                failure.message.replace('\n', " ")
            );
            problems.push((Problem::BackupFailed, text));
        }
        if last.unusable > 0 {
            let text = format!(
                "the points in {} of the database can't be read anymore once this server stops, because the disk \
                 damaged their indexes. The last backup has them, so restore it",
                segments(last.unusable as u64)
            );
            problems.push((Problem::SegmentsUnusable, text));
        }
    }
    if let Some(newest) = &status.newest
        && newest.damaged_blocks > 0
    {
        let text = format!(
            "{} damaged blocks are in the newest backup, as they are in the database. Keep older backups, which may \
             have them intact",
            newest.damaged_blocks
        );
        problems.push((Problem::BackupDamaged, text));
    }
    if let Some(newest) = &status.newest
        && newest.left_out_segments > 0
    {
        let text = format!(
            "the newest backup lacks the points of {} of the database, which couldn't be read. Keep older backups, \
             which may have them",
            segments(newest.left_out_segments)
        );
        problems.push((Problem::BackupDamaged, text));
    }
    problems
}

/// Writes a number of segments, with the word for them.
pub fn segments(number: u64) -> String {
    match number {
        1 => "1 segment".to_owned(),
        number => format!("{number} segments"),
    }
}

/// Adds the metrics that depend on single backups.
pub fn write_metrics(status: &BackupStatus, text: &mut Exposition) {
    let newest = status.newest.as_ref();
    #[expect(
        clippy::cast_precision_loss,
        reason = "the time is exact for longer than anybody needs"
    )]
    let time = newest.map_or(0.0, |newest| newest.timestamp as f64 / 1000.0);
    text.gauge(
        "nova_backup_last_success_timestamp_seconds",
        "Time of the newest complete backup, as a Unix timestamp, or 0 if there is none.",
        time,
    );
    text.gauge(
        "nova_backup_damaged_blocks",
        "Blocks in the newest backup that were damaged in the database.",
        newest.map_or(0, |newest| newest.damaged_blocks),
    );
    text.gauge(
        "nova_backup_left_out_segments",
        "Segments that the newest backup lacks, because they couldn't be read.",
        newest.map_or(0, |newest| newest.left_out_segments),
    );
    if let Some(last) = &status.last
        && last.failure.is_none()
    {
        text.gauge(
            "nova_backup_duration_seconds",
            "How long the last backup took.",
            last.took.as_secs_f64(),
        );
    }
}

/// Checks the directory for backups before the server starts. Returns a warning if it can't be used yet, which is no
/// reason not to start: the disk with the backups may be away, and the database isn't.
///
/// # Errors
///
/// Returns an error if it is in the data directory.
pub fn check_backup_directory(
    directory: &Path,
    data_directory: &Path,
) -> anyhow::Result<Option<String>> {
    ensure!(
        !resolve(directory).starts_with(resolve(data_directory)),
        "backup_dir can't be used: {} is in the data directory. Choose a directory on another disk, if you can",
        directory.display()
    );
    Ok((!directory.is_dir()).then(|| {
        format!(
            "there can't be any backups, because the directory {} doesn't exist. Nova doesn't create it, since its \
             disk may only be away",
            directory.display()
        )
    }))
}

/// Returns where a path leads, also if its last parts don't exist.
pub fn resolve(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let resolved = path.ancestors().find_map(|ancestor| {
        let rest = path.strip_prefix(ancestor).ok()?;
        Some(ancestor.canonicalize().ok()?.join(rest))
    });
    resolved.unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, time::Duration};

    use nova_engine::{
        BackupFailure, BackupStatus, BackupSummary, EndedBackup, RunningBackup, WaitingBackup,
    };
    use nova_protocol::parse_backup_status;
    use tempfile::tempdir;

    use super::{Problem, check_backup_directory, describe, problems, show};

    fn newest(damaged_blocks: u64) -> BackupSummary {
        BackupSummary {
            name: "a".to_owned(),
            timestamp: 1_765_678_500_000,
            points: 3,
            bytes: 4,
            damaged_blocks,
            left_out_segments: 0,
        }
    }

    fn ended(unusable: usize, failure: Option<&str>) -> EndedBackup {
        EndedBackup {
            name: "b".to_owned(),
            ended: 6,
            took: Duration::from_millis(7),
            unusable,
            failure: failure.map(|message| BackupFailure {
                code: "IO",
                message: message.to_owned(),
            }),
        }
    }

    #[test]
    fn the_status_has_what_applies() {
        let nothing = BackupStatus::default();
        assert_eq!(show(&nothing), "BACKUPS running=none last=none newest=none");
        assert_eq!(describe(&nothing), [("newest_backup", "none".to_owned())]);
        assert!(problems(&nothing).is_empty());

        let status = BackupStatus {
            running: Some(RunningBackup {
                name: "c".to_owned(),
                is_copy: false,
                started: 5,
                copied_bytes: 1,
                total_bytes: 2,
            }),
            waiting: None,
            last: Some(ended(0, Some("no disk\n at /b"))),
            newest: Some(newest(0)),
        };
        let text = show(&status);
        assert_eq!(
            text,
            "BACKUPS running=c running_since=5 copied_bytes=1 total_bytes=2 last=b last_ended=6 last_took_ms=7 \
             last_result=IO newest=a newest_time=1765678500000 newest_points=3 newest_bytes=4 \
             newest_damaged_blocks=0 newest_left_out_segments=0 message=no disk  at /b"
        );
        assert_eq!(parse_backup_status(&text).unwrap().len(), 15);
        assert_eq!(
            describe(&status)[1].1,
            "a from 2025-12-14 02:15:00 UTC, 3 points, 4 bytes"
        );
        assert_eq!(
            problems(&status),
            [(
                Problem::BackupFailed,
                "the last backup failed: no disk  at /b".to_owned()
            )]
        );

        let status = BackupStatus {
            last: Some(ended(1, None)),
            newest: Some(newest(2)),
            ..BackupStatus::default()
        };
        assert!(show(&status).contains("last_result=complete last_unusable_segments=1 newest=a"));
        let [
            (Problem::SegmentsUnusable, unusable),
            (Problem::BackupDamaged, damaged),
        ] = &problems(&status)[..]
        else {
            panic!("{:?}", problems(&status));
        };
        assert!(unusable.contains("restore it"), "{unusable}");
        assert!(damaged.contains("Keep older backups"), "{damaged}");

        // A backup that lacks segments says so, as one with damaged blocks does.
        let status = BackupStatus {
            newest: Some(BackupSummary {
                left_out_segments: 2,
                ..newest(0)
            }),
            ..BackupStatus::default()
        };
        assert!(show(&status).contains("newest_left_out_segments=2"));
        let [(Problem::BackupDamaged, lacks)] = &problems(&status)[..] else {
            panic!("{:?}", problems(&status));
        };
        assert!(lacks.contains("lacks the points of 2 segments"), "{lacks}");
        assert!(lacks.contains("Keep older backups"), "{lacks}");
    }

    #[test]
    fn a_backup_that_waits_says_for_what() {
        let status = BackupStatus {
            running: Some(RunningBackup {
                name: "copy-a".to_owned(),
                is_copy: true,
                started: 5,
                copied_bytes: 1,
                total_bytes: 2,
            }),
            waiting: Some(WaitingBackup {
                name: "b".to_owned(),
                since: 6,
            }),
            ..BackupStatus::default()
        };
        assert_eq!(
            show(&status),
            "BACKUPS running=copy-a running_since=5 copied_bytes=1 total_bytes=2 waiting=b waiting_since=6 \
             waiting_for=replica_copy last=none newest=none"
        );
        let lines = describe(&status);
        assert!(
            lines.contains(&(
                "backup_waiting",
                "b, until the copy for a replica is made".to_owned()
            )),
            "{lines:?}"
        );
    }

    #[test]
    fn the_directory_for_backups_is_outside_of_the_database() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let backups = directory.path().join("backups");
        let check = |backups: &Path| check_backup_directory(backups, &data);
        // Neither exists yet.
        assert!(check(&backups).unwrap().unwrap().contains("doesn't exist"));
        for inside in [data.clone(), data.join("backups")] {
            assert!(check(&inside).is_err());
            fs::create_dir(&inside).unwrap();
            assert!(check(&inside).is_err());
        }
        fs::create_dir(&backups).unwrap();
        assert_eq!(check(&backups).unwrap(), None);
        assert!(check(&data.join("../backups")).unwrap().is_none());
        assert!(check(&backups.join("../data/backups")).is_err());
    }
}
