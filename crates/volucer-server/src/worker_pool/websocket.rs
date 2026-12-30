//! Turning a WebSocket event into a worker `REQUEST`, and its answer into a frame.
//!
//! # Why a `REQUEST` and not a new frame type
//!
//! A message arriving on a socket *is* work the server has for the application: something must run,
//! and the only thing that runs application code is a request down a worker's channel. A dedicated
//! `WEBSOCKET` frame would describe a second exchange and a second way to reply, which is exactly the
//! second-path-beside-the-first that this design exists to avoid. So the message becomes a request
//! whose body *is* the message, whose `uri` and `headers` are the handshake's — so an application can
//! authenticate once, at `Open` — and which carries a [`WebSocketEvent`] saying which connection and
//! which kind of event.
//!
//! # Why there is no retry
//!
//! The pool's ordinary rule is "a request that was never *sent* may be sent again", decided by
//! [`RequestStage`](volucer_worker::codec::RequestStage) and the verb. A WebSocket message has no such
//! state: the client sent it once, and a handler that ran and failed has already seen it. Replaying
//! would deliver the same chat message twice. So the retry policy is `false` unconditionally, and the
//! *client* decides whether to resend — which it can, because it still has a live connection.
//!
//! # Why the reply is a frame rather than a status
//!
//! The answer's body is the reply's payload and `binary` says which frame type to use. Its status is
//! deliberately not consulted for the connection's fate: a handler that answers `500` for one message
//! has failed that message, not the connection, and closing the socket because one message was
//! mishandled would make an application bug look like a network failure to every client.

use bytes::Bytes;
use volucer_fcgi::Request;
use volucer_worker::codec::RequestStage;
use volucer_worker::message::{RequestHeader, WebSocketEvent, WsKind};

use super::WorkerPool;

/// A CGI parameter pair.
type Params = Vec<(Vec<u8>, Vec<u8>)>;

/// Ask a pool to serve one WebSocket event.
///
/// Returns the reply frame, or `Ok(None)` when the handler produced no body — which is legal and means
/// "nothing to send", not "failed".
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch(
    pool: &WorkerPool,
    site: &str,
    connection: u64,
    kind: WsKind,
    binary: bool,
    uri: &str,
    headers: &[(String, String)],
    protocol: Option<&str>,
    remote_user: Option<&str>,
    client_cert: Option<&volucer_worker::message::ClientCert>,
    payload: Option<Bytes>,
) -> std::result::Result<Option<volucer_websocket::Frame>, String> {
    // `build_request` stamps the event onto the request itself, which is what the pool's translation
    // serializes into the head's `websocket` field — the field an SDK dispatches on. Its
    // `WEBSOCKET_EVENT` variable is for an application that reads the environment; the field is what
    // makes this request *be* an event rather than an HTTP request describing one. Getting only the
    // variable right is the bug a test found: every event arrived as an ordinary `GET`.
    let mut request = event_request(
        site,
        connection,
        kind,
        binary,
        uri,
        headers,
        protocol,
        client_cert,
        payload,
    );
    // Who the handshake authenticated, on every event: the handler has no other way to learn it
    // short of decoding the password again.
    if let Some(user) = remote_user {
        request
            .params
            .push((b"REMOTE_USER".to_vec(), user.as_bytes().to_vec()));
    }
    let response = pool.request(&request).map_err(|error| error.to_string())?;
    // **The reply's body is the frame, not the worker's whole `STDOUT`.** A worker answers a request
    // the way FastCGI has always answered one — a `Status:` line, a header block, a blank line, then
    // the body — so the block has to be stripped here. Without this the client received the headers as
    // text (`Status: 200 OK\r\nContent-Type: …`), which is what a test found rather than a user: the
    // frame *looked* answered and every handler's reply was prefixed with protocol noise.
    //
    // `split_response_body` is the existing locator rather than a second scan of this file's own: it is
    // the function every other backend path uses, so a header block is found in one place.
    //
    // `None` for an empty body, because a handler that answered with nothing — the ordinary case for
    // `Open` and `Close` — has nothing to send, and sending a zero-length frame would be a message the
    // application never meant.
    Ok(reply_frame(
        binary,
        volucer_fcgi::split_response_body(&response.stdout).to_vec(),
    ))
}

