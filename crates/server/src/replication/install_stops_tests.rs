//! A start that puts a copy in place stops after each change to a file or a name, as a process can stop at any moment,
//! and then again during the next start. The start after that has to finish, or go on with the replica's own data.

use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use nova_engine::{Engine, EngineOptions};
use nova_replication::{ReplicationState, Role};
use nova_types::{Point, SeriesKey};
use nova_wal::sync::watch;
use tempfile::{TempDir, tempdir};

use super::*;

/// The points of the primary, which the copy has.
const COPIED: [i64; 3] = [1, 2, 3];
/// The points of the replica's own data.
const OWN: [i64; 2] = [100, 101];

/// What stops a start.
struct Stop;

fn key() -> SeriesKey {
    "cpu".parse().unwrap()
}

fn engine_options(state: &ReplicationState, start: u64) -> EngineOptions {
    EngineOptions {
        replication: Some(nova_engine::ReplicationOptions {
            start,
            ..super::super::options_for(state.stream, &state.terms, 1 << 30)
        }),
        ..EngineOptions::default()
    }
}

fn timestamps(engine: &Engine) -> Vec<i64> {
    let points = engine.range(&key(), i64::MIN, i64::MAX).unwrap();
    points.iter().map(|point| point.timestamp).collect()
}

/// A replica with data of its own and a complete copy from its primary, as a start finds them.
struct Template {
    directory: TempDir,
    state: ReplicationState,
    position: u64,
}

