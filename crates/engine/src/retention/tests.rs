use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nova_query::{Aggregation, Cancellation, Function, Limits, Operation, Query, TimeRange};
use nova_types::{Point, Retention, Selector, SeriesKey};
use proptest::{prelude::*, sample::select};
use tempfile::tempdir;

use super::{MAX_RETENTION_RULES, MAX_RULE_PATTERNS, Moment, RetentionRule, Rules, Settling};
use crate::{
    Durability, Engine, EngineError, EngineOptions, Hook,
    checkpoint::{
        Stage,
        tests::{damage_block, hook, is_long, limits, write_both},
    },
    descriptions::{Description, Descriptions},
    disk::tests::{FakeDisk, LIMITS},
    merge_policy::FAN_OUT,
    removal_policy::MAX_OVERDUE_MS,
};

fn rules_of(default: Retention, rules: Vec<RetentionRule>) -> Result<Rules, EngineError> {
    let directory = tempdir().unwrap();
    let descriptions = Descriptions::load(directory.path(), 10, 10_000).unwrap();
    Rules::new(default, rules, Arc::default(), Arc::new(descriptions))
}

fn no_rules() -> Rules {
    rules_of(Retention::FOREVER, Vec::new()).unwrap()
}

fn rule(selector: &str, retention: &str) -> RetentionRule {
    RetentionRule {
        selector: selector.parse().unwrap(),
        retention: retention.parse().unwrap(),
    }
}

