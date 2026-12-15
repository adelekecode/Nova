use std::sync::Arc;

use nova_engine::{Snapshot, SnapshotPoints, SnapshotReader};
use nova_promql::Data;
use nova_query::{Execution, QueryError};
use nova_types::{Point, SeriesKey};

/// What a query reads, as it was at one moment, and what it may use.
pub struct EngineData<'r, 's, 'e, 'l> {
    snapshot: &'s Snapshot<'s>,
    reader: &'r SnapshotReader<'s>,
    execution: &'e mut Execution<'l>,
    /// The points of the series that was opened last.
    points: Option<SnapshotPoints<'r, 's>>,
}

impl<'r, 's, 'e, 'l> EngineData<'r, 's, 'e, 'l> {
    pub const fn new(
        snapshot: &'s Snapshot<'s>,
        reader: &'r SnapshotReader<'s>,
        execution: &'e mut Execution<'l>,
    ) -> Self {
        Self {
            snapshot,
            reader,
            execution,
            points: None,
        }
    }
}

impl Data for EngineData<'_, '_, '_, '_> {
    type Error = QueryError;

    fn series(&self, selector: usize) -> &[Arc<SeriesKey>] {
        self.snapshot.series(selector)
    }

    fn open(&mut self, selector: usize, series: usize) -> Result<(), QueryError> {
        self.close();
        self.points = Some(self.reader.points(selector, series, self.execution)?);
        Ok(())
    }

    fn next(&mut self, from: i64) -> Result<Option<Point>, QueryError> {
        let Some(points) = &mut self.points else {
            return Ok(None);
        };
        points.skip_to(from, self.execution);
        points.next(self.execution)
    }

    fn close(&mut self) {
        if let Some(points) = self.points.take() {
            points.close(self.execution);
        }
    }

    fn hold(&mut self, bytes: u64) -> Result<(), QueryError> {
        self.execution.hold_memory(bytes)
    }

    fn release(&mut self, bytes: u64) {
        self.execution.release_memory(bytes);
    }

    fn work(&mut self, values: u64) -> Result<(), QueryError> {
        self.execution.work(values)
    }

    fn answer(&mut self, values: u64) -> Result<(), QueryError> {
        self.execution.return_points(values)
    }
}