impl Template {
    fn new(damaged: bool) -> Self {
        let mut state = ReplicationState::new_primary().unwrap();
        let primary_directory = tempdir().unwrap();
        let primary =
            Engine::open_with_options(primary_directory.path(), engine_options(&state, 0)).unwrap();
        for timestamp in COPIED {
            primary.write(key(), &Point::new(timestamp, 1.0)).unwrap();
        }
        let copy = primary.make_copy().unwrap();

        let directory = tempdir().unwrap();
        let replica =
            Engine::open_with_options(directory.path(), engine_options(&state, 0)).unwrap();
        for timestamp in OWN {
            replica.write(key(), &Point::new(timestamp, 1.0)).unwrap();
        }
        drop(replica);
        let incoming = directory.path().join(INCOMING_NAME);
        for file in &copy.files {
            let target = incoming.join(FILES_NAME).join(&file.path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(copy.path.join(&file.path), &target).unwrap();
            if damaged
                && Path::new(&file.path)
                    .extension()
                    .is_some_and(|kind| kind == "seg")
            {
                let mut bytes = fs::read(&target).unwrap();
                let last = bytes.len() - 1;
                bytes[last] ^= 1;
                fs::write(&target, bytes).unwrap();
            }
        }
        let about = About {
            stream: state.stream,
            terms: state.terms.clone(),
            position: Position::new(copy.position),
            checksum: copy.checksum,
        };
        write_durably(&incoming.join(ABOUT_NAME), &about.encode()).unwrap();
        state.role = Role::Replica;
        super::super::save(
            &directory.path().join(nova_replication::STATE_FILE_NAME),
            &state,
        )
        .unwrap();
        Self {
            directory,
            state,
            position: copy.position,
        }
    }

    /// Returns a directory with the same files.
    fn copy(&self) -> TempDir {
        let directory = tempdir().unwrap();
        copy_all(self.directory.path(), directory.path());
        directory
    }
}

fn copy_all(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Does what a start does with a copy, and stops it after the change with the number `stop_at`, if there are that
/// many. Returns how many changes there were, and the result if it didn't stop.
fn start(
    directory: &Path,
    stop_at: Option<usize>,
) -> (usize, Option<anyhow::Result<Option<Position>>>) {
    stopping(stop_at, || install_in(directory))
}

/// Does what a start does with a copy.
fn install_in(directory: &Path) -> anyhow::Result<Option<Position>> {
    let state_path = directory.join(nova_replication::STATE_FILE_NAME);
    let mut state = super::super::read_state(&state_path)?.expect("a replica has a state");
    install(
        directory,
        &state_path,
        &mut state,
        nova_engine::DiskLimits::default(),
    )
}

/// Runs `run`, and stops it after the change with the number `stop_at`, if there are that many. Returns how many changes
/// there were, and the result if it didn't stop.
fn stopping<T>(stop_at: Option<usize>, run: impl FnOnce() -> T) -> (usize, Option<T>) {
    let this = thread::current().id();
    let count = Arc::new(AtomicUsize::new(0));
    let change = {
        let count = Arc::clone(&count);
        move || {
            if thread::current().id() == this {
                let number = count.fetch_add(1, Ordering::Relaxed);
                if Some(number) == stop_at {
                    resume_unwind(Box::new(Stop));
                }
            }
        }
    };
    let _steps = watch::watch_steps({
        let change = change.clone();
        move |_| change()
    });
    // Durability doesn't matter for a process that stops, only what it did.
    let _syncs = watch::watch(move |_| {
        change();
        (thread::current().id() == this).then_some(Ok(()))
    });
    let started = catch_unwind(AssertUnwindSafe(run));
    let changes = count.load(Ordering::Relaxed);
    match started {
        Ok(result) => (changes, Some(result)),
        Err(stop) if stop.is::<Stop>() => (changes, None),
        Err(panic) => resume_unwind(panic),
    }
}

/// Checks what a start that wasn't stopped left: the copy in place, or the replica's own data and no copy.
fn check(template: &Template, directory: &Path, damaged: bool, case: &str) {
    let (_, result) = start(directory, None);
    let result = result.unwrap();
    let result = result.unwrap_or_else(|error| panic!("{case}: {error:#}"));
    for name in [
        INCOMING_NAME,
        DELETED_COPY_NAME,
        PARTIAL_NAME,
        nova_engine::INSTALLING_DIRECTORY_NAME,
        nova_engine::SET_ASIDE_DIRECTORY_NAME,
        nova_engine::MOVING_COPY_FILE_NAME,
        // What finds out whether files can have two names.
        "LINK-TEST",
        "LINK-TEST.2",
    ] {
        assert!(!directory.join(name).exists(), "{case}: {name} is left");
    }
    // A damaged copy counts once, or not at all if a stop came before it was counted, and a complete one never.
    let bad = super::super::bad_copy::BadCopies::read(directory).unwrap();
    assert!(
        bad.copies <= u32::from(damaged),
        "{case}: {} damaged copies",
        bad.copies
    );
    let state = super::super::read_state(&directory.join(nova_replication::STATE_FILE_NAME))
        .unwrap()
        .unwrap();
    assert_eq!(state.stream, template.state.stream, "{case}");
    let (start, expected) = if damaged {
        assert_eq!(result, None, "{case}");
        (0, OWN.to_vec())
    } else {
        let copied = About::read(&directory.join(COPIED_NAME)).unwrap();
        assert_eq!(
            copied.map(|about| about.position.get()),
            Some(template.position),
            "{case}"
        );
        (template.position, COPIED.to_vec())
    };
    // Durability doesn't matter here either.
    let this = thread::current().id();
    let _syncs = watch::watch(move |_| (thread::current().id() == this).then_some(Ok(())));
    let engine = Engine::open_with_options(directory, engine_options(&state, start))
        .unwrap_or_else(|error| panic!("{case}: {error}"));
    assert_eq!(timestamps(&engine), expected, "{case}");
}

/// Stops a start after each change, and the next one after some of its own, in a copy of the template each time.
/// Returns how many stops it tried, and what went wrong.
fn stops(damaged: bool, in_order: bool) -> (usize, Vec<String>) {
    let every = if std::env::var_os("NOVA_LONG_TESTS").is_some() {
        1
    } else {
        13
    };
    watch::delete_in_order(in_order);
    let order = if in_order {
        "in order"
    } else {
        "the other way round"
    };
    let template = Template::new(damaged);
    let (changes, result) = start(template.copy().path(), None);
    result.unwrap().unwrap();
    assert!(changes > 5, "{changes}");
    let mut tried = 0;
    let mut failed = Vec::new();
    for first in 0..changes {
        let directory = template.copy();
        let (_, stopped) = start(directory.path(), Some(first));
        assert!(
            stopped.is_none(),
            "the start had fewer than {first} changes"
        );
        let after_first = tempdir().unwrap();
        copy_all(directory.path(), after_first.path());
        let case = format!("deleting {order}, a stop after {first}");
        failed.extend(checked(&template, directory.path(), damaged, &case));
        tried += 1;
        // And a second stop during the next start. Each change of it is one that some first stop is followed by, and with
        // NOVA_LONG_TESTS, every change is, for each first stop.
        for second in (first % every..).step_by(every) {
            let directory = tempdir().unwrap();
            copy_all(after_first.path(), directory.path());
            let (_, result) = start(directory.path(), Some(second));
            if result.is_some() {
                break;
            }
            let case = format!("deleting {order}, a stop after {first}, then after {second}");
            failed.extend(checked(&template, directory.path(), damaged, &case));
            tried += 1;
        }
    }
    watch::delete_in_order(false);
    (tried, failed)
}

/// Returns what went wrong if [`check`] fails.
fn checked(template: &Template, directory: &Path, damaged: bool, case: &str) -> Option<String> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        check(template, directory, damaged, case);
    }));
    result.err().map(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default();
        message.replace('\n', " ")
    })
}

