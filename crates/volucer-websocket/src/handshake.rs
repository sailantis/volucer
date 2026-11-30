//! The opening handshake: RFC 6455 §4, both halves.
//!
//! # What this module decides, and what it refuses to decide
//!
//! It decides **whether the bytes on the wire are a WebSocket handshake**, and it computes the one
//! value a client will check. It does *not* decide whether the request is allowed: which site, which
//! backend, whether the path is configured, whether the site is at its cap and whether a subprotocol
//! is acceptable are all questions about a deployment. [`Request::validate`] answers the protocol
//! question, and [`Request::accept`] takes the caller's policy answers as arguments rather than
//! reading them from anywhere.
//!
//! The split matters because the failure modes are different. A protocol failure is a `400` and the
//! client's own error message will quote it. A policy failure is `403` or `503` and is the
//! operator's business. A server that reported both as "refused" would send operators looking at
//! browsers for a configuration mistake.
//!
//! # The accept value is not a security decision
//!
//! `Sec-WebSocket-Accept` exists to prove that the peer understood the handshake rather than that a
//! cached response was replayed — it is SHA-1 over a nonce and a constant, and its security
//! properties are irrelevant to what WebSocket protects. That is why a small SHA-1 is the correct
//! implementation here and would not be for a signature (see this crate's manifest).

use http::header::{
    HeaderMap, HeaderValue, CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY,
    SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use http::Method;

use crate::base64;
use crate::error::{HandshakeError, HandshakeResult};

/// The GUID RFC 6455 §4.2.2 appends to the client's key before hashing.
///
/// Spelled once, here, because it appears in exactly one computation and a second spelling anywhere
/// else would produce an accept value no client accepts — with no server-side symptom at all.
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The only version this server speaks. RFC 6455 defines 13 and nothing else has ever shipped.
pub const VERSION: &str = "13";

/// The `Sec-WebSocket-Key` shape RFC 6455 §4.1 requires: 16 bytes, base64, which is 24 characters
/// ending in `==`.
const KEY_BYTES: usize = 16;

/// A validated opening handshake's request.
///
/// Built by [`Request::validate`], so a value of this type *is* the proof that the headers were
/// well-formed. [`Request::accept`] cannot fail for a protocol reason, which is what lets a caller
/// answer with a `101` without a second round of checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The `Sec-WebSocket-Key` text, exactly as received.
    ///
    /// Kept as text rather than as the 16 decoded bytes, because RFC 6455 §4.2.2 hashes the *text*:
    /// a server that re-encoded the decoded bytes would produce a different accept value for a key
    /// whose base64 had non-canonical trailing bits, and refuse a handshake that is only unusual.
    key: String,
    /// The subprotocols the client offered, in preference order, trimmed and de-duplicated.
    protocols: Vec<String>,
}

/// The response headers a granted handshake must carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accept {
    /// The value of `Sec-WebSocket-Accept`, ready to be inserted.
    pub accept: String,
    /// The subprotocol agreed, if the caller required one or one was negotiated.
    pub protocol: Option<String>,
}

