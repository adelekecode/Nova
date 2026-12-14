//! A connection to a Nova server.

use std::{net::SocketAddr, sync::OnceLock};

use anyhow::{Context, ensure};
use nova_server::Password;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};

/// What a server that this program didn't start needs, if anything.
pub static PASSWORD: OnceLock<Password> = OnceLock::new();

pub struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    response: String,
}

impl Connection {
    pub async fn open(address: SocketAddr) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(address)
            .await
            .with_context(|| format!("failed to connect to {address}"))?;
        stream.set_nodelay(true)?;
        let (reader, writer) = stream.into_split();
        let mut connection = Self {
            reader: BufReader::new(reader),
            writer,
            response: String::new(),
        };
        if let Some(password) = PASSWORD.get() {
            let login = format!("AUTH {}\n", password.reveal());
            let response = connection.request(&login).await?;
            ensure!(response == "OK", "the login failed: {response}");
        }
        Ok(connection)
    }

    /// Sends a newline-terminated command and waits for the response line.
    pub async fn request(&mut self, command: &str) -> anyhow::Result<&str> {
        self.writer.write_all(command.as_bytes()).await?;
        self.response.clear();
        let read = self.reader.read_line(&mut self.response).await?;
        ensure!(read > 0, "server closed the connection");
        Ok(self.response.trim_end())
    }
}

pub struct ServerInfo {
    /// Version, commit, compiler, and profile, as the server reports them.
    pub build: String,
    pub points: usize,
}

/// Describes the server at the first address, with the points of all shards.
pub async fn server_info(addresses: &[SocketAddr]) -> anyhow::Result<ServerInfo> {
    let (&first, others) = addresses.split_first().context("there is no server")?;
    let mut info = shard_info(first).await?;
    for &address in others {
        info.points += shard_info(address).await?.points;
    }
    Ok(info)
}

async fn shard_info(address: SocketAddr) -> anyhow::Result<ServerInfo> {
    let mut connection = Connection::open(address).await?;
    let response = connection.request("INFO\n").await?;
    let (build, counts) = response
        .strip_prefix("INFO ")
        .and_then(|info| info.split_once(" metrics="))
        .with_context(|| format!("unexpected INFO response: {response}"))?;
    let points = counts
        .split_once("points=")
        .context("INFO response has no point count")?
        .1
        .parse()?;
    Ok(ServerInfo {
        build: build.to_owned(),
        points,
    })
}
