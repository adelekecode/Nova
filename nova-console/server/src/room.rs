//! The memory for answers: while they arrive from a database, while they are built, and until whoever asked has taken
//! them. There is a limit for each database and one for all together, both in bytes.
//!
//! What the system itself keeps for a connection isn't counted, which can be a few megabytes for each.

use std::{
    fs,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::http::StatusCode;
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use crate::error::{ApiError, ApiResult};

const MIB: usize = 1024 * 1024;
/// Memory is counted in pieces of this size.
const PIECE: usize = 1024;
/// Smaller ones aren't counted, as every connection has buffers of about this size. So most questions go on while there
/// is no room for larger answers.
const SMALL: usize = 256 * 1024;
/// So many answers of one database can be sent in parts at the same time. So small ones don't add up either, and one
/// account can't fill the room of all with answers that it takes slowly.
const SENT_AT_ONCE: usize = 16;
/// How much more is taken at once while an answer arrives.
const STEP: usize = MIB;
/// How long an answer waits for others to make room.
const PATIENCE: Duration = Duration::from_secs(3);
/// Answers can use this part of the memory together: one in so many bytes. Most of it is for the databases, which run
/// in the same container.
const PART: u64 = 8;
const LEAST: usize = 256 * MIB;
const MOST: usize = 1024 * MIB;
/// For what the console asks by itself, such as for alerts. So it never depends on the answers of others.
const CONSOLE: usize = 64 * MIB;
/// How long an answer waits when it is the next to get memory, in halves of `PATIENCE`. Others of its database give up
/// after two halves, and then it has what they had. For the memory of all, it can be another two halves until those
/// that were next in their own databases give up as well. Without a difference, all could give up at the same moment.
const OWN_TURN: u32 = 3;
const TURN_OF_ALL: u32 = 5;
const CONSOLE_PATIENCE: Duration = Duration::from_secs(30);
/// The largest answer that a database gives needs this while it is read.
const LEAST_SHARE: usize = 128 * MIB;

/// Memory that several answers share.
struct Space {
    pieces: Arc<Semaphore>,
    /// Of the answer that gets the next pieces if there are too few.
    turn: Mutex<()>,
    /// How long the one whose turn it is waits, in halves of the usual time.
    halves: u32,
}

impl Space {
    fn new(pieces: usize, halves: u32) -> Arc<Self> {
        Arc::new(Self {
            pieces: Arc::new(Semaphore::new(pieces)),
            turn: Mutex::new(()),
            halves,
        })
    }

    /// Takes more pieces, or returns nothing if there are none for a while.
    ///
    /// Answers take their memory in steps, so each of several can have a part and wait for the rest. If they all gave
    /// up at the same time, none would ever arrive. So one of them waits longer than the others, and gets what they had.
    async fn take(&self, more: u32, patience: Duration) -> Option<OwnedSemaphorePermit> {
        if let Ok(taken) = Arc::clone(&self.pieces).try_acquire_many_owned(more) {
            return Some(taken);
        }
        let _turn = timeout(patience, self.turn.lock()).await.ok()?;
        let taken = Arc::clone(&self.pieces).acquire_many_owned(more);
        timeout(patience * self.halves / 2, taken).await.ok()?.ok()
    }
}

struct Room {
    all: Arc<Space>,
    share: usize,
    patience: Duration,
}

static ROOM: OnceLock<Room> = OnceLock::new();

/// Sets the memory for all answers together, before the first one.
pub fn set(bytes: usize) {
    let _ = ROOM.set(Room::new(bytes));
}

/// A part of the memory of this machine or container, and what was found out about that.
pub fn choose() -> (usize, Option<u64>) {
    let memory = usable_memory(Path::new("/"));
    (part_of(memory), memory)
}

fn part_of(memory: Option<u64>) -> usize {
    let part = memory.map_or(0, |memory| memory / PART);
    usize::try_from(part).unwrap_or(MOST).clamp(LEAST, MOST)
}

impl Room {
    fn new(bytes: usize) -> Self {
        Self {
            all: Space::new(bytes / PIECE, TURN_OF_ALL),
            // One database can't take the room of all others.
            share: (bytes / 4).max(LEAST_SHARE.min(bytes)) / PIECE,
            patience: PATIENCE,
        }
    }
}

fn room() -> &'static Room {
    ROOM.get_or_init(|| Room::new(LEAST))
}

/// What the answers of one database can use.
#[derive(Clone)]
pub struct Share {
    own: Arc<Space>,
    all: Arc<Space>,
    pieces: usize,
    sent: Arc<Semaphore>,
    patience: Duration,
}

impl Default for Share {
    fn default() -> Self {
        Self::of(room())
    }
}