#[test]
fn the_most_specific_rule_applies_and_then_the_longest() {
    let rules = [
        rule("cpu", "30d"),
        rule(r#"cpu{env="dev"}"#, "1d"),
        rule(r#"cpu{host="db"}"#, "2d"),
        rule(r#"cpu{env="dev",host=~"web.*"}"#, "1h"),
        rule("billing", "forever"),
    ];
    // The order in which they were added doesn't matter.
    for rules in [rules.to_vec(), rules.iter().rev().cloned().collect()] {
        let rules = rules_of("7d".parse().unwrap(), rules).unwrap();
        for (series, expected) in [
            ("disk", "7d"),
            ("cpu", "30d"),
            (r#"cpu{env="prod"}"#, "30d"),
            (r#"cpu{env="dev"}"#, "1d"),
            (r#"cpu{env="dev",host="db"}"#, "2d"),
            (r#"cpu{env="dev",host="web-1"}"#, "1h"),
            (r#"billing{env="dev"}"#, "forever"),
        ] {
            let retention = rules.of(&series.parse().unwrap());
            assert_eq!(retention, expected.parse().unwrap(), "{series}");
        }
        assert_eq!(rules.shortest, "1h".parse().unwrap());
        assert_eq!(rules.list().len(), 5);
    }
}

#[test]
fn nothing_expires_without_a_limit() {
    assert!(!no_rules().can_expire());
    let forever = rules_of(Retention::FOREVER, vec![rule("cpu", "forever")]).unwrap();
    assert!(!forever.can_expire());
    let some = rules_of(Retention::FOREVER, vec![rule("cpu", "1d")]).unwrap();
    assert!(some.can_expire());
    let others = rules_of("1d".parse().unwrap(), vec![rule("cpu", "forever")]).unwrap();
    assert!(others.can_expire());
}

#[test]
fn rules_are_limited_and_checked() {
    let many = |count: usize, selector: &dyn Fn(usize) -> String| {
        let rules = (0..count).map(|index| rule(&selector(index), "1d"));
        rules_of(Retention::FOREVER, rules.collect())
    };
    let plain = |index: usize| format!("m{index}");
    assert!(many(MAX_RETENTION_RULES, &plain).is_ok());
    let error = many(MAX_RETENTION_RULES + 1, &plain).unwrap_err();
    assert!(matches!(error, EngineError::RuleLimit));
    let pattern = |index: usize| format!(r#"m{index}{{a=~"b"}}"#);
    assert!(many(MAX_RULE_PATTERNS, &pattern).is_ok());
    let error = many(MAX_RULE_PATTERNS + 1, &pattern).unwrap_err();
    assert!(matches!(error, EngineError::RuleLimit));

    let mut unnamed = rule(r#"cpu{a="b"}"#, "1d");
    unnamed.selector.matchers[0].name.clear();
    let error = rules_of(Retention::FOREVER, vec![unnamed]).unwrap_err();
    assert_eq!(error.code(), "INVALID_RULE");
    let error = many(1, &|_| r#"cpu{a=~"("}"#.into()).unwrap_err();
    assert!(matches!(error, EngineError::Index(_)));
}

#[test]
fn a_clock_that_was_set_new_rules_or_a_new_term_start_the_wait_again() {
    let moment = |wall: i64, seconds| Moment {
        wall: wall * 1000,
        steady: Duration::from_secs(seconds),
    };
    let rules = Arc::new(no_rules());
    let mut settling = Settling::start(Arc::clone(&rules), moment(5000, 10));
    let mut check = |rules, terms, wall, seconds| {
        settling
            .check(rules, terms, moment(wall, seconds))
            .as_secs()
    };
    assert_eq!(check(&rules, 0, 5060, 70), 60);
    // Small corrections are normal.
    assert_eq!(check(&rules, 0, 5150, 130), 120);
    assert_eq!(check(&rules, 0, 5180, 190), 180);
    // Forward, and back again.
    assert_eq!(check(&rules, 0, 9000, 250), 0);
    assert_eq!(check(&rules, 0, 9060, 310), 60);
    assert_eq!(check(&rules, 0, 5300, 370), 0);
    assert_eq!(check(&rules, 0, 5400, 470), 100);
    // Equal rules are still new ones.
    let other = Arc::new(no_rules());
    assert_eq!(check(&other, 0, 5500, 570), 0);
    assert_eq!(check(&other, 0, 5600, 670), 100);
    // So is a new term, after a promotion.
    assert_eq!(check(&other, 1, 5700, 770), 0);
    assert_eq!(check(&other, 1, 5800, 870), 100);
}

// How an engine uses the rules.

pub const HOUR: i64 = 60 * 60 * 1000;
pub const DAY: i64 = 24 * HOUR;
/// A time for tests to start at.
pub const START: i64 = 1_000 * DAY;
const DELAY: Duration = Duration::from_secs(600);

/// A clock that only moves when a test says so.
#[derive(Clone)]
pub struct TestClock(Arc<Mutex<Moment>>);

impl TestClock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Moment {
            wall: START,
            steady: Duration::ZERO,
        })))
    }

    pub fn now(&self) -> Moment {
        *self.0.lock().unwrap()
    }

    /// Lets time pass.
    pub fn advance(&self, millis: i64) {
        let mut now = self.0.lock().unwrap();
        now.wall += millis;
        now.steady += Duration::from_millis(millis.unsigned_abs());
    }

    /// Sets the clock without any time passing.
    pub fn jump(&self, millis: i64) {
        self.0.lock().unwrap().wall += millis;
    }
}

pub struct Setup {
    pub clock: TestClock,
    pub disk: FakeDisk,
    pub retention: &'static str,
    pub delay: Duration,
    pub segment_points: usize,
    /// Replaces how long a merge that found no room waits, unless room returns before.
    pub room_period: Option<Duration>,
    /// Replaces how long the copy of an index that couldn't be written waits.
    pub copies_retry: Option<Duration>,
    /// Replaces how long notes of blocks that can't be read wait until they are read again.
    pub notes_period: Option<Duration>,
    /// See [`EngineOptions::give_up_hours`].
    pub give_up_hours: Option<u32>,
    pub durability: Durability,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            clock: TestClock::new(),
            disk: FakeDisk::default(),
            retention: "1d",
            delay: Duration::ZERO,
            segment_points: 4,
            room_period: None,
            copies_retry: None,
            notes_period: None,
            give_up_hours: EngineOptions::default().give_up_hours,
            durability: Durability::default(),
        }
    }
}

const REPLICATION: crate::ReplicationOptions = crate::ReplicationOptions {
    stream: [7; 16],
    term: (1, [1; 16]),
    start: 0,
    keep_log_bytes: 1 << 30,
};

impl Setup {
    pub fn open(&self, directory: &Path) -> Engine {
        self.open_with(directory, |_| Ok(()))
    }

    pub fn open_with(
        &self,
        directory: &Path,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Engine {
        self.open_with_options(directory, None, false, call)
    }

    /// Opens an engine that gives its changes positions in one stream.
    pub fn open_replicated(&self, directory: &Path) -> Engine {
        self.open_replicated_with(directory, |_| Ok(()))
    }

    /// Opens a replica with a copy that was made at a position.
    pub fn open_following_from(&self, directory: &Path, start: u64) -> Engine {
        self.open_replicated_at(directory, start, true, |_| Ok(()))
    }

    /// Opens with replication, and calls a function at every stage of the background thread.
    pub fn open_replicated_with(
        &self,
        directory: &Path,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Engine {
        self.open_replicated_at(directory, 0, false, call)
    }

    /// Opens an engine that follows a primary from the start.
    pub fn open_following(&self, directory: &Path) -> Engine {
        self.open_replicated_at(directory, 0, true, |_| Ok(()))
    }

    /// Opens an engine that follows a primary from the start, and calls a function at every stage.
    pub fn open_following_with(
        &self,
        directory: &Path,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Engine {
        self.open_replicated_at(directory, 0, true, call)
    }

    fn open_replicated_at(
        &self,
        directory: &Path,
        start: u64,
        is_following: bool,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Engine {
        let replication = crate::ReplicationOptions {
            start,
            ..REPLICATION
        };
        self.open_with_options(directory, Some(replication), is_following, call)
    }

    fn open_with_options(
        &self,
        directory: &Path,
        replication: Option<crate::ReplicationOptions>,
        is_following: bool,
        call: impl Fn(Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Engine {
        let options = EngineOptions {
            limits: limits(self.segment_points),
            retention: Some(self.retention.parse().unwrap()),
            expiry_delay: self.delay,
            disk: LIMITS,
            replication,
            is_following,
            give_up_hours: self.give_up_hours,
            durability: self.durability,
            ..EngineOptions::default()
        };
        let clock = self.clock.clone();
        let hook = Hook {
            clock: Some(Box::new(move || clock.now())),
            disk: Some(self.disk.look()),
            // This disk has as much space as a test says, also after kept logs were deleted to make room.
            room_from_thread: Some(Box::new(|_| 0)),
            room_period: self.room_period,
            copies_retry: self.copies_retry,
            notes_period: self.notes_period,
            ..hook(call)
        };
        Engine::open_with_hook(directory, options, hook).unwrap()
    }
}

pub fn key_selector(text: &str) -> Selector {
    text.parse().unwrap()
}

pub fn key(text: &str) -> SeriesKey {
    text.parse().unwrap()
}

/// Writes points in one batch. If they fill a segment, they get one of their own.
pub fn write(engine: &Engine, series: &str, timestamps: impl IntoIterator<Item = i64>) {
    let points = timestamps.into_iter();
    let records = points.map(|timestamp| (key(series), Point::new(timestamp, 1.0)));
    engine.write_batch(records.collect::<Vec<_>>()).unwrap();
}

pub fn read(engine: &Engine, series: &str) -> Vec<i64> {
    let points = engine.range(&key(series), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// Returns how many points of a series the segments on disk have before some time, also those that reads leave out
/// because they expired.
pub fn stored_before(engine: &Engine, series: &str, time: i64) -> u64 {
    let key = key(series);
    let files = engine.shared.lock_files();
    let segments = files.store.segments().iter();
    let found = segments.filter_map(|segment| segment.get(&key));
    let blocks = found.flat_map(|series| {
        let blocks = series.blocks(i64::MIN, time.saturating_sub(1));
        blocks.map(|block| block.stats()).collect::<Vec<_>>()
    });
    blocks
        .filter(|stats| stats.start < time)
        .map(|stats| u64::from(stats.count))
        .sum()
}

/// Waits until something has happened. The limit only stops a test that hangs: on a busy machine, the background thread
/// can need far more than 20 seconds for work that takes a second on an idle one.
pub fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waited for: {what}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until the background thread has looked at everything as it is now, and done what it wants to.
pub fn let_it_run(engine: &Engine) {
    let signals = &engine.shared.signals;
    let before = signals.sweeps();
    wait_until("the background thread", || {
        let rules = engine.shared.rules.get();
        let has_rollups = !rules.rollups().is_empty();
        if rules.can_expire() || has_rollups || !engine.shared.deletions().is_empty() {
            // The first one after this started in time, and has ended once there is another.
            signals.sweeps() >= before + 2
        } else {
            // While the disk is too full, the thread always has something planned.
            signals.is_idle() || (engine.shared.disk_shortage().is_some() && signals.is_waiting())
        }
    });
}

pub fn files(directory: &Path) -> usize {
    let entries = fs::read_dir(directory.join("segments")).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    paths
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .count()
}

#[test]
fn reads_leave_out_points_the_moment_they_expire() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        delay: Duration::MAX,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    // On disk, and in memory.
    write(&engine, "cpu", (0..4).map(|point| START - DAY + point));
    wait_until("a segment", || engine.disk_segment_count() == 1);
    write(&engine, "cpu", [START - DAY - 1, START - DAY + 4, START]);

    let count = |range: (i64, i64)| {
        let aggregation = Aggregation {
            function: Function::Count,
            bucket_width: None,
            group_by: None,
        };
        let range = TimeRange::new(range.0, range.1).unwrap();
        let operation = Operation::Aggregate(aggregation);
        let query = Query::new(key_selector("cpu"), range, operation).unwrap();
        let result = engine.query(&query, &Limits::default(), &Cancellation::default());
        let series = result.unwrap().series;
        series.first().map(|series| series.points[0].value)
    };
    for left in (0_u8..6).rev() {
        let oldest = [
            START,
            START - DAY + 4,
            START - DAY + 3,
            START - DAY + 2,
            START - DAY + 1,
            START - DAY,
        ];
        let mut expected = oldest[..=usize::from(left)].to_vec();
        expected.reverse();
        assert_eq!(read(&engine, "cpu"), expected);
        assert_eq!(count((i64::MIN, i64::MAX)), Some(f64::from(left + 1)));
        setup.clock.advance(if left == 1 { DAY - 4 } else { 1 });
    }
    assert!(read(&engine, "cpu").is_empty());
    assert_eq!(count((i64::MIN, i64::MAX)), None);
    // A range that ends before the points to keep start.
    assert!(
        engine
            .range(&key("cpu"), 0, START - DAY)
            .unwrap()
            .is_empty()
    );
    assert_eq!(count((0, START - DAY)), None);
    // Nothing was removed.
    assert_eq!(engine.point_count(), 7);
}

#[test]
fn expired_points_and_series_are_removed_from_disk() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    write(&engine, "old", (0..4).map(|point| START - DAY + point));
    write(
        &engine,
        "cpu",
        [
            START - DAY,
            START - DAY + 1,
            START + 2 * HOUR,
            START + 3 * HOUR,
        ],
    );
    wait_until("two segments", || engine.disk_segment_count() == 2);
    assert_eq!(engine.series_count(), 2);

    setup.clock.advance(HOUR);
    write(&engine, "cpu", [START + HOUR]);
    wait_until("the old series to go", || engine.series_count() == 1);
    wait_until("its file to go", || files(directory.path()) == 1);
    assert_eq!(engine.metrics().expired_series.get(), 1);
    assert_eq!(
        read(&engine, "cpu"),
        [START + HOUR, START + 2 * HOUR, START + 3 * HOUR]
    );

    // So little of the other segment has expired that it can wait, but not forever.
    let_it_run(&engine);
    assert_eq!(engine.point_count(), 5);
    let rule = |text: &str| engine.set_retention("cpu".parse().unwrap(), text.parse().unwrap());
    rule("30d").unwrap();
    assert_eq!(read(&engine, "cpu").len(), 5);
    rule("1d").unwrap();
    setup.clock.advance(DAY - 2 * HOUR);
    write(&engine, "cpu", [START + DAY - HOUR]);
    let_it_run(&engine);
    assert_eq!(engine.point_count(), 6);
    setup.clock.advance(2 * HOUR);
    write(&engine, "cpu", [START + DAY + HOUR]);
    wait_until("the segment to be rewritten", || engine.point_count() == 5);
    assert_eq!(engine.metrics().expired_points.get(), 4 + 2);

    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(engine.series_count(), 1);
    assert_eq!(read(&engine, "old"), []);
}

/// A segment can only be deleted without reading it if its last point has expired as well.
#[test]
fn the_last_point_of_a_segment_can_be_the_first_to_keep() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..4).map(|point| START - DAY - point));
    write(&engine, "cpu", [START]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    let_it_run(&engine);
    assert_eq!(read(&engine, "cpu"), [START - DAY, START]);
    write(&engine, "cpu", [START + 1]);
    setup.clock.advance(1);
    wait_until("the segment to go", || engine.disk_segment_count() == 0);
    assert_eq!(read(&engine, "cpu"), [START, START + 1]);
}

#[test]
fn removed_series_make_room_for_new_ones() {
    let directory = tempdir().unwrap();
    let clock = TestClock::new();
    let test_clock = clock.clone();
    let mut limits = limits(4);
    limits.series.series = 5;
    let options = EngineOptions {
        limits,
        retention: Some("1d".parse().unwrap()),
        expiry_delay: Duration::ZERO,
        ..EngineOptions::default()
    };
    let hook = Hook {
        clock: Some(Box::new(move || test_clock.now())),
        ..Hook::default()
    };
    let engine = Engine::open_with_hook(directory.path(), options, hook).unwrap();
    for round in 0..5 {
        let now = clock.now().wall;
        let name = |round: i32, host: i32| key(&format!(r#"cpu{{host="{round}-{host}"}}"#));
        let write_all = || {
            let records = (0..4).map(|host| (name(round, host), Point::new(now, 1.0)));
            engine.write_batch(records.collect::<Vec<_>>())
        };
        if round > 0 {
            assert_eq!(write_all().unwrap_err().code(), "SERIES_LIMIT");
            // Time only goes on with the newest point, which has to be in a known series.
            let points = (0..4).map(|point| Point::new(now + point, 1.0));
            let records = points.map(|point| (name(round - 1, 0), point));
            engine.write_batch(records.collect::<Vec<_>>()).unwrap();
            wait_until("room", || engine.series_count() == 1);
        }
        write_all().unwrap();
        clock.advance(2 * DAY);
    }
}

#[test]
fn nothing_is_removed_until_the_clock_and_the_rules_have_settled() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        delay: DELAY,
        ..Setup::default()
    };
    let delay = i64::try_from(DELAY.as_millis()).unwrap();
    let engine = setup.open(directory.path());
    let is_intact = || {
        let_it_run(&engine);
        files(directory.path()) == 1 && engine.point_count() == 5
    };
    write(&engine, "cpu", (0..4).map(|point| START - 2 * DAY + point));
    write(&engine, "cpu", [START]);
    wait_until("a segment", || engine.disk_segment_count() == 1);
    assert!(read(&engine, "cpu").len() == 1 && is_intact());

    // Changing a rule starts the wait again, and changing it back loses nothing.
    setup.clock.advance(delay - 1);
    let_it_run(&engine);
    engine
        .set_retention("cpu".parse().unwrap(), "30d".parse().unwrap())
        .unwrap();
    setup.clock.advance(delay - 1);
    assert_eq!(read(&engine, "cpu").len(), 5);
    assert!(is_intact());
    assert!(engine.remove_retention("cpu".parse().unwrap()).unwrap());
    let_it_run(&engine);
    setup.clock.advance(delay - 1);
    assert!(read(&engine, "cpu").len() == 1 && is_intact());

    // So does setting the clock, in both directions.
    setup.clock.jump(HOUR);
    assert!(is_intact());
    setup.clock.advance(delay - 1);
    assert!(is_intact());
    setup.clock.jump(-HOUR);
    assert!(is_intact());
    setup.clock.advance(delay - 1);
    assert!(is_intact());

    setup.clock.advance(1);
    wait_until("the segment to go", || engine.point_count() == 1);
    wait_until("its file to go", || files(directory.path()) == 0);
}

#[test]
fn a_clock_that_stays_wrong_removes_nothing_newer_than_the_retention_of_the_newest_point() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..4).map(|point| START - 3 * DAY + point));
    write(&engine, "cpu", (0..4).map(|point| START - DAY + point));
    setup.clock.jump(1_000 * DAY);
    setup.clock.advance(HOUR);
    wait_until("the expired segment to go", || engine.point_count() == 4);
    let_it_run(&engine);
    assert!(read(&engine, "cpu").is_empty());
    assert_eq!(engine.point_count(), 4);
    setup.clock.jump(-1_000 * DAY - HOUR);
    assert_eq!(read(&engine, "cpu").len(), 4);
}

#[test]
fn a_replaced_value_never_comes_back() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let value = |value: f64, timestamps: [i64; 4]| {
        let records = timestamps.map(|timestamp| (key("cpu"), Point::new(timestamp, value)));
        engine.write_batch(records).unwrap();
    };
    // Most of the first segment stays, while all of the second one expires.
    value(1.0, [START - 30 * HOUR, START, START + 1, START + 2]);
    value(
        2.0,
        [
            START - 30 * HOUR,
            START - 29 * HOUR,
            START - 28 * HOUR,
            START - 27 * HOUR,
        ],
    );
    wait_until("two segments", || engine.disk_segment_count() == 2);
    let rule = |text: &str| engine.set_retention("cpu".parse().unwrap(), text.parse().unwrap());
    rule("1d").unwrap();
    let_it_run(&engine);
    rule("forever").unwrap();
    let points = engine.range(&key("cpu"), i64::MIN, START - 1).unwrap();
    assert!(
        points
            .iter()
            .all(|point| point.value.to_bits() == 2.0_f64.to_bits()),
        "{points:?}"
    );

    // Once it is worth it, both are cleaned.
    rule("1d").unwrap();
    setup.clock.advance(DAY - HOUR);
    value(3.0, [START + DAY - HOUR; 4]);
    wait_until("both to be cleaned", || {
        engine.metrics().expired_points.get() >= 5
    });
    rule("forever").unwrap();
    let points = engine.range(&key("cpu"), i64::MIN, START - 1).unwrap();
    assert!(points.is_empty(), "{points:?}");
}

/// A merge may only leave out an expired point once no older segment has a value that it replaced.
#[test]
fn merging_newer_segments_does_not_bring_back_a_replaced_value() {
    const POINTS: i32 = 1_000;
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 1_000,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let old = START - 30 * HOUR;
    let fill = |first: Point, value: fn(i32) -> f64| {
        let rest = (1..POINTS).map(|point| Point::new(START - i64::from(point), value(point)));
        let records = std::iter::once(first).chain(rest);
        let records: Vec<_> = records.map(|point| (key("cpu"), point)).collect();
        for records in records.chunks(500) {
            engine.write_batch(records.to_vec()).unwrap();
        }
    };
    // Too large to be merged with the others, and with too little expired to be worth cleaning.
    fill(Point::new(old, 1.0), |point| f64::from(point).sqrt());
    wait_until("a segment", || engine.disk_segment_count() == 1);
    fill(Point::new(old, 2.0), |_| 0.0);
    for _ in 1..FAN_OUT {
        fill(Point::new(START, 0.0), |_| 0.0);
    }
    wait_until("the merge", || {
        engine.metrics().merge_seconds.count() == 1 && engine.disk_segment_count() == 2
    });

    let forever = Retention::FOREVER;
    engine
        .set_retention("cpu".parse().unwrap(), forever)
        .unwrap();
    let points = engine.range(&key("cpu"), old, old).unwrap();
    assert_eq!(points, [Point::new(old, 2.0)]);
}

#[test]
fn points_that_stay_in_memory_for_long_are_moved_to_disk() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 1_000,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    write(&engine, "old", [START]);
    let_it_run(&engine);
    for _ in 0..6 {
        setup.clock.advance(DAY / 2);
        write(&engine, "cpu", [setup.clock.now().wall]);
        let_it_run(&engine);
    }
    wait_until("the old series to go", || engine.series_count() == 1);
    assert!(read(&engine, "old").is_empty());
}

/// A segment with fewer expired points than others that stay isn't worth writing again for them. They go once they are
/// overdue by a day, also if nothing else changes in the segment.
#[test]
fn expired_points_among_many_that_stay_go_once_a_day_overdue() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "3h",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let kept: Selector = "kept".parse().unwrap();
    engine.set_retention(kept, Retention::FOREVER).unwrap();
    let points = [
        ("old", START),
        ("kept", START),
        ("kept", START + 1),
        ("kept", START + 2),
    ];
    let points = points.map(|(series, time)| (key(series), Point::new(time, 1.0)));
    engine.write_batch(points.to_vec()).unwrap();
    wait_until("the segment", || {
        stored_before(&engine, "kept", i64::MAX) == 3
    });
    assert_eq!(stored_before(&engine, "old", i64::MAX), 1);

    setup.clock.advance(4 * HOUR);
    write(&engine, "newer", [setup.clock.now().wall]);
    let_it_run(&engine);
    let_it_run(&engine);
    assert!(read(&engine, "old").is_empty());
    assert_eq!(stored_before(&engine, "old", i64::MAX), 1, "not worthwhile");

    setup.clock.advance(MAX_OVERDUE_MS);
    write(&engine, "newer", [setup.clock.now().wall]);
    wait_until("the overdue point to go", || {
        stored_before(&engine, "old", i64::MAX) == 0
    });
    assert_eq!(read(&engine, "kept"), [START, START + 1, START + 2]);
}

#[test]
fn without_limits_nothing_is_sealed_early() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    write(&engine, "cpu", [0]);
    let_it_run(&engine);
    setup.clock.advance(1_000 * DAY);
    let_it_run(&engine);
    assert_eq!(engine.disk_segment_count(), 0);
    assert_eq!(read(&engine, "cpu"), [0]);
}

#[test]
fn rules_survive_a_restart() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open(directory.path());
    let set = |text: &str, retention: &str| {
        engine.set_retention(text.parse().unwrap(), retention.parse().unwrap())
    };
    set("mem", "forever").unwrap();
    set(r#"cpu{b="1",a="2"}"#, "7d").unwrap();
    // The same rule, written differently.
    set(r#"cpu{a="2", b="1"}"#, "9d").unwrap();
    set("disk", "1h").unwrap();
    assert!(engine.remove_retention("disk".parse().unwrap()).unwrap());
    assert!(!engine.remove_retention("disk".parse().unwrap()).unwrap());
    let error = set(r#"cpu{a=~"("}"#, "1d").unwrap_err();
    assert_eq!(error.code(), "INVALID_REGEX");
    let expected = [rule(r#"cpu{a="2",b="1"}"#, "9d"), rule("mem", "forever")];
    assert_eq!(engine.retention_rules(), expected);
    assert_eq!(engine.default_retention(), "1d".parse().unwrap());

    // If a rule can't be stored, it isn't used either.
    let blocker = directory.path().join("RULES.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(set("disk", "1h").is_err());
    assert_eq!(engine.retention_rules(), expected);
    fs::remove_dir(&blocker).unwrap();

    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(engine.retention_rules(), expected);
    drop(engine);

    // Opening without the rules could delete what they protect.
    let path = directory.path().join("RULES");
    let mut bytes = fs::read(&path).unwrap();
    bytes[20] ^= 1;
    write_both(&path, &bytes);
    let error = Engine::open(directory.path()).err().unwrap();
    assert_eq!(error.code(), "CORRUPT");
}

#[test]
fn damage_only_delays_the_removal_of_its_own_segment() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "3d",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let old = START - 2 * DAY;
    for series in ["a", "b"] {
        write(&engine, series, [old, old + 1, old + 2, START]);
    }
    wait_until("two segments", || engine.disk_segment_count() == 2);
    let damaged = engine.shared.read_memory().disk()[0].path().to_owned();
    damage_block(&damaged, 0);

    // Both are overdue and have a point to keep, but only one can be written again.
    for series in ["a", "b"] {
        let hour = "1h".parse().unwrap();
        engine.set_retention(series.parse().unwrap(), hour).unwrap();
    }
    wait_until("the damage to be found", || {
        engine.status().merge_failure.is_some()
    });
    wait_until("the other one to be cleaned", || engine.point_count() == 5);
    assert!(damaged.exists());
    assert_eq!(read(&engine, "b"), [START]);

    // Once nothing in it is needed, the damage doesn't matter.
    setup.clock.advance(2 * HOUR);
    write(&engine, "c", [START + 2 * HOUR]);
    wait_until("both to go", || engine.series_count() == 1);
    // The file goes right after the series, once nothing uses it anymore.
    wait_until("the file to go", || !damaged.exists());
}

/// A crash at any step loses nothing that should be kept, and what had expired stays hidden.
#[test]
fn a_crash_at_any_step_is_harmless() {
    let directory = tempdir().unwrap();
    let copies = tempdir().unwrap();
    let setup = Setup::default();
    let (from, to) = (directory.path().to_owned(), copies.path().to_owned());
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let seen = Arc::new(Mutex::new(HashSet::new()));
    let reached = Arc::clone(&seen);
    let engine = setup.open_with(directory.path(), move |stage| {
        reached.lock().unwrap().insert(stage);
        let copy = to.join(counter.fetch_add(1, Ordering::Relaxed).to_string());
        copy_directory(&from, &copy);
        Ok(())
    });
    write(&engine, "old", (0..4).map(|point| START - DAY + point));
    write(
        &engine,
        "cpu",
        [
            START - 2 * DAY,
            START - 2 * DAY + 1,
            START - 2 * DAY + 2,
            START,
        ],
    );
    wait_until("two segments", || engine.disk_segment_count() == 2);
    setup.clock.advance(HOUR);
    write(&engine, "cpu", [START + HOUR]);
    wait_until("the removal", || engine.point_count() == 2);
    wait_until("the last stage", || files(directory.path()) == 1);
    drop(engine);
    let seen = seen.lock().unwrap();
    for stage in [
        Stage::Merging,
        Stage::MergeWritten,
        Stage::MergePublished,
        Stage::MergeCommitted,
        Stage::MergedFilesRemoved,
    ] {
        assert!(seen.contains(&stage), "{stage:?}");
    }

    for copy in 0..count.load(Ordering::Relaxed) {
        let copy = copies.path().join(copy.to_string());
        let engine = setup.open(&copy);
        assert!(read(&engine, "old").is_empty());
        let points = read(&engine, "cpu");
        let written = [START, START + HOUR];
        assert!(written.starts_with(&points), "{points:?}");
        // Cleaning goes on where it stopped.
        write(&engine, "cpu", written);
        wait_until("the removal", || {
            engine.point_count() <= 3 && engine.series_count() == 1
        });
        assert_eq!(read(&engine, "cpu"), written);
    }
}

fn copy_directory(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            match fs::copy(entry.path(), target) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => panic!("{error}"),
                _ => {}
            }
        }
    }
}

/// The last points of a series are removed while another one is on its way to the log.
#[test]
fn a_series_stays_while_a_write_to_it_is_stored() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let clock = setup.clock.clone();
    let is_armed = Arc::new(AtomicBool::new(false));
    let is_removed = Arc::new(AtomicBool::new(false));
    let (armed, removed) = (Arc::clone(&is_armed), Arc::clone(&is_removed));
    let engine = setup.open_with(directory.path(), move |stage| {
        match stage {
            Stage::Append if armed.swap(false, Ordering::SeqCst) => {
                clock.advance(2 * DAY);
                wait_until("the removal", || removed.load(Ordering::SeqCst));
            }
            Stage::MergedFilesRemoved => removed.store(true, Ordering::SeqCst),
            _ => {}
        }
        Ok(())
    });
    let new = START + 2 * DAY;
    write(&engine, "cpu", (0..4).map(|point| START - point));
    write(&engine, "mem", [new]);
    wait_until("a segment", || engine.disk_segment_count() == 1);

    is_armed.store(true, Ordering::SeqCst);
    write(&engine, "cpu", [new]);
    assert!(is_removed.load(Ordering::SeqCst));
    assert_eq!(read(&engine, "cpu"), [new]);
    assert_eq!(engine.series_count(), 2);
}

/// A query holds the memory while a write to a series that exists is stored. The write finds its series anyway,
/// and only waits for the query to make its point visible.
#[test]
fn queries_go_on_while_a_write_finds_its_series() {
    let directory = tempdir().unwrap();
    let is_appending = Arc::new(AtomicBool::new(false));
    let appending = Arc::clone(&is_appending);
    let engine = Setup::default().open_with(directory.path(), move |stage| {
        if stage == Stage::Append {
            appending.store(true, Ordering::SeqCst);
        }
        Ok(())
    });
    write(&engine, "cpu", [START]);
    is_appending.store(false, Ordering::SeqCst);

    let query = engine.shared.read_memory();
    thread::scope(|scope| {
        let writer = scope.spawn(|| write(&engine, "cpu", [START + 1]));
        wait_until("the write to reach the log", || {
            is_appending.load(Ordering::SeqCst)
        });
        drop(query);
        writer.join().unwrap();
    });
    assert_eq!(read(&engine, "cpu"), [START, START + 1]);
}

/// The last points of a series are removed while a write to it is on its way to the log, and that fails.
#[test]
fn a_failed_write_leaves_no_series_without_points() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let clock = setup.clock.clone();
    let is_armed = Arc::new(AtomicBool::new(false));
    let is_removed = Arc::new(AtomicBool::new(false));
    let (armed, removed) = (Arc::clone(&is_armed), Arc::clone(&is_removed));
    let engine = setup.open_with(directory.path(), move |stage| match stage {
        Stage::Append if armed.swap(false, Ordering::SeqCst) => {
            clock.advance(2 * DAY);
            wait_until("the removal", || removed.load(Ordering::SeqCst));
            Err(io::Error::other("disk full"))
        }
        Stage::MergedFilesRemoved => {
            removed.store(true, Ordering::SeqCst);
            Ok(())
        }
        _ => Ok(()),
    });
    write(&engine, "cpu", (0..4).map(|point| START - point));
    write(&engine, "mem", [START + 2 * DAY]);
    wait_until("a segment", || engine.disk_segment_count() == 1);

    is_armed.store(true, Ordering::SeqCst);
    let point = Point::new(START + 2 * DAY, 1.0);
    engine.write(key("cpu"), &point).unwrap_err();
    assert_eq!(engine.series_count(), 1);
    // One that still has points stays.
    engine.write(key("mem"), &point).unwrap();
    assert_eq!(engine.series_count(), 1);
}