/// Tries both orders of deleting, and fails with every case that went wrong.
fn all_stops(damaged: bool, least: usize) {
    let mut failed = Vec::new();
    for in_order in [false, true] {
        let (tried, mut failures) = stops(damaged, in_order);
        assert!(tried > least, "{tried}");
        failed.append(&mut failures);
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// Stops `delete` after each change, in a copy of a template with a copy that is complete, and starts again. Returns how
/// many stops there were.
fn stops_while_deleting(
    template: &Template,
    delete: impl Fn(&Path),
    check: impl Fn(&Path, anyhow::Result<Option<Position>>, &str),
) -> usize {
    let mut first = 0;
    for in_order in [false, true] {
        watch::delete_in_order(in_order);
        for stop in 0.. {
            let directory = template.copy();
            let (_, stopped) = stopping(Some(stop), || delete(directory.path()));
            if stopped.is_some() {
                nova_storage::pretend_disk_space(directory.path(), None);
                break;
            }
            let (_, result) = start(directory.path(), None);
            nova_storage::pretend_disk_space(directory.path(), None);
            let case = format!("deleting in order {in_order}, a stop after {stop}");
            check(directory.path(), result.unwrap(), &case);
            assert_eq!(
                super::super::bad_copy::BadCopies::read(directory.path())
                    .unwrap()
                    .copies,
                0,
                "{case}: a copy that is complete counts as damaged"
            );
            for name in [INCOMING_NAME, DELETED_COPY_NAME] {
                assert!(
                    !directory.path().join(name).exists(),
                    "{case}: {name} is left"
                );
            }
            first += 1;
        }
    }
    watch::delete_in_order(false);
    first
}

/// A copy that the disk is too full to check is deleted. The start after one that stopped while it deleted the copy
/// counts no damaged copy, which would make the replica wait longer for the next one.
#[test]
fn a_copy_that_is_deleted_for_room_counts_as_no_damaged_copy_after_any_stop() {
    let template = Template::new(false);
    // The default keeps 51 MiB of this disk free.
    let full = nova_engine::DiskSpace {
        free_bytes: 1 << 20,
        size_bytes: 1 << 30,
    };
    let stops = stops_while_deleting(
        &template,
        |directory| {
            nova_storage::pretend_disk_space(directory, Some(full));
            assert_eq!(install_in(directory).unwrap(), None);
        },
        |_, result, case| assert_eq!(result.unwrap(), None, "{case}"),
    );
    assert!(stops > 6, "{stops}");
}

/// A server that isn't a replica deletes a copy that came. Once it is a replica again, a start after one that stopped
/// while it deleted the copy puts it in place, or counts no damaged copy.
#[test]
fn a_copy_that_a_server_deletes_counts_as_no_damaged_copy_after_any_stop() {
    let template = Template::new(false);
    let stops = stops_while_deleting(
        &template,
        |directory| remove_received(directory).unwrap(),
        |_, result, case| {
            let position = result.unwrap_or_else(|error| panic!("{case}: {error:#}"));
            assert!(
                position.is_none_or(|position| position.get() == template.position),
                "{case}"
            );
        },
    );
    assert!(stops > 6, "{stops}");
}

#[test]
fn a_start_that_puts_a_copy_in_place_finishes_after_any_stop() {
    all_stops(false, 10);
}

#[test]
fn a_start_with_a_damaged_copy_goes_on_with_its_own_data_after_any_stop() {
    all_stops(true, 5);
}
