//! Points that are stored together.

use nova_types::{Point, SeriesKey};

use crate::{
    Error,
    requests::{EncodedPoint, Requests},
};

/// Points for [`Client::write_batch`](crate::Client::write_batch), which the server stores completely or not at
/// all. Create one with [`Client::batch`](crate::Client::batch).
///
/// It holds the finished request, so nothing has to be prepared when it is sent.
#[derive(Debug)]
pub struct Batch(Requests);

impl Batch {
    pub(crate) const fn new(max_request_bytes: usize) -> Self {
        Self(Requests::new(max_request_bytes))
    }

    /// Adds a point.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TooLarge`] if the point has no room, and leaves the batch as it was. A batch is limited
    /// by [`Options::max_request_bytes`](crate::Options::max_request_bytes), and by the 16 KiB that it can take
    /// in the server's log.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "like all functions that take a point"
    )]
    pub fn add(&mut self, series: &SeriesKey, point: Point) -> Result<(), Error> {
        self.0.add_to_batch(&EncodedPoint::new(series, &point))
    }

    pub(crate) const fn requests(&self) -> &Requests {
        &self.0
    }
}
