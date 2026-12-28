use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Write as _},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

use nova_query::Function;
use nova_storage::WalFrame;
use nova_types::Point;
use proptest::{collection::vec, prelude::*, sample::select};
use tempfile::{TempDir, tempdir};

use super::{FinishedRound, Said, Unsaid};
use crate::{
    Engine,
    checkpoint::{Stage, tests::is_long},
    commands::Command,
    copies::install_copy,
    logged::READ_AGAIN,
    logs,
    replication::tests::changes_after,
    retention::tests::{DAY, HOUR, START, Setup, key, key_selector, let_it_run, wait_until},
    rollups::{
        RollupFunctions, RollupRule,
        late::tests::{Held, aggregate, check_name, create, destination},
        tests::{MINUTE, failing_at, forever, roll, rollup, settle, write_values},
    },
};

/// A primary, and a replica whose segments end at other places.
struct Pair {
    setup: Setup,
    primary: Engine,
    replica: Engine,
    directories: (TempDir, TempDir),
}

impl Pair {
    fn new() -> Self {
        Self::new_with(forever(), |_| Ok(()))
    }

    /// Calls a function at every stage of the primary.
    fn new_with(
        setup: Setup,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let directories = (tempdir().unwrap(), tempdir().unwrap());
        let primary = setup.open_replicated_with(directories.0.path(), call);
        let replica = open_replica(&setup, directories.1.path());
        Self {
            setup,
            primary,
            replica,
            directories,
        }
    }

    fn at(&self) -> u64 {
        self.replica.replication_position().unwrap()
    }

    /// Returns what the replica lacks.
    fn missing(&self) -> Vec<Vec<u8>> {
        changes_after(&self.primary, self.at())
    }

    /// Gives the replica some of what it lacks at a time, and lets its threads run in between now and then.
    fn send(&self) {
        for changes in self.missing().chunks(7) {
            self.replica.apply_changes(changes).unwrap();
        }
        roll(&self.replica);
    }

    fn settle(&self) {
        settle(&self.setup, &self.primary);
        self.send();
        // The replica's own segments follow the same clock.
        settle(&self.setup, &self.replica);
    }

    fn open_replica_again(&mut self) {
        let next = tempdir().unwrap();
        let old = std::mem::replace(&mut self.replica, self.setup.open(next.path()));
        drop(old);
        self.replica = open_replica(&self.setup, self.directories.1.path());
    }

    fn open_primary_again(&mut self) {
        let next = tempdir().unwrap();
        let old = std::mem::replace(&mut self.primary, self.setup.open(next.path()));
        drop(old);
        self.primary = self.setup.open_replicated(self.directories.0.path());
    }

    fn check(&self, when: &str) {
        check_name(&self.primary, "cpu:1m", MINUTE, &format!("primary {when}"));
        check_name(&self.replica, "cpu:1m", MINUTE, &format!("replica {when}"));
    }
}

fn open_replica(setup: &Setup, directory: &Path) -> Engine {
    let mut small = Setup {
        retention: setup.retention,
        clock: setup.clock.clone(),
        ..Setup::default()
    };
    small.segment_points = setup.segment_points / 2 + 1;
    let replica = small.open_following(directory);
    roll(&replica);
    replica
}

/// Returns with how many segments each rollup is done, and whether a record of the primary said so.
fn places(engine: &Engine) -> Vec<(u64, bool)> {
    let rules = engine.shared.rules.get();
    let files = engine.shared.lock_files();
    let told = engine.shared.following.rounds.in_use();
    let place = |rule: &Arc<RollupRule>| {
        let mut progress = files.store.rollups().iter();
        let progress = progress.find(|progress| progress.number == rule.number);
        let done = progress.map_or(0, |progress| progress.done_segments);
        (done, told.contains(&rule.number))
    };
    rules.rollups().active().map(place).collect()
}

fn records(changes: &[Vec<u8>]) -> Vec<FinishedRound> {
    let commands = changes.iter().filter_map(|payload| {
        let frame = WalFrame::from_payload(payload).unwrap();
        match Command::decode(frame.command()?).unwrap() {
            Command::FinishRound(round) => Some(round),
            _ => None,
        }
    });
    commands.collect()
}

fn payload(round: FinishedRound) -> Vec<u8> {
    let command = Command::FinishRound(round).encode().unwrap();
    let frame = WalFrame::with_command(&command).unwrap();
    frame.payload().to_vec()
}

fn write_days(engine: &Engine, days: std::ops::Range<i64>) {
    for day in days {
        for host in ["a", "b"] {
            let series = format!(r#"cpu{{host="{host}"}}"#);
            for minute in 0..4 {
                #[expect(clippy::cast_precision_loss, reason = "small numbers")]
                let value = (day * 5 + minute) as f64;
                let time = START + day * HOUR + minute * MINUTE;
                write_values(engine, &series, [(time, value), (time + 1, 1.0)]);
            }
        }
    }
}

/// A replica has the points before the values. What the record says tells it which of them count already.
#[test]
fn old_points_count_on_a_replica_at_once() {
    let pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    create(&pair.primary, "a");
    create(&pair.primary, "b");
    pair.primary
        .create_rule(&key("a"), &key("b"), RollupFunctions::SUM, MINUTE)
        .unwrap();
    pair.send();
    for round in 0..4 {
        write_days(&pair.primary, 2 * round..2 * round + 2);
        let time = START + round * HOUR;
        write_values(&pair.primary, "a", [(time, 1.0), (time + MINUTE, 2.0)]);
        pair.settle();
        assert!(!records(&changes_after(&pair.primary, 0)).is_empty());
        for (done, is_known) in places(&pair.replica) {
            assert!(done > 0 && is_known, "{done} {is_known}");
        }
        pair.check("after a round");

        // Late ones, which no round has yet.
        let late = START + round * HOUR + 30 * MINUTE;
        write_values(
            &pair.primary,
            r#"cpu{host="a"}"#,
            [(late, 7.0), (START, 3.0)],
        );
        write_values(&pair.primary, "a", [(START + 2, 1.0)]);
        pair.send();
        pair.check("with late points");
        for latest in [false, true] {
            assert_eq!(
                destination(&pair.replica, "b", latest),
                destination(&pair.primary, "b", latest)
            );
        }
    }
}

/// The name alone doesn't say which rollup a record is about.
#[test]
fn a_late_record_of_an_earlier_rollup_changes_nothing() {
    let mut pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..3);
    pair.settle();
    let of_first = records(&changes_after(&pair.primary, 0));
    let old = of_first.last().unwrap().clone();
    assert!(old.covered > 0 && old.set_at > 0);

    // Another one with the same name, for which nothing was calculated yet on either server. A replica gets the late
    // record of the first one, as if it had been written while the round of that one was still going on.
    pair.primary.remove_rollup("cpu:1m").unwrap();
    // Its values are ordinary series now, which are in the way of another one with this name.
    for name in ["min", "max", "sum", "count"] {
        let selector = format!("cpu:1m:{name}").parse().unwrap();
        pair.primary
            .delete_matching(selector, i64::MIN, i64::MAX)
            .unwrap();
    }
    settle(&pair.setup, &pair.primary);
    pair.send();
    let mut other = rollup("cpu", 2 * MINUTE);
    "cpu:1m".clone_into(&mut other.name);
    pair.primary.set_rollup(other).unwrap();
    let changes = pair.missing();
    let set = 1 + changes
        .iter()
        .position(|payload| {
            let frame = WalFrame::from_payload(payload).unwrap();
            let command = frame
                .command()
                .map(|command| Command::decode(command).unwrap());
            matches!(command, Some(Command::SetRollup { .. }))
        })
        .unwrap();
    pair.replica.apply_changes(&changes[..set]).unwrap();
    assert_eq!(places(&pair.replica), [(0, false)]);

    let newer = FinishedRound {
        covered: pair.at(),
        ..old.clone()
    };
    pair.replica
        .apply_changes(&[payload(old), payload(newer)])
        .unwrap();
    roll(&pair.replica);
    assert_eq!(places(&pair.replica), [(0, false)]);
    pair.open_replica_again();
    assert_eq!(places(&pair.replica), [(0, false)]);
}

#[test]
fn a_record_that_fits_nothing_changes_nothing_and_stops_nothing() {
    // No round of the primary is recorded, so that it writes no record of its own.
    let call = failing_at(Stage::RollupWritten, &Arc::new(AtomicBool::new(true)));
    let mut pair = Pair::new_with(forever(), call);
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..2);
    pair.send();
    let before = places(&pair.replica);
    assert_eq!(before, [(0, false)]);
    let set_at = pair.primary.shared.rules.get();
    let set_at = set_at.rollups().active().next().unwrap().set_at;
    assert!(set_at > 0);
    let round = FinishedRound {
        name: "cpu:1m".to_owned(),
        set_at,
        covered: pair.at() + 1000,
        complete: i64::MAX,
        frozen: i64::MAX,
        is_settled: true,
    };
    let of_nobody = FinishedRound {
        name: "disk:1m".to_owned(),
        covered: 1,
        ..round.clone()
    };
    let of_another = FinishedRound {
        set_at: set_at + 1,
        covered: 1,
        ..round.clone()
    };
    let changes = [round, of_nobody, of_another].map(payload);
    pair.replica.apply_changes(&changes).unwrap();
    settle(&pair.setup, &pair.replica);
    assert_eq!(places(&pair.replica), before);
    pair.open_replica_again();
    assert_eq!(places(&pair.replica), before);
    // What follows arrives as ever.
    write_values(&pair.primary, "cpu", [(START - 1, 1.0)]);
    let last = changes_after(
        &pair.primary,
        pair.primary.replication_position().unwrap() - 1,
    );
    pair.replica.apply_changes(&last).unwrap();
    let points = pair.replica.range(&key("cpu"), START - 1, START - 1);
    assert_eq!(points.unwrap().len(), 1);
}

