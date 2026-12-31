//! What a peer can do wrong, and which of the two ways a refusal has to happen.
//!
//! The distinction this module exists to keep is not "bad vs. worse"; it is **who has to be told**.
//! A handshake that is refused is refused with an HTTP status, because there is still an HTTP
//! connection to answer on and the client's own error message will quote it. A connection that is
//! closed is closed with a WebSocket close code, because the peer is past HTTP and a close code is
//! the only vocabulary left.
//!
//! Collapsing the two produces the failure that makes a protocol bug look like a client bug: a
//! server that answers a bad `Sec-WebSocket-Key` by closing a socket that was never upgraded leaves
//! the client with a connection that ends, no status, and nothing to log.

use http::StatusCode;

/// A refused opening handshake.
///
/// Every variant carries the status it must be answered with, because RFC 6455 §4.2.2 assigns them
/// and a caller that chose for itself would drift: `400` for the request's own syntax, `426` for a
/// version that is not 13, and `403` for a policy refusal — the last being the only one an
/// application chooses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandshakeError {
    /// The request did not ask for a WebSocket at all.
    #[error("the request is not a WebSocket upgrade: {0}")]
    NotAnUpgrade(String),

    /// `Sec-WebSocket-Version` is absent or is not `13`.
    ///
    /// The only variant that must be answered with an `Upgrade` header naming the version this
    /// server does speak, which is what makes a client retry rather than report a failure.
    #[error("this server speaks WebSocket version 13, and the request asked for {asked:?}")]
    UnsupportedVersion { asked: String },

    /// `Sec-WebSocket-Key` is absent, is not 16 decoded bytes, or is not base64.
    ///
    /// Checked rather than ignored even though the accept value is derived from whatever the client
    /// sent: the key's shape is the client's proof that it is a WebSocket client rather than a
    /// request that happens to carry headers, and a proxy sitting in front of two servers needs the
    /// nonce to be unique to notice a replayed handshake.
    #[error("Sec-WebSocket-Key is unusable: {reason}")]
    BadKey { reason: String },

    /// A subprotocol the server does not implement was the only one offered, or none was offered
    /// while the route requires one.
    #[error("no subprotocol in common: the client offered {offered:?}, the route requires {}", required.join(", "))]
    NoSubprotocol {
        offered: Vec<String>,
        required: Vec<String>,
    },

    /// The browser's `Origin` is not allowed to open this endpoint (cross-site WebSocket
    /// hijacking protection).
    #[error("the Origin {origin:?} may not open this WebSocket endpoint")]
    ForbiddenOrigin {
        /// The `Origin` header the request carried.
        origin: String,
    },

    /// The site's connection cap is already reached.
    ///
    /// A policy refusal rather than a failure: the server is healthy and this client may retry. It
    /// is a `503` with `Retry-After` rather than a `403`, because the client did nothing wrong.
    #[error("the site is at its WebSocket cap of {limit} connections")]
    AtCapacity { limit: usize },
}

