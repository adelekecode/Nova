//! The turns of commands that change what the database keeps: deletions, and rules for retention and rollups.
//!
//! Each needs a thread for as long as it takes, which is long when it waits for the disk. Any number of clients can send
//! them, so only a few run at once. Those that wait for their turn have no thread, and count as reads that wait do.

use std::sync::Arc;

use nova_engine::Engine;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task,
};

use crate::{
    SharedEngine,
    commands::Refusal,
    monitor::Monitor,
    waiting::{Asked, WaitingReads},
};

/// How many of a kind run at once. All of them need the log in turn, so more would hardly be faster.
const TURNS: usize = 2;

/// Commands that share their turns.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// These wait while the disk doesn't keep up.
    Deletion,
    /// These have turns of their own, so that deletions that wait for the disk never hold them up. A shorter retention
    /// can be what makes room there.
    Rule,
}

/// The turns of all clients.
#[derive(Debug)]
pub struct Changes {
    deletions: Arc<Semaphore>,
    rules: Arc<Semaphore>,
    /// Closed when the server stops, which ends the wait of those without a turn.
    stopping: Semaphore,
    /// How much memory those that wait can take, together with reads that do.
    max_waiting: usize,
}

impl Changes {
    pub fn new(max_waiting_bytes: usize) -> Self {
        Self {
            deletions: Arc::new(Semaphore::new(TURNS)),
            rules: Arc::new(Semaphore::new(TURNS)),
            stopping: Semaphore::new(0),
            max_waiting: WaitingReads::share(max_waiting_bytes),
        }
    }

    /// Refuses all that wait for their turn. Those that have one still end.
    pub fn stop(&self) {
        self.stopping.close();
    }

    /// Carries out a command on a thread of its own when it is its turn. Those of a kind run in the order in which they
    /// came. There is no limit to how long one waits, as a client that sends many wants all of them carried out.
    pub async fn run<A, T>(
        &self,
        kind: Kind,
        asked: A,
        (engine, monitor): (&SharedEngine, &Monitor),
        work: impl FnOnce(&Engine, A) -> T + Send + 'static,
    ) -> Result<T, Refusal>
    where
        A: Asked + Send + 'static,
        T: Send + 'static,
    {
        let turn = self.wait_for_turn(kind, &asked, monitor).await?;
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

    async fn wait_for_turn(
        &self,
        kind: Kind,
        asked: &impl Asked,
        monitor: &Monitor,
    ) -> Result<OwnedSemaphorePermit, Refusal> {
        let turns = self.turns(kind);
        if let Ok(turn) = Arc::clone(turns).try_acquire_owned() {
            return Ok(turn);
        }
        let limit = monitor.pressure.shared_bytes(self.max_waiting);
        let _waits = monitor.waiting_reads.enter(asked.heap_bytes(), limit)?;
        tokio::select! {
            biased;
            // It is never given, only closed.
            _ = self.stopping.acquire() => Err(stopping()),
            turn = Arc::clone(turns).acquire_owned() => turn.map_err(|_| stopping()),
        }
    }

    pub const fn turns(&self, kind: Kind) -> &Arc<Semaphore> {
        match kind {
            Kind::Deletion => &self.deletions,
            Kind::Rule => &self.rules,
        }
    }
}

fn stopping() -> Refusal {
    Refusal::new(
        "IO",
        "the server is shutting down, and this command was not carried out",
    )
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use tokio::{io::AsyncWriteExt, time::sleep};

    use super::{Kind, TURNS};
    use crate::{
        ServerLimits,
        testing::{TestServer, line, until},
    };

    /// Four deletions wait, two of them with a turn, as while the disk doesn't keep up. What can free space still runs.
    #[tokio::test]
    async fn deletions_that_wait_hold_up_nothing_else() {
        let mut server = TestServer::start(ServerLimits::default());
        let deletions = Arc::clone(server.services.changes.turns(Kind::Deletion));
        let turns = deletions.acquire_many_owned(2).await.unwrap();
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
        assert_eq!(
            server
                .services
                .changes
                .turns(Kind::Deletion)
                .available_permits(),
            TURNS
        );
    }

    #[tokio::test]
    async fn commands_that_wait_have_a_limit() {
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 2048,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let rules = Arc::clone(server.services.changes.turns(Kind::Rule));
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
        let deletions = Arc::clone(server.services.changes.turns(Kind::Deletion));
        let turns = deletions.acquire_many_owned(2).await.unwrap();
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
