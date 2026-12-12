//! Sources that break their guarantees, as one reading damaged files might.

use nova_query::{Function, Limits, Operation, QueryError, Statistics};

use crate::support::{TestChunk, TestSource, aggregation, key, query, run_with};

/// Damages an otherwise valid chunk and returns what queries report about it.
fn problem(operation: Operation, damage: impl Fn(&mut TestChunk)) -> &'static str {
    let intact = TestChunk::new(&[(1, 1.0), (2, 2.0), (4, 4.0)]).with_statistics();
    let mut damaged = TestChunk::new(&[(5, 1.0), (6, 2.0), (8, 4.0)]).with_statistics();
    damage(&mut damaged);
    let source = TestSource::single(vec![intact, damaged]);

    match run_with(&query((0, 9), operation), &source, &Limits::default()) {
        Err(QueryError::Corrupt { series, problem }) => {
            assert_eq!(series, key(&[]));
            problem
        }
        result => panic!("damage was not noticed: {result:?}"),
    }
}

#[test]
fn contents_must_match_their_description() {
    for operation in [
        Operation::Points,
        Operation::Last(2),
        aggregation(Function::Rate, None),
    ] {
        let problem = |damage: fn(&mut TestChunk)| problem(operation.clone(), damage);
        assert_eq!(
            problem(|chunk| chunk.values.truncate(2)),
            "chunk has a different number of timestamps and values"
        );
        assert_eq!(
            problem(|chunk| {
                chunk.timestamps.remove(1);
                chunk.values.remove(1);
            }),
            "chunk has a different number of points than its description"
        );
        assert_eq!(
            problem(|chunk| {
                chunk.timestamps.clear();
                chunk.values.clear();
            }),
            "chunk has a different number of points than its description"
        );
        assert_eq!(
            problem(|chunk| chunk.timestamps[0] = 0),
            "chunk covers a different time span than its description"
        );
        assert_eq!(
            problem(|chunk| chunk.timestamps[2] = 9),
            "chunk covers a different time span than its description"
        );
        for middle in [5, 8, 3, 20] {
            assert_eq!(
                self::problem(operation.clone(), |chunk| chunk.timestamps[1] = middle),
                "chunk timestamps are not strictly ascending"
            );
        }
    }
}

#[test]
fn descriptions_must_be_possible() {
    // These are noticed even when the chunk does not have to be read.
    let problem = |damage: fn(&mut TestChunk)| problem(aggregation(Function::Sum, None), damage);
    assert_eq!(
        problem(|chunk| chunk.last_timestamp = 4),
        "chunk ends before it starts"
    );
    assert_eq!(problem(|chunk| chunk.count = 0), "chunk has no points");
    for damage in [
        |chunk: &mut TestChunk| chunk.count = 5,
        |chunk: &mut TestChunk| chunk.count = u64::MAX,
        |chunk: &mut TestChunk| chunk.count = 1,
        |chunk: &mut TestChunk| chunk.last_timestamp = 5,
    ] {
        assert_eq!(
            problem(damage),
            "chunk has an impossible number of points for its time span"
        );
    }
    for damage in [
        |statistics: &mut Statistics| statistics.min = 5.0,
        |statistics: &mut Statistics| statistics.min = f64::NAN,
        |statistics: &mut Statistics| statistics.max = f64::NAN,
    ] {
        assert_eq!(
            self::problem(aggregation(Function::Sum, None), |chunk| {
                damage(chunk.statistics.as_mut().unwrap());
            }),
            "chunk statistics contradict each other"
        );
    }
}

#[test]
fn a_series_must_not_be_listed_twice() {
    let series = (key(&[("host", "a")]), vec![TestChunk::new(&[(1, 1.0)])]);
    let source = TestSource::new(vec![series.clone(), series]);
    let query = query((0, 9), aggregation(Function::Sum, None));

    let error = run_with(&query, &source, &Limits::default()).unwrap_err();

    assert_eq!(error.code(), "CORRUPT");
    assert_eq!(
        error.to_string(),
        "corrupt data in series requests{host=\"a\"}: series is listed more than once"
    );
}