impl Request {
    /// Check that these headers are a well-formed opening handshake.
    ///
    /// `method` is passed rather than assumed because RFC 6455 §4.1 requires `GET`: a `POST` that
    /// carried these headers is a client that will send a body, and a server that upgraded it would
    /// then read that body as frames.
    pub fn validate(method: &Method, headers: &HeaderMap) -> HandshakeResult<Request> {
        // Order matters, and it is the order of the client's own experience: "you did not ask for
        // this" is a different mistake from "you asked for it wrongly", and a client that gets the
        // second when it made the first is led to fix the wrong thing.
        if !has_token(headers, CONNECTION, "upgrade") || !has_token(headers, UPGRADE, "websocket") {
            return Err(HandshakeError::NotAnUpgrade(format!(
                "Connection must contain \"upgrade\" and Upgrade must be \"websocket\", and this \
                 request has Connection: {} and Upgrade: {}",
                header_text(headers, CONNECTION),
                header_text(headers, UPGRADE)
            )));
        }

        if *method != Method::GET {
            return Err(HandshakeError::NotAnUpgrade(format!(
                "the opening handshake is a GET in RFC 6455 §4.1, and this request is {method}"
            )));
        }

        match headers.get(SEC_WEBSOCKET_VERSION) {
            Some(value) if value.as_bytes() == VERSION.as_bytes() => {}
            other => {
                return Err(HandshakeError::UnsupportedVersion {
                    asked: other
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("<absent>")
                        .to_string(),
                })
            }
        }

        let key = headers
            .get(SEC_WEBSOCKET_KEY)
            .ok_or_else(|| HandshakeError::BadKey {
                reason: "the header is absent".to_string(),
            })?
            .to_str()
            .map_err(|_| HandshakeError::BadKey {
                reason: "the header is not visible ASCII".to_string(),
            })?
            .trim()
            .to_string();

        // The key is validated but **not** used to derive the accept value, because §4.2.2 hashes
        // the text. `trim` above matches what a client sending a compliant value cannot notice, and
        // what protects a server behind a proxy that added a space.
        let decoded = base64::decode(&key).map_err(|reason| HandshakeError::BadKey { reason })?;
        if decoded.len() != KEY_BYTES {
            return Err(HandshakeError::BadKey {
                reason: format!(
                    "it decodes to {} bytes and RFC 6455 §4.1 requires {KEY_BYTES}",
                    decoded.len()
                ),
            });
        }

        Ok(Request {
            key,
            protocols: offered_protocols(headers),
        })
    }

    /// The subprotocols the client offered, in the order it offered them.
    pub fn protocols(&self) -> &[String] {
        &self.protocols
    }

    /// Check the headers of RFC 8441's extended `CONNECT`, which has no `Upgrade` to check.
    ///
    /// # Why this is a separate entry point rather than a flag on [`Request::validate`]
    ///
    /// Because the two requests share almost nothing. An HTTP/1.1 opening handshake *is* an upgrade:
    /// `Connection: Upgrade`, `Upgrade: websocket`, `Sec-WebSocket-Version: 13`, a `GET`, and a
    /// `Sec-WebSocket-Key`. An RFC 8441 handshake has none of those:
    ///
    /// - the method is `CONNECT`, and RFC 7231 gives it no defined payload semantics;
    /// - the version is `13` **by definition** ? RFC 8441 ?5 says so, and there is no
    ///   `Sec-WebSocket-Version` header to read, so a missing version is not an error here;
    /// - `:protocol: websocket` and `:path` take the places `Upgrade` and the request target had, and
    ///   `hyper` has already turned `:protocol` into an extension by the time this is called.
    ///
    /// Only the key survives unchanged, and it has to: ?5 keeps `Sec-WebSocket-Accept` so that a
    /// cache or a proxy cannot mistake a granted switch for an ordinary `200` with an empty body.
    /// So the key is validated and the accept value computed exactly as before.
    ///
    /// A flag on `validate` would be a boolean that switched off four of its six checks, which is a
    /// function whose two modes share one line.
    pub fn validate_connect(headers: &HeaderMap) -> HandshakeResult<Request> {
        let key = headers
            .get(SEC_WEBSOCKET_KEY)
            .ok_or_else(|| HandshakeError::BadKey {
                reason: "the header is absent, and RFC 8441 ?5 keeps it: without it the granted \
                         switch could be mistaken for an ordinary 200"
                    .to_string(),
            })?
            .to_str()
            .map_err(|_| HandshakeError::BadKey {
                reason: "the header is not visible ASCII".to_string(),
            })?
            .trim()
            .to_string();

        let decoded = base64::decode(&key).map_err(|reason| HandshakeError::BadKey { reason })?;
        if decoded.len() != KEY_BYTES {
            return Err(HandshakeError::BadKey {
                reason: format!(
                    "it decodes to {} bytes and RFC 6455 ?4.1 requires {KEY_BYTES}",
                    decoded.len()
                ),
            });
        }

        Ok(Request {
            key,
            protocols: offered_protocols(headers),
        })
    }

