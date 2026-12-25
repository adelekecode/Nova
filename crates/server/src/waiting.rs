//! The memory of reads, and of commands that change what is kept, while they wait for their turn.
//!
//! A connection waits with its read, so there can be as many of them as connections. Each keeps what the client asked
//! for, and the text of it, which is still where it arrived. Nothing is counted for a read that runs at once.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use nova_engine::Rollup;
use nova_metrics::Exposition;
use nova_protocol::{
    DeleteCommand, DeleteTarget, ListCommand, PreviewCommand, RetentionCommand, TopCommand,
    timeseries::{Rule, Search, ShownLabels},
};
use nova_query::{Operation, Query, Selection};
use nova_types::{LabelFilter, LabelMatcher, Listed, NameKind, Selector, SeriesKey};

use crate::{commands::Refusal, rollups::RuleCommand};

/// Why a read was refused if those of other clients that wait leave no room for it.
pub const NO_ROOM_TO_WAIT: &str =
    "there is no room to wait, because of what other clients wait with; try again later";
/// What a shared block has besides its content.
const SHARED_BYTES: usize = 2 * size_of::<usize>();

/// The memory of all reads that wait for their turn.
///
/// It is apart from that of answers. A read that has ended keeps its turn until there is room for its answer, so it could
/// otherwise wait for those that wait for its turn.
#[derive(Debug, Default)]
pub struct WaitingReads {
    bytes: AtomicUsize,
    refused: AtomicU64,
}

impl WaitingReads {
    /// How much of `max_waiting_bytes` they can take, which is a third.
    pub const fn share(max_waiting_bytes: usize) -> usize {
        max_waiting_bytes / 3
    }

    /// Counts a read until what this returns is dropped. One alone always has room. Others are refused at once if there
    /// is none, since a read that waited for room would take the same memory meanwhile.
    pub fn enter(&self, bytes: usize, limit: usize) -> Result<Waits<'_>, Refusal> {
        let add = |total: usize| {
            let sum = total.checked_add(bytes)?;
            (bytes == 0 || total == 0 || sum <= limit).then_some(sum)
        };
        if self.bytes.fetch_update(Relaxed, Relaxed, add).is_err() {
            self.refused.fetch_add(1, Relaxed);
            return Err(Refusal::new("MEMORY_LIMIT", NO_ROOM_TO_WAIT));
        }
        Ok(Waits { reads: self, bytes })
    }

    pub fn write_metrics(&self, limit: usize, text: &mut Exposition) {
        text.gauge(
            "nova_waiting_query_bytes",
            "Memory for what clients asked for in queries and administrative commands that wait for others. Over HTTP, nova_http_body_bytes has it.",
            self.bytes.load(Relaxed),
        );
        text.gauge(
            "nova_waiting_query_limit_bytes",
            "How much memory these may take while they wait for others. Less while memory is short on the machine.",
            limit,
        );
        text.counter(
            "nova_waiting_queries_refused",
            "Queries and administrative commands that were refused because those that waited for others left no room.",
            self.refused.load(Relaxed),
        );
    }

    /// How much they take now, and how many were refused.
    #[cfg(test)]
    pub fn state(&self) -> (usize, u64) {
        (self.bytes.load(Relaxed), self.refused.load(Relaxed))
    }
}

/// A read that waits.
#[derive(Debug)]
pub struct Waits<'a> {
    reads: &'a WaitingReads,
    bytes: usize,
}

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.reads.bytes.fetch_sub(self.bytes, Relaxed);
    }
}

/// What a client asked for.
pub trait Asked {
    /// How much memory this takes besides its own size. Allocators round up, and so does this.
    fn heap_bytes(&self) -> usize;
}

/// What a block takes with the room that allocators leave after it: up to 128 bytes, a multiple of 16, and then one of
/// four sizes up to the double.
const fn block(bytes: usize) -> usize {
    let step = if bytes <= 128 {
        16
    } else {
        bytes.next_power_of_two() / 8
    };
    bytes.next_multiple_of(step)
}

/// Something that is counted elsewhere.
impl Asked for () {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl Asked for String {
    fn heap_bytes(&self) -> usize {
        block(self.capacity())
    }
}

impl<T: Asked> Asked for Vec<T> {
    fn heap_bytes(&self) -> usize {
        block(self.capacity() * size_of::<T>()) + self.iter().map(T::heap_bytes).sum::<usize>()
    }
}

impl<T: Asked> Asked for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, T::heap_bytes)
    }
}

impl Asked for SeriesKey {
    fn heap_bytes(&self) -> usize {
        let labels = self.labels.iter();
        let texts = |(name, value): (&str, &str)| block(name.len()) + block(value.len());
        block(SHARED_BYTES + self.metric.as_str().len())
            + block(SHARED_BYTES + labels.len() * size_of::<(String, String)>())
            + labels.map(texts).sum::<usize>()
    }
}