#[test]
fn a_replica_knows_after_a_restart_and_goes_on_as_a_primary() {
    let mut pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..6);
    pair.settle();
    pair.open_primary_again();
    pair.open_replica_again();
    assert!(places(&pair.replica)[0].1, "the log still has the record");
    write_values(&pair.primary, "cpu", [(START + 5, 9.0)]);
    pair.send();
    pair.check("after a restart");
    write_days(&pair.primary, 6..9);
    pair.settle();
    pair.check("after a round of the primary that started again");

    // The points that the values have aren't calculated again. Merges change the number of segments, but not of points,
    // except for the one that is written again.
    let done = points_done(&pair.replica);
    assert!(done > 1);
    write_values(&pair.primary, "cpu", [(START + 6, 4.0)]);
    pair.send();
    pair.replica.set_following(false);
    write_days(&pair.replica, 9..11);
    check_name(&pair.replica, "cpu:1m", MINUTE, "right after the switch");
    settle(&pair.setup, &pair.replica);
    check_name(&pair.replica, "cpu:1m", MINUTE, "after its own round");
    let now_done = points_done(&pair.replica);
    assert!(now_done >= done - 1, "{now_done} of {done}");
}

/// Every start in the tests compares what it noted with what the log has. This checks that it relies on that, and
/// reads the log again if something was wrong with it.
#[test]
fn a_start_reads_a_log_again_only_if_it_was_damaged() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 10,
        ..forever()
    };
    let engine = setup.open_replicated(directory.path());
    engine.set_rollup(rollup("cpu", MINUTE)).unwrap();
    for hour in 0..5 {
        for minute in 0..4 {
            let time = START + hour * HOUR + minute * MINUTE;
            write_values(&engine, "cpu", [(time, 1.0), (time + 1, 2.0)]);
        }
        settle(&setup, &engine);
    }
    engine.delete_series(key("cpu"), START, START + 1).unwrap();
    write_values(&engine, "cpu", [(START, 3.0)]);
    // The values that the deletion removed are calculated again in the background. The log gets a record of that
    // afterwards, at the end of the same round.
    assert!(engine.finish_deleted_values(Duration::from_secs(60)));
    roll(&engine);
    let state = |engine: &Engine| {
        let log = engine.shared.lock_log();
        let position = log.position.map(|position| position + log.changes);
        (log.number, position)
    };
    let before = state(&engine);
    assert!(before.1.is_some_and(|position| position > 20));
    drop(engine);

    for is_cut in [false, true, false] {
        if is_cut {
            // As a write that was interrupted leaves it.
            let path = logs::path(directory.path(), before.0);
            let mut log = fs::OpenOptions::new().append(true).open(path).unwrap();
            log.write_all(&[1, 2, 3]).unwrap();
        }
        READ_AGAIN.set(0);
        let engine = setup.open_replicated(directory.path());
        assert_eq!(READ_AGAIN.get(), usize::from(is_cut));
        assert_eq!(state(&engine), before, "{is_cut}");
        drop(engine);
    }
}

/// Returns how many points the segments have that the first rollup is done with.
fn points_done(engine: &Engine) -> u64 {
    let files = engine.shared.lock_files();
    let done = files.store.rollups()[0].done_segments;
    let done = files.store.readable_before(done);
    let segments = files.store.segments()[..done].iter();
    segments.map(|segment| segment.points()).sum()
}

/// Opens a replica with a copy of the primary.
fn join(setup: &Setup, primary: &Engine, directory: &Path) -> Engine {
    let copy = primary.make_copy().unwrap();
    let incoming = directory.join("incoming").join("copy");
    for file in &copy.files {
        let target = incoming.join(&file.path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(copy.path.join(&file.path), &target).unwrap();
    }
    install_copy(directory, &incoming, &[], crate::DiskLimits::default()).unwrap();
    let replica = setup.open_following_from(directory, copy.position);
    assert_eq!(replica.replication_position(), Some(copy.position));
    replica
}

fn set_at(engine: &Engine) -> u64 {
    let rules = engine.shared.rules.get();
    rules.rollups().active().next().unwrap().set_at
}

/// A copy has the rollup, how far it is, and maybe newer rules than the position from which its replica goes on.
#[test]
fn a_replica_with_a_copy_joins_a_rollup_that_ran_before() {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let primary = setup.open_replicated(directories.0.path());
    primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&primary, 0..8);
    settle(&setup, &primary);
    let replica = join(&setup, &primary, directories.1.path());
    assert!(set_at(&primary) > 0);
    assert_eq!(set_at(&replica), set_at(&primary));

    let send = || {
        let after = replica.replication_position().unwrap();
        replica
            .apply_changes(&changes_after(&primary, after))
            .unwrap();
        roll(&replica);
    };
    write_days(&primary, 8..10);
    settle(&setup, &primary);
    send();
    settle(&setup, &replica);
    let (done, is_known) = places(&replica)[0];
    assert!(done > 0 && is_known, "{done} {is_known}");
    write_values(&primary, "cpu", [(START + 5, 9.0), (START + 9 * HOUR, 1.0)]);
    send();
    check_name(&replica, "cpu:1m", MINUTE, "after joining");
}

/// The primary calculates values again that a deletion removed, and the replica knows when it has them.
#[test]
fn a_replica_knows_when_a_deletion_is_dealt_with() {
    let pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..4);
    pair.settle();
    let series = key(r#"cpu{host="a"}"#);
    pair.primary
        .delete_series(series, START + 30_000, START + HOUR + 1)
        .unwrap();
    pair.send();
    pair.check("right after a deletion");
    settle(&pair.setup, &pair.primary);
    pair.send();
    let deletions = pair.replica.shared.deletions();
    assert_eq!(deletions.waiting().count(), 0);
    pair.check("after the values came");
}

/// Returns a primary and a replica whose points expire after a day, with a rollup that keeps its values.
fn expiring() -> Servers {
    expiring_with(|_| Ok(()), |_| Ok(()))
}

type Servers = (Setup, Engine, Engine, (TempDir, TempDir));

/// Does what [`expiring`] does, and calls a function at every stage of the primary, and one at every stage of the
/// replica.
fn expiring_with(
    on_primary: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    on_replica: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
) -> Servers {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let primary = setup.open_replicated_with(directories.0.path(), on_primary);
    let replica = setup.open_following_with(directories.1.path(), on_replica);
    primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    (setup, primary, replica, directories)
}

fn send(primary: &Engine, replica: &Engine, until: Option<usize>) {
    let after = replica.replication_position().unwrap();
    let changes = changes_after(primary, after);
    let until = until.unwrap_or(changes.len());
    replica.apply_changes(&changes[..until]).unwrap();
}

fn count(engine: &Engine, series: &str) -> usize {
    let segments = engine.shared.read_memory().disk();
    let points = segments.iter().filter_map(|segment| {
        let series = segment.get(&key(series))?;
        Some(
            series
                .blocks(i64::MIN, i64::MAX)
                .map(|block| block.stats().count as usize),
        )
    });
    points.flatten().sum()
}

/// Expired points stay on a replica until its primary has said that the rollup has them. If the replica takes over, it
/// calculates their values itself.
#[test]
fn a_replica_keeps_expired_points_until_the_rollup_has_them() {
    let (setup, primary, replica, _directories) = expiring();
    write_days(&primary, 0..2);
    settle(&setup, &primary);
    send(&primary, &replica, None);
    settle(&setup, &replica);
    assert!(places(&replica)[0].1);

    // More points, whose values the replica doesn't get.
    write_values(
        &primary,
        "cpu",
        [(START + 3 * HOUR, 1.0), (START + 3 * HOUR + 1, 2.0)],
    );
    write_values(
        &primary,
        "other",
        [(START + 3 * HOUR, 1.0), (START + 3 * HOUR + 1, 2.0)],
    );
    let without_values = changes_after(&primary, replica.replication_position().unwrap()).len();
    send(&primary, &replica, Some(without_values));
    setup.clock.advance(3 * DAY);
    write_values(
        &replica,
        "now",
        (0..4).map(|index| (START + 3 * DAY + index, 0.0)),
    );
    replica.note_primary_time(setup.clock.now().wall);
    settle(&setup, &replica);
    assert_eq!(count(&replica, "other"), 0, "nothing waits for these");
    assert_eq!(count(&replica, "cpu"), 2);
    let failure = replica.status().rollup_failure.expect("a reason");
    assert!(
        failure.contains("hasn't said for") && failure.contains("`cpu:1m`"),
        "{failure}"
    );

    replica.set_following(false);
    settle(&setup, &replica);
    settle(&setup, &replica);
    assert_eq!(count(&replica, "cpu"), 0);
    let sums = replica.range(&key("cpu:1m:sum"), START + 3 * HOUR, START + 3 * HOUR);
    assert_eq!(sums.unwrap()[0].value.to_bits(), 3.0_f64.to_bits());
}