impl HandshakeError {
    /// The status this refusal must be answered with.
    ///
    /// `is_capacity` is a separate question from the status because the answer also gets a
    /// `Retry-After` header, and a caller reading the status alone would have to match on the
    /// variant to know that.
    pub fn status(&self) -> StatusCode {
        match self {
            HandshakeError::NotAnUpgrade(_) => StatusCode::BAD_REQUEST,
            HandshakeError::UnsupportedVersion { .. } => StatusCode::UPGRADE_REQUIRED,
            HandshakeError::BadKey { .. } => StatusCode::BAD_REQUEST,
            HandshakeError::NoSubprotocol { .. } => StatusCode::BAD_REQUEST,
            HandshakeError::ForbiddenOrigin { .. } => StatusCode::FORBIDDEN,
            HandshakeError::AtCapacity { .. } => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// The close code a failure ends a connection with.
///
/// Named constants rather than bare integers at each call site, because the difference between
/// `1002` and `1011` is a claim about *whose fault it was* that a client's reconnect policy reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum CloseCode {
    /// 1000 — the connection completed what it was for.
    Normal = 1000,
    /// 1001 — the server is going away. A client should reconnect, deliberately.
    GoingAway = 1001,
    /// 1002 — a frame broke the protocol. The peer must not retry the same bytes.
    Protocol = 1002,
    /// 1007 — a text frame was not valid UTF-8.
    InvalidPayload = 1007,
    /// 1008 — a policy refusal, e.g. the application rejected the connection at open.
    Policy = 1008,
    /// 1009 — a message or frame exceeded its configured bound.
    TooBig = 1009,
    /// 1011 — the server failed, or could not keep up with this connection's outbound queue.
    ///
    /// The overflow case: a client that does not read must not be allowed to grow a queue until the
    /// process runs out of memory, so the queue is bounded and its bound is enforced by closing with
    /// this code. `1011` rather than `1008` because the *server* chose the bound.
    Internal = 1011,
}

impl CloseCode {
    /// The numeric code, as it appears on the wire.
    pub fn as_u16(self) -> u16 {
        self as u16
    }

    /// Whether a peer may retry after receiving this code.
    ///
    /// True for the codes that describe a condition rather than a malformed conversation: a
    /// reconnect after `1001` or `1011` is reasonable, and after `1002` it is not.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            CloseCode::Normal | CloseCode::GoingAway | CloseCode::Internal
        )
    }
}

/// A frame read from, or refused by, a connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The two reserved bits were set and no extension was negotiated, so the frame cannot be read.
    ///
    /// RFC 6455 §5.2 makes this a hard failure: an extension the peer thinks it negotiated changes
    /// what the payload bytes mean, so reading them anyway would be reading a different protocol.
    #[error("a frame set a reserved bit, but no extension was negotiated")]
    ReservedBits,

    /// An opcode this crate does not implement.
    #[error("opcode {opcode:#04x} is not one this server implements")]
    UnknownOpcode { opcode: u8 },

    /// A control frame was fragmented, or carried more than 125 bytes.
    #[error(
        "a control frame must be unfragmented and at most 125 bytes, and this one was {reason}"
    )]
    BadControlFrame { reason: String },

    /// A continuation arrived with nothing to continue, or a new data frame arrived mid-message.
    #[error("fragmentation is wrong: {reason}")]
    BadFragmentation { reason: String },

    /// A client's frame was not masked. RFC 6455 §5.1 requires every client frame to be masked, and
    /// the requirement exists precisely so that a server cannot be tricked into interpreting frames
    /// injected by an intermediary that cannot compute the mask.
    #[error("a frame from the client was not masked")]
    Unmasked,

    /// A frame's declared length exceeded `max_frame_bytes`, or a message's total exceeded
    /// `max_message_bytes`.
    #[error("{limit_name} is {limit} bytes and the peer sent {got}")]
    TooLarge {
        limit_name: &'static str,
        limit: usize,
        got: u64,
    },

    /// A text frame's payload was not valid UTF-8, or a close frame's reason was not.
    #[error("{reason}")]
    InvalidUtf8 { reason: String },

    /// The peer's frame announced a length that cannot fit in a `usize` on this platform, or that
    /// plus the bytes already buffered would.
    #[error("a frame declared a length of {declared} bytes, which cannot be held here")]
    LengthOverflow { declared: u64 },

    /// An I/O failure while reading or writing.
    #[error("{0}")]
    Io(String),
}

impl From<FrameError> for std::io::Error {
    /// Turn a framing failure into an i/o error, for the places that write a socket.
    ///
    /// Deliberately a `new(InvalidData, ...)` rather than an `ErrorKind` per variant: the caller that
    /// converts is the one that has already decided a connection is ending, and the sentence it needs
    /// is the variant's own message rather than a kind a reader has to map back.
    fn from(error: FrameError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
    }
}

