//! Collects points and sends them in batches.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nova_types::{Point, SeriesKey};
use tokio::{
    sync::{mpsc, oneshot},
    time::sleep,
};

use crate::{
    Client, Error, MAX_REQUESTS_AHEAD,
    requests::{EncodedPoint, Requests},
};

/// Most points that wait to be sent.
const MAX_WAITING_POINTS: usize = 8 * 1024;

/// Writes points in the background, in batches.
///
/// A batch is sent when it is full, or [a moment](crate::Options::batch_delay) after its first point. If
/// points arrive faster than the server stores them, [`Writer::write`] waits.
///
/// **Only [`Writer::flush`] says whether points were stored.** Once it has succeeded, the server has
/// confirmed every point before it. After it failed, any point since the last success may be missing. To be
/// sure, keep these and write them again, which is harmless under
/// [the same condition](crate::Options::repeat_writes) as repeating a write.
///
/// ```no_run
/// # async fn example(client: nova_client::Client) -> Result<(), Box<dyn std::error::Error>> {
/// use nova_client::Point;
///
/// let series = r#"cpu{host="web-01"}"#.parse()?;
/// let mut writer = client.writer();
/// for second in 0..3600 {
///     writer.write(&series, Point::new(second * 1000, 0.5)).await?;
/// }
/// writer.flush().await?;
/// # Ok(())
/// # }
/// ```
///
/// A dropped writer still sends what it was given, as long as the Tokio runtime goes on, but nobody learns
/// whether that worked.
#[derive(Debug)]
pub struct Writer {
    sender: mpsc::Sender<Message>,
    /// The first error since the last flush.
    failure: Arc<Mutex<Option<Error>>>,
    max_request_bytes: usize,
}

#[derive(Debug)]
enum Message {
    Point(EncodedPoint),
    /// Asks for an answer once everything before has been sent.
    Flush(oneshot::Sender<()>),
}

impl Writer {
    pub(crate) fn start(client: Client) -> Self {
        let (sender, receiver) = mpsc::channel(MAX_WAITING_POINTS);
        let failure = Arc::default();
        let max_request_bytes = client.options().max_request_bytes;
        tokio::spawn(run(client, receiver, Arc::clone(&failure)));
        Self {
            sender,
            failure,
            max_request_bytes,
        }
    }

    /// Adds a point. It is not stored yet when this returns.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TooLarge`] if the point doesn't fit in a request. If sending earlier points failed,
    /// this returns why, until [`Writer::flush`] is called. The point is not added then.
    pub async fn write(&mut self, series: &SeriesKey, point: Point) -> Result<(), Error> {
        if let Some(error) = &*lock(&self.failure) {
            return Err(error.clone());
        }
        let point = EncodedPoint::new(series, &point);
        // Points that don't fit are found here, where the caller knows which one it was.
        Requests::new(self.max_request_bytes).add(&point)?;
        self.send(Message::Point(point)).await
    }

    /// Sends what was added so far without waiting for more, and waits until it is stored.
    ///
    /// # Errors
    ///
    /// Returns the first error since the last call. The other points were sent anyway.
    pub async fn flush(&mut self) -> Result<(), Error> {
        let (sender, done) = oneshot::channel();
        self.send(Message::Flush(sender)).await?;
        done.await.map_err(|_| Error::Closed)?;
        // Nothing can interrupt this after the last wait, so the error can't get lost.
        lock(&self.failure).take().map_or(Ok(()), Err)
    }

    async fn send(&self, message: Message) -> Result<(), Error> {
        // The task only ends early if the runtime does.
        self.sender.send(message).await.map_err(|_| Error::Closed)
    }
}

async fn run(
    client: Client,
    mut receiver: mpsc::Receiver<Message>,
    failure: Arc<Mutex<Option<Error>>>,
) {
    let mut requests = Requests::new(client.options().max_request_bytes);
    while let Some(message) = receiver.recv().await {
        let flush = collect(&client, message, &mut receiver, &mut requests).await;
        if !requests.is_empty() {
            if let Err(error) = client.send_writes(&requests).await {
                lock(&failure).get_or_insert(error);
            }
            requests.clear();
        }
        if let Some(flush) = flush {
            // The caller may have stopped waiting.
            let _ = flush.send(());
        }
    }
}

/// Collects points until a batch is full, the time is over, or somebody waits for them. What has arrived
/// by then is included, up to the number of requests that are sent at once.
async fn collect(
    client: &Client,
    first: Message,
    receiver: &mut mpsc::Receiver<Message>,
    requests: &mut Requests,
) -> Option<oneshot::Sender<()>> {
    let delay = sleep(client.options().batch_delay);
    tokio::pin!(delay);
    let mut message = first;
    loop {
        match message {
            Message::Flush(flush) => return Some(flush),
            Message::Point(point) => requests
                .add(&point)
                .expect("points that don't fit in a request were refused before"),
        }
        if requests.len() > MAX_REQUESTS_AHEAD {
            return None;
        }
        message = if requests.len() > 1 {
            receiver.try_recv().ok()?
        } else {
            tokio::select! {
                biased;
                message = receiver.recv() => message?,
                () = &mut delay => return None,
            }
        };
    }
}

fn lock(failure: &Mutex<Option<Error>>) -> MutexGuard<'_, Option<Error>> {
    failure.lock().unwrap_or_else(PoisonError::into_inner)
}
