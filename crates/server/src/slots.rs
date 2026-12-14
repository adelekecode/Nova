//! Which connections are open, and which of them can be closed to make room for another.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::sync::Notify;

/// The open connections.
///
/// A connection that waits for its client for long stays open, because programs often keep some ready for
/// later. It only has to go when there are too many and another client wants to connect.
pub struct Slots {
    max: usize,
    idle_timeout: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: u64,
    open: HashMap<u64, Arc<Waiting>>,
}

#[derive(Default)]
struct Waiting {
    /// When the connection began to wait for its next request, if it does.
    since: Mutex<Since>,
    evicted: Notify,
}

#[derive(Clone, Copy, Default)]
enum Since {
    #[default]
    Working,
    Waiting(Instant),
    Evicted,
}

impl Slots {
    pub fn new(max: usize, idle_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            max,
            idle_timeout,
            state: Mutex::default(),
        })
    }

    /// Returns a place for a new connection, or `None` if every other one is in use. This may ask the
    /// connection that has been idle for the longest time to close.
    pub fn enter(self: &Arc<Self>) -> Option<Slot> {
        let mut state = lock(&self.state);
        if state.open.len() >= self.max {
            let idlest = self.idlest(&state)?;
            // It doesn't count anymore, although it may take a moment to close.
            state.open.remove(&idlest);
        }
        let id = state.next;
        state.next += 1;
        let waiting = Arc::new(Waiting::default());
        state.open.insert(id, Arc::clone(&waiting));
        Some(Slot {
            slots: Arc::clone(self),
            id,
            waiting,
        })
    }

    /// Finds the connection that has been idle for the longest time, and evicts it.
    fn idlest(&self, state: &State) -> Option<u64> {
        loop {
            let idle = state.open.iter().filter_map(|(id, waiting)| {
                let Since::Waiting(since) = *lock(&waiting.since) else {
                    return None;
                };
                (since.elapsed() >= self.idle_timeout).then_some((since, *id))
            });
            let (since, id) = idle.min()?;
            let waiting = &state.open[&id];
            let mut now = lock(&waiting.since);
            // A request may have arrived since then.
            if matches!(*now, Since::Waiting(still) if still == since) {
                *now = Since::Evicted;
                waiting.evicted.notify_one();
                return Some(id);
            }
        }
    }
}

/// The place of one connection, which is free again once this is dropped.
pub struct Slot {
    slots: Arc<Slots>,
    id: u64,
    waiting: Arc<Waiting>,
}

impl Slot {
    /// Says that the connection waits for a request. A request that has arrived in part doesn't count.
    pub fn wait(&self) {
        let mut since = lock(&self.waiting.since);
        if matches!(*since, Since::Working) {
            *since = Since::Waiting(Instant::now());
        }
    }

    /// Says that a request has arrived. Returns false if the connection was evicted before that, so that
    /// the request must not be carried out.
    pub fn begin(&self) -> bool {
        let mut since = lock(&self.waiting.since);
        if matches!(*since, Since::Evicted) {
            return false;
        }
        *since = Since::Working;
        true
    }

    /// Waits until the connection has to make room for another.
    pub async fn evicted(&self) {
        self.waiting.evicted.notified().await;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.slots.state).open.remove(&self.id);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::{thread::sleep, time::Duration};

    use super::Slots;

    const TIMEOUT: Duration = Duration::from_millis(10);

    #[test]
    fn the_longest_idle_connection_makes_room() {
        let slots = Slots::new(3, TIMEOUT);
        let [working, first, second] = [(); 3].map(|()| slots.enter().unwrap());
        assert!(working.begin());
        first.wait();
        sleep(TIMEOUT);
        second.wait();
        // Waiting on doesn't make it younger.
        first.wait();
        let new = slots.enter().unwrap();
        assert!(!first.begin());
        assert!(second.begin() && working.begin());

        // None of the others has been idle for long enough.
        new.wait();
        assert!(slots.enter().is_none());
        // The evicted one has no place to give back.
        drop(first);
        assert!(slots.enter().is_none());
        drop(second);
        assert!(slots.enter().is_some());
    }

    #[test]
    fn a_request_in_time_keeps_the_connection() {
        let slots = Slots::new(1, TIMEOUT);
        let only = slots.enter().unwrap();
        only.wait();
        sleep(TIMEOUT);
        assert!(only.begin());
        assert!(slots.enter().is_none());
        only.wait();
        assert!(slots.enter().is_none());
    }
}
