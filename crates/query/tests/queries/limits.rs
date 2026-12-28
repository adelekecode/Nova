use std::{cell::Cell, rc::Rc, time::Duration};

use nova_query::{
    Cancellation, Function, Limits, Operation, QueryError, QueryResult, SystemClock, execute,
};

use crate::support::{
    TestChunk, TestClock, TestSource, aggregation, grouped, key, query, run_with,
};
use nova_types::{Point, SeriesKey};

/// Two series with two chunks of two points each.
fn source() -> TestSource {
    TestSource::new(
        ["a", "b"]
            .map(|host| {
                let chunks = vec![
                    TestChunk::new(&[(0, 1.0), (1, 2.0)]).with_statistics(),
                    TestChunk::new(&[(10, 3.0), (11, 4.0)]).with_statistics(),
                ];
                (key(&[("host", host)]), chunks)
            })
            .to_vec(),
    )
}

fn run(operation: Operation, limits: &Limits) -> Result<QueryResult, QueryError> {
    run_with(&query((0, 99), operation), &source(), limits)
}

#[test]
fn series_are_limited() {
    let limits = |max_series| Limits {
        max_series,
        ..Limits::default()
    };
    assert!(run(Operation::Points, &limits(2)).is_ok());
    let error = run(Operation::Points, &limits(1)).unwrap_err();
    assert_eq!(error.code(), "SERIES_LIMIT");
}

#[test]
fn scanned_points_are_limited() {
    let limits = |max_points_scanned| Limits {
        max_points_scanned,
        ..Limits::default()
    };
    assert!(run(Operation::Points, &limits(8)).is_ok());
    let error = run(Operation::Points, &limits(7)).unwrap_err();
    assert_eq!(error.code(), "SCAN_LIMIT");
    // Reading statistics is not scanning.
    assert!(run(aggregation(Function::Sum, None), &limits(0)).is_ok());
}

#[test]
fn result_points_are_limited() {
    let limits = |max_result_points| Limits {
        max_result_points,
        ..Limits::default()
    };
    for (operation, size) in [
        (Operation::Points, 8),
        (Operation::Last(3), 6),
        (aggregation(Function::Sum, Some(10)), 4),
        (grouped(Function::Sum, Some(10), &[]), 2),
    ] {
        assert!(run(operation.clone(), &limits(size)).is_ok());
        let error = run(operation, &limits(size - 1)).unwrap_err();
        assert_eq!(error.code(), "RESULT_LIMIT");
    }
}

#[test]
fn chunks_too_large_for_memory_are_not_read() {
    let mut source = TestSource::single(vec![TestChunk::new(&[(0, 1.0)])]);
    let chunk = &mut source.series[0].1[0];
    (chunk.last_timestamp, chunk.count) = (i64::MAX, 1 << 62);
    source.on_read = Box::new(|| panic!("the chunk was read"));
    let limits = Limits {
        max_points_scanned: u64::MAX,
        ..Limits::default()
    };

    let error = run_with(&query((0, 99), Operation::Points), &source, &limits).unwrap_err();

    assert_eq!(error.code(), "MEMORY_LIMIT");
}

/// The list of the series that a query finds counts before the source makes it. If there isn't room for it, the
/// source isn't asked at all.
#[test]
fn the_list_of_series_counts_before_it_is_made() {
    let one = || vec![TestChunk::new(&[(0, 1.0)])];
    let hosts: Vec<String> = (0..100).map(|host| host.to_string()).collect();
    let mut source = TestSource::new(
        hosts
            .iter()
            .map(|host| (key(&[("host", host)]), one()))
            .collect(),
    );
    let cancellation = Cancellation::new();
    let shown = Rc::new(Cell::new(None));
    let (seen, held) = (Rc::clone(&shown), cancellation.clone());
    source.on_find = Box::new(move || seen.set(Some(held.memory_bytes())));
    let list = 100 * size_of::<(SeriesKey, usize)>() as u64;
    let points = query((0, 99), Operation::Points);

    execute(
        &points,
        &source,
        &Limits::default(),
        &SystemClock,
        &cancellation,
    )
    .unwrap();
    assert!(shown.get().unwrap() >= list, "{:?} of {list}", shown.get());

    shown.set(None);
    let limits = Limits {
        max_memory_bytes: list - 1,
        ..Limits::default()
    };
    let refused = execute(&points, &source, &limits, &SystemClock, &cancellation);
    assert_eq!(refused.unwrap_err().code(), "MEMORY_LIMIT");
    assert_eq!(shown.get(), None, "the source was asked to find the series");
}

/// A query that is refused holds nothing any more, also if it was refused while it held memory.
#[test]
fn a_refused_query_gives_back_all_its_memory() {
    let points: Vec<(i64, f64)> = (0..1_000).map(|point| (point, 1.0)).collect();
    let mut source = TestSource::single(vec![TestChunk::new(&points)]);
    let cancellation = Cancellation::new();
    let most = Rc::new(Cell::new(0));
    let (seen, held) = (Rc::clone(&most), cancellation.clone());
    source.on_read = Box::new(move || seen.set(seen.get().max(held.memory_bytes())));
    let limits = Limits {
        // Room to read the chunk, but not for its points in the answer.
        max_memory_bytes: 1_000 * 16 + 1_000,
        ..Limits::default()
    };
    let refused = execute(
        &query((0, 9_999), Operation::Points),
        &source,
        &limits,
        &SystemClock,
        &cancellation,
    );
    assert_eq!(refused.unwrap_err().code(), "MEMORY_LIMIT");
    assert!(most.get() > 0);
    assert_eq!(cancellation.memory_bytes(), 0);

    // An answer keeps what it holds counted.
    let sum = query((0, 9_999), aggregation(Function::Sum, None));
    execute(&sum, &source, &limits, &SystemClock, &cancellation).unwrap();
    assert!(cancellation.memory_bytes() > 0);
}