/// An older segment can end at exactly the time at which a newer one begins. With a limit of their own, the
/// points there can expire while others in the older segment, even from before, stay.
#[test]
fn a_replaced_value_at_the_edge_of_a_segment_never_comes_back() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let edge = START - 30 * HOUR;
    let point = |series: &str, timestamp, value| (key(series), Point::new(timestamp, value));
    let older = (1..4).map(|back| point("mem", edge - back, 1.0));
    engine
        .write_batch(older.chain([point("cpu", edge, 1.0)]))
        .unwrap();
    engine
        .write_batch((0..4).map(|next| point("cpu", edge + next, 2.0)))
        .unwrap();
    wait_until("two segments", || engine.disk_segment_count() == 2);
    // Only points that are older than the newest one by more than the limit are removed.
    write(&engine, "mem", [START]);
    let cpu: Selector = "cpu".parse().unwrap();
    engine
        .set_retention(cpu.clone(), "1d".parse().unwrap())
        .unwrap();
    let_it_run(&engine);
    engine.remove_retention(cpu).unwrap();
    let points = engine.range(&key("cpu"), i64::MIN, i64::MAX).unwrap();
    assert!(
        points
            .iter()
            .all(|point| point.value.to_bits() == 2.0_f64.to_bits()),
        "{points:?}"
    );
}

