//! Messages of replication on a connection.

use anyhow::bail;
use nova_replication::{Message, decode, encode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How much is read at once.
const READ_BYTES: usize = 64 * 1024;

/// Reads messages. Waiting for the next one can be cancelled without losing anything.
pub struct Messages<R> {
    reader: R,
    input: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Messages<R> {
    /// Begins with what was read already.
    pub const fn new(reader: R, input: Vec<u8>) -> Self {
        Self { reader, input }
    }

    /// Returns the next message, or `None` if the other side closed the connection between two.
    pub async fn next(&mut self) -> anyhow::Result<Option<Message>> {
        loop {
            if let Some((message, used)) = decode(&self.input)? {
                self.input.drain(..used);
                return Ok(Some(message));
            }
            self.input.reserve(READ_BYTES);
            if self.reader.read_buf(&mut self.input).await? == 0 {
                if self.input.is_empty() {
                    return Ok(None);
                }
                bail!("the connection ended in the middle of a message");
            }
        }
    }
}

/// Sends one message. This can't be cancelled, as a part of it could be sent.
pub async fn send(writer: &mut (impl AsyncWrite + Unpin), message: &Message) -> anyhow::Result<()> {
    let mut bytes = Vec::new();
    encode(message, &mut bytes);
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
