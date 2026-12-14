//! How the benchmark uses the client library.

use std::{net::SocketAddr, time::Duration};

use anyhow::Context;
use nova_client::Options;
use nova_server::Password;

/// Describes how to connect to a server. Every client has a connection of its own.
///
/// Nothing is repeated, and no connection is opened again. Both would hide a failure, and would look like a
/// slow answer. The client also waits for as long as the server needs, and limits requests no more than the
/// server does.
pub fn options(address: SocketAddr, password: Option<&Password>) -> Options {
    let options = Options::new(address.to_string())
        .max_connections(1)
        .reconnect(false)
        .answer_timeout(Duration::MAX)
        .max_request_bytes(usize::MAX);
    match password {
        Some(password) => options.password(password.reveal()),
        None => options,
    }
}

pub struct ServerInfo {
    /// Version, commit, compiler, profile, and settings, as the server reports them.
    pub build: String,
    pub points: usize,
}

/// Describes the first server, with the points of all shards.
pub async fn server_info(servers: &[Options]) -> anyhow::Result<ServerInfo> {
    let (first, others) = servers.split_first().context("there is no server")?;
    let mut info = shard_info(first).await?;
    for server in others {
        info.points += shard_info(server).await?.points;
    }
    Ok(info)
}

async fn shard_info(server: &Options) -> anyhow::Result<ServerInfo> {
    let info = server.clone().connect().await?.info().await?;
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