/// If one segment can't be cleaned, it is the turn of the next one, not only after the first works again.
#[test]
fn a_failure_does_not_keep_other_segments_from_being_cleaned() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let attempts = AtomicUsize::new(0);
    let engine = setup.open_with(directory.path(), move |stage| {
        // Only the second attempt succeeds.
        if stage == Stage::Merging && attempts.fetch_add(1, Ordering::SeqCst) != 1 {
            return Err(io::Error::other("injected failure"));
        }
        Ok(())
    });
    let old = START - 3 * DAY;
    write(&engine, "a", [old, old + 1, START, START + 1]);
    write(&engine, "b", [old, old + 1, old + 2, START]);
    // The second segment waits for a sweep after the failure, which takes longer on a busy machine.
    wait_until("both segments to be cleaned", || {
        engine.metrics().expired_points.get() >= 3
    });
    let_it_run(&engine);
    assert_eq!(engine.metrics().expired_points.get(), 3);
    assert!(engine.status().merge_failure.is_some());
}

/// The manifest can't be written, so it isn't certain which segments it lists. The result is kept for the
/// next attempt, but must not be used if the limit was raised in the meantime.
#[test]
fn a_removal_that_could_not_be_recorded_is_finished_or_given_up_later() {
    for is_raised in [false, true] {
        let directory = tempdir().unwrap();
        let setup = Setup::default();
        let blocker = directory.path().join("segments/MANIFEST.tmp");
        let (path, is_armed) = (blocker.clone(), AtomicBool::new(true));
        let engine = setup.open_with(directory.path(), move |stage| {
            if stage == Stage::MergePublished && is_armed.swap(false, Ordering::SeqCst) {
                fs::create_dir(&path)?;
            }
            Ok(())
        });
        let old = START - 3 * DAY;
        write(&engine, "cpu", [old, old + 1, START, START + 1]);
        wait_until("the failure", || engine.status().merge_failure.is_some());
        assert_eq!(read(&engine, "cpu"), [START, START + 1]);
        if is_raised {
            let limit = "30d".parse().unwrap();
            engine.set_retention(key_selector("cpu"), limit).unwrap();
        }
        fs::remove_dir(&blocker).unwrap();
        wait_until("it to work again", || {
            engine.status().merge_failure.is_none()
        });
        let_it_run(&engine);
        assert_eq!(files(directory.path()), 1);
        let (removed, left) = if is_raised { (0, 4) } else { (2, 2) };
        assert_eq!(engine.metrics().expired_points.get(), removed);
        assert_eq!(read(&engine, "cpu").len(), left);
        drop(engine);
        assert_eq!(read(&setup.open(directory.path()), "cpu").len(), left);
    }
}