impl Share {
    /// What the console asks by itself, for all databases together.
    pub fn of_console() -> &'static Self {
        static SHARE: OnceLock<Share> = OnceLock::new();
        SHARE.get_or_init(|| {
            Self::of(&Room {
                patience: CONSOLE_PATIENCE,
                ..Room::new(CONSOLE)
            })
        })
    }

    fn of(room: &Room) -> Self {
        Self {
            own: Space::new(room.share, OWN_TURN),
            all: Arc::clone(&room.all),
            pieces: room.share,
            sent: Arc::new(Semaphore::new(SENT_AT_ONCE)),
            patience: room.patience,
        }
    }

    /// Nothing yet, for an answer that begins.
    pub fn begin(&self) -> Held {
        Held {
            share: self.clone(),
            permits: None,
            pieces: 0,
        }
    }
}

/// The memory of one answer. It is given back when this is dropped.
pub struct Held {
    share: Share,
    permits: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    pieces: usize,
}

impl Held {
    /// One of the answers of its database that are sent at the same time.
    pub async fn place(&self) -> ApiResult<OwnedSemaphorePermit> {
        let place = Arc::clone(&self.share.sent).acquire_owned();
        match timeout(self.share.patience, place).await {
            Ok(Ok(place)) => Ok(place),
            _ => Err(busy(OWN_ANSWERS)),
        }
    }

    /// Makes sure that an answer can use so many bytes, all in all. Waits a moment if there is no room.
    pub async fn hold(&mut self, bytes: usize) -> ApiResult<()> {
        if bytes <= SMALL || bytes <= self.pieces * PIECE {
            return Ok(());
        }
        let needed = bytes.div_ceil(PIECE);
        if needed > self.share.pieces {
            return Err(too_large());
        }
        // In steps, so that an answer that arrives in many parts doesn't come here for each.
        let wanted = needed.next_multiple_of(STEP / PIECE);
        let wanted = wanted.min(self.share.pieces);
        let more = u32::try_from(wanted - self.pieces).map_err(|_| too_large())?;
        let patience = self.share.patience;
        let Some(own) = self.share.own.take(more, patience).await else {
            return Err(busy(OWN_ANSWERS));
        };
        let Some(all) = self.share.all.take(more, patience).await else {
            return Err(busy(
                "Our server is sending many large answers at the moment. Please try again in a moment.",
            ));
        };
        match &mut self.permits {
            Some((held_own, held_all)) => {
                held_own.merge(own);
                held_all.merge(all);
            }
            None => self.permits = Some((own, all)),
        }
        self.pieces = wanted;
        Ok(())
    }

    /// Gives back what isn't needed any more.
    pub fn shrink(&mut self, bytes: usize) {
        let needed = if bytes <= SMALL {
            0
        } else {
            bytes.div_ceil(PIECE)
        };
        if needed == 0 {
            (self.permits, self.pieces) = (None, 0);
        } else if needed < self.pieces
            && let Some((own, all)) = &mut self.permits
        {
            drop(own.split(self.pieces - needed));
            drop(all.split(self.pieces - needed));
            self.pieces = needed;
        }
    }
}

const OWN_ANSWERS: &str = "Other large answers of this database are still on their way. Please try again once they arrived.";

fn busy(message: &str) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "BUSY", message)
}

/// For an answer that is larger than any can be.
pub fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "RESULT_LIMIT",
        "The answer is too large. Ask for one value \"every\" few minutes, for a shorter time, or for fewer series. In \
         a table, each row repeats the labels of its series.",
    )
}

