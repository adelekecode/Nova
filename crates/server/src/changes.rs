//! The turns of commands that change what the database keeps: deletions, and rules for retention and rollups.
//!
//! Each needs a thread for as long as it takes, which is long when it waits for the disk. Any number of clients can send
//! them, so only a few run at once. Those that wait for their turn have no thread, and count as reads that wait do.
//!
//! Rules and deletions have turns of their own, so that deletions that wait for the disk never hold up a rule. A shorter
//! retention can be what makes room there.

use std::{
    collections::BTreeMap,
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use nova_engine::{DeleteRequest, Engine, EngineError};
use nova_protocol::{DeleteCommand, DeleteTarget};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    task,
};

use crate::{
    SharedEngine,
    commands::Refusal,
    monitor::Monitor,
    waiting::{Asked, WaitingReads, Waits},
};

/// How many changes of rules run at once. All of them need the log in turn, so more would hardly be faster.
const RULE_TURNS: usize = 2;

/// The turns of all clients.
#[derive(Debug)]
pub struct Changes {
    /// There is a single turn. Whoever has it carries out all deletions that wait, since storing many takes hardly
    /// longer than storing one.
    deletions: Arc<Semaphore>,
    waiting: Arc<WaitingDeletions>,
    rules: Arc<Semaphore>,
    /// Closed when the server stops, which ends the wait of those without a turn.
    stopping: Semaphore,
    /// How much memory those that wait can take, together with reads that do.
    max_waiting: usize,
}

impl Changes {
    pub fn new(max_waiting_bytes: usize) -> Self {
        Self {
            deletions: Arc::new(Semaphore::new(1)),
            waiting: Arc::default(),
            rules: Arc::new(Semaphore::new(RULE_TURNS)),
            stopping: Semaphore::new(0),
            max_waiting: WaitingReads::share(max_waiting_bytes),
        }
    }

    /// Refuses all that wait for their turn. Those that have one still end.
    pub fn stop(&self) {
        self.stopping.close();
    }

    /// Changes a rule on a thread of its own when it is its turn, in the order in which they came. There is no limit to
    /// how long one waits, as a client that sends many wants all of them carried out.
    pub async fn change_rule<A, T>(
        &self,
        asked: A,
        (engine, monitor): (&SharedEngine, &Monitor),
        work: impl FnOnce(&Engine, A) -> T + Send + 'static,
    ) -> Result<T, Refusal>
    where
        A: Asked + Send + 'static,
        T: Send + 'static,
    {
        let turn = if let Ok(turn) = Arc::clone(&self.rules).try_acquire_owned() {
            turn
        } else {
            let _waits = self.wait(&asked, monitor)?;
            tokio::select! {
                biased;
                // It is never given, only closed.
                _ = self.stopping.acquire() => return Err(stopping()),
                turn = Arc::clone(&self.rules).acquire_owned() => turn.map_err(|_| stopping())?,
            }
        };
        let engine = Arc::clone(engine);
        let running = task::spawn_blocking(move || {
            // It lasts as long as the thread, also if the connection ends before.
            let _turn = turn;
            work(&engine, asked)
        });
        Ok(running
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic())))
    }

    /// Deletes points, together with all other deletions that wait when it is the turn of one of them. There is no limit
    /// to how long one waits. If this is dropped before that, nothing is deleted.
    pub async fn delete(
        &self,
        asked: DeleteCommand,
        (engine, monitor): (&SharedEngine, &Monitor),
    ) -> Result<(), Refusal> {
        let (answer, mut answered) = oneshot::channel();
        if let Ok(turn) = Arc::clone(&self.deletions).try_acquire_owned() {
            let _place = self.waiting.enter(request_of(asked), answer);
            self.delete_waiting(turn, engine);
            return outcome(answered.await);
        }
        let _waits = self.wait(&asked, monitor)?;
        let place = self.waiting.enter(request_of(asked), answer);
        tokio::select! {
            biased;
            // Another client had the turn, and took this one along.
            result = &mut answered => return outcome(result),
            _ = self.stopping.acquire() => {
                if place.leave() {
                    return Err(stopping());
                }
                // It is being carried out.
            }
            turn = Arc::clone(&self.deletions).acquire_owned() => {
                self.delete_waiting(turn.map_err(|_| stopping())?, engine);
            }
        }
        outcome(answered.await)
    }

    /// Carries out all deletions that wait, on a thread that goes on if this connection ends.
    fn delete_waiting(&self, turn: OwnedSemaphorePermit, engine: &SharedEngine) {
        let (engine, waiting) = (Arc::clone(engine), Arc::clone(&self.waiting));
        task::spawn_blocking(move || {
            // The next turn begins once all of these have their answer.
            let _turn = turn;
            let (requests, answers): (Vec<_>, Vec<_>) = waiting.take().into_values().unzip();
            if requests.is_empty() {
                return;
            }
            for (answer, result) in answers.into_iter().zip(engine.delete_many(requests)) {
                // The client may be gone.
                let _ = answer.send(result);
            }
        });
    }

    /// Counts the memory of a command until it no longer waits.
    fn wait<'a>(&self, asked: &impl Asked, monitor: &'a Monitor) -> Result<Waits<'a>, Refusal> {
        let limit = monitor.pressure.shared_bytes(self.max_waiting);
        monitor.waiting_reads.enter(asked.heap_bytes(), limit)
    }

    #[cfg(test)]
    pub const fn turns(&self) -> [&Arc<Semaphore>; 2] {
        [&self.deletions, &self.rules]
    }
}