impl Asked for LabelMatcher {
    fn heap_bytes(&self) -> usize {
        self.name.heap_bytes() + self.value.heap_bytes()
    }
}

impl Asked for Selector {
    fn heap_bytes(&self) -> usize {
        block(SHARED_BYTES + self.metric.as_str().len()) + self.matchers.heap_bytes()
    }
}

impl Asked for LabelFilter {
    fn heap_bytes(&self) -> usize {
        self.name.heap_bytes() + self.values.heap_bytes()
    }
}

impl Asked for Search {
    fn heap_bytes(&self) -> usize {
        let labels = match &self.labels {
            ShownLabels::Some(names) => names.heap_bytes(),
            ShownLabels::None | ShownLabels::All => 0,
        };
        self.filters.heap_bytes() + labels
    }
}

impl Asked for Query {
    fn heap_bytes(&self) -> usize {
        let selection = match self.selection() {
            Selection::Matching(selector) => selector.heap_bytes(),
            Selection::Series(series) => series.heap_bytes(),
        };
        let operation = match self.operation() {
            Operation::Aggregate(aggregation) => aggregation.group_by.heap_bytes(),
            Operation::Points | Operation::First(_) | Operation::Last(_) => 0,
        };
        selection + operation
    }
}

impl Asked for ListCommand {
    fn heap_bytes(&self) -> usize {
        let listed = match &self.listed {
            Listed::Metrics => 0,
            Listed::Labels(selector) => selector.heap_bytes(),
            Listed::Values { label, selector } => label.heap_bytes() + selector.heap_bytes(),
            Listed::Series(selector) => selector.heap_bytes(),
        };
        listed + self.after.heap_bytes()
    }
}

impl Asked for TopCommand {
    fn heap_bytes(&self) -> usize {
        match &self.kind {
            NameKind::Metric | NameKind::Label => 0,
            NameKind::ValueOf(label) => label.heap_bytes(),
        }
    }
}

impl Asked for PreviewCommand {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Merge => 0,
            Self::Delete(command) => command.heap_bytes(),
            Self::SetRetention { selector, .. } | Self::RemoveRetention { selector } => {
                selector.heap_bytes()
            }
        }
    }
}

impl Asked for DeleteCommand {
    fn heap_bytes(&self) -> usize {
        match &self.target {
            DeleteTarget::Series(series) => series.heap_bytes(),
            DeleteTarget::Matching(selector) => selector.heap_bytes(),
        }
    }
}

impl Asked for RetentionCommand {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::List => 0,
            Self::Set { selector, .. } | Self::Remove { selector } => selector.heap_bytes(),
        }
    }
}

/// A rollup to add, or the name of one to remove.
impl Asked for Result<Rollup, String> {
    fn heap_bytes(&self) -> usize {
        match self {
            Ok(rollup) => rollup.name.heap_bytes() + rollup.selector.heap_bytes(),
            Err(name) => name.heap_bytes(),
        }
    }
}

impl Asked for RuleCommand {
    fn heap_bytes(&self) -> usize {
        let (Self::Create(Rule {
            source,
            destination,
            ..
        })
        | Self::Delete {
            source,
            destination,
        }) = self;
        source.heap_bytes() + destination.heap_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::{Asked, NO_ROOM_TO_WAIT, WaitingReads, block};

    #[test]
    fn one_read_alone_always_has_room() {
        let reads = WaitingReads::default();
        let first = reads.enter(1000, 10).unwrap();
        assert_eq!(reads.state(), (1000, 0));
        assert_eq!(reads.enter(1, 10).unwrap_err().message, NO_ROOM_TO_WAIT);
        // One that is counted elsewhere takes no room.
        assert!(reads.enter(0, 10).is_ok());
        drop(first);
        assert_eq!(reads.state(), (0, 1));

        // Several fit up to the limit, and what one gives back is there for the next.
        let first = reads.enter(6, 10).unwrap();
        let second = reads.enter(4, 10).unwrap();
        assert_eq!(reads.enter(1, 10).unwrap_err().code, "MEMORY_LIMIT");
        drop(first);
        let third = reads.enter(6, 10).unwrap();
        drop((second, third));
        assert_eq!(reads.state(), (0, 2));
    }

    #[test]
    fn blocks_are_as_large_as_allocators_make_them() {
        let sizes = [0, 1, 16, 17, 128, 129, 160, 161, 1000, 1025, 5000];
        let blocks = [0, 16, 16, 32, 128, 160, 160, 192, 1024, 1280, 5120];
        assert_eq!(sizes.map(block), blocks);
        assert_eq!(vec!["ab".to_owned(), String::new()].heap_bytes(), 48 + 16);
    }
}
