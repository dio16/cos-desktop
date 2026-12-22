//! Byte-oriented transport boundary.
//!
//! The client owns protocol encoding, frame-size policy and recovery; a
//! transport only moves encoded frames. This keeps `CosClient` independent of
//! any concrete transport (fixture, loopback HTTP or a future adapter).

/// Transport-level failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// The peer is gone or the transport was closed.
    #[error("transport disconnected")]
    Disconnected,
    /// The Runtime rejected the presented credential (HTTP 401).
    #[error("transport unauthorized")]
    Unauthorized,
    /// The principal is authenticated but not permitted (HTTP 403).
    #[error("transport forbidden")]
    Forbidden,
    /// The bounded receive queue overflowed; the stream must be cancelled.
    #[error("receive queue overflow")]
    QueueOverflow,
    /// I/O failure with a safe message.
    #[error("transport i/o failure: {0}")]
    Io(String),
}

/// A duplex byte transport for encoded protocol frames.
pub trait Transport: Send {
    /// Bind the actual close-only publication fence before the first observation.
    fn bind_observation_control(&mut self, control: crate::ObservationControl);

    /// Server identity verified by the trusted adapter, not inferred from Hello.
    /// Unsupported/unverified adapters return None and cannot publish.
    fn authenticated_server(&self) -> Option<desktop_protocol::ServerId> {
        None
    }

    /// Fetch the authenticated Desktop catalog document.
    ///
    /// A transport without an authenticated catalog read refuses explicitly;
    /// fixture/scripted transports never synthesize a catalog.
    fn fetch_catalog(
        &mut self,
    ) -> Result<crate::protocol_transport::CatalogDocument, TransportError> {
        Err(TransportError::Io(
            "catalog fetch is unsupported by this transport".to_owned(),
        ))
    }

    /// No authenticated evidence endpoint means no measurement.
    fn fetch_measurement(
        &mut self,
        _target: &desktop_protocol::MeasurementTarget,
    ) -> Option<desktop_protocol::MeasurementDocument> {
        None
    }

    /// Fetch one bounded authenticated task history page.
    ///
    /// A transport without an authenticated history read refuses explicitly;
    /// fixture/scripted transports never synthesize a page.
    fn fetch_history(
        &mut self,
        _request: &crate::history::HistoryQuery,
    ) -> Result<crate::history::HistoryDocument, crate::history::HistoryFetchError> {
        Err(crate::history::HistoryFetchError::Unsupported)
    }

    /// Send one encoded frame.
    ///
    /// The call must enqueue bounded output and return without waiting on network
    /// or filesystem work: the owner wraps final command acceptance and its
    /// dispatch in one short boundary, which may only contain bounded work.
    fn send(&mut self, frame: Vec<u8>) -> Result<(), TransportError>;

    /// Receive one encoded frame if one is available.
    ///
    /// Returns `Ok(None)` when the receive queue is currently empty; this is not
    /// an error and never blocks.
    fn poll(&mut self) -> Result<Option<Vec<u8>>, TransportError>;

    /// Drop queued inbound frames, cancelling the current stream.
    fn reset_stream(&mut self);
}
