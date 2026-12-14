//! The connection to a server.

use anyhow::Context;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};

pub struct ClientConnection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl ClientConnection {
    pub async fn connect(address: &str) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(address)
            .await
            .with_context(|| connection_hint(address))?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
        })
    }

    pub async fn send(&mut self, command: &str) -> anyhow::Result<String> {
        self.writer.write_all(command.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;

        let mut response = String::new();
        let bytes = self.reader.read_line(&mut response).await?;
        anyhow::ensure!(bytes > 0, "connection closed by server");
        Ok(response.trim_end().to_owned())
    }
}

pub fn connection_hint(address: &str) -> String {
    format!(
        "could not connect to Nova at {address}\n\n\
         Start the server in another terminal:\n  \
         cargo run -p nova-server\n\n\
         Or point the CLI at a running server:\n  \
         nova-cli --address <host:port>"
    )
}