/// A round also stores values of the last period, which hasn't ended, and the next one corrects them. Until its primary
/// says how far that one is, a server that follows it must not take them for complete, however it became a replica.
#[test]
fn a_value_of_a_part_of_a_period_is_never_shown_on_a_replica() {
    for way in ["copy", "copy that starts again", "switch"] {
        let directories = (tempdir().unwrap(), tempdir().unwrap());
        let setup = forever();
        let first = setup.open_replicated(directories.0.path());
        first.set_rollup(rollup("cpu", HOUR)).unwrap();
        write_days(&first, 0..2);
        // The round comes while this hour goes on.
        let hour = START + 5 * HOUR;
        assert_eq!(hour % HOUR, 0);
        setup.clock.advance(hour + MINUTE - setup.clock.now().wall);
        write_values(&first, "cpu", [(hour, 1.0), (hour + 1, 2.0)]);
        settle(&setup, &first);
        let part = [(hour, 3.0)];
        assert_eq!(sums_in_log(&first, hour), part, "{way}");

        let second = join(&setup, &first, directories.1.path());
        let (primary, mut replica) = if way == "switch" {
            second.set_following(false);
            first.set_following(true);
            (second, first)
        } else {
            (first, second)
        };
        if way == "copy that starts again" {
            drop(replica);
            replica = setup.open_following(directories.1.path());
        }
        // The rest of the hour, and then the next one. No round has these.
        let next = hour + HOUR;
        for points in [
            [(hour + 2, 4.0), (hour + 3, 8.0)],
            [(next, 1.0), (next + 1, 1.0)],
        ] {
            write_values(&primary, "cpu", points);
            let after = replica.replication_position().unwrap();
            let changes = changes_after(&primary, after);
            // A new primary says at once how far the rollup is, but not yet which points the values have.
            let covers = |round: &FinishedRound| round.covered > 0;
            assert!(!records(&changes).iter().any(covers), "{way}");
            replica.apply_changes(&changes).unwrap();
            roll(&replica);
            for (engine, name) in [(&primary, "primary"), (&replica, "replica")] {
                check_name(engine, "cpu:1h", HOUR, &format!("{name}, {way}"));
                // The values themselves are hidden until they are complete.
                let shown = engine.range(&key("cpu:1h:sum"), hour, i64::MAX).unwrap();
                assert!(shown.is_empty(), "{name}, {way}: {shown:?}");
            }
        }

        setup.clock.advance(HOUR);
        settle(&setup, &primary);
        let changes = changes_after(&primary, replica.replication_position().unwrap());
        replica.apply_changes(&changes).unwrap();
        settle(&setup, &replica);
        for engine in [&primary, &replica] {
            check_name(engine, "cpu:1h", HOUR, way);
            let shown = engine.range(&key("cpu:1h:sum"), hour, i64::MAX).unwrap();
            let shown: Vec<_> = shown
                .iter()
                .map(|point| (point.timestamp, point.value))
                .collect();
            assert_eq!(shown, [(hour, 15.0)], "{way}");
        }
    }
}

/// Returns the sums of `cpu:1h` from a time on that the log has, also those that reads don't show yet.
fn sums_in_log(engine: &Engine, from: i64) -> Vec<(i64, f64)> {
    let sum = key("cpu:1h:sum");
    let changes = changes_after(engine, 0);
    let frames = changes
        .iter()
        .map(|payload| WalFrame::from_payload(payload).unwrap());
    let records = frames.filter(|frame| frame.command().is_none());
    let records = records.flat_map(|frame| frame.records().unwrap());
    let sums = records.filter(|record| record.series == sum && record.point.timestamp >= from);
    sums.map(|record| (record.point.timestamp, record.point.value))
        .collect()
}