    /// The accept value, computed from the key.
    ///
    /// Public mostly so a test can assert against RFC 6455's own example without going through
    /// [`Request::accept`]; every production caller should use `accept`.
    pub fn accept_value(&self) -> String {
        let mut digest = sha1_smol::Sha1::new();
        digest.update(self.key.as_bytes());
        digest.update(ACCEPT_GUID.as_bytes());
        base64::encode(&digest.digest().bytes())
    }

    /// The response headers for a granted handshake.
    ///
    /// `required` is the route's configured subprotocol list, in the operator's preference order.
    /// The negotiation is: the first required protocol the client also offered; otherwise the
    /// client's first offering when the route requires nothing; otherwise a refusal. Choosing the
    /// *server's* order rather than the client's when both lists are non-empty is deliberate and is
    /// what RFC 6455 §4.2.2 leaves open — a deployment that wrote `subprotocols = ["v2", "v1"]` has
    /// said which it would rather speak.
    pub fn accept(&self, required: &[String]) -> HandshakeResult<Accept> {
        let protocol = if required.is_empty() {
            // Nothing required: echo nothing. Echoing the client's first choice would claim support
            // for a subprotocol this server has never heard of, and a client that then spoke v2 to a
            // server that speaks v1 is the failure the negotiation exists to prevent.
            None
        } else if let Some(chosen) = required
            .iter()
            .find(|wanted| self.protocols.iter().any(|offered| offered == *wanted))
        {
            Some(chosen.clone())
        } else {
            return Err(HandshakeError::NoSubprotocol {
                offered: self.protocols.clone(),
                required: required.to_vec(),
            });
        };

        Ok(Accept {
            accept: self.accept_value(),
            protocol,
        })
    }
}

impl Accept {
    /// The headers to add to a `101` response.
    ///
    /// `Connection` and `Upgrade` are included because RFC 6455 §4.2.2 requires the response to
    /// carry them: an HTTP/1.1 client will not switch protocols on a `101` that does not name the
    /// upgrade it is switching to. They are also the only two hop-by-hop headers this server ever
    /// sends *out*, which is why they are spelled here rather than by a translation layer.
    pub fn headers(&self) -> HandshakeResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            SEC_WEBSOCKET_ACCEPT,
            HeaderValue::from_str(&self.accept).map_err(|_| HandshakeError::BadKey {
                reason: "the computed accept value is not a header value".to_string(),
            })?,
        );
        if let Some(protocol) = &self.protocol {
            headers.insert(
                SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_str(protocol).map_err(|_| HandshakeError::BadKey {
                    reason: format!(
                        "the negotiated subprotocol {protocol:?} is not a header value"
                    ),
                })?,
            );
        }
        Ok(headers)
    }
}

/// Whether a comma-separated header contains a token, case-insensitively.
///
/// Split on commas rather than substring-matched: `x-upgrade-y` contains `upgrade`, and a `Connection`
/// header of `x-upgrade-y` is not an upgrade request. The same function, for the same reason, as
/// `volucer_upstream::upgrade`'s — duplicated because a protocol crate cannot depend on the proxy
/// crate, and pinned by a test that lists both mistakes.
fn has_token(headers: &HeaderMap, name: http::header::HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    })
}

/// A header's value for an error message, or a word saying it is absent.
fn header_text(headers: &HeaderMap, name: http::header::HeaderName) -> String {
    match headers.get(name) {
        Some(value) => match value.to_str() {
            Ok(text) => format!("{text:?}"),
            Err(_) => "<not ASCII>".to_string(),
        },
        None => "<absent>".to_string(),
    }
}