type Answer = oneshot::Sender<Result<(), EngineError>>;

/// The deletions that nobody carries out yet, by their number, which is the order in which they came.
#[derive(Debug, Default)]
struct WaitingDeletions {
    /// The next number, and those that wait.
    places: Mutex<(u64, Places)>,
    /// How often some were carried out together.
    #[cfg(test)]
    rounds: std::sync::atomic::AtomicUsize,
}

type Places = BTreeMap<u64, (DeleteRequest, Answer)>;

impl WaitingDeletions {
    fn lock(&self) -> MutexGuard<'_, (u64, Places)> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self, request: DeleteRequest, answer: Answer) -> Place<'_> {
        let mut waiting = self.lock();
        let number = waiting.0;
        waiting.0 += 1;
        waiting.1.insert(number, (request, answer));
        Place {
            waiting: self,
            number,
        }
    }

    fn take(&self) -> Places {
        #[cfg(test)]
        self.rounds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        mem::take(&mut self.lock().1)
    }
}

/// The place of a deletion among those that wait. Without it, the deletion isn't carried out, unless that has begun.
struct Place<'a> {
    waiting: &'a WaitingDeletions,
    number: u64,
}

impl Place<'_> {
    /// Returns whether it was still waiting.
    fn leave(&self) -> bool {
        self.waiting.lock().1.remove(&self.number).is_some()
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.leave();
    }
}

fn request_of(DeleteCommand { target, start, end }: DeleteCommand) -> DeleteRequest {
    match target {
        DeleteTarget::Series(series) => DeleteRequest::Series { series, start, end },
        DeleteTarget::Matching(selector) => DeleteRequest::Matching {
            selector,
            start,
            end,
        },
    }
}

/// Returns the answer to a deletion.
fn outcome(
    answered: Result<Result<(), EngineError>, oneshot::error::RecvError>,
) -> Result<(), Refusal> {
    let mut refusal = match answered {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => Refusal::for_admin(error),
        Err(_) => Refusal::new("IO", "the server failed while it carried out this deletion"),
    };
    if refusal.code == "IO" {
        refusal
            .message
            .push_str("; in rare cases, the deletion takes effect after all, at the latest when the server starts the next time");
    }
    Err(refusal)
}