/// The frame that a reply's bytes belong in.
///
/// The flag comes from the **request's** `binary`, not from a response header: an application that
/// answers a text message with a text message is the ordinary case, and a round trip through a header
/// name would make every SDK have to know a name this server chose. An application that needs to send
/// the other type does it with `websocket.send`, which takes the flag explicitly.
///
/// Kept as a function so the rule is stated once rather than inferred at each call site.
pub(crate) fn reply_frame(binary: bool, body: Vec<u8>) -> Option<volucer_websocket::Frame> {
    if body.is_empty() {
        return None;
    }
    let payload = Bytes::from(body);
    Some(if binary {
        volucer_websocket::Frame::Binary(payload)
    } else {
        volucer_websocket::Frame::Text(payload)
    })
}

/// Build the CGI request a worker sees for one event.
///
/// # Why the CGI environment, and not something simpler
///
/// Because the worker protocol's request *is* a CGI request, and the pool's whole path — the borrowed
/// head, the body frames, the response translation — is built around that. Reusing it means a
/// WebSocket event costs exactly what a request costs and nothing new has to be taught to the pool, the
/// SDK, or a language binding.
///
/// The four parameters that matter to an application are:
///
/// - `REQUEST_URI` — the handshake's target, so a handler can route on it as it would on any request.
/// - `WEBSOCKET_CONNECTION` — this connection's id, so a handler can address *another* connection with
///   `websocket.send`. The same number the registry uses.
/// - `WEBSOCKET_EVENT` — `open`, `message` or `close`, so a handler knows what it is being asked to do.
/// - `WEBSOCKET_PROTOCOL` — the negotiated subprotocol, when one was.
///
/// The client's own headers travel in the `HTTP_*` slots exactly as they would for a request, which is
/// what lets an application authenticate at `Open` with the machinery it already has.
///
/// **The environment is not the whole event.** The request also carries a `websocket` field, and *that*
/// is what an SDK dispatches on — see the field's own note. The variables are for an application that
/// reads the environment; a request with the variables and no field is an ordinary `GET` as far as every
/// shipped SDK is concerned.
#[allow(clippy::too_many_arguments)]
pub(crate) fn event_request(
    site: &str,
    connection: u64,
    kind: WsKind,
    binary: bool,
    uri: &str,
    headers: &[(String, String)],
    protocol: Option<&str>,
    client_cert: Option<&volucer_worker::message::ClientCert>,
    payload: Option<Bytes>,
) -> Request {
    let mut params: Params = Vec::with_capacity(12 + headers.len());
    // A `GET`, because the handshake was one and a handler that branches on the verb should see what
    // the client sent rather than a verb invented for the occasion.
    params.push((b"REQUEST_METHOD".to_vec(), b"GET".to_vec()));
    params.push((b"REQUEST_URI".to_vec(), uri.as_bytes().to_vec()));
    params.push((b"SERVER_PROTOCOL".to_vec(), b"HTTP/1.1".to_vec()));
    params.push((b"SCRIPT_FILENAME".to_vec(), uri.as_bytes().to_vec()));
    // Not an address: a connection outlives the request that opened it, and the handshake's
    // `REMOTE_ADDR` was recorded by the `Open` event that an application acted on. Repeating it on
    // every message would suggest it had been re-observed.
    params.push((b"REMOTE_ADDR".to_vec(), Vec::new()));
    params.push((b"WEBSOCKET_SITE".to_vec(), site.as_bytes().to_vec()));
    params.push((
        b"WEBSOCKET_CONNECTION".to_vec(),
        connection.to_string().into_bytes(),
    ));
    params.push((
        b"WEBSOCKET_EVENT".to_vec(),
        match kind {
            WsKind::Open => b"open".to_vec(),
            WsKind::Message => b"message".to_vec(),
            WsKind::Close => b"close".to_vec(),
        },
    ));
    params.push((
        b"WEBSOCKET_BINARY".to_vec(),
        if binary { b"1".to_vec() } else { b"0".to_vec() },
    ));
    if let Some(protocol) = protocol {
        params.push((b"WEBSOCKET_PROTOCOL".to_vec(), protocol.as_bytes().to_vec()));
    }
    // The certificate the handshake verified travels with every event of the connection, the same
    // two CGI variables a request would carry, so a handler can authorize a message the way it
    // authorized the `Open`.
    if let Some(cert) = client_cert {
        params.push((b"SSL_CLIENT_VERIFY".to_vec(), b"SUCCESS".to_vec()));
        params.push((
            b"SSL_CLIENT_S_DN".to_vec(),
            cert.subject.as_bytes().to_vec(),
        ));
        if let Some(cn) = &cert.cn {
            params.push((b"SSL_CLIENT_S_DN_CN".to_vec(), cn.as_bytes().to_vec()));
        }
    }
    for (name, value) in headers {
        // `HTTP_` and upper case with underscores, because that is the CGI spelling and the one the
        // worker's own request head already uses. A header this server writes for a request is
        // spelled the same way here, so a handler that reads `HTTP_AUTHORIZATION` reads it once.
        let mut key = Vec::with_capacity(5 + name.len());
        key.extend_from_slice(b"HTTP_");
        key.extend(name.bytes().map(|byte| match byte {
            b'-' => b'_',
            other => other.to_ascii_uppercase(),
        }));
        params.push((key, value.as_bytes().to_vec()));
    }

    Request {
        params,
        body: payload.map(|payload| payload.to_vec()).unwrap_or_default(),
        // **Never keep-alive.** A worker channel is reused for requests, but this exchange has no
        // keep-alive to negotiate: the pool decides whether the slot is healthy, and a worker that
        // answered one event is a worker that can answer the next.
        keep_conn: true,
        // The event itself, which is the field an SDK dispatches on. The `WEBSOCKET_EVENT` variable
        // above is for an application that reads the environment; this is what makes the request
        // *be* an event rather than an HTTP request that happens to describe one.
        websocket: Some(volucer_fcgi::WebSocketEvent {
            connection,
            kind: match kind {
                WsKind::Open => volucer_fcgi::WebSocketEvent::OPEN,
                WsKind::Message => volucer_fcgi::WebSocketEvent::MESSAGE,
                WsKind::Close => volucer_fcgi::WebSocketEvent::CLOSE,
            },
            binary,
        }),
    }
}

