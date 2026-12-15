//! How the benchmark uses the client library.

use std::{net::SocketAddr, time::Duration};

use anyhow::Context;
use nova_client::{Encryption, Options};
use nova_server::Password;

/// A server to measure.
#[derive(Clone)]
pub struct Server {
    pub address: SocketAddr,
    pub password: Option<Password>,
    /// Whether and how to encrypt the connections.
    pub encryption: Option<Encryption>,
}

impl Server {
    /// Describes how the client library connects to it. Every client has a connection of its own.
    ///
    /// Nothing is repeated, and no connection is opened again. Both would hide a failure, and would look like a
    /// slow answer. The client also waits for as long as the server needs, and limits requests no more than the
    /// server does.
    pub fn options(&self) -> Options {
        let options = Options::new(self.address.to_string())
            .max_connections(1)
            .reconnect(false)
            .answer_timeout(Duration::MAX)
            .max_request_bytes(usize::MAX);
        let options = match &self.encryption {
            Some(encryption) => options.encryption(encryption.clone()),
            None => options,
        };
        match &self.password {
            Some(password) => options.password(password.reveal()),
            None => options,
        }
    }
}

pub struct ServerInfo {
    /// Version, commit, compiler, profile, and settings, as the server reports them.
    pub build: String,
    pub points: usize,
}

/// Describes the first server, with the points of all shards.
pub async fn server_info(servers: &[Server]) -> anyhow::Result<ServerInfo> {
    let (first, others) = servers.split_first().context("there is no server")?;
    let mut info = shard_info(first).await?;
    for server in others {
        info.points += shard_info(server).await?.points;
    }
    Ok(info)
}

async fn shard_info(server: &Server) -> anyhow::Result<ServerInfo> {
    let info = server.options().connect().await?.info().await?;
    // What comes after these depends on the data.
    let build = info.iter().take_while(|(name, _)| name != "metrics");
    let build: Vec<_> = build
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let points = info.iter().find(|(name, _)| name == "points");
    let (_, points) = points.context("the server did not report how many points it has")?;
    Ok(ServerInfo {
        build: build.join(" "),
        points: points.parse()?,
    })
}
