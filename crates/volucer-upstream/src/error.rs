//! What can go wrong on the way to an origin.
//!
//! The distinction the front-end needs is the same one [`volucer_fcgi::FcgiError`] makes, and it
//! exists for the same reason: a gateway has to choose between a 502 and a 504, and only the layer
//! that talked to the backend knows which failure a deadline produces. [`UpstreamError::is_timeout`]
//! is that knowledge, kept here rather than repeated in a front-end.
//!
//! [`volucer_fcgi::FcgiError`]: https://docs.rs/volucer-fcgi

/// A failure on the request's way to or from an origin.
#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    /// The configured origin is not usable. Reported at startup, not per request.
    #[error("{origin:?} is not a usable origin: {reason}")]
    InvalidOrigin { origin: String, reason: String },

    /// A CA certificate named for an `https:` origin could not be read.
    #[error("{path}: cannot read the CA certificate: {reason}")]
    Ca { path: String, reason: String },

    /// A client certificate or key named for an `https:` origin could not be used.
    #[error("{path}: cannot use the client certificate: {reason}")]
    ClientCert { path: String, reason: String },

    /// Nothing answered, or the connection failed. This is the 502.
    #[error("the origin is unreachable: {0}")]
    Unreachable(String),

    /// The origin was reached and refused every ALPN protocol this end offered.
    ///
    /// Its own variant rather than an [`UpstreamError::Unreachable`] string, because a protocol
    /// switch needs to recognise it: a hop that offers only `h2` cannot carry an HTTP/1.1 upgrade,
    /// and the answer is [`UpstreamError::UpgradeOverHttp2`] — a configuration fix — rather than a
    /// 502 blaming a network that is working.
    #[error("the origin {origin} refused every protocol this server offered in ALPN")]
    NoSharedAlpn { origin: String },

    #[error("the request to the origin could not be built: {0}")]
    BadRequest(String),

    /// A protocol switch can only be carried over HTTP/1.1, and this hop refused to speak it.
    ///
    /// **Not a `BadRequest`, and not a `BadResponse`**, because both of those blame a message. This
    /// blames the *hop*: the request was well-formed and the origin may be perfectly healthy. What
    /// happened is that this server writes HTTP/1.1's `Connection: upgrade`, so a switch takes a
    /// connection whose handshake offers `http/1.1` alone — and the origin answered ALPN with
    /// `no_application_protocol`, meaning it will only ever speak HTTP/2. RFC 8441's extended
    /// `CONNECT` is the sole way a WebSocket may be switched over HTTP/2, and it is not implemented
    /// towards an origin.
    ///
    /// Sending the HTTP/1.1 form down an h2 connection instead would not work either: `hyper`'s h2
    /// client strips `Upgrade` and `Connection` before the origin sees them, and an origin cannot
    /// answer `101` in HTTP/2, so the client would receive an ordinary `200` page — or a `400` —
    /// instead of a socket, with no server-side symptom explaining why.
    ///
    /// The front-end answers `502` with this text. There is **no configuration fix** for an origin
    /// that genuinely speaks nothing but HTTP/2, and saying so is better than naming a key that
    /// would not help. A deployment whose origin merely *prefers* HTTP/2 needs nothing: a switch
    /// takes a connection of its own whose handshake offers `http/1.1` beside `h2`, so ALPN agrees
    /// and the switch is carried.
    #[error(
        "the origin {origin} refused `http/1.1` in ALPN, so it will only speak HTTP/2 — and a \
         protocol switch cannot be carried over HTTP/2 (RFC 8441's `CONNECT` is not implemented \
         towards an origin)"
    )]
    UpgradeOverHttp2 { origin: String },

    #[error("the origin's response is unusable: {0}")]
    BadResponse(String),

    /// The origin was reached but did not answer in time. This is the 504.
    #[error("the origin did not answer in time")]
    Timeout,

    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl UpstreamError {
    /// Whether the origin was reached but did not answer in time.
    ///
    /// The distinction between a 502 and a 504, decided where it is known. A TLS handshake that
    /// times out is a `TimedOut` i/o error and is deliberately *not* a timeout here: a handshake
    /// that never completed means the origin is not serving, which is what a 502 says.
    pub fn is_timeout(&self) -> bool {
        matches!(self, UpstreamError::Timeout)
    }

    /// Whether the origin could not be *reached* at all, as opposed to reached and unusable.
    ///
    /// Its own predicate because a gRPC failure has to distinguish the two and the 502/504 split does
    /// not need to: the gRPC status mapping sends an unreachable origin to
    /// `UNAVAILABLE`, which the specification defines as *transient* and which is the code a client
    /// is allowed to retry, while an origin that answered badly is `INTERNAL` and is not. A mapping
    /// that used `is_timeout` for this would call a refused connection `INTERNAL` and a retrying
    /// client would never retry.
    ///
    /// A `BadResponse` is deliberately *not* unreachable: the origin answered, so the failure is the
    /// origin's rather than the network's, and that is exactly the distinction a client acts on.
    ///
    /// [`UpstreamError::UpgradeOverHttp2`] and [`UpstreamError::NoSharedAlpn`] are **not**
    /// unreachable either, and for the same kind of reason: both are configuration answers rather
    /// than transport failures. The first is never sent to the network at all, and the second is a
    /// handshake that failed because the two ends were told to speak different protocols — a retry
    /// repeats it until an operator changes a key. So a gRPC client is told `INTERNAL`, which is
    /// correct, because retrying cannot help.
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            UpstreamError::Unreachable(_) | UpstreamError::Timeout | UpstreamError::Io(_)
        )
    }
}