fn stopping() -> Refusal {
    Refusal::new(
        "IO",
        "the server is shutting down, and this command was not carried out",
    )
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, atomic::Ordering::Relaxed},
        time::Duration,
    };

    use nova_protocol::{DeleteCommand, DeleteTarget};
    use tokio::{
        io::AsyncWriteExt,
        time::{sleep, timeout},
    };

    use super::RULE_TURNS;
    use crate::{
        ServerLimits,
        testing::{TestServer, line, until},
    };

    /// Four deletions wait, as while the disk doesn't keep up. What can free space still runs.
    #[tokio::test]
    async fn deletions_that_wait_hold_up_nothing_else() {
        let mut server = TestServer::start(ServerLimits::default());
        let [deletions, _] = server.services.changes.turns().map(Arc::clone);
        let turns = deletions.acquire_owned().await.unwrap();
        let mut waiting = Vec::new();
        for number in 1..=4 {
            let mut client = server.connect(1024);
            client.write_all(b"WRITE cpu 1 1\n").await.unwrap();
            assert_eq!(line(&mut client).await, "OK\n");
            client.write_all(b"DELETE cpu 0 9\n").await.unwrap();
            waiting.push(client);
            until("they are counted", || {
                server.monitor.waiting_reads.state().0 >= number * 32
            })
            .await;
        }
        let mut other = server.connect(1024);
        for command in [
            "RETENTION SET cpu 1d",
            "ROLLUP SET cpu EVERY 1m AS short",
            "ROLLUP REMOVE short",
            "RETENTION REMOVE cpu",
            "WRITE mem 1 1",
        ] {
            other
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            assert_eq!(line(&mut other).await, "OK\n", "{command}");
        }
        other.write_all(b"QUERY cpu 0 9\n").await.unwrap();
        assert!(line(&mut other).await.starts_with("SERIES 1"));

        drop(turns);
        for client in &mut waiting {
            assert_eq!(line(client).await, "OK\n");
        }
        assert_eq!(server.monitor.waiting_reads.state(), (0, 0));
        let turns = server.services.changes.turns();
        until("all turns are free", || {
            turns.map(|turns| turns.available_permits()) == [1, RULE_TURNS]
        })
        .await;
    }

    /// Each gets an answer of its own. One that is given up meanwhile isn't carried out.
    #[tokio::test]
    async fn deletions_that_wait_are_carried_out_together() {
        let mut server = TestServer::start(ServerLimits::default());
        let mut writer = server.connect(1024);
        for name in ["a", "b", "c", "d"] {
            for time in 1..=3 {
                let write = format!("WRITE {name} {time} 1\n");
                writer.write_all(write.as_bytes()).await.unwrap();
                assert_eq!(line(&mut writer).await, "OK\n");
            }
        }
        let [deletions, _] = server.services.changes.turns().map(Arc::clone);
        let turn = deletions.acquire_owned().await.unwrap();
        let before = server_rounds(&server);
        let mut waiting = Vec::new();
        for command in [
            "DELETE a 1 1",
            "DELETE b 3 2",
            "DELETE MATCHING c 2 9",
            "DELETE a 3 3",
        ] {
            let mut client = server.connect(1024);
            let count = server.services.changes.waiting.lock().1.len();
            client
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            until("it waits", || {
                server.services.changes.waiting.lock().1.len() > count
            })
            .await;
            waiting.push(client);
        }
        let command = DeleteCommand {
            target: DeleteTarget::Series("d".parse().unwrap()),
            start: 0,
            end: 9,
        };
        let database = (&server.services.engine, &*server.services.monitor);
        let given_up = server.services.changes.delete(command, database);
        assert!(timeout(Duration::from_millis(10), given_up).await.is_err());
        assert_eq!(server.services.changes.waiting.lock().1.len(), 4);
        drop(turn);
        for (client, expected) in
            waiting
                .iter_mut()
                .zip(["OK\n", "ERR INVALID_RANGE", "OK\n", "OK\n"])
        {
            let answer = line(client).await;
            assert!(answer.starts_with(expected), "{answer}");
        }
        assert_eq!(server_rounds(&server), before + 1);
        for (name, count) in [("a", 1), ("b", 3), ("c", 1), ("d", 3)] {
            let points = server.services.engine.range(&name.parse().unwrap(), 0, 9);
            assert_eq!(points.unwrap().len(), count, "{name}");
        }
    }

    fn server_rounds(server: &TestServer) -> usize {
        server.services.changes.waiting.rounds.load(Relaxed)
    }

    #[tokio::test]
    async fn commands_that_wait_have_a_limit() {
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 2048,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let [_, rules] = server.services.changes.turns().map(Arc::clone);
        let turns = rules.acquire_many_owned(2).await.unwrap();
        let request = format!("RETENTION SET cpu{{host=\"{}\"}} 1d\n", "a".repeat(200));
        let mut waiting = Vec::new();
        let refusal = loop {
            let mut client = server.connect(1024);
            client.write_all(request.as_bytes()).await.unwrap();
            let before = server.monitor.waiting_reads.state();
            until("it waits or is refused", || {
                server.monitor.waiting_reads.state() != before
            })
            .await;
            if server.monitor.waiting_reads.state().1 > 0 {
                break line(&mut client).await;
            }
            waiting.push(client);
        };
        assert!(
            refusal.starts_with("ERR MEMORY_LIMIT there is no room"),
            "{refusal}"
        );
        assert!((2..=8).contains(&waiting.len()), "{}", waiting.len());
        drop(turns);
        for client in &mut waiting {
            assert_eq!(line(client).await, "OK\n");
        }
    }

    /// Those without a turn are refused at once, and one that has started ends as usual.
    #[tokio::test]
    async fn a_server_that_stops_answers_those_that_wait() {
        let mut server = TestServer::start(ServerLimits::default());
        let [deletions, _] = server.services.changes.turns().map(Arc::clone);
        let turns = deletions.acquire_owned().await.unwrap();
        let mut client = server.connect(1024);
        client.write_all(b"DELETE cpu 0 9\n").await.unwrap();
        until("it waits", || server.monitor.waiting_reads.state().0 > 0).await;
        sleep(Duration::from_millis(20)).await;
        server.stop();
        let answer = line(&mut client).await;
        assert!(
            answer.starts_with("ERR IO the server is shutting down"),
            "{answer}"
        );
        drop(turns);
    }
}
