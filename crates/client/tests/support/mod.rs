//! A real server that can be restarted, and a network that can fail.

use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use nova_engine::Engine;
use nova_server::{Monitor, Password, ServerLimits, serve_monitored};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

pub struct Server {
    pub address: SocketAddr,
    pub engine: Arc<Engine>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Server {
    pub async fn start(directory: &Path) -> Self {
        Self::start_at("127.0.0.1:0", directory, ServerLimits::default()).await
    }

    pub async fn start_at(address: &str, directory: &Path, limits: ServerLimits) -> Self {
        Self::start_with(address, directory, limits, None).await
    }

    pub async fn start_with(
        address: &str,
        directory: &Path,
        limits: ServerLimits,
        password: Option<&str>,
    ) -> Self {
        let listener = TcpListener::bind(address).await.unwrap();
        let engine = Arc::new(Engine::open(directory).unwrap());
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = oneshot::channel();
        let shared = Arc::clone(&engine);
        let password = password.map(|password| Password::new(password.to_owned()).unwrap());
        let task = tokio::spawn(async move {
            let monitor = Arc::new(Monitor::default());
            let stop = async {
                let _ = stopped.await;
                Ok(())
            };
            serve_monitored(listener, shared, limits, password.as_ref(), monitor, stop).await
        });
        Self {
            address,
            engine,
            shutdown,
            task,
        }
    }

    /// Stops the server and frees its directory and address.
    pub async fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }
}

/// What happens to an answer on its way to the client.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// The connection is closed instead.
    Cut,
    /// It never arrives, and the connection stays open.
    Hold,
    /// The server says that it has closed the connection before reading the request.
    Evict,
    /// The connection is closed instead, and new ones fail from then on.
    Break,
}

/// Passes everything on between clients and a server, until it is told to fail.
#[derive(Clone, Default)]
pub struct Network {
    /// How many answers still arrive before a fault, which happens once.
    fault: Arc<Mutex<Option<(usize, Fault)>>>,
    /// How many answers have arrived, without those to `PING` and `HELLO`.
    pub answers: Arc<AtomicUsize>,
    is_broken: Arc<AtomicBool>,
    pub connections: Arc<AtomicUsize>,
    pub most_connections: Arc<AtomicUsize>,
}

impl Network {
    /// Returns the network, and the address under which clients reach the server through it.
    pub async fn start(server: SocketAddr) -> (Self, String) {
        let network = Self::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let shared = network.clone();
        tokio::spawn(async move {
            loop {
                let (client, _) = listener.accept().await.unwrap();
                let network = shared.clone();
                tokio::spawn(async move {
                    let now = network.connections.fetch_add(1, Ordering::SeqCst) + 1;
                    network.most_connections.fetch_max(now, Ordering::SeqCst);
                    network.pass_on(client, server).await;
                    network.connections.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (network, address)
    }

    pub fn fail_after(&self, answers: usize, fault: Fault) {
        *self.fault.lock().unwrap() = Some((answers, fault));
    }

    /// Whether the fault has happened.
    pub fn has_failed(&self) -> bool {
        self.fault.lock().unwrap().is_none()
    }

    async fn pass_on(&self, client: TcpStream, server: SocketAddr) {
        if self.is_broken.load(Ordering::SeqCst) {
            return;
        }
        let Ok(server) = TcpStream::connect(server).await else {
            return;
        };
        let (mut from_client, mut to_client) = client.into_split();
        let (from_server, mut to_server) = server.into_split();
        let answers = async move {
            let mut lines = BufReader::new(from_server).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                // Every connection starts with these, which aren't what tests want to lose.
                let is_greeting = line == "PONG" || line.starts_with("HELLO ");
                match (!is_greeting).then(|| self.next_fault()).flatten() {
                    Some(Fault::Cut) => return,
                    Some(Fault::Evict) => {
                        let notice = b"ERR IDLE_TIMEOUT connection idle for too long\n";
                        let _ = to_client.write_all(notice).await;
                        return;
                    }
                    Some(Fault::Break) => return self.is_broken.store(true, Ordering::SeqCst),
                    Some(Fault::Hold) => std::future::pending().await,
                    None => {}
                }
                let sent = to_client.write_all(format!("{line}\n").as_bytes()).await;
                if sent.is_err() {
                    return;
                }
                if !is_greeting {
                    self.answers.fetch_add(1, Ordering::SeqCst);
                }
            }
        };
        tokio::select! {
            () = answers => {}
            _ = tokio::io::copy(&mut from_client, &mut to_server) => return,
        }
        // The client sees the end now. Closing a connection before everything was read can also destroy
        // answers that have arrived, and tests count those.
        let _ = tokio::io::copy(&mut from_client, &mut tokio::io::sink()).await;
    }

    fn next_fault(&self) -> Option<Fault> {
        let mut fault = self.fault.lock().unwrap();
        match &mut *fault {
            Some((0, _)) => fault.take().map(|(_, fault)| fault),
            Some((answers, _)) => {
                *answers -= 1;
                None
            }
            None => None,
        }
    }
}
