//! Which connections are open, and which of them can be closed to make room for another.

use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use nova_metrics::Counter;
use tokio::{sync::Notify, time};

use crate::logins::Origin;

/// Most connections that can wait for a login, if there are enough places. At most half of them can.
const MAX_GUESTS: usize = 128;

/// The open connections.
///
/// A connection that waits for its client for long stays open, because programs often keep some ready for
/// later. It only has to go when there are too many and another client wants to connect.
///
/// Those that still have to log in are guests. There are fewer places for them, so that nobody without a
/// password can take all.
#[derive(Debug)]
pub struct Slots {
    max: usize,
    idle_timeout: Duration,
    /// Whether new connections are guests.
    needs_login: bool,
    state: Mutex<State>,
    refused: Counter,
    evicted: Counter,
    evicted_guests: Counter,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    open: HashMap<u64, Arc<Waiting>>,
    /// Those that still have to log in, with the oldest first.
    guests: BTreeMap<u64, Origin>,
}

#[derive(Debug, Default)]
struct Waiting {
    /// When the connection began to wait for its next request, if it does.
    since: Mutex<Since>,
    evicted: Notify,
}

#[derive(Clone, Copy, Debug, Default)]
enum Since {
    #[default]
    Working,
    Waiting(Instant),
    Evicted,
}

impl Slots {
    pub fn new(max: usize, idle_timeout: Duration, needs_login: bool) -> Arc<Self> {
        Arc::new(Self {
            max,
            idle_timeout,
            needs_login,
            state: Mutex::default(),
            refused: Counter::default(),
            evicted: Counter::default(),
            evicted_guests: Counter::default(),
        })
    }

    /// The most connections that can be open.
    pub const fn max(&self) -> usize {
        self.max
    }

    /// How many connections were refused since the start because there was no place, and none could be made.
    pub fn refused(&self) -> u64 {
        self.refused.get()
    }

    /// How many idle connections had to make room for others since the start.
    pub fn evicted(&self) -> u64 {
        self.evicted.get()
    }

    /// How many connections that still had to log in had to make room for others since the start.
    pub fn evicted_guests(&self) -> u64 {
        self.evicted_guests.get()
    }

    /// Returns a place for a new connection, or `None` if every other one is in use. This may ask the
    /// connection that has been idle for the longest time to close.
    pub fn enter(self: &Arc<Self>, address: IpAddr) -> Option<Slot> {
        let origin = Origin::new(address);
        let mut state = lock(&self.state);
        if self.needs_login {
            self.make_room_for_guest(&mut state);
        }
        if state.open.len() >= self.max {
            let Some(idlest) = self.idlest(&state) else {
                self.refused.increment();
                return None;
            };
            self.evicted.increment();
            // It doesn't count anymore, although it may take a moment to close.
            state.open.remove(&idlest);
            state.guests.remove(&idlest);
        }
        let id = state.next;
        state.next += 1;
        let waiting = Arc::new(Waiting::default());
        state.open.insert(id, Arc::clone(&waiting));
        if self.needs_login {
            state.guests.insert(id, origin);
        }
        Some(Slot {
            slots: Arc::clone(self),
            id,
            address,
            origin,
            accepted: time::Instant::now(),
            waiting,
        })
    }