/// The manifest without the expired points is in place, but isn't certain to stay. Before the next attempt,
/// the limit is raised, and the process ends.
#[cfg(unix)]
#[test]
fn points_are_back_on_disk_at_once_if_their_removal_is_uncertain() {
    use std::os::unix::fs::PermissionsExt;
    let allow = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let old = START - 3 * DAY;
    for (points, stage) in [
        // The segment is written again.
        ([old, old + 1, START, START + 1], Stage::MergePublished),
        // It is deleted.
        ([old, old + 1, old + 2, old + 3], Stage::ManifestCommitted),
    ] {
        let directory = tempdir().unwrap();
        let setup = Setup::default();
        let segments = directory.path().join("segments");
        let path = segments.clone();
        let engine = setup.open_with(directory.path(), move |reached| {
            if reached == stage {
                // Files can be renamed, but the directory can't be synchronized.
                allow(&path, 0o300);
            }
            Ok(())
        });
        write(&engine, "cpu", points);
        wait_until("a segment", || engine.disk_segment_count() == 1);
        write(&engine, "now", [START]);
        // The next attempt is more than a second later.
        wait_until("failures", || engine.metrics().merge_failures.get() >= 8);
        let limit = "30d".parse().unwrap();
        engine.set_retention(key_selector("cpu"), limit).unwrap();
        allow(&segments, 0o700);
        let copy = tempdir().unwrap();
        copy_directory(directory.path(), copy.path());
        assert_eq!(read(&engine, "cpu"), points);
        assert_eq!(read(&setup.open(copy.path()), "cpu"), points);
    }
}