/// The subprotocols a client offered, in order, trimmed, with blanks and duplicates removed.
///
/// A repeated header is legal (`Sec-WebSocket-Protocol` may appear more than once and the values
/// concatenate), so `get_all` is used rather than `get`. Deduplication is not cosmetic: a client
/// that lists `chat.v1` twice and a server that picks by position would otherwise be able to agree
/// on the same protocol twice in one handshake's log line.
fn offered_protocols(headers: &HeaderMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            let protocol = part.trim();
            if protocol.is_empty() {
                continue;
            }
            if !out.iter().any(|existing| existing == protocol) {
                out.push(protocol.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6455 §1.3's example request, header for header, so the accept value below is the one the
    /// document prints rather than one this implementation happens to produce.
    const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn rfc_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(SEC_WEBSOCKET_KEY, HeaderValue::from_static(RFC_KEY));
        headers.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
        headers
    }

    #[test]
    fn the_rfcs_own_example_produces_the_rfcs_own_accept_value() {
        // This single assertion is what makes the SHA-1 and the base64 trustworthy: the document
        // prints the expected answer, so a difference in either implementation cannot be mistaken
        // for a difference in interpretation.
        let request = Request::validate(&Method::GET, &rfc_headers()).expect("RFC 6455's example");
        assert_eq!(request.accept_value(), RFC_ACCEPT);
        let accept = request.accept(&[]).expect("nothing required");
        assert_eq!(accept.accept, RFC_ACCEPT);
        assert_eq!(accept.protocol, None);
    }

    #[test]
    fn an_absent_or_wrong_version_is_refused_and_the_refusal_names_13() {
        for headers in [
            {
                let mut h = rfc_headers();
                h.remove(SEC_WEBSOCKET_VERSION);
                h
            },
            {
                let mut h = rfc_headers();
                h.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("8"));
                h
            },
            {
                let mut h = rfc_headers();
                h.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13, 8"));
                h
            },
        ] {
            let error = Request::validate(&Method::GET, &headers).unwrap_err();
            assert!(
                matches!(error, HandshakeError::UnsupportedVersion { .. }),
                "{error:?}"
            );
            assert!(error.to_string().contains("13"), "{error}");
        }
    }

    #[test]
    fn a_plain_request_is_not_an_upgrade_and_says_which_header_was_wrong() {
        // The most common shape of this mistake is a route configured one path over: an ordinary
        // GET arrives, and "not an upgrade" without naming the header sends the operator looking in
        // the wrong place.
        let mut headers = rfc_headers();
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        let error = Request::validate(&Method::GET, &headers).unwrap_err();
        assert!(
            matches!(error, HandshakeError::NotAnUpgrade(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("keep-alive"), "{error}");
        assert!(error.to_string().contains("websocket"), "{error}");
    }

    #[test]
    fn a_connection_header_that_merely_contains_the_word_is_not_an_upgrade() {
        // The exact bug a substring test has: `x-upgrade-y` contains `upgrade`. Both directions.
        let mut headers = rfc_headers();
        headers.insert(
            CONNECTION,
            HeaderValue::from_static("keep-alive, x-upgrade-y"),
        );
        assert!(Request::validate(&Method::GET, &headers).is_err());

        let mut headers = rfc_headers();
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        assert!(Request::validate(&Method::GET, &headers).is_ok());

        let mut headers = rfc_headers();
        headers.insert(CONNECTION, HeaderValue::from_static("UPGRADE"));
        assert!(
            Request::validate(&Method::GET, &headers).is_ok(),
            "the token is case-insensitive"
        );
    }

    #[test]
    fn a_key_that_is_not_sixteen_bytes_is_refused_with_the_count() {
        // 24 base64 characters ending in `==` is 16 bytes. Anything else is a client that is not
        // generating the nonce RFC 6455 §4.1 describes, and the message says how far off it was.
        // A truncated key is a different mistake from a key of the wrong size, so the message has to
        // say which: a client whose random source was cut short needs the first, and one that sent a
        // constant needs the second.
        for (key, expect) in [
            // 8 characters, 5 bytes: the right alphabet, the wrong size.
            ("c2hvcnQ=", "5 bytes"),
            // 23 characters: one was lost in transit.
            ("dGhlIHNhbXBsZSBub25jZQ=", "not a multiple of 4"),
        ] {
            let mut headers = rfc_headers();
            headers.insert(SEC_WEBSOCKET_KEY, HeaderValue::from_str(key).unwrap());
            let error = Request::validate(&Method::GET, &headers).unwrap_err();
            assert!(matches!(error, HandshakeError::BadKey { .. }), "{error:?}");
            assert!(error.to_string().contains(expect), "{error} (for {key:?})");
        }

        let mut headers = rfc_headers();
        headers.remove(SEC_WEBSOCKET_KEY);
        let error = Request::validate(&Method::GET, &headers).unwrap_err();
        assert!(error.to_string().contains("absent"), "{error}");
    }

    #[test]
    fn a_post_is_not_an_opening_handshake_even_with_every_header_right() {
        // §4.1 says GET. A POST that carried these headers has a body, and a server that upgraded it
        // would then read that body as frames — so the body would be interpreted as the client's
        // first message, which is a request-smuggling shape rather than a WebSocket.
        let error = Request::validate(&Method::POST, &rfc_headers()).unwrap_err();
        assert!(
            matches!(error, HandshakeError::NotAnUpgrade(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("POST"), "{error}");
    }

    #[test]
    fn negotiation_prefers_the_servers_order_and_refuses_when_nothing_overlaps() {
        let mut headers = rfc_headers();
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat.v1, chat.v2"),
        );
        let request = Request::validate(&Method::GET, &headers).unwrap();
        assert_eq!(request.protocols(), ["chat.v1", "chat.v2"]);

        // The server's list is the preference when both are non-empty: an operator writing
        // `["chat.v2", "chat.v1"]` has said which it would rather speak, and the client's order is
        // its own preference rather than a decision.
        let accept = request
            .accept(&["chat.v2".into(), "chat.v1".into()])
            .expect("both are offered");
        assert_eq!(accept.protocol.as_deref(), Some("chat.v2"));

        // Nothing in common is a refusal rather than a silent downgrade to no subprotocol: the
        // application's protocol would then be spoken under an unnamed channel, which is the failure
        // the subprotocol header exists to prevent.
        let error = request.accept(&["chat.v3".into()]).unwrap_err();
        assert!(
            matches!(error, HandshakeError::NoSubprotocol { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("chat.v3"), "{error}");
        assert!(error.to_string().contains("chat.v1"), "{error}");
    }

    #[test]
    fn a_repeated_protocol_header_is_concatenated_and_deduplicated() {
        let mut headers = rfc_headers();
        headers.append(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("chat.v1"));
        headers.append(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat.v1, chat.v2"),
        );
        let request = Request::validate(&Method::GET, &headers).unwrap();
        assert_eq!(request.protocols(), ["chat.v1", "chat.v2"]);
    }

    #[test]
    fn nothing_required_means_nothing_echoed() {
        // A server that echoed the client's first offering would be claiming to implement a
        // subprotocol it has never heard of, and the client would then speak it.
        let mut headers = rfc_headers();
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("vendor.magic"),
        );
        let request = Request::validate(&Method::GET, &headers).unwrap();
        let accept = request.accept(&[]).expect("nothing required");
        assert_eq!(accept.protocol, None);

        let headers = accept.headers().unwrap();
        assert!(headers.get(SEC_WEBSOCKET_PROTOCOL).is_none());
        assert_eq!(headers.get(CONNECTION).unwrap(), "upgrade");
        assert_eq!(headers.get(UPGRADE).unwrap(), "websocket");
        assert_eq!(headers.get(SEC_WEBSOCKET_ACCEPT).unwrap(), RFC_ACCEPT);
    }

    #[test]
    fn the_negotiated_protocol_is_echoed_in_the_response_headers() {
        let mut headers = rfc_headers();
        headers.insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("chat.v1"));
        let accept = Request::validate(&Method::GET, &headers)
            .unwrap()
            .accept(&["chat.v1".into()])
            .unwrap();
        let response = accept.headers().unwrap();
        assert_eq!(response.get(SEC_WEBSOCKET_PROTOCOL).unwrap(), "chat.v1");
    }
}
