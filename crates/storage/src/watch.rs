//! Lets a program see how long the single operations of a thread on the disk take, so that it notices a disk that
//! hangs. Only the threads that it watches pay for that.

use std::{
    cell::{Cell, RefCell},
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
    /// Whether an operation is under way, so that one within it doesn't count again.
    static IS_IN_OPERATION: Cell<bool> = const { Cell::new(false) };
}

/// Watches the operations of this thread on the disk from now on.
pub fn watch_thread(watch: Arc<dyn OperationWatch>) {
    let _ = WATCH.try_with(|current| *current.borrow_mut() = Some(watch));
}

/// An operation on the disk, which ends when this is dropped. One within another counts as part of it.
///
/// While the thread ends, its watch can already be gone, and then nothing counts. That never panics, since a
/// file can be removed then too.
pub(crate) struct Operation {
    watch: Option<Arc<dyn OperationWatch>>,
    is_outer: bool,
}

pub(crate) fn operation() -> Operation {
    let is_outer = IS_IN_OPERATION
        .try_with(|is_in| !is_in.replace(true))
        .unwrap_or(false);
    let watch = if is_outer {
        let current =
            |watch: &RefCell<Option<Arc<dyn OperationWatch>>>| watch.try_borrow().ok()?.clone();
        WATCH.try_with(current).ok().flatten()
    } else {
        None
    };
    if let Some(watch) = &watch {
        watch.begin();
    }
    Operation { watch, is_outer }
}

impl Drop for Operation {
    fn drop(&mut self) {
        if let Some(watch) = &self.watch {
            watch.end();
        }
        if self.is_outer {
            let _ = IS_IN_OPERATION.try_with(|is_in| is_in.set(false));
        }
    }
}

/// Runs a single operation on the disk, such as creating, renaming or deleting a file, so that a watched thread
/// counts it.
pub fn on_disk<T>(step: impl FnOnce() -> T) -> T {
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