/// The limit of a series comes before every rule, and creating series doesn't delay the removal of others.
#[test]
fn a_series_can_be_created_with_a_limit_of_its_own() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        retention: "forever",
        delay: Duration::from_secs(60),
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let create = |series: &str, retention: &str| {
        let description = Description {
            retention: Some(retention.parse().unwrap()),
            labels: Vec::new(),
        };
        engine.create_series(key(series), description).unwrap();
    };
    create("short", "1d");
    create("long", "forever");
    let rule = "12h".parse().unwrap();
    engine.set_retention(key_selector("long"), rule).unwrap();
    write(&engine, "short", (1..7).map(|back| START - DAY - back));
    write(&engine, "short", [START - HOUR, START]);
    write(&engine, "long", [START - 2 * DAY]);
    write(&engine, "other", [START - 2 * DAY]);
    let check = |engine: &Engine| {
        assert_eq!(read(engine, "short"), [START - HOUR, START]);
        assert_eq!(read(engine, "long").len(), 1);
        assert_eq!(read(engine, "other").len(), 1);
    };
    check(&engine);
    let_it_run(&engine);
    assert_eq!(engine.metrics().expired_points.get(), 0);
    setup.clock.advance(59_000);
    create("another", "2d");
    setup.clock.advance(1000);
    wait_until("the points to be deleted", || {
        engine.metrics().expired_points.get() == 6
    });
    check(&engine);
    drop(engine);
    check(&setup.open(directory.path()));
}

/// Another client writes to a series while it is created with a limit of its own, and a removal starts that
/// doesn't know this limit yet.
#[test]
fn a_limit_applies_to_points_that_were_written_while_it_was_stored() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let step = Arc::new(AtomicUsize::new(0));
    let at = Arc::clone(&step);
    let engine = setup.open_with(directory.path(), move |stage| {
        let next = match (stage, at.load(Ordering::SeqCst)) {
            (Stage::Describe, 0) => 1,
            (Stage::Merging, 1) => 2,
            _ => return Ok(()),
        };
        at.store(next, Ordering::SeqCst);
        wait_until("permission", || at.load(Ordering::SeqCst) >= next + 2);
        Ok(())
    });
    let reached = |expected| {
        wait_until("a step", || step.load(Ordering::SeqCst) == expected);
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let description = Description {
                retention: Some(Retention::FOREVER),
                labels: Vec::new(),
            };
            engine.create_series(key("cpu"), description).unwrap();
        });
        reached(1);
        let old = START - 3 * DAY;
        write(&engine, "cpu", [old, old + 1, START, START + 1]);
        reached(2);
        step.store(3, Ordering::SeqCst);
    });
    assert_eq!(read(&engine, "cpu").len(), 4);
    step.store(4, Ordering::SeqCst);
    let_it_run(&engine);
    assert_eq!(read(&engine, "cpu").len(), 4);
}

/// Points wait in memory because the disk is full, and a segment on it has expired as a whole.
#[test]
fn whole_segments_are_deleted_while_points_cannot_be_moved_to_disk() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let is_full = Arc::new(AtomicBool::new(false));
    let full = Arc::clone(&is_full);
    let engine = setup.open_with(directory.path(), move |stage| match stage {
        Stage::SegmentWritten | Stage::Merging if full.load(Ordering::SeqCst) => {
            Err(io::Error::other("disk full"))
        }
        _ => Ok(()),
    });
    write(&engine, "whole", (0..4).map(|point| START + point));
    write(
        &engine,
        "partly",
        [START, START + 1, START + 3 * DAY, START + 3 * DAY + 1],
    );
    wait_until("segments", || engine.disk_segment_count() == 2);
    is_full.store(true, Ordering::SeqCst);
    write(&engine, "new", (0..4).map(|point| START + 3 * DAY + point));
    wait_until("the failure", || {
        engine.status().checkpoint_failure.is_some()
    });
    setup.clock.advance(3 * DAY);
    wait_until("the deletion", || engine.disk_segment_count() == 1);
    assert_eq!(engine.status().sealed_segments, 1);
    // Writing a segment again needs room that isn't there, and moving points has to be tried first.
    assert_eq!(engine.metrics().merge_failures.get(), 0);
    is_full.store(false, Ordering::SeqCst);
    wait_until("the rest", || engine.metrics().expired_points.get() == 6);
    assert_eq!(engine.status().checkpoint_failure, None);
    assert!(!engine.has_series(&key("whole")));
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!(read(&engine, "partly").len(), 2);
    assert_eq!(read(&engine, "new").len(), 4);
}

