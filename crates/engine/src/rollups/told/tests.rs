use std::{fs, path::Path, sync::Arc};

use nova_query::Function;
use nova_storage::WalFrame;
use nova_types::Point;
use proptest::{collection::vec, prelude::*};
use tempfile::{TempDir, tempdir};

use super::{FinishedRound, LastRound, Unsaid};
use crate::{
    Engine,
    commands::Command,
    copies::install_copy,
    replication::tests::changes_after,
    retention::tests::{DAY, HOUR, START, Setup, key, key_selector},
    rollups::{
        RollupFunctions, RollupRule,
        late::tests::{aggregate, check_name, create, destination},
        tests::{MINUTE, forever, roll, rollup, settle, write_values},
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
        let directories = (tempdir().unwrap(), tempdir().unwrap());
        let setup = forever();
        let primary = setup.open_replicated(directories.0.path());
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
    let mut pair = Pair::new();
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

    // The points that the values have aren't calculated again.
    let done = places(&pair.replica)[0].0;
    assert!(done > 0);
    write_values(&pair.primary, "cpu", [(START + 6, 4.0)]);
    pair.send();
    pair.replica.set_following(false);
    write_days(&pair.replica, 9..11);
    check_name(&pair.replica, "cpu:1m", MINUTE, "right after the switch");
    settle(&pair.setup, &pair.replica);
    check_name(&pair.replica, "cpu:1m", MINUTE, "after its own round");
    assert!(places(&pair.replica)[0].0 >= done);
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
    install_copy(directory, &incoming, &[]).unwrap();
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
fn expiring() -> (Setup, Engine, Engine, (TempDir, TempDir)) {
    let directories = (tempdir().unwrap(), tempdir().unwrap());
    let setup = Setup::default();
    let primary = setup.open_replicated(directories.0.path());
    let replica = setup.open_following(directories.1.path());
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
            assert!(records(&changes).is_empty(), "{way}");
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
    write_values(
        &replica,
        "now",
        (0..4).map(|index| (START + 3 * DAY + index, 0.0)),
    );
    replica.note_primary_time(setup.clock.now().wall);
    settle(&setup, &replica);
    assert_eq!(count(&replica, r#"cpu{host="a"}"#), 0);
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

/// Points can expire on a replica before anything says that the rollup is done with them. What is left of their period
/// would give a wrong value, so the stored one counts, which its primary calculated from all of them. That stays so if
/// the points are kept for longer from then on.
#[test]
fn a_stored_value_counts_when_some_points_of_its_period_have_expired() {
    for case in ["older primary", "disk almost full"] {
        let (setup, primary, replica, _directories) = expiring();
        let is_older = case == "older primary";
        // An older primary writes no records. Other changes take their places, so that the positions stay.
        let filler = WalFrame::record(&key("filler"), &Point::new(START, 0.0)).unwrap();
        let send = |with_records: bool| {
            let mut changes = changes_after(&primary, replica.replication_position().unwrap());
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
        };
        write_values(&primary, "cpu", (0..4).map(|index| (START + index, 1.0)));
        settle(&setup, &primary);
        assert!(send(!is_older) > 0, "{case}");
        settle(&setup, &replica);
        assert_eq!(places(&replica)[0].1, !is_older, "{case}");

        // Values that the replica gets without the record that says so.
        let minute = START + HOUR;
        let seconds = |seconds: i64| minute + seconds * 1000;
        let points = [
            (seconds(10), 1.0),
            (seconds(20), 2.0),
            (seconds(25), 4.0),
            (seconds(50), 8.0),
        ];
        write_values(&primary, "cpu", points);
        settle(&setup, &primary);
        assert!(send(false) > 0, "{case}");
        settle(&setup, &replica);
        let sums = || aggregate(&replica, "cpu:1m", Function::Sum, MINUTE);
        let all = [Point::new(START, 4.0), Point::new(minute, 15.0)];
        let all = [format!("[] {:?}", &all[..])];
        assert_eq!(sums(), all, "{case}");

        // Now the points of the first half of this minute are older than a day.
        let now = seconds(30) + DAY;
        setup.clock.advance(now - setup.clock.now().wall);
        write_values(&replica, "now", (0..4).map(|index| (now - 3 + index, 0.0)));
        replica.note_primary_time(setup.clock.now().wall);
        settle(&setup, &replica);
        if !is_older {
            assert_eq!(count(&replica, "cpu"), 4, "they wait for the record");
            setup.disk.set_free(0);
            settle(&setup, &replica);
        }
        assert_eq!(count(&replica, "cpu"), 1, "{case}: only the last is left");
        let check = |when: &str| {
            assert_eq!(sums(), all, "{case}, {when}");
            let stored = replica.range(&key("cpu:1m:sum"), START, minute).unwrap();
            let stored: Vec<_> = stored.iter().map(|point| point.value).collect();
            assert_eq!(stored, [4.0, 15.0], "{case}, {when}");
        };
        check("after they expired");

        let longer = "30d".parse().unwrap();
        replica.set_retention(key_selector("cpu"), longer).unwrap();
        check("right after the limit became longer");
        settle(&setup, &replica);
        check("some time after the limit became longer");
    }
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
        last: LastRound::default(),
        is_settled: true,
    }];
    pair.primary.shared.log_rounds(&mut unsaid).unwrap();
    assert_eq!(unsaid[0].last.covered, 0);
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
    assert_eq!(waiting(&pair.primary), 0);
    write_values(&pair.primary, "busy", [(now + 1, 1.0)]);
    assert_eq!(changes_after(&pair.primary, before).len(), 2);
    pair.send();
    pair.check("after another rollup");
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
