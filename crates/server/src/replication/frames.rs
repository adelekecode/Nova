//! Messages of replication on a connection.

use anyhow::bail;
use nova_replication::{JoinRequest, Message, decode, encode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::commands::one_line;

/// How much is read at once.
const READ_BYTES: usize = 64 * 1024;
/// How many characters are kept of a name that another server gives itself. Names of machines have up to 255.
const MAX_NAME_CHARACTERS: usize = 256;
/// How many characters are kept of what another server says, such as why it refuses something.
const MAX_TEXT_CHARACTERS: usize = 2048;

/// Returns what another server said as one line, and only its start if it is very long. It goes into the log, the status,
/// and answers to clients, and stays in memory.
pub fn heard(text: String) -> String {
    shorten(text, MAX_TEXT_CHARACTERS)
}

fn shorten(mut text: String, most: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(most) {
        text.truncate(end);
        text.push_str("...");
        // Otherwise, it would keep the memory of all of it.
        text.shrink_to_fit();
    }
    one_line(text)
}

/// Shortens the texts in a message, which can have any characters.
fn tidy(message: Message) -> Message {
    match message {
        Message::Join(join) => Message::Join(JoinRequest {
            name: shorten(join.name, MAX_NAME_CHARACTERS),
            ..join
        }),
        Message::Successor {
            stream,
            terms,
            name,
        } => Message::Successor {
            stream,
            terms,
            name: shorten(name, MAX_NAME_CHARACTERS),
        },
        Message::Refused { refusal, text } => Message::Refused {
            refusal,
            text: heard(text),
        },
        Message::Diverged { terms, text } => Message::Diverged {
            terms,
            text: heard(text),
        },
        message => message,
    }
}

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
                return Ok(Some(tidy(message)));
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

#[cfg(test)]
mod tests {
    use nova_replication::{Refusal, ServerId, StreamId, TermId, Terms};

    use super::*;

    async fn arrived(message: Message) -> Message {
        let mut bytes = Vec::new();
        encode(&message, &mut bytes);
        let mut messages = Messages::new(&bytes[..], Vec::new());
        messages.next().await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn what_another_server_says_is_one_line_that_is_not_long() {
        let text = "no\nstate: ready\r\u{1b}[2J\u{2028}é".to_owned();
        let expected = "no\\nstate: ready\\r\\u{1b}[2J\\u{2028}é";
        let refusal = Refusal::Failed;
        let refused = Message::Refused { refusal, text };
        let Message::Refused { text, .. } = arrived(refused).await else {
            panic!("another message arrived");
        };
        assert_eq!(text, expected);

        let terms = Terms::first(TermId::from_bytes([7; 16]));
        let text = "é".repeat(500_000);
        let Message::Diverged { text, .. } = arrived(Message::Diverged { terms, text }).await
        else {
            panic!("another message arrived");
        };
        assert_eq!(text, "é".repeat(MAX_TEXT_CHARACTERS) + "...");
        assert!(text.capacity() < 10_000);
    }

    #[tokio::test]
    async fn the_name_of_a_replica_is_one_line_that_is_not_long() {
        for (name, expected) in [
            ("db-1.example.com".to_owned(), "db-1.example.com".to_owned()),
            ("a\nstate: ready".to_owned(), "a\\nstate: ready".to_owned()),
            ("x".repeat(256), "x".repeat(256)),
            ("x".repeat(257), "x".repeat(256) + "..."),
        ] {
            let join = JoinRequest {
                server: ServerId::from_bytes([7; 16]),
                name,
                stream: StreamId::NONE,
                last: None,
                newest_record: 0,
                wants_copy: false,
            };
            let Message::Join(join) = arrived(Message::Join(join)).await else {
                panic!("another message arrived");
            };
            assert_eq!(join.name, expected);
        }
    }
}