/// The removal of expired points stops because points can't be moved to disk. That has to be tried again before
/// anything is merged, since writes are refused until then if memory is full.
#[test]
fn a_failed_checkpoint_is_repeated_before_merging() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let step = Arc::new(AtomicUsize::new(0));
    let next = Arc::new(Mutex::new(None));
    let (at, seen) = (Arc::clone(&step), Arc::clone(&next));
    let engine = setup.open_with(directory.path(), move |stage| {
        match (at.load(Ordering::SeqCst), stage) {
            // The first segment that is written again waits for points in memory.
            (1, Stage::Merging) => {
                at.store(2, Ordering::SeqCst);
                wait_until("points", || at.load(Ordering::SeqCst) == 3);
            }
            (3, Stage::SegmentWritten) => at.store(4, Ordering::SeqCst),
            (4, Stage::SegmentWritten) => {
                at.store(5, Ordering::SeqCst);
                return Err(io::Error::other("disk full"));
            }
            (5, stage) if !matches!(stage, Stage::SpaceNeeded | Stage::SegmentBegins) => {
                seen.lock().unwrap().get_or_insert(stage);
            }
            _ => {}
        }
        Ok(())
    });
    // Most points in each segment expire before the last one.
    let write_segment = || {
        for (series, hours) in [("a", -23), ("b", -23), ("c", -23), ("d", 2)] {
            write(&engine, series, [START + hours * HOUR]);
        }
    };
    for _ in 0..FAN_OUT - 1 {
        write_segment();
    }
    wait_until("segments", || engine.disk_segment_count() == FAN_OUT - 1);
    step.store(1, Ordering::SeqCst);
    setup.clock.advance(2 * HOUR);
    wait_until("a removal", || step.load(Ordering::SeqCst) == 2);
    // The first one is moved to disk, where there are then enough for a merge. The second one fails.
    write_segment();
    write_segment();
    step.store(3, Ordering::SeqCst);
    wait_until("the next attempt", || next.lock().unwrap().is_some());
    assert_eq!(*next.lock().unwrap(), Some(Stage::SegmentWritten));
}

/// A limit is raised, or the clock corrected, while the removal that relied on it is running.
#[test]
fn points_stay_if_the_limit_or_the_clock_changes_during_their_removal() {
    for is_clock in [false, true] {
        let directory = tempdir().unwrap();
        let setup = Setup::default();
        let shared = Arc::new(Mutex::new(None::<Arc<Engine>>));
        let (during, clock) = (Arc::clone(&shared), setup.clock.clone());
        let is_armed = Arc::new(AtomicBool::new(true));
        let armed = Arc::clone(&is_armed);
        let engine = setup.open_with(directory.path(), move |stage| {
            if stage == Stage::Merging && armed.swap(false, Ordering::SeqCst) {
                let engine = during.lock().unwrap().take().unwrap();
                if is_clock {
                    clock.jump(-2 * DAY);
                } else {
                    let limit = "30d".parse().unwrap();
                    engine.set_retention(key_selector("cpu"), limit).unwrap();
                }
            }
            Ok(())
        });
        let engine = Arc::new(engine);
        *shared.lock().unwrap() = Some(Arc::clone(&engine));
        let old = START - DAY / 2;
        // Two segments, which would be cleaned one after the other.
        for start in [old, old + 10] {
            write(
                &engine,
                "cpu",
                [start, start + 1, start + 2, START + DAY + start],
            );
        }
        wait_until("two segments", || engine.disk_segment_count() == 2);
        assert_eq!(read(&engine, "cpu").len(), 8);

        setup.clock.advance(2 * DAY - HOUR);
        wait_until("the removal", || !is_armed.load(Ordering::SeqCst));
        let_it_run(&engine);
        assert_eq!(read(&engine, "cpu").len(), 8);
        assert_eq!(engine.metrics().expired_points.get(), 0);
        // What was written for nothing is gone.
        assert_eq!(files(directory.path()), 2);
    }
}

/// After a restart, points can be on disk in segments that the manifest doesn't list yet.
#[test]
fn a_series_stays_if_it_has_points_in_uncommitted_segments() {
    let directory = tempdir().unwrap();
    let mut setup = Setup {
        retention: "forever",
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..4).map(|point| START - 3 * DAY + point));
    let is_idle = |engine: &Engine| engine.shared.signals.is_idle();
    wait_until("a segment", || {
        engine.disk_segment_count() == 1 && is_idle(&engine)
    });
    drop(engine);
    setup.segment_points = 1000;
    let engine = setup.open(directory.path());
    write(&engine, "cpu", (0..8).map(|point| START + point));
    write(&engine, "mem", [START]);
    drop(engine);

    // Now the log has to be split, but a new one can't be started.
    setup.segment_points = 4;
    setup.retention = "1d";
    let engine = setup.open_with(directory.path(), |stage| match stage {
        Stage::LogCreated => Err(io::Error::other("disk full")),
        _ => Ok(()),
    });
    wait_until("the removal", || engine.metrics().expired_points.get() == 4);
    let_it_run(&engine);
    assert_eq!((read(&engine, "cpu").len(), engine.series_count()), (8, 2));
    drop(engine);
    let engine = setup.open(directory.path());
    assert_eq!((read(&engine, "cpu").len(), engine.series_count()), (8, 2));
}

#[test]
fn a_full_disk_does_not_keep_whole_segments_from_being_deleted() {
    let directory = tempdir().unwrap();
    let setup = Setup::default();
    let engine = setup.open_with(directory.path(), |stage| match stage {
        Stage::Merging => Err(io::Error::other("disk full")),
        _ => Ok(()),
    });
    let old = START - 3 * DAY;
    write(&engine, "a", [old, START, START + 1, START + 2]);
    for series in ["b", "c"] {
        write(&engine, series, (0..4).map(|point| old + point));
    }
    wait_until("the others to go", || engine.series_count() == 1);
    assert_eq!(engine.disk_segment_count(), 1);
    wait_until("the failure", || engine.status().merge_failure.is_some());
    let_it_run(&engine);
    assert!(engine.status().merge_failure.is_some());
}