impl From<hyper_util::client::legacy::Error> for UpstreamError {
    fn from(source: hyper_util::client::legacy::Error) -> Self {
        // **A TLS handshake that found no shared ALPN protocol is its own variant**, and the one
        // place that matters is a protocol switch: an origin that offers only `h2` cannot carry an
        // HTTP/1.1 upgrade, and the caller has to answer with the fix rather than with a 502 that
        // blames the network. Rustls' own error is boxed inside the client's by the time it
        // arrives, so the marker is matched on the rendered chain — see `no_shared_protocol_marker`.
        if is_no_shared_protocol(&source) {
            return UpstreamError::NoSharedAlpn {
                origin: source.to_string(),
            };
        }
        // The client's own error type carries the cause as its source; `to_string` renders both,
        // which is what belongs in a log line and in the 502 the operator reads.
        UpstreamError::Unreachable(source.to_string())
    }
}

/// Whether a client error's cause chain is rustls reporting no shared ALPN protocol.
///
/// **A string match, and the only one in this crate**, because the alternative is a second error
/// type threaded through `hyper-util`'s `Connect` contract: the connector's error is the only one a
/// caller sees, and rustls' own has been boxed by the time it arrives — and the connector's `Debug`
/// is the only thing that renders its source, which is why the search walks
/// [`std::error::Error::source`] rather than formatting the error this function was handed.
/// [`no_shared_protocol_marker`] is pinned by `tests/tls.rs`, so a rustls release that rewords it
/// fails a test rather than a deployment.
fn is_no_shared_protocol(source: &hyper_util::client::legacy::Error) -> bool {
    let mut cause = Some(source as &(dyn std::error::Error + 'static));
    while let Some(error) = cause {
        if error.to_string().contains(no_shared_protocol_marker()) {
            return true;
        }
        cause = error.source();
    }
    false
}

/// The text a rustls **client** renders when the peer refused every protocol it offered.
///
/// A server that has ALPN configured and finds no match sends `no_application_protocol`
/// (`server/hs.rs`), and the client's own error is
/// `AlertReceived(AlertDescription::NoApplicationProtocol)` — which `Display`s as
/// "received fatal alert: NoApplicationProtocol". The client-side `NoApplicationProtocol` variant
/// is only raised for QUIC (`client/hs.rs`), so matching on *that* text would never fire for a TLS
/// hop; this is the marker that actually appears.
fn no_shared_protocol_marker() -> &'static str {
    "NoApplicationProtocol"
}

impl From<hyper::Error> for UpstreamError {
    fn from(source: hyper::Error) -> Self {
        UpstreamError::Unreachable(source.to_string())
    }
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, UpstreamError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_deadline_is_a_timeout() {
        // A 504 is a specific claim about the origin: it was reached and stayed silent. A
        // handshake that timed out means the origin is not serving at all, which is a 502.
        assert!(UpstreamError::Timeout.is_timeout());
        assert!(!UpstreamError::Unreachable("connection refused".into()).is_timeout());
        assert!(!UpstreamError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "handshake"
        ))
        .is_timeout());
    }

    #[test]
    fn messages_name_what_to_look_at() {
        let err = UpstreamError::InvalidOrigin {
            origin: "https://1.2.3.4".into(),
            reason: "the CA could not be read".into(),
        };
        assert!(err.to_string().contains("https://1.2.3.4"), "{err}");
        assert!(err.to_string().contains("CA"), "{err}");
    }
}