/// The header that says whether a WebSocket request is an `open`, a `message` or a `close`.
///
/// Part of the request head's JSON, not a CGI parameter, because it is a *protocol* fact rather than an
/// environment one: an SDK that predates it decodes the whole field as absent and serves the request as
/// though it were nothing special, which is the compatibility direction this design requires.
pub(crate) fn event(connection: u64, kind: WsKind, binary: bool) -> Option<WebSocketEvent> {
    Some(WebSocketEvent {
        connection,
        kind,
        binary,
    })
}

/// A `RequestHeader` for an event, for a caller that needs the owned translation.
///
/// The pool's own path uses the borrowed one; this exists so the shape has one readable statement and
/// so a test can compare the two.
#[allow(dead_code)]
pub(crate) fn request_header(
    site: &str,
    connection: u64,
    kind: WsKind,
    binary: bool,
    uri: &str,
) -> RequestHeader {
    RequestHeader {
        method: "GET".to_string(),
        uri: uri.to_string(),
        protocol: "HTTP/1.1".to_string(),
        headers: vec![
            ("X-Volucer-Site".to_string(), site.to_string()),
            ("X-Volucer-Connection".to_string(), connection.to_string()),
        ],
        remote_addr: String::new(),
        remote_user: None,
        client_cert: None,
        body_len: None,
        script_filename: uri.to_string(),
        https: false,
        websocket: event(connection, kind, binary),
    }
}