/// The limits of many series are found before a query locks the memory, and those of new ones later.
#[test]
fn queries_use_rules_with_conditions() {
    let directory = tempdir().unwrap();
    let engine = Setup::default().open(directory.path());
    let set = |selector: &str, limit: &str| {
        let limit = limit.parse().unwrap();
        engine
            .set_retention(selector.parse().unwrap(), limit)
            .unwrap();
    };
    set(r#"cpu{env=~"te.*"}"#, "1h");
    set(r#"cpu{env="dev"}"#, "30d");
    let times = [START - 2 * DAY, START - 2 * HOUR, START];
    for env in ["test", "dev", "prod"] {
        write(&engine, &format!(r#"cpu{{env="{env}"}}"#), times);
    }
    let count = |selector: &str, max_series| {
        let range = TimeRange::new(i64::MIN, i64::MAX).unwrap();
        let query = Query::new(key_selector(selector), range, Operation::Points).unwrap();
        let limits = Limits {
            max_series,
            ..Limits::default()
        };
        let result = engine.query(&query, &limits, &Cancellation::default());
        result.map(|result| {
            result
                .series
                .iter()
                .map(|series| series.points.len())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(count("cpu", 3).unwrap(), [3, 2, 1]);
    assert_eq!(count(r#"cpu{env!~"d.*"}"#, 3).unwrap(), [2, 1]);
    assert!(count("cpu", 2).is_err());
}

/// Series come and go while others write to them.
#[test]
fn writes_race_with_the_removal_of_their_series() {
    let directory = tempdir().unwrap();
    let setup = Setup {
        segment_points: 8,
        ..Setup::default()
    };
    let engine = setup.open(directory.path());
    let names = ["a", "b", "c", "d"];
    thread::scope(|scope| {
        for name in names {
            let (engine, clock) = (&engine, &setup.clock);
            scope.spawn(move || {
                for _ in 0..300 {
                    let now = clock.now().wall;
                    write(engine, name, [now]);
                    let points = read(engine, name);
                    // Others let time pass, but never as much as a day before this is read.
                    assert!(
                        points.contains(&now) || clock.now().wall >= now + DAY,
                        "{name}"
                    );
                    clock.advance(DAY / 3);
                }
            });
        }
    });
    let now = setup.clock.now().wall;
    for name in names {
        write(&engine, name, [now]);
        assert_eq!(read(&engine, name).last(), Some(&now));
    }
    // More than 1,200 points were written, and at most the last few of each series are still needed.
    // Writes don't wait for a new log to be durable, so on a slow disk the points of many logs can wait to move to
    // disk once the writes are done.
    let started = Instant::now();
    while engine.shared.read_memory().oldest_sealed().is_some() {
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "the points never moved to disk"
        );
        thread::sleep(Duration::from_millis(1));
    }
    wait_until("the removal to catch up", || engine.point_count() < 50);
    for name in names {
        assert_eq!(read(&engine, name).last(), Some(&now));
    }
}

#[derive(Clone, Debug)]
enum Step {
    Write(Vec<(usize, i64)>),
    Advance(i64),
    Set(usize, &'static str),
    Remove(usize),
    Restart,
    /// The disk has this many free bytes from now on.
    Disk(u64),
}

const SERIES: [&str; 3] = ["cpu", r#"cpu{host="a"}"#, "mem"];
const RULES: [&str; 3] = ["cpu", r#"cpu{host=~"a|b"}"#, "mem"];

fn step() -> impl Strategy<Value = Step> {
    let hours = (0..SERIES.len(), 0_i64..60);
    prop_oneof![
        8 => prop::collection::vec(hours, 1..8).prop_map(Step::Write),
        3 => (1_i64..20).prop_map(Step::Advance),
        3 => (0..RULES.len(), select(vec!["6h", "1d", "2d", "forever"]))
            .prop_map(|(rule, retention)| Step::Set(rule, retention)),
        1 => (0..RULES.len()).prop_map(Step::Remove),
        1 => Just(Step::Restart),
        2 => select(vec![0, 5_000, 9_000, 15_000, 500_000]).prop_map(Step::Disk),
    ]
}

proptest! {
    // A quarter of them, unless it is a long run.
    #![proptest_config(ProptestConfig::with_cases(if is_long() { 64 } else { 16 }))]

    /// Whatever happens, and even if every few steps of the background thread fail:
    ///
    /// - No expired point is visible.
    /// - Every point that never expired is.
    /// - What is visible has the value that was written last, unless that was refused because the disk was
    ///   full.
    #[test]
    fn agrees_with_a_model(
        steps in prop::collection::vec(step(), 1..40),
        failures in 2_usize..12,
        default in select(vec!["1d", "forever"]),
    ) {
        let directory = tempdir().unwrap();
        let setup = Setup { retention: default, segment_points: 5, ..Setup::default() };
        let open = || {
            let calls = AtomicUsize::new(0);
            let disk = setup.disk.clone();
            let reserve = directory.path().join("RESERVE");
            setup.open_with(directory.path(), move |stage| {
                if stage == Stage::SpaceNeeded {
                    return disk.allocate(&reserve);
                }
                // An engine can't be opened while its log can't be synchronized.
                let is_failing = !matches!(stage, Stage::LogSync | Stage::PreviousLogSync | Stage::Append | Stage::Describe | Stage::LogCreating) && calls.fetch_add(1, Ordering::Relaxed) % failures == failures - 1;
                if is_failing { Err(io::Error::other("planned")) } else { Ok(()) }
            })
        };
        let mut engine = open();
        let mut model: BTreeMap<(usize, i64), f64> = BTreeMap::new();
        // What has been expired at some time can be gone.
        let mut floor = [i64::MIN; SERIES.len()];
        let mut value = 0.0;
        for step in steps {
            match step {
                Step::Write(points) => {
                    let now = setup.clock.now().wall;
                    let points: Vec<_> = points.into_iter().map(|(series, hours)| {
                        value += 1.0;
                        ((series, now - hours * HOUR), value)
                    }).collect();
                    let records = points.iter().map(|&((series, timestamp), value)| {
                        (key(SERIES[series]), Point::new(timestamp, value))
                    });
                    match engine.write_batch(records) {
                        Ok(()) => model.extend(points),
                        Err(error) => prop_assert_eq!(error.code(), "DISK_FULL"),
                    }
                }
                Step::Advance(hours) => setup.clock.advance(hours * HOUR),
                Step::Set(rule, retention) => {
                    let result = engine.set_retention(RULES[rule].parse().unwrap(), retention.parse().unwrap());
                    prop_assert!(result.is_ok() || setup.disk.is_full());
                }
                Step::Remove(rule) => {
                    let result = engine.remove_retention(RULES[rule].parse().unwrap());
                    prop_assert!(result.is_ok() || setup.disk.is_full());
                }
                Step::Disk(free) => setup.disk.set_free(free),
                Step::Restart => {
                    drop(engine);
                    engine = open();
                }
            }
            // Sometimes there is time to remove something in between, and sometimes there isn't.
            if value.rem_euclid(3.0) == 0.0 {
                thread::sleep(Duration::from_millis(8));
            }
            let now = setup.clock.now().wall;
            for (index, name) in SERIES.iter().enumerate() {
                let cutoff = engine.shared.rules.get().of(&key(name)).cutoff(now);
                floor[index] = floor[index].max(cutoff);
                let found = engine.range(&key(name), i64::MIN, i64::MAX).unwrap();
                for point in &found {
                    prop_assert!(point.timestamp >= cutoff);
                    let newest = model[&(index, point.timestamp)];
                    prop_assert_eq!(point.value.to_bits(), newest.to_bits());
                }
                let found: HashSet<_> = found.iter().map(|point| point.timestamp).collect();
                for (&(_, timestamp), _) in model.range((index, floor[index])..=(index, i64::MAX)) {
                    prop_assert!(found.contains(&timestamp), "{} at {}", name, timestamp);
                }
            }
        }
    }
}