/// Before the first record, nobody would ever say that they can go.
#[test]
fn a_replica_of_an_older_primary_removes_expired_points_as_before() {
    let (setup, primary, replica, _directories) = expiring();
    write_days(&primary, 0..2);
    send(&primary, &replica, None);
    setup.clock.advance(3 * DAY);
    let new = (0..4).map(|index| (START + 3 * DAY + index, 0.0));
    write_values(&replica, "now", new.clone());
    // These haven't expired, although nothing waits for the rollup of either series.
    write_values(&replica, "cpu", new);
    replica.note_primary_time(setup.clock.now().wall);
    settle(&setup, &replica);
    assert_eq!(count(&replica, r#"cpu{host="a"}"#), 0);
    assert_eq!(count(&replica, "cpu"), 4);
    assert_eq!(replica.status().rollup_failure, None);
}

/// A replica can't make its primary calculate values, so room goes first.
#[test]
fn a_replica_with_a_disk_that_is_almost_full_does_not_wait() {
    let (setup, primary, replica, _directories) = expiring();
    write_days(&primary, 0..2);
    settle(&setup, &primary);
    send(&primary, &replica, None);
    settle(&setup, &replica);
    write_values(
        &primary,
        "cpu",
        [(START + 3 * HOUR, 1.0), (START + 3 * HOUR + 1, 2.0)],
    );
    write_values(
        &primary,
        "cpu",
        [(START + 3 * HOUR + 2, 1.0), (START + 3 * HOUR + 3, 2.0)],
    );
    let changes = changes_after(&primary, replica.replication_position().unwrap()).len();
    send(&primary, &replica, Some(changes));
    setup.clock.advance(3 * DAY);
    write_values(
        &replica,
        "now",
        (0..4).map(|index| (START + 3 * DAY + index, 0.0)),
    );
    settle(&setup, &replica);
    setup.disk.set_free(0);
    replica.note_primary_time(setup.clock.now().wall);
    settle(&setup, &replica);
    assert_eq!(count(&replica, "cpu"), 0);
}

/// Gives a replica what it lacks. Without records, it is as if the primary were older and wrote none: other changes take
/// their places, so that the positions stay. Returns how many records there were.
fn send_all(primary: &Engine, replica: &Engine, with_records: bool) -> usize {
    let filler = WalFrame::record(&key("filler"), &Point::new(START, 0.0)).unwrap();
    let mut changes = changes_after(primary, replica.replication_position().unwrap());
    let mut found = 0;
    for payload in &mut changes {
        if !records(std::slice::from_ref(payload)).is_empty() {
            found += 1;
            if !with_records {
                *payload = filler.payload().to_vec();
            }
        }
    }
    replica.apply_changes(&changes).unwrap();
    found
}

/// Changes how much space the disk has, and waits until both have seen it.
fn set_free(setup: &Setup, bytes: u64, engines: [&Engine; 2]) {
    setup.disk.set_free(bytes);
    for engine in engines {
        wait_until("a look at the disk", || {
            engine.shared.signals.request();
            engine.status().disk.unwrap().free_bytes == bytes
        });
    }
}

/// Returns what [`expiring`] does, and the start of a minute with points of 1, 2, 4, 8, and 16. The replica has their
/// values, but no record said so. If its primary is older, it never wrote one.
fn with_minute(is_older: bool) -> (Setup, Engine, Engine, (TempDir, TempDir), i64) {
    with_minute_on(expiring(), is_older)
}

fn with_minute_on(
    (setup, primary, replica, directories): Servers,
    is_older: bool,
) -> (Setup, Engine, Engine, (TempDir, TempDir), i64) {
    let case = if is_older { "older" } else { "full" };
    // Expires with the points of `cpu` that were written together with it. Those can be merged with others that stay, and
    // such a segment is only written again soon if more of it goes than stays.
    let write_with_more = |points: [(i64, f64); 4]| {
        let cpu = points.map(|(time, value)| (key("cpu"), Point::new(time, value)));
        let more = (0..300).map(|index| {
            let value = f64::from(index).sin();
            (
                key("more"),
                Point::new(points[0].0 + i64::from(index), value),
            )
        });
        let batch: Vec<_> = cpu.into_iter().chain(more).collect();
        primary.write_batch(batch).unwrap();
    };
    write_with_more([0, 1, 2, 3].map(|index| (START + index, 1.0)));
    settle(&setup, &primary);
    assert!(send_all(&primary, &replica, !is_older) > 0, "{case}");
    settle(&setup, &replica);
    assert_eq!(places(&replica)[0].1, !is_older, "{case}");

    let minute = START + HOUR;
    let halves = [
        [(10, 1.0), (15, 2.0), (20, 4.0), (25, 8.0)],
        [(50, 16.0), (51, 0.0), (52, 0.0), (53, 0.0)],
    ];
    for (index, half) in halves.into_iter().enumerate() {
        let points = half.map(|(second, value)| (minute + second * 1000, value));
        if index == 0 {
            write_with_more(points);
        } else {
            write_values(&primary, "cpu", points);
        }
        // The values come, but not the record that says so.
        send_all(&primary, &replica, false);
        let_it_run(&replica);
    }
    settle(&setup, &primary);
    assert!(send_all(&primary, &replica, false) > 0, "{case}");
    assert_eq!(count(&replica, "cpu"), 12, "{case}");
    (setup, primary, replica, directories, minute)
}

/// Returns what [`with_minute`] does, after all points of the minute but the last have expired and are gone from the
/// replica. Its primary is older, or the disk of the replica is almost full.
fn half_expired(is_older: bool) -> (Setup, Engine, Engine, (TempDir, TempDir), i64) {
    half_expired_on(expiring(), is_older)
}

fn half_expired_on(
    servers: Servers,
    is_older: bool,
) -> (Setup, Engine, Engine, (TempDir, TempDir), i64) {
    let case = if is_older { "older" } else { "full" };
    let (setup, primary, replica, directories, minute) = with_minute_on(servers, is_older);
    // Written by the primary, or the replica would take its next change for one that it has.
    let now = minute + 30_000 + DAY;
    let points = (0..4).map(|index| (now - 3 + index, 0.0));
    write_values(&primary, "now", points);
    send_all(&primary, &replica, false);
    if !is_older {
        // Too little for writes, but a segment can still be written again to remove points from it.
        set_free(&setup, 7_999, [&primary, &replica]);
    }
    setup.clock.advance(now - setup.clock.now().wall);
    replica.note_primary_time(setup.clock.now().wall);
    let started = Instant::now();
    while count(&replica, "cpu") > 4 {
        replica.shared.signals.request();
        thread::sleep(Duration::from_millis(5));
        let segments = replica.shared.read_memory().disk();
        let segments: Vec<_> = segments
            .iter()
            .map(|segment| (segment.points(), segment.file_bytes()))
            .collect();
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{case}: {segments:?} {:?}",
            replica.status().disk
        );
    }
    let_it_run(&replica);
    assert_eq!(count(&replica, "cpu"), 4, "{case}: the last half is left");
    let frozen = replica.rollups()[0].frozen;
    assert!(
        frozen.is_some_and(|frozen| frozen > minute),
        "{case}: {frozen:?}, {minute}"
    );
    (setup, primary, replica, directories, minute)
}

/// What is left of a period whose points have expired in part would give a wrong value, so the stored one counts, which
/// the primary calculated from all of them. That stays so if the points are kept for longer from then on.
#[test]
fn a_stored_value_counts_when_some_points_of_its_period_have_expired() {
    for is_older in [true, false] {
        let (setup, _primary, replica, _directories, minute) = half_expired(is_older);
        let all = [Point::new(START, 4.0), Point::new(minute, 31.0)];
        let all = [format!("{:?} {all:?}", key("cpu").labels)];
        let check = |when: &str| {
            let sums = aggregate(&replica, "cpu:1m", Function::Sum, MINUTE);
            assert_eq!(sums, all, "older primary: {is_older}, {when}");
            let stored = replica.range(&key("cpu:1m:sum"), START, minute).unwrap();
            let stored: Vec<_> = stored.iter().map(|point| point.value).collect();
            assert_eq!(stored, [4.0, 31.0], "older primary: {is_older}, {when}");
        };
        check("after they expired");

        let longer = "30d".parse().unwrap();
        replica.set_retention(key_selector("cpu"), longer).unwrap();
        check("right after the limit became longer");
        settle(&setup, &replica);
        check("some time after the limit became longer");
    }
}

/// Gives a replica what it lacks up to the first deletion.
fn send_deletion(primary: &Engine, replica: &Engine) {
    let changes = changes_after(primary, replica.replication_position().unwrap());
    let is_deletion = |payload: &Vec<u8>| {
        let frame = WalFrame::from_payload(payload).unwrap();
        let command = frame
            .command()
            .map(|command| Command::decode(command).unwrap());
        command.is_some_and(|command| command.deletes())
    };
    let deletion = changes.iter().position(is_deletion).unwrap();
    replica.apply_changes(&changes[..=deletion]).unwrap();
}

fn sums(engine: &Engine) -> Vec<String> {
    aggregate(engine, "cpu:1m", Function::Sum, MINUTE)
}

fn has_waiting(engine: &Engine) -> bool {
    engine.shared.deletions().waiting().count() > 0
}

/// A primary keeps whole periods, so it can calculate a value again after a deletion for which a replica lacks points. The
/// replica carries the deletion out all the same. It never calculates that period, since what it has left would give a
/// wrong value, and takes the one of its primary, also after a restart in between.
#[test]
fn a_replica_carries_out_a_deletion_in_a_period_whose_points_have_expired_there() {
    for (is_older, is_restarted) in [(true, false), (false, false), (true, true), (false, true)] {
        let case = format!("older primary: {is_older}, restarted: {is_restarted}");
        let (setup, primary, mut replica, directories, minute) = half_expired(is_older);
        set_free(&setup, 1 << 40, [&primary, &replica]);
        assert_eq!(
            sums(&replica),
            minutes(&[(START, 4.0), (minute, 31.0)]),
            "{case}"
        );
        primary
            .delete_series(key("cpu"), minute + 45_000, minute + MINUTE - 1)
            .unwrap();

        // The value of all points goes with the deletion.
        let without = minutes(&[(START, 4.0)]);
        send_deletion(&primary, &replica);
        assert_eq!(sums(&replica), without, "{case}");
        assert!(!has_waiting(&replica), "{case}");
        if is_restarted {
            drop(replica);
            replica = setup.open_following(directories.1.path());
        }
        let_it_run(&replica);
        roll(&replica);
        assert_eq!(sums(&replica), without, "{case}");

        settle(&setup, &primary);
        let right = minutes(&[(START, 4.0), (minute, 15.0)]);
        assert_eq!(sums(&primary), right, "{case}");
        send_all(&primary, &replica, !is_older);
        assert_eq!(sums(&replica), right, "{case}");
        assert_eq!(
            replica.replication_position(),
            primary.replication_position(),
            "{case}"
        );
        replica.set_following(false);
        settle(&setup, &replica);
        assert_eq!(sums(&replica), right, "{case}, as the primary");
    }
}

/// If a replica becomes the primary before the value of such a period came, the period has none. One that the same deletion
/// cut and whose points are all there is calculated as ever.
#[test]
fn a_new_primary_calculates_only_the_cut_periods_that_it_has_all_points_of() {
    for is_older in [true, false] {
        let (setup, primary, replica, directories, minute) = half_expired(is_older);
        set_free(&setup, 1 << 40, [&primary, &replica]);
        let later = minute + 10 * MINUTE;
        write_values(
            &primary,
            "cpu",
            [(later + 10_000, 5.0), (later + 40_000, 7.0)],
        );
        settle(&setup, &primary);
        send_all(&primary, &replica, !is_older);
        // One of the points that the replica still has of the first period stays.
        primary
            .delete_series(key("cpu"), minute + 50_500, later + 30_000)
            .unwrap();
        send_deletion(&primary, &replica);
        let expected = minutes(&[(START, 4.0), (later, 7.0)]);
        assert_eq!(sums(&replica), expected, "older: {is_older}");
        assert!(has_waiting(&replica), "older: {is_older}");

        replica.set_following(false);
        settle(&setup, &replica);
        assert!(!has_waiting(&replica), "older: {is_older}");
        assert_eq!(sums(&replica), expected, "older: {is_older}");
        drop(replica);
        let replica = setup.open_replicated(directories.1.path());
        settle(&setup, &replica);
        assert_eq!(sums(&replica), expected, "older: {is_older}, restarted");
    }
}

/// A replica can end between the record of a deletion in its log and the list of deletions. The next start carries it out
/// again, as a replica or as the primary, and knows as well which periods it can't calculate.
#[test]
fn a_start_carries_out_such_a_deletion_again_in_either_role() {
    for is_following in [true, false] {
        let is_failing = Arc::new(AtomicBool::new(false));
        let call = failing_at(Stage::DeletionStored, &is_failing);
        let servers = expiring_with(|_| Ok(()), call);
        let (setup, primary, replica, directories, minute) = half_expired_on(servers, true);
        primary
            .delete_series(key("cpu"), minute + 45_000, minute + MINUTE - 1)
            .unwrap();
        is_failing.store(true, SeqCst);
        let changes = changes_after(&primary, replica.replication_position().unwrap());
        let error = replica.apply_changes(&changes).unwrap_err();
        assert_eq!(error.code(), "IO", "{error}");
        assert_eq!(replica.shared.deletions().iter().count(), 0);
        drop(replica);

        let replica = if is_following {
            setup.open_following(directories.1.path())
        } else {
            setup.open_replicated(directories.1.path())
        };
        assert_eq!(replica.shared.deletions().iter().count(), 1);
        assert!(!has_waiting(&replica), "following: {is_following}");
        settle(&setup, &replica);
        let without = minutes(&[(START, 4.0)]);
        assert_eq!(sums(&replica), without, "following: {is_following}");
        if is_following {
            settle(&setup, &primary);
            send_all(&primary, &replica, false);
            let right = minutes(&[(START, 4.0), (minute, 15.0)]);
            assert_eq!(sums(&replica), right);
        }
    }
}

/// If the list of deletions can't be stored at first, points can expire before the next attempt. What counts is what is
/// there when it is stored.
#[test]
fn points_can_expire_before_a_deletion_is_stored() {
    let is_failing = Arc::new(AtomicBool::new(false));
    let call = failing_at(Stage::DeletionStored, &is_failing);
    let servers = expiring_with(|_| Ok(()), call);
    let (setup, primary, replica, _directories, minute) = with_minute_on(servers, true);
    let now = minute + 30_000 + DAY;
    write_values(&primary, "now", (0..4).map(|index| (now - 3 + index, 0.0)));
    send_all(&primary, &replica, false);
    primary
        .delete_series(key("cpu"), minute + 50_000, minute + 50_000)
        .unwrap();
    is_failing.store(true, SeqCst);
    let changes = changes_after(&primary, replica.replication_position().unwrap());
    assert_eq!(replica.apply_changes(&changes).unwrap_err().code(), "IO");
    setup.clock.advance(now - setup.clock.now().wall);
    replica.note_primary_time(setup.clock.now().wall);
    wait_until("the first half to go", || {
        replica.shared.signals.request();
        count(&replica, "cpu") <= 4
    });
    is_failing.store(false, SeqCst);
    wait_until("the deletion", || {
        replica.shared.retry_unfinished();
        replica.shared.deletions().iter().count() == 1
    });
    assert!(!has_waiting(&replica));
    let without = minutes(&[(START, 4.0)]);
    assert_eq!(sums(&replica), without);
    replica.set_following(false);
    settle(&setup, &replica);
    assert_eq!(sums(&replica), without, "as the primary");
}

/// A value that the primary calculated before a deletion, but didn't store yet, never comes after it: the primary
/// calculates it again. So whatever comes to a replica after the deletion is right.
#[test]
fn no_value_from_before_a_deletion_comes_after_it() {
    let (is_held, is_reached) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let pause = {
        let (is_held, is_reached) = (Arc::clone(&is_held), Arc::clone(&is_reached));
        move |stage| {
            while stage == Stage::RollupCalculated && is_held.load(SeqCst) {
                is_reached.store(true, SeqCst);
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let servers = expiring_with(pause, |_| Ok(()));
    let (setup, primary, replica, _directories, minute) = half_expired_on(servers, true);
    // A point that arrives late makes the primary calculate the value again, with the point of 16.
    is_held.store(true, SeqCst);
    let held = Held(Arc::clone(&is_held));
    write_values(&primary, "cpu", [(minute + 35_000, 100.0)]);
    thread::scope(|scope| {
        scope.spawn(|| settle(&setup, &primary));
        wait_until("the value with all points", || is_reached.load(SeqCst));
        primary
            .delete_series(key("cpu"), minute + 45_000, minute + MINUTE - 1)
            .unwrap();
        drop(held);
    });
    let right = minutes(&[(START, 4.0), (minute, 115.0)]);
    assert_eq!(sums(&primary), right);

    send_deletion(&primary, &replica);
    let without = minutes(&[(START, 4.0)]);
    assert_eq!(sums(&replica), without);
    let mut last = without.to_vec();
    for change in changes_after(&primary, replica.replication_position().unwrap()) {
        replica.apply_changes(&[change]).unwrap();
        let found = sums(&replica);
        assert!(found == last || found == right, "{found:?}");
        last = found;
    }
    assert_eq!(last, right);
}

/// A deletion leaves periods without a value until they are calculated again, so that comes before the next rollup, however
/// many have rounds to do.
#[test]
fn values_that_a_deletion_removed_come_before_the_rounds_of_other_rollups() {
    let directory = tempdir().unwrap();
    let setup = forever();
    let is_held = Arc::new(AtomicBool::new(false));
    // Whether the first round of `b` is over, and how many rounds stored values.
    let (is_reached, stored) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let order = Arc::new(AtomicUsize::new(usize::MAX));
    let call = {
        let (is_held, is_reached) = (Arc::clone(&is_held), Arc::clone(&is_reached));
        let (stored, order) = (Arc::clone(&stored), Arc::clone(&order));
        move |stage| {
            match stage {
                Stage::RollupCalculated if is_reached.load(SeqCst) => {
                    stored.fetch_add(1, SeqCst);
                }
                Stage::RollupCalculated => {
                    while is_held.load(SeqCst) {
                        is_reached.store(true, SeqCst);
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Stage::RollupRecalculation => {
                    order.fetch_min(stored.load(SeqCst), SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
    };
    let engine = setup.open_with(directory.path(), call);
    let names = ["a", "b", "c", "d"];
    for name in names {
        engine.set_rollup(rollup(name, MINUTE)).unwrap();
        write_values(&engine, name, [(START, 1.0), (START + 1, 2.0)]);
    }
    settle(&setup, &engine);
    is_held.store(true, SeqCst);
    let held = Held(Arc::clone(&is_held));
    for name in names {
        write_values(
            &engine,
            name,
            [(START + HOUR, 1.0), (START + HOUR + 1, 2.0)],
        );
    }
    thread::scope(|scope| {
        scope.spawn(|| settle(&setup, &engine));
        wait_until("the first round", || is_reached.load(SeqCst));
        engine.delete_series(key("d"), START, START).unwrap();
        drop(held);
    });
    assert_eq!(order.load(SeqCst), 0, "other rounds came first");
    let sums = aggregate(&engine, "d:1m", Function::Sum, MINUTE);
    assert_eq!(sums, minutes(&[(START, 2.0), (START + HOUR, 3.0)]));
}

/// Before a primary hands over, it calculates what deletions removed, since the replica may lack the points.
#[test]
fn a_primary_can_wait_for_the_values_that_deletions_removed() {
    let is_held = Arc::new(AtomicBool::new(false));
    let pause = {
        let is_held = Arc::clone(&is_held);
        move |stage| {
            while stage == Stage::RollupRecalculation && is_held.load(SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let servers = expiring_with(pause, |_| Ok(()));
    let (setup, primary, replica, _directories, minute) = half_expired_on(servers, true);
    assert!(
        primary.finish_deleted_values(Duration::ZERO),
        "nothing waits"
    );
    is_held.store(true, SeqCst);
    let held = Held(Arc::clone(&is_held));
    primary
        .delete_series(key("cpu"), minute + 45_000, minute + MINUTE - 1)
        .unwrap();
    assert!(!primary.finish_deleted_values(Duration::from_millis(50)));
    drop(held);
    assert!(primary.finish_deleted_values(Duration::from_secs(60)));

    primary.set_following(true);
    let last = primary.close_writes().unwrap();
    send_all(&primary, &replica, false);
    assert_eq!(replica.replication_position(), Some(last));
    replica.set_following(false);
    settle(&setup, &replica);
    let right = minutes(&[(START, 4.0), (minute, 15.0)]);
    assert_eq!(sums(&replica), right);
}

/// Returns the sums of the minutes that have some, as a query by the name of the rollup gives them.
fn minutes(sums: &[(i64, f64)]) -> [String; 1] {
    let points = sums.iter().map(|&(start, sum)| Point::new(start, sum));
    [format!(
        "{:?} {:?}",
        key("cpu").labels,
        points.collect::<Vec<_>>()
    )]
}

/// A deletion can cut a period on a replica before its points expire there. If only some of them went then, a server that
/// becomes the primary would calculate a wrong value from the others, also in place of a right one that has come.
#[test]
fn a_replica_never_calculates_a_period_that_a_deletion_cut_from_a_part_of_its_points() {
    for (is_older, has_value) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("older primary: {is_older}, with the value: {has_value}");
        let (setup, primary, replica, directories, minute) = with_minute(is_older);
        assert_eq!(
            sums(&replica),
            minutes(&[(START, 4.0), (minute, 31.0)]),
            "{case}"
        );

        // The point of 16. What is left after half a minute expires has a sum of 0.
        primary
            .delete_series(key("cpu"), minute + 50_000, minute + 50_000)
            .unwrap();
        if has_value {
            settle(&setup, &primary);
            send_all(&primary, &replica, false);
        } else {
            send_deletion(&primary, &replica);
        }
        let right = minutes(&[(START, 4.0), (minute, 15.0)]);
        assert_eq!(sums(&replica), right, "{case}");

        let now = minute + 30_000 + DAY;
        let points = (0..4).map(|index| (now - 3 + index, 0.0));
        write_values(&replica, "now", points);
        if !is_older {
            // Too little for writes, but a segment can still be written again to remove points from it.
            set_free(&setup, 7_999, [&primary, &replica]);
        }
        setup.clock.advance(now - setup.clock.now().wall);
        replica.note_primary_time(setup.clock.now().wall);
        let expected = if is_older {
            for _ in 0..5 {
                let_it_run(&replica);
                assert_eq!(sums(&replica), right, "{case}, after some points expired");
            }
            assert!(has_waiting(&replica), "{case}");
            right
        } else {
            // Nothing else makes room, so they go in the end, but not before this server knows that it can't calculate
            // the value anymore.
            let expected = if has_value {
                right.clone()
            } else {
                minutes(&[(START, 4.0)])
            };
            wait_until("the points to go", || {
                replica.shared.signals.request();
                let found = sums(&replica);
                assert!(found == right || found == expected, "{case}: {found:?}");
                count(&replica, "cpu") <= 4
            });
            assert!(!has_waiting(&replica), "{case}");
            assert_eq!(sums(&replica), expected, "{case}, after some points went");
            set_free(&setup, 1 << 40, [&primary, &replica]);
            expected
        };

        replica.set_following(false);
        settle(&setup, &replica);
        assert_eq!(sums(&replica), expected, "{case}, as the primary");
        assert!(!has_waiting(&replica), "{case}");
        drop(replica);
        let replica = setup.open_replicated(directories.1.path());
        assert_eq!(sums(&replica), expected, "{case}, after a restart");
    }
}

/// While the values of a period that a deletion cut are on their way, a replica calculates them from the points, also if
/// expired points of other series went, which moves the one time before which the values of the rollup are final.
#[test]
fn a_replica_reads_a_period_that_a_deletion_cut_while_points_of_others_go() {
    let is_held = Arc::new(AtomicBool::new(false));
    let pause = {
        let is_held = Arc::clone(&is_held);
        move |stage| {
            while stage == Stage::RollupRecalculation && is_held.load(SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    };
    let setup = Setup {
        segment_points: 2000,
        ..forever()
    };
    let pair = Pair::new_with(setup, pause);
    pair.primary.set_rollup(rollup("cpu", HOUR)).unwrap();
    pair.setup.clock.advance(11 * HOUR);
    // So many that their segment is written again once they have expired.
    let many = (0..600).map(|second| {
        (
            START + i64::from(second) * 1000,
            f64::from(second * 7919 % 1009),
        )
    });
    let many: Vec<_> = many.collect();
    let first: f64 = many.iter().map(|(_, value)| value).sum();
    write_values(&pair.primary, r#"cpu{n="0"}"#, many);
    let points = [(START, 2.0), (START + 30 * MINUTE, 3.0)];
    write_values(&pair.primary, r#"cpu{n="1"}"#, points);
    write_values(&pair.primary, "other", [(START + 11 * HOUR, 0.0)]);
    // A round can wait for as long as a period.
    pair.setup.clock.advance(HOUR);
    pair.settle();
    // The replica is done with the first points once a record covers the values that it got after them.
    write_values(&pair.primary, r#"cpu{n="2"}"#, [(START + 11 * HOUR, 0.0)]);
    pair.setup.clock.advance(HOUR);
    pair.settle();
    let (done, is_told) = places(&pair.replica)[0];
    assert!(done > 0 && is_told, "{done}");
    let check = |engine: &Engine, second: f64, when: &str| {
        for (n, sum) in [("0", first), ("1", second)] {
            let selector = format!(r#"cpu:1h{{n="{n}"}}"#);
            let labels = key(&format!(r#"cpu{{n="{n}"}}"#)).labels;
            let expected = [format!("{labels:?} {:?}", [Point::new(START, sum)])];
            let found = aggregate(engine, &selector, Function::Sum, HOUR);
            assert_eq!(found, expected, "{n} {when}");
        }
    };
    check(&pair.replica, 5.0, "before the deletion");
    let frozen = || pair.replica.rollups()[0].frozen;
    assert_eq!(frozen(), None);

    let held = Held(Arc::clone(&is_held));
    is_held.store(true, SeqCst);
    let cut = (START + 30 * MINUTE, START + 31 * MINUTE);
    let series = key(r#"cpu{n="1"}"#);
    pair.primary.delete_series(series, cut.0, cut.1).unwrap();
    pair.send();
    check(&pair.replica, 2.0, "after the deletion");
    pair.primary
        .set_retention(key_selector("cpu"), "3h".parse().unwrap())
        .unwrap();
    pair.send();
    pair.replica.note_primary_time(pair.setup.clock.now().wall);
    wait_until("the points of the other series", || {
        let_it_run(&pair.replica);
        frozen().is_some_and(|frozen| frozen > START)
    });
    check(&pair.replica, 2.0, "while its values wait");

    drop(held);
    settle(&pair.setup, &pair.primary);
    pair.send();
    check(&pair.replica, 2.0, "once its values have come");
}

/// The first values of a series and the record of the primary's round can come while a read by the name of the rollup has
/// looked for series with values already, but not yet for points that the rollup lacks. It would find neither, so it has to
/// start again, as on the primary.
#[test]
fn a_read_on_a_replica_starts_again_if_a_record_is_used_meanwhile() {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let is_held = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let hold = {
        let (is_held, attempts) = (Arc::clone(&is_held), Arc::clone(&attempts));
        move |stage| {
            if stage == Stage::RollupRead {
                attempts.fetch_add(1, SeqCst);
                while is_held.load(SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        }
    };
    let primary = setup.open_replicated(directories.0.path());
    let replica = setup.open_following_with(directories.1.path(), hold);
    let settle_both = || {
        setup.clock.advance(HOUR);
        settle(&setup, &primary);
        send_all(&primary, &replica, true);
        settle(&setup, &replica);
    };
    primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_values(&primary, r#"cpu{n="0"}"#, [(START, 1.0)]);
    // The period ends with the first point after it.
    write_values(&primary, "other", [(START + HOUR, 0.0)]);
    settle_both();
    let sums = || aggregate(&replica, "cpu:1m", Function::Sum, MINUTE);
    let sum = |n: &str, value: f64| {
        let labels = key(&format!(r#"cpu{{n="{n}"}}"#)).labels;
        format!("{labels:?} {:?}", [Point::new(START, value)])
    };
    assert_eq!(sums(), [sum("0", 1.0)]);
    assert!(places(&replica)[0].1, "no record is in use");

    // Late, in a period that the rollup is done with, and of a series without values.
    write_values(&primary, r#"cpu{n="1"}"#, [(START + 1, 2.0)]);
    send_all(&primary, &replica, true);
    let expected = [sum("0", 1.0), sum("1", 2.0)];
    assert_eq!(sums(), expected, "from its points");
    let before = Arc::clone(replica.shared.read_memory().rollups());

    attempts.store(0, SeqCst);
    is_held.store(true, SeqCst);
    thread::scope(|scope| {
        let _held = Held(Arc::clone(&is_held));
        let reader = scope.spawn(sums);
        wait_until("the read", || attempts.load(SeqCst) == 1);
        wait_until("the record", || {
            settle_both();
            let memory = replica.shared.read_memory();
            let values = key(r#"cpu:1m:sum{n="1"}"#);
            memory.index.id(&values).is_some() && *memory.rollups() != before
        });
        is_held.store(false, SeqCst);
        assert_eq!(reader.join().unwrap(), expected, "during the round");
    });
    assert_eq!(attempts.load(SeqCst), 2);
    assert_eq!(sums(), expected, "afterwards");
}

/// A round can end when its rollup is gone already, and another one has its name.
#[test]
fn a_primary_writes_no_record_of_a_rollup_that_was_set_again() {
    let mut pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let rule_of = |engine: &Engine| {
        let rules = engine.shared.rules.get();
        Arc::clone(rules.rollups().active().next().unwrap())
    };
    let first = rule_of(&pair.primary);
    // Without points, there are no values in the way of the next one.
    pair.primary.remove_rollup("cpu:1m").unwrap();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    let second = rule_of(&pair.primary);
    assert_ne!(first.number, second.number);
    assert!(first.set_at < second.set_at);

    let before = pair.primary.replication_position();
    let mut unsaid = [Unsaid {
        rule: &first,
        said: Said::default(),
        is_settled: true,
    }];
    pair.primary.shared.log_rounds(&mut unsaid).unwrap();
    assert_eq!(unsaid[0].said.last().covered, 0);
    assert_eq!(pair.primary.replication_position(), before);

    pair.open_primary_again();
    assert_eq!(rule_of(&pair.primary).set_at, second.set_at);
    write_days(&pair.primary, 0..3);
    pair.settle();
    let records = records(&changes_after(&pair.primary, 0));
    assert!(!records.is_empty());
    assert!(records.iter().all(|round| round.set_at == second.set_at));
    pair.check("after the round of the second one");
}

#[derive(Clone, Debug)]
enum Step {
    /// Points of one of three series, by their minutes from the start.
    Write(usize, Vec<(i64, i8)>),
    /// A series, and the first and the last second.
    Delete(usize, i64, i64),
    /// Gives the replica at most this many changes.
    Send(usize),
    PrimarySettles,
    ReplicaSettles,
    PrimaryStartsAgain,
    ReplicaStartsAgain,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0..3_usize, vec((0..240_i64, any::<i8>()), 1..6)).prop_map(|(series, points)| Step::Write(series, points)),
        1 => (0..3_usize, 0..14_400_i64, 0..3_600_i64).prop_map(|(series, start, len)| Step::Delete(series, start, start + len)),
        4 => (1..30_usize).prop_map(Step::Send),
        3 => Just(Step::PrimarySettles),
        2 => Just(Step::ReplicaSettles),
        1 => Just(Step::PrimaryStartsAgain),
        1 => Just(Step::ReplicaStartsAgain),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Whatever is done with both, a replica that knows how far the rollup is agrees with its own points once it has
    /// everything, and so does it as a primary.
    #[test]
    fn a_replica_agrees_with_its_points(steps in vec(step(), 1..30)) {
        let names = ["cpu", r#"cpu{host="a"}"#, r#"cpu{host="b"}"#];
        let mut pair = Pair::new();
        pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
        for step in steps {
            match step {
                Step::Write(series, points) => {
                    let points = points.into_iter();
                    let points = points.map(|(at, value)| (START + at * 20_000, f64::from(value)));
                    write_values(&pair.primary, names[series], points);
                }
                Step::Delete(series, start, end) => {
                    let (start, end) = (START + start * 1000, START + end * 1000);
                    pair.primary.delete_series(key(names[series]), start, end).unwrap();
                }
                Step::Send(most) => {
                    let changes = pair.missing();
                    let most = most.min(changes.len());
                    pair.replica.apply_changes(&changes[..most]).unwrap();
                }
                Step::PrimarySettles => settle(&pair.setup, &pair.primary),
                Step::ReplicaSettles => settle(&pair.setup, &pair.replica),
                Step::PrimaryStartsAgain => pair.open_primary_again(),
                Step::ReplicaStartsAgain => pair.open_replica_again(),
            }
        }
        write_values(&pair.primary, "cpu", [(START + 9 * HOUR, 1.0)]);
        write_values(&pair.primary, "cpu", [(START + 9 * HOUR + 1, 1.0)]);
        pair.settle();
        settle(&pair.setup, &pair.primary);
        pair.send();
        pair.check("in the end");
        prop_assert!(places(&pair.replica)[0].1);
        write_values(&pair.primary, "cpu", [(START, 5.0), (START + 9 * HOUR + 2, 1.0)]);
        pair.send();
        pair.check("with late points");
        pair.replica.set_following(false);
        write_values(&pair.replica, "cpu", [(START + 1, 6.0)]);
        check_name(&pair.replica, "cpu:1m", MINUTE, "as a primary");
        settle(&pair.setup, &pair.replica);
        check_name(&pair.replica, "cpu:1m", MINUTE, "after its own round");
    }
}

/// Without replication, `RULES` has nothing that builds from before the records don't know. Once such a server gets a
/// replica, neither knows the position of the rollup, and the same holds for a pair that ran before there were records.
#[test]
fn a_rollup_from_before_replication_is_known_by_its_name() {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = forever();
    let alone = setup.open(directories.0.path());
    alone.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&alone, 0..4);
    settle(&setup, &alone);
    assert_eq!(set_at(&alone), 0);
    drop(alone);

    let primary = setup.open_replicated(directories.0.path());
    assert_eq!(set_at(&primary), 0);
    let replica = join(&setup, &primary, directories.1.path());
    assert_eq!(set_at(&replica), 0);
    write_days(&primary, 4..7);
    settle(&setup, &primary);
    let rounds = records(&changes_after(&primary, 0));
    assert!(
        rounds
            .iter()
            .any(|round| round.set_at == 0 && round.covered > 0)
    );
    send(&primary, &replica, None);
    settle(&setup, &replica);
    let (done, is_known) = places(&replica)[0];
    assert!(done > 0 && is_known, "{done} {is_known}");
    write_values(&primary, "cpu", [(START + 5, 9.0), (START + 6 * HOUR, 1.0)]);
    send(&primary, &replica, None);
    check_name(&replica, "cpu:1m", MINUTE, "a pair that didn't note it");
}

/// Replicas are upgraded first. Then the replica notes the position of a rollup, and its primary doesn't.
#[test]
fn a_replica_that_was_upgraded_first_knows_its_rollup() {
    let pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..4);
    pair.send();
    settle(&pair.setup, &pair.replica);
    assert!(set_at(&pair.replica) > 0);
    let round = FinishedRound {
        name: "cpu:1m".to_owned(),
        set_at: 0,
        covered: pair.at(),
        complete: START,
        frozen: i64::MIN,
        is_settled: true,
    };
    pair.replica.apply_changes(&[payload(round)]).unwrap();
    roll(&pair.replica);
    let (done, is_known) = places(&pair.replica)[0];
    assert!(done > 0 && is_known, "{done} {is_known}");
}

/// The records of rollups whose series get nothing cost next to nothing, however many there are.
#[test]
fn quiet_rollups_get_a_record_an_hour_in_one_write() {
    let directory = tempdir().unwrap();
    let mut setup = forever();
    let primary = setup.open_replicated(directory.path());
    for number in 0..20 {
        primary
            .set_rollup(rollup(&format!("quiet{number}"), MINUTE))
            .unwrap();
        write_values(&primary, &format!("quiet{number}"), [(START, 1.0)]);
    }
    settle(&setup, &primary);
    drop(primary);
    // So few points start no segment, which would take a new log and synchronizations of its own.
    setup.segment_points = 10_000;
    let primary = setup.open_replicated(directory.path());
    settle(&setup, &primary);
    settle(&setup, &primary);
    let look = || {
        let shared = &primary.shared;
        let log = shared.lock_log();
        let (position, number) = (log.end_position().unwrap(), log.number);
        let metrics = &shared.metrics;
        let syncs = metrics.log_append_seconds.count() + metrics.log_sync_seconds.count();
        (position, number, syncs)
    };

    // Nothing is written at all, so nothing is worth saying.
    let before = look();
    for _ in 0..24 {
        setup.clock.advance(HOUR);
        roll(&primary);
    }
    assert_eq!(look(), before);

    // Another series gets a point every ten minutes.
    let (position, number, syncs) = look();
    let writes = 24 * 6;
    for write in 1..=writes {
        setup.clock.advance(10 * MINUTE);
        write_values(&primary, "busy", [(START + DAY + write * 10 * MINUTE, 1.0)]);
        roll(&primary);
    }
    let after = look();
    let writes = writes.unsigned_abs();
    let records = after.0 - position - writes;
    assert!((20..=500).contains(&records), "{records} records in a day");
    let extra = after.2 - syncs - writes;
    assert_eq!(after.1, number, "no new log");
    // Each record went into the log with a point.
    assert_eq!(extra, 0, "more synchronizations in a day");
}

/// Returns a pair whose primary has a record that waits for the next points.
fn pair_with_waiting_record() -> Pair {
    let pair = Pair::new();
    pair.primary.set_rollup(rollup("cpu", MINUTE)).unwrap();
    write_days(&pair.primary, 0..1);
    pair.settle();
    pair.setup.clock.advance(2 * HOUR);
    let now = pair.setup.clock.now().wall;
    write_values(&pair.primary, "busy", [(now, 1.0)]);
    roll(&pair.primary);
    assert_eq!(waiting(&pair.primary), 1);
    pair
}

fn waiting(engine: &Engine) -> usize {
    engine.shared.lock_log().waiting_rounds.len()
}

#[test]
fn a_record_that_waits_goes_with_the_next_points_but_not_past_a_command() {
    let pair = pair_with_waiting_record();
    let now = pair.setup.clock.now().wall;
    let before = pair.primary.replication_position().unwrap();
    write_values(&pair.primary, "busy", [(now + 1, 1.0)]);
    assert_eq!(waiting(&pair.primary), 0);
    let changes = changes_after(&pair.primary, before);
    assert_eq!(changes.len(), 2);
    // What the client wrote comes first, so its position doesn't depend on the record.
    assert_eq!(self::records(&changes[..1]).len(), 0);
    let records = records(&changes);
    assert_eq!(records.len(), 1);
    // It can't tell whether a deletion comes before it.
    assert!(!records[0].is_settled);
    assert!(records[0].complete > now - HOUR, "{records:?}");
    pair.send();
    pair.check("after the record");

    let pair = pair_with_waiting_record();
    let before = pair.primary.replication_position().unwrap();
    pair.primary.set_rollup(rollup("other", MINUTE)).unwrap();
    // Another one is made after the command, and waits in its place.
    roll(&pair.primary);
    write_values(&pair.primary, "busy", [(now + 1, 1.0)]);
    let changes = changes_after(&pair.primary, before);
    let records = self::records(&changes);
    assert_eq!(
        records
            .iter()
            .filter(|round| round.name == "cpu:1m")
            .count(),
        1
    );
    pair.send();
    pair.check("after another rollup");
}

/// A new log, a command, and a write that fails all lose the record that waits. Then the replica gets one with later
/// points, and not only after another hour: until then, it would hide the values of the last period.
#[test]
fn a_record_that_was_lost_while_it_waited_is_made_again() {
    for cause in ["a new log", "a command", "a write that fails"] {
        let is_failing = Arc::new(AtomicBool::new(false));
        let failing = Arc::clone(&is_failing);
        // So few points start no segment, which would lead to a record at once.
        let mut setup = forever();
        setup.segment_points = 10_000;
        let pair = Pair::new_with(setup, move |stage| match stage {
            Stage::Append if failing.load(SeqCst) => Err(io::Error::other("the disk fails")),
            _ => Ok(()),
        });
        let period = (pair.setup.clock.now().wall / HOUR + 1) * HOUR;
        pair.setup
            .clock
            .advance(period - pair.setup.clock.now().wall);
        write_values(
            &pair.primary,
            "cpu",
            (0..8).map(|index| (period + index, 1.0)),
        );
        // The first round of a rollup takes all points that are there, while their last period still goes on.
        pair.primary.set_rollup(rollup("cpu", HOUR)).unwrap();
        settle(&pair.setup, &pair.primary);
        settle(&pair.setup, &pair.primary);
        let shown = |engine: &Engine| {
            let values = engine.range(&key("cpu:1h:max"), period, period);
            values.unwrap().len()
        };
        let write = |after: i64| {
            let now = pair.setup.clock.now().wall;
            write_values(&pair.primary, "busy", [(now + after, 1.0)]);
        };
        pair.setup.clock.advance(HOUR);
        write(0);
        roll(&pair.primary);
        assert_eq!(waiting(&pair.primary), 1, "{cause}");
        pair.send();
        assert_eq!(shown(&pair.replica), 0, "{cause}");

        let before = pair.primary.replication_position().unwrap();
        let said = || {
            let records = records(&changes_after(&pair.primary, before));
            records
                .iter()
                .filter(|round| round.name == "cpu:1h")
                .count()
        };
        match cause {
            "a new log" => {
                let shared = &pair.primary.shared;
                shared.replace_log(&mut shared.lock_log());
            }
            "a command" => pair.primary.set_rollup(rollup("other", MINUTE)).unwrap(),
            _ => {
                is_failing.store(true, SeqCst);
                let point = Point::new(period + 2 * HOUR, 1.0);
                pair.primary.write(key("busy"), &point).unwrap_err();
                is_failing.store(false, SeqCst);
            }
        }
        assert_eq!(said(), 0, "{cause}");
        // No time passes, and the series of the rollup get nothing.
        roll(&pair.primary);
        write(1);
        assert_eq!(said(), 1, "{cause}");
        pair.send();
        assert_eq!(shown(&pair.replica), 1, "{cause}");
        assert_eq!(shown(&pair.primary), 1, "{cause}");

        // Now it is in the log, so nothing more is worth saying.
        roll(&pair.primary);
        write(2);
        assert_eq!(said(), 1, "{cause}");
    }
}

/// Otherwise it would have a change that its primary doesn't.
#[test]
fn a_server_that_becomes_a_replica_never_writes_the_record_that_waited() {
    let pair = pair_with_waiting_record();
    pair.send();
    let position = pair.primary.replication_position().unwrap();
    assert_eq!(pair.replica.replication_position().unwrap(), position);
    pair.primary.set_following(true);
    pair.replica.set_following(false);
    let now = pair.setup.clock.now().wall;
    write_values(&pair.replica, "busy", [(now + 1, 1.0)]);
    let changes = changes_after(&pair.replica, position);
    pair.primary.apply_changes(&changes).unwrap();
    let position = position + changes.len() as u64;
    assert_eq!(pair.primary.replication_position().unwrap(), position);
}

/// One of the two servers, the points that it has got, and until when points of each series can have expired there.
struct Side {
    engine: Option<Engine>,
    directory: TempDir,
    points: BTreeMap<(usize, i64), f64>,
    floor: [i64; EXPIRING.len()],
}

impl Side {
    fn engine(&self) -> &Engine {
        self.engine.as_ref().unwrap()
    }

    /// Notes what has expired by now, with the limits that this server knows.
    fn expire(&mut self, now: i64) {
        self.engine().note_primary_time(now);
        for (index, name) in EXPIRING.iter().enumerate() {
            let cutoff = self.engine().shared.rules.get().of(&key(name)).cutoff(now);
            self.floor[index] = self.floor[index].max(cutoff);
        }
    }

    /// Checks that everything is there that has never expired.
    fn check(&self, when: &str) -> Result<(), TestCaseError> {
        for (index, name) in EXPIRING.iter().enumerate() {
            let found = self.engine().range(&key(name), i64::MIN, i64::MAX).unwrap();
            let found: HashMap<_, _> = found
                .iter()
                .map(|point| (point.timestamp, point.value))
                .collect();
            let kept = (index, self.floor[index])..=(index, i64::MAX);
            for (&(_, at), value) in self.points.range(kept) {
                prop_assert_eq!(
                    found.get(&at),
                    Some(value),
                    "{} at {}, kept from {}, {}",
                    name,
                    at,
                    self.floor[index],
                    when
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
enum Event {
    /// Points of a series, by how many hours old they are.
    Write(Vec<(usize, i64)>),
    HoursPass(i64),
    Limit(usize, &'static str),
    NoLimit(usize),
    /// Sets one of the rollups, or removes it if there is one.
    Rollup(usize),
    /// The replica gets everything, or everything but the records, as from an older primary.
    Send(bool),
    Settle(usize),
    /// The disk is almost full for a while.
    Shortage,
    StartAgain(usize),
    /// A new replica begins with a copy.
    Copy,
    /// The replica gets everything, and becomes the primary.
    Switch,
}

const EXPIRING: [&str; 3] = ["cpu", r#"cpu{host="a"}"#, "mem"];
const ROLLED_UP: [(&str, &str, i64); 3] = [
    ("cpu", "cpu:1m", MINUTE),
    ("cpu", "cpu:1h", HOUR),
    ("mem", "mem:1m", MINUTE),
];

fn event() -> impl Strategy<Value = Event> {
    let limits = select(vec!["6h", "1d", "2d", "forever"]);
    prop_oneof![
        6 => vec((0..EXPIRING.len(), 0..60_i64), 1..8).prop_map(Event::Write),
        3 => (1..20_i64).prop_map(Event::HoursPass),
        2 => (0..EXPIRING.len(), limits).prop_map(|(rule, limit)| Event::Limit(rule, limit)),
        1 => (0..EXPIRING.len()).prop_map(Event::NoLimit),
        1 => (0..ROLLED_UP.len()).prop_map(Event::Rollup),
        4 => any::<bool>().prop_map(Event::Send),
        4 => (0..2_usize).prop_map(Event::Settle),
        1 => Just(Event::Shortage),
        2 => (0..2_usize).prop_map(Event::StartAgain),
        1 => Just(Event::Copy),
        1 => Just(Event::Switch),
    ]
}

/// Replaces the replica with one that begins with a copy.
fn copy(setup: &Setup, sides: &mut [Side; 2]) {
    // Their names have the time in seconds.
    setup.clock.advance(1000);
    let directory = tempdir().unwrap();
    let engine = join(setup, sides[0].engine(), directory.path());
    sides[1] = Side {
        engine: Some(engine),
        directory,
        points: sides[0].points.clone(),
        floor: sides[0].floor,
    };
}

/// Gives the replica what it lacks, one change at a time, since each can move a limit.
fn send_each(setup: &Setup, sides: &mut [Side; 2], with_records: bool) {
    let now = setup.clock.now().wall;
    let after = sides[1].engine().replication_position().unwrap();
    if sides[0].engine().find_change(after).unwrap().is_none() {
        // The primary has removed the logs with these changes, for example because its disk was full.
        return copy(setup, sides);
    }
    let filler = WalFrame::record(&key("filler"), &Point::new(START, 0.0)).unwrap();
    let [primary, replica] = sides;
    for mut change in changes_after(primary.engine(), after) {
        if !with_records && !records(std::slice::from_ref(&change)).is_empty() {
            change = filler.payload().to_vec();
        }
        replica.engine().apply_changes(&[change]).unwrap();
        replica.expire(now);
    }
    replica.points.clone_from(&primary.points);
}

proptest! {
    // Few enough for a minute or two, unless it is a long run.
    #![proptest_config(ProptestConfig::with_cases(if is_long() { 64 } else { 10 }))]

    /// Whatever happens to a primary and its replica, whether a record says how far the rollups are or not, neither
    /// removes a point that hasn't expired.
    #[test]
    fn no_point_goes_before_it_expires(
        events in vec(event(), 5..25),
        retention in select(vec!["1d", "forever"]),
        rolled_up in 0..=ROLLED_UP.len(),
    ) {
        let setup = Setup { retention, ..Setup::default() };
        let side = |is_replica: bool| {
            let directory = tempdir().unwrap();
            let engine = if is_replica {
                setup.open_following(directory.path())
            } else {
                setup.open_replicated(directory.path())
            };
            Side {
                engine: Some(engine),
                directory,
                points: BTreeMap::new(),
                floor: [i64::MIN; EXPIRING.len()],
            }
        };
        let mut sides = [side(false), side(true)];
        for (source, _, width) in &ROLLED_UP[..rolled_up] {
            sides[0].engine().set_rollup(rollup(source, *width)).unwrap();
        }
        let mut value = 0.0;
        for (number, event) in events.into_iter().enumerate() {
            let when = format!("event {number}: {event:?}");
            let now = setup.clock.now().wall;
            match event {
                Event::Write(points) => {
                    for (series, hours) in points {
                        value += 1.0;
                        let at = now - hours * HOUR;
                        write_values(sides[0].engine(), EXPIRING[series], [(at, value)]);
                        sides[0].points.insert((series, at), value);
                    }
                }
                Event::HoursPass(hours) => setup.clock.advance(hours * HOUR),
                Event::Limit(rule, limit) => sides[0]
                    .engine()
                    .set_retention(EXPIRING[rule].parse().unwrap(), limit.parse().unwrap())
                    .unwrap(),
                Event::NoLimit(rule) => {
                    let selector = EXPIRING[rule].parse().unwrap();
                    sides[0].engine().remove_retention(selector).unwrap();
                }
                Event::Rollup(number) => {
                    let (source, name, width) = ROLLED_UP[number];
                    // Values of an earlier one can be in the way of a new one, which is refused then.
                    if sides[0].engine().remove_rollup(name).is_err() {
                        let _ = sides[0].engine().set_rollup(rollup(source, width));
                    }
                }
                Event::Send(with_records) => send_each(&setup, &mut sides, with_records),
                Event::Settle(side) => settle(&setup, sides[side].engine()),
                Event::Shortage => {
                    let engines = [sides[0].engine(), sides[1].engine()];
                    set_free(&setup, 7_999, engines);
                    for engine in engines {
                        settle(&setup, engine);
                    }
                    set_free(&setup, 1 << 40, engines);
                }
                Event::StartAgain(number) => {
                    let side = &mut sides[number];
                    side.engine = None;
                    let path = side.directory.path();
                    side.engine = Some(if number == 0 {
                        setup.open_replicated(path)
                    } else {
                        setup.open_following(path)
                    });
                }
                Event::Copy => copy(&setup, &mut sides),
                Event::Switch => {
                    // In the order of a handover, so that the old primary adds nothing that the new one lacks.
                    sides[0].engine().set_following(true);
                    let last = sides[0].engine().close_writes().unwrap();
                    send_each(&setup, &mut sides, true);
                    prop_assert_eq!(sides[1].engine().replication_position(), Some(last));
                    sides[1].engine().set_following(false);
                    sides[1].engine().open_writes();
                    sides.swap(0, 1);
                }
            }
            let now = setup.clock.now().wall;
            for (side, role) in sides.iter_mut().zip(["primary", "replica"]) {
                side.expire(now);
                side.check(&format!("{role}, {when}"))?;
            }
        }
        // Everything that can go is gone in the end.
        setup.clock.advance(HOUR);
        send_each(&setup, &mut sides, true);
        for side in &mut sides {
            settle(&setup, side.engine());
        }
        for side in &mut sides {
            side.expire(setup.clock.now().wall);
            side.check("in the end")?;
        }
    }
}