    /// Closes a guest if there are too many. It is the oldest from the address that has the most of them, so
    /// nobody can push out the guests from other addresses.
    fn make_room_for_guest(&self, state: &mut State) {
        let max = MAX_GUESTS.min(self.max / 2).max(1);
        if state.guests.len() < max {
            return;
        }
        let mut counts: HashMap<Origin, usize> = HashMap::new();
        for origin in state.guests.values() {
            *counts.entry(*origin).or_default() += 1;
        }
        let most = counts.values().max().copied();
        let oldest = state.guests.iter();
        let oldest = oldest.map(|(id, origin)| (*id, counts[origin]));
        let mut oldest = oldest.filter(|(_, count)| Some(*count) == most);
        let Some((id, _)) = oldest.next() else {
            return;
        };
        state.guests.remove(&id);
        if let Some(waiting) = state.open.remove(&id) {
            *lock(&waiting.since) = Since::Evicted;
            waiting.evicted.notify_one();
            self.evicted_guests.increment();
        }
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
    address: IpAddr,
    origin: Origin,
    accepted: time::Instant,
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

    /// Returns the address of the client.
    pub const fn address(&self) -> IpAddr {
        self.address
    }

    /// Returns where the client connects from, for counting.
    pub const fn origin(&self) -> Origin {
        self.origin
    }

    /// Returns when the connection was accepted.
    pub const fn accepted(&self) -> time::Instant {
        self.accepted
    }

    /// Says that the client has logged in. Returns false if it was evicted before that.
    pub fn leave_guests(&self) -> bool {
        lock(&self.slots.state).guests.remove(&self.id).is_some()
    }

    /// Says that the client has to log in again.
    pub fn join_guests(&self) {
        let mut state = lock(&self.slots.state);
        // Not if it is evicted already.
        if state.open.contains_key(&self.id) && !state.guests.contains_key(&self.id) {
            self.slots.make_room_for_guest(&mut state);
            state.guests.insert(self.id, self.origin);
        }
    }

    /// Waits until the connection has to make room for another.
    pub async fn evicted(&self) {
        self.waiting.evicted.notified().await;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = lock(&self.slots.state);
        state.open.remove(&self.id);
        state.guests.remove(&self.id);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, thread::sleep, time::Duration};

    use super::{MAX_GUESTS, Slots};

    const TIMEOUT: Duration = Duration::from_millis(10);

    fn address(number: u8) -> IpAddr {
        [10, 0, 0, number].into()
    }

    #[test]
    fn the_longest_idle_connection_makes_room() {
        let slots = Slots::new(3, TIMEOUT, false);
        let [working, first, second] = [(); 3].map(|()| slots.enter(address(1)).unwrap());
        assert!(working.begin());
        first.wait();
        sleep(TIMEOUT);
        second.wait();
        // Waiting on doesn't make it younger.
        first.wait();
        let new = slots.enter(address(1)).unwrap();
        assert!(!first.begin());
        assert!(second.begin() && working.begin());

        // None of the others has been idle for long enough.
        new.wait();
        assert!(slots.enter(address(1)).is_none());
        // The evicted one has no place to give back.
        drop(first);
        assert!(slots.enter(address(1)).is_none());
        drop(second);
        assert!(slots.enter(address(1)).is_some());
        assert_eq!(
            (slots.refused(), slots.evicted(), slots.evicted_guests()),
            (2, 1, 0)
        );
    }

    #[test]
    fn a_request_in_time_keeps_the_connection() {
        let slots = Slots::new(1, TIMEOUT, false);
        let only = slots.enter(address(1)).unwrap();
        only.wait();
        sleep(TIMEOUT);
        assert!(only.begin());
        assert!(slots.enter(address(1)).is_none());
        only.wait();
        assert!(slots.enter(address(1)).is_none());
    }

    #[test]
    fn guests_only_push_out_those_from_the_same_address() {
        let slots = Slots::new(1_000, TIMEOUT, true);
        let quiet = slots.enter(address(1)).unwrap();
        let client = slots.enter(address(2)).unwrap();
        assert!(client.leave_guests());
        let attackers: Vec<_> = (0..MAX_GUESTS * 3)
            .map(|_| slots.enter(address(2)).unwrap())
            .collect();
        let open: Vec<_> = attackers.iter().map(super::Slot::begin).collect();
        let evicted = MAX_GUESTS * 2 + 1;
        assert!(open[..evicted].iter().all(|is_open| !is_open));
        assert!(open[evicted..].iter().all(|is_open| *is_open));
        assert!(!attackers[0].leave_guests(), "it was evicted");
        assert!(quiet.begin() && client.begin());

        // An evicted one has no place to come back to.
        attackers[0].join_guests();
        assert!(!attackers[0].begin() && attackers[evicted].begin());
        // But one that has to log in again takes the place of a guest.
        client.join_guests();
        assert!(client.begin() && !attackers[evicted].begin());
        drop(attackers);
        drop(client);
        assert!(quiet.leave_guests());
        assert!(super::lock(&slots.state).guests.is_empty());
        assert_eq!(super::lock(&slots.state).open.len(), 1);
    }

    #[test]
    fn half_of_the_places_are_not_for_guests() {
        let slots = Slots::new(4, TIMEOUT, true);
        let guests = [1, 2, 3].map(|number| slots.enter(address(number)).unwrap());
        assert!(!guests[0].begin(), "the oldest of those with one each");
        assert!(guests[1].begin() && guests[2].begin());
        assert_eq!(
            (slots.refused(), slots.evicted(), slots.evicted_guests()),
            (0, 0, 1)
        );
    }
}