/// How many bytes this process can use, or `None` if the system isn't Linux: the memory of the machine, or less in a
/// container with a limit.
fn usable_memory(root: &Path) -> Option<u64> {
    let total = fs::read_to_string(root.join("proc/meminfo")).ok()?;
    let total = total
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let total: u64 = total.trim().strip_suffix(" kB")?.parse().ok()?;
    // Without a limit, the file has the word `max` or a number beyond any memory.
    let limits = [
        "sys/fs/cgroup/memory.max",
        "sys/fs/cgroup/memory/memory.limit_in_bytes",
    ];
    let limits = limits.into_iter().filter_map(|file| {
        fs::read_to_string(root.join(file))
            .ok()?
            .trim()
            .parse()
            .ok()
    });
    Some(limits.fold(total.saturating_mul(1024), u64::min))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_is_a_part_of_the_memory() {
        let gib = 1 << 30;
        for (memory, expected) in [
            (None, 256),
            (Some(gib / 2), 256),
            (Some(2 * gib), 256),
            (Some(4 * gib), 512),
            (Some(8 * gib), 1024),
            (Some(64 * gib), 1024),
        ] {
            assert_eq!(part_of(memory), expected * MIB, "{memory:?}");
        }
        assert_eq!(Room::new(256 * MIB).share, 128 * 1024);
        assert_eq!(Room::new(1024 * MIB).share, 256 * 1024);
        // Never more than there is.
        assert_eq!(Room::new(16 * MIB).share, 16 * 1024);
    }

    #[test]
    fn the_memory_is_that_of_the_container() {
        let root = std::env::temp_dir().join(format!("nova-room-{}", uuid::Uuid::new_v4()));
        let cgroup = root.join("sys/fs/cgroup");
        fs::create_dir_all(root.join("proc")).unwrap();
        fs::create_dir_all(&cgroup).unwrap();
        assert_eq!(usable_memory(&root), None);
        fs::write(
            root.join("proc/meminfo"),
            "MemTotal:  2048 kB\nMemFree: 1 kB\n",
        )
        .unwrap();
        assert_eq!(usable_memory(&root), Some(2048 * 1024));
        for (limit, expected) in [("max\n", 2048 * 1024), ("4096\n", 4096)] {
            fs::write(cgroup.join("memory.max"), limit).unwrap();
            assert_eq!(usable_memory(&root), Some(expected));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn large_answers_wait_for_each_other_and_small_ones_dont() {
        // Each database can use 128 MiB, and all together 256.
        let mut room = Room::new(256 * MIB);
        room.patience = Duration::from_millis(200);
        let (first, second, third) = (Share::of(&room), Share::of(&room), Share::of(&room));
        let code = |result: ApiResult<()>| result.unwrap_err().code;

        let mut one = first.begin();
        one.hold(100 * MIB).await.unwrap();
        // Of the same database.
        assert_eq!(code(first.begin().hold(30 * MIB).await), "BUSY");
        let mut two = second.begin();
        two.hold(128 * MIB).await.unwrap();
        // There is room for this one in the share of its database, but not in all.
        assert_eq!(code(third.begin().hold(30 * MIB).await), "BUSY");
        third.begin().hold(SMALL).await.unwrap();
        assert_eq!(code(third.begin().hold(129 * MIB).await), "RESULT_LIMIT");

        // What failed holds nothing, and what isn't needed any more has room for others.
        one.shrink(10 * MIB);
        first.begin().hold(118 * MIB).await.unwrap();
        third.begin().hold(100 * MIB).await.unwrap();
        one.hold(20 * MIB).await.unwrap();
        one.shrink(SMALL);
        drop(two);
        assert_eq!(room.all.pieces.available_permits(), 256 * 1024);
        assert_eq!(first.own.pieces.available_permits(), 128 * 1024);

        // One that waits goes on as soon as there is room.
        one.hold(128 * MIB).await.unwrap();
        let mut next = first.begin();
        let (waited, ()) = tokio::join!(next.hold(MIB), async {
            tokio::time::sleep(room.patience / 4).await;
            drop(one);
        });
        waited.unwrap();
    }

    #[tokio::test]
    async fn of_answers_that_hold_each_other_up_one_arrives() {
        // Of one database, and of several that only share the room of all.
        for databases in [1, 4] {
            let mut room = Room::new(16 * MIB);
            room.patience = Duration::from_millis(200);
            let shares: Vec<_> = (0..databases).map(|_| Share::of(&room)).collect();
            let answers = (0..4).map(|index| {
                let mut held = shares[index % databases].begin();
                async move {
                    // They all have a part now, and none can have the rest.
                    held.hold(4 * MIB).await.unwrap();
                    tokio::task::yield_now().await;
                    let has_arrived = held.hold(12 * MIB).await.is_ok();
                    // Whoever gives up is a moment later in making room, as it can be on another thread.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    has_arrived
                }
            });
            let arrived = futures_util::future::join_all(answers).await;
            assert!(arrived.contains(&true), "{databases}");
            assert_eq!(room.all.pieces.available_permits(), 16 * 1024);
        }
    }

    /// As it is while the console runs: in many small steps, and on several threads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn of_many_large_answers_one_arrives() {
        for databases in [1, 4, 12] {
            let mut room = Room::new(16 * MIB);
            room.patience = Duration::from_millis(100);
            let shares: Vec<_> = (0..databases).map(|_| Share::of(&room)).collect();
            let answers: Vec<_> = (0..12)
                .map(|index| {
                    let mut held = shares[index % databases].begin();
                    tokio::spawn(async move {
                        for step in 1..=12 {
                            held.hold(step * MIB).await.ok()?;
                            tokio::task::yield_now().await;
                        }
                        Some(())
                    })
                })
                .collect();
            let mut arrived = 0;
            for answer in answers {
                arrived += usize::from(answer.await.unwrap().is_some());
            }
            assert!(arrived > 0, "{databases}");
            assert_eq!(room.all.pieces.available_permits(), 16 * 1024);
        }
    }
}
