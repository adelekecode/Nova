//! Lets a program see how long the single operations of a thread on the disk take, so that it notices a disk that
//! hangs. Only the threads that it watches pay for that.

use std::{
    cell::RefCell,
    io::{self, Seek, SeekFrom, Write},
    sync::Arc,
};

/// Told when an operation on the disk begins and when it ends. Operations never overlap within one thread.
pub trait OperationWatch: Send + Sync {
    fn begin(&self);
    fn end(&self);
}

thread_local! {
    static WATCH: RefCell<Option<Arc<dyn OperationWatch>>> = const { RefCell::new(None) };
}

/// Watches the operations of this thread on the disk from now on.
pub fn watch_thread(watch: Arc<dyn OperationWatch>) {
    WATCH.with_borrow_mut(|current| *current = Some(watch));
}

/// An operation on the disk, which ends when this is dropped. Only around a single one, never around one that
/// contains another.
pub(crate) struct Operation(Option<Arc<dyn OperationWatch>>);

pub(crate) fn operation() -> Operation {
    let watch = WATCH.with_borrow(Clone::clone);
    if let Some(watch) = &watch {
        watch.begin();
    }
    Operation(watch)
}

impl Drop for Operation {
    fn drop(&mut self) {
        if let Some(watch) = &self.0 {
            watch.end();
        }
    }
}

/// Runs a single operation on the disk.
pub(crate) fn on_disk<T>(step: impl FnOnce() -> T) -> T {
    let _operation = operation();
    step()
}

/// A file each of whose writes is an operation, as a buffer passes them on.
#[derive(Debug)]
pub(crate) struct Watched<W>(pub W);

impl<W: Write> Write for Watched<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        on_disk(|| self.0.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        on_disk(|| self.0.flush())
    }
}

impl<W: Seek> Seek for Watched<W> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        on_disk(|| self.0.seek(position))
    }
}