impl FrameError {
    /// The close code this failure ends the connection with.
    ///
    /// The mapping is the one RFC 6455 §7.4.1 assigns, with `1011` reserved for an I/O failure: a
    /// socket that died mid-frame is the server's condition to report, not the peer's fault to
    /// attribute.
    pub fn close_code(&self) -> CloseCode {
        match self {
            FrameError::ReservedBits
            | FrameError::UnknownOpcode { .. }
            | FrameError::BadControlFrame { .. }
            | FrameError::BadFragmentation { .. }
            | FrameError::Unmasked => CloseCode::Protocol,
            FrameError::TooLarge { .. } => CloseCode::TooBig,
            FrameError::InvalidUtf8 { .. } => CloseCode::InvalidPayload,
            FrameError::LengthOverflow { .. } => CloseCode::TooBig,
            FrameError::Io(_) => CloseCode::Internal,
        }
    }

    /// Whether the connection may still be written to after this failure.
    ///
    /// A protocol failure must still produce a close frame — RFC 6455 §7.1.7 requires the *failing*
    /// side to send one so the peer knows what happened — while an I/O failure cannot, because the
    /// thing that would carry the close frame is what broke. Answering `true` for `Io` would make
    /// every write after a reset an error to be logged, which is noise.
    pub fn is_writable(&self) -> bool {
        !matches!(self, FrameError::Io(_))
    }
}

/// The outcome a close handshake had.
///
/// Three states rather than "closed": a peer that answered the close frame completed the handshake
/// and one that did not abandoned it, and the difference is what tells an operator whether clients
/// are disconnecting properly or being cut off by a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseInitiator {
    /// This side sent the close frame first.
    Server,
    /// The peer sent the close frame first.
    Peer,
    /// The transport ended without a close frame, in either direction.
    Transport,
}

/// Convenience alias for the handshake's result.
pub type HandshakeResult<T> = Result<T, HandshakeError>;

/// Convenience alias for a frame's result.
pub type FrameResult<T> = Result<T, FrameError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capacity_refusal_is_a_retry_and_a_policy_refusal_is_not() {
        // The distinction a client acts on: 503 says the server is fine and this may work later,
        // 403 says it will not. Both are refusals at the same point in the handshake.
        let capacity = HandshakeError::AtCapacity { limit: 10 };
        assert_eq!(capacity.status(), StatusCode::SERVICE_UNAVAILABLE);
        let no_subprotocol = HandshakeError::NoSubprotocol {
            offered: vec!["chat.v1".into()],
            required: vec!["chat.v2".into()],
        };
        assert_eq!(no_subprotocol.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_version_refusal_names_the_version_that_would_work() {
        // `426` is only useful because it pairs with an `Upgrade` header, and a client that gets a
        // bare `400` here reports "unsupported browser" rather than retrying with version 13.
        let error = HandshakeError::UnsupportedVersion { asked: "8".into() };
        assert_eq!(error.status(), StatusCode::UPGRADE_REQUIRED);
        assert!(error.to_string().contains("13"), "{error}");
    }

    #[test]
    fn every_frame_failure_has_a_close_code_that_describes_it() {
        assert_eq!(
            FrameError::Unmasked.close_code(),
            CloseCode::Protocol,
            "an unmasked client frame is a protocol violation, not the peer's policy"
        );
        assert_eq!(
            FrameError::TooLarge {
                limit_name: "max_frame_bytes",
                limit: 1024,
                got: 2048
            }
            .close_code(),
            CloseCode::TooBig
        );
        assert_eq!(
            FrameError::InvalidUtf8 {
                reason: "bad continuation".into()
            }
            .close_code(),
            CloseCode::InvalidPayload
        );
    }

    #[test]
    fn an_io_failure_is_the_one_failure_that_cannot_be_answered() {
        // Every other failure must still be *sent* to the peer before the socket closes, so that the
        // close code reaches it. An I/O failure cannot be, and pretending otherwise makes every
        // write after a reset an error to log.
        assert!(!FrameError::Io("connection reset".into()).is_writable());
        assert!(FrameError::Unmasked.is_writable());
        assert!(FrameError::ReservedBits.is_writable());
    }

    #[test]
    fn only_the_codes_that_describe_a_condition_are_retryable() {
        assert!(CloseCode::GoingAway.is_retryable());
        assert!(CloseCode::Internal.is_retryable());
        assert!(!CloseCode::Protocol.is_retryable());
        assert!(!CloseCode::Policy.is_retryable());
    }
}