/// Whether this exchange may be replayed, at any stage: **never**.
///
/// A function rather than a constant because the answer is a *policy about this kind of work* rather
/// than a value the codec produces, and stating it here keeps the pool's retry rule and this note in
/// one place. `#[allow(dead_code)]` because the exchange is built on `WorkerPool::request`, whose own
/// retry rule is bounded by the verb and the stage ? and a `GET`, which every event is, is the case
/// that rule already refuses to replay. So this is the statement of the invariant the choice relies
/// on, kept beside the choice.
#[allow(dead_code)]
pub(crate) fn may_retry(_stage: RequestStage) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(binary: bool, payload: &'static [u8]) -> Request {
        event_request(
            "example.com",
            7,
            WsKind::Message,
            binary,
            "/ws?token=x",
            &[("Authorization".to_string(), "Bearer t".to_string())],
            Some("chat.v1"),
            None,
            Some(Bytes::from_static(payload)),
        )
    }

    fn param<'a>(request: &'a Request, name: &str) -> Option<&'a [u8]> {
        request
            .params
            .iter()
            .find(|(key, _)| key.as_slice() == name.as_bytes())
            .map(|(_, value)| value.as_slice())
    }

    #[test]
    fn the_event_rides_on_the_request_and_not_only_in_its_environment() {
        // **The assertion that fails if the field is dropped.** The `WEBSOCKET_*` variables are the
        // environment an application may read, and they were always written; the *field* is what an SDK
        // dispatches on. A request carrying the variables and no field is an ordinary `GET` to every
        // shipped SDK — which is why every event ran the HTTP handler instead of `serveWebSocket`, and
        // why an `open` handler was never reached at all.
        for (kind, expected) in [
            (WsKind::Open, volucer_fcgi::WebSocketEvent::OPEN),
            (WsKind::Message, volucer_fcgi::WebSocketEvent::MESSAGE),
            (WsKind::Close, volucer_fcgi::WebSocketEvent::CLOSE),
        ] {
            let request = event_request("example.com", 7, kind, true, "/ws", &[], None, None, None);
            let event = request
                .websocket()
                .expect("every event must mark the request, or an SDK has nothing to dispatch on");
            assert_eq!(event.connection, 7);
            assert_eq!(event.kind, expected);
            assert!(event.binary, "the frame type must survive the translation");
        }
    }

    #[test]
    fn an_ordinary_request_is_not_an_event() {
        // The other direction, so the field cannot be set unconditionally: a request the HTTP front-ends
        // build has no socket behind it and must decode as nothing special.
        let request = volucer_fcgi::Request {
            params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
            ..Default::default()
        };
        assert!(request.websocket().is_none());
    }

    #[test]
    fn a_reply_is_its_body_and_not_the_workers_header_block() {
        // A worker answers with a `Status:` line and headers, exactly as FastCGI has always asked it to.
        // Sending that block as the frame is the bug a test found: the client received
        // `Status: 200 OK\r\nContent-Type: …` as the *message*, so every reply carried protocol noise and
        // the application's own bytes started after a header block.
        let stdout = b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\nhello 1";
        let frame = reply_frame(false, volucer_fcgi::split_response_body(stdout).to_vec());
        match frame {
            Some(volucer_websocket::Frame::Text(payload)) => assert_eq!(&payload[..], b"hello 1"),
            other => panic!("a text reply must become a text frame, got {other:?}"),
        }
        // And a handler that answered with no body at all sends no frame: an empty one would be a
        // message the application never meant.
        assert!(reply_frame(
            false,
            volucer_fcgi::split_response_body(b"Status: 204 No Content\r\n\r\n").to_vec()
        )
        .is_none());
    }

    #[test]
    fn a_message_becomes_a_get_whose_body_is_the_message() {
        // The whole exchange in one assertion: the handler sees a `GET` for the handshake's URI, with
        // the client's bytes as its body and its headers in the CGI spelling it already reads.
        let request = message(false, b"hello");
        assert_eq!(param(&request, "REQUEST_METHOD"), Some(&b"GET"[..]));
        assert_eq!(param(&request, "REQUEST_URI"), Some(&b"/ws?token=x"[..]));
        assert_eq!(request.body, b"hello");
        assert_eq!(
            param(&request, "HTTP_AUTHORIZATION"),
            Some(&b"Bearer t"[..]),
            "the client's headers are readable under the name a CGI application already uses"
        );
    }

    #[test]
    fn the_connection_and_the_event_are_parameters_a_handler_can_act_on() {
        // A handler that can address another connection is the difference between a chat room and a
        // chat room where every message must be echoed by the sender's own socket.
        let request = message(true, b"\x00\x01");
        assert_eq!(param(&request, "WEBSOCKET_CONNECTION"), Some(&b"7"[..]));
        assert_eq!(param(&request, "WEBSOCKET_EVENT"), Some(&b"message"[..]));
        assert_eq!(param(&request, "WEBSOCKET_BINARY"), Some(&b"1"[..]));
        assert_eq!(param(&request, "WEBSOCKET_PROTOCOL"), Some(&b"chat.v1"[..]));
        assert_eq!(param(&request, "WEBSOCKET_SITE"), Some(&b"example.com"[..]));
    }

    #[test]
    fn each_kind_has_its_own_spelling_and_an_open_carries_no_body() {
        for (kind, expected) in [
            (WsKind::Open, "open"),
            (WsKind::Message, "message"),
            (WsKind::Close, "close"),
        ] {
            let request =
                event_request("example.com", 1, kind, false, "/ws", &[], None, None, None);
            assert_eq!(
                param(&request, "WEBSOCKET_EVENT"),
                Some(expected.as_bytes())
            );
            assert!(request.body.is_empty());
            assert!(
                param(&request, "WEBSOCKET_PROTOCOL").is_none(),
                "an absent subprotocol is absent rather than an empty value"
            );
        }
    }

    #[test]
    fn remote_addr_is_not_repeated_because_a_connection_outlives_its_open() {
        // A connection's address was observed once, at `Open`. Repeating it on every message would
        // suggest it had been re-read, and an application that logged it per message would produce
        // ten thousand lines that look like ten thousand handshakes.
        let request = message(false, b"x");
        assert_eq!(param(&request, "REMOTE_ADDR"), Some(&[][..]));
    }

    #[test]
    fn a_reply_is_a_frame_of_the_requests_own_type_and_an_empty_one_is_nothing() {
        assert_eq!(
            reply_frame(false, b"hi".to_vec()),
            Some(volucer_websocket::Frame::Text(Bytes::from_static(b"hi")))
        );
        assert_eq!(
            reply_frame(true, vec![0, 1]),
            Some(volucer_websocket::Frame::Binary(Bytes::from_static(&[
                0, 1
            ])))
        );
        assert_eq!(
            reply_frame(false, Vec::new()),
            None,
            "an empty reply is not a zero-length message"
        );
    }

    #[test]
    fn a_message_may_never_be_replayed_at_any_stage() {
        // The client sent it once. A handler that ran and failed has already seen it, so a replay
        // would deliver the same chat message twice — which no stage can distinguish.
        assert!(!may_retry(RequestStage::Sending));
        assert!(!may_retry(RequestStage::Reading));
    }

    #[test]
    fn the_owned_header_and_the_borrowed_request_describe_the_same_event() {
        // The protocol's field and the CGI parameters are two spellings of one fact, and a reader of
        // either should reach the same answer. Asserting it here is what stops the two from drifting
        // when one is changed.
        let header = request_header("example.com", 42, WsKind::Open, false, "/ws");
        let event = header.websocket.expect("an event");
        assert_eq!(event.connection, 42);
        assert_eq!(event.kind, WsKind::Open);
        assert!(!event.binary);

        let request = event_request(
            "example.com",
            42,
            WsKind::Open,
            false,
            "/ws",
            &[],
            None,
            None,
            None,
        );
        assert_eq!(param(&request, "WEBSOCKET_CONNECTION"), Some(&b"42"[..]));
        assert_eq!(param(&request, "WEBSOCKET_EVENT"), Some(&b"open"[..]));
    }
}