#[test]
fn memory_is_released_after_each_chunk() {
    let chunks: Vec<TestChunk> = (0..50)
        .map(|chunk| {
            let points: Vec<(i64, f64)> =
                (0..100).map(|point| (chunk * 100 + point, 1.0)).collect();
            TestChunk::new(&points)
        })
        .collect();
    let limits = Limits {
        // Enough for 10 of the 50 chunks, and for their descriptions.
        max_memory_bytes: 10 * 100 * 16,
        ..Limits::default()
    };
    let source = TestSource::single(chunks);
    let run = |operation| run_with(&query((0, 9_999), operation), &source, &limits);

    let sum = run(aggregation(Function::Sum, None)).unwrap();
    assert_eq!(sum.explain.points_scanned, 5_000);
    assert_eq!(run(Operation::Points).unwrap_err().code(), "MEMORY_LIMIT");
}

/// Runs a query on one chunk of 10,000 points during whose read `during_read` is called.
fn run_interrupted(
    clock: &TestClock,
    cancellation: &Cancellation,
    during_read: impl Fn() + 'static,
) -> Result<QueryResult, QueryError> {
    let points: Vec<(i64, f64)> = (0..10_000).map(|timestamp| (timestamp, 1.0)).collect();
    let mut source = TestSource::single(vec![TestChunk::new(&points)]);
    source.on_read = Box::new(during_read);
    let limits = Limits {
        timeout: Duration::from_secs(10),
        ..Limits::default()
    };
    let query = query((0, 99_999), aggregation(Function::Sum, None));
    execute(&query, &source, &limits, clock, cancellation)
}

#[test]
fn deadlines_interrupt_a_scan() {
    for (seconds, expected) in [(9, None), (10, Some("DEADLINE_EXCEEDED"))] {
        let clock = Rc::new(TestClock::new());
        let reading = Rc::clone(&clock);
        let result = run_interrupted(&clock, &Cancellation::new(), move || {
            reading.advance(Duration::from_secs(seconds));
        });
        assert_eq!(result.err().map(|error| error.code()), expected);
    }
}

#[test]
fn cancellation_interrupts_a_scan() {
    let cancellation = Cancellation::new();
    let canceller = cancellation.clone();
    let error =
        run_interrupted(&TestClock::new(), &cancellation, move || canceller.cancel()).unwrap_err();
    assert_eq!(error.code(), "CANCELLED");
}

#[test]
fn no_chunk_is_read_after_the_deadline() {
    let clock = Rc::new(TestClock::new());
    let reads = Rc::new(Cell::new(0));
    let mut source = source();
    let (reading, counter) = (Rc::clone(&clock), Rc::clone(&reads));
    source.on_read = Box::new(move || {
        counter.set(counter.get() + 1);
        reading.advance(Duration::from_secs(20));
    });

    let error = execute(
        &query((0, 99), Operation::Points),
        &source,
        &Limits::default(),
        &*clock,
        &Cancellation::new(),
    )
    .unwrap_err();

    assert_eq!(error.code(), "DEADLINE_EXCEEDED");
    // The default limit is 30 seconds.
    assert_eq!(reads.get(), 2);
}

#[test]
fn cancelled_queries_do_not_start() {
    let mut source = source();
    source.on_read = Box::new(|| panic!("a chunk was read"));
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let query = query((0, 99), Operation::Points);

    let result = execute(
        &query,
        &source,
        &Limits::default(),
        &SystemClock,
        &cancellation,
    );

    assert_eq!(result.unwrap_err().code(), "CANCELLED");
}

/// A list of points grows by doubling. What it takes counts before it grows, not only the points in it.
#[test]
fn a_list_of_points_counts_what_it_takes() {
    // Many small chunks, as on disk, so that the list is larger than what is read at once.
    let peak = |count: i64| {
        let chunks = (0..count)
            .map(|time| TestChunk::new(&[(time, 1.0)]))
            .collect();
        let source = TestSource::single(chunks);
        let range = (0, count);
        let result = run_with(
            &query(range, Operation::Points),
            &source,
            &Limits::default(),
        )
        .unwrap();
        result.explain.peak_memory_bytes
    };
    let point = size_of::<Point>() as u64;
    // The 1,025th point doubles the list from 1,024 to 2,048 points.
    let grown = peak(1025) - peak(1024);
    assert!(grown >= 1023 * point, "{grown}");
    assert!(grown < 1100 * point, "{grown}");
}

/// Others can see how much a running query holds, to stop the largest when memory is short.
#[test]
fn a_cancellation_shows_the_memory_of_its_query() {
    let cancellation = Cancellation::new();
    let peak = {
        let source = TestSource::single(
            (0..100)
                .map(|time| TestChunk::new(&[(time, 1.0)]))
                .collect(),
        );
        let query = query((0, 100), Operation::Points);
        let result = execute(
            &query,
            &source,
            &Limits::default(),
            &SystemClock,
            &cancellation,
        )
        .unwrap();
        result.explain.peak_memory_bytes
    };
    // What the result holds at the end, which is part of the peak.
    let held = cancellation.memory_bytes();
    assert!(held > 0 && held <= peak, "{held} of {peak}");
    assert_eq!(Cancellation::new().memory_bytes(), 0);
}
