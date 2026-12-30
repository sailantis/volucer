//! The one request and the one answer that are allowed to carry hop-by-hop headers.
//!
//! # Why this is a module rather than a flag on the existing functions
//!
//! `prepare_request` and `translate_response` exist to *remove* `Connection`, `Upgrade` and every
//! header a `Connection:` value names. That is correct for every ordinary message and must stay
//! correct — a proxy that forwards `Connection: keep-alive` is a proxy that breaks the next hop's
//! framing.
//!
//! A protocol switch is the single exception, and it is an exception about **one message in each
//! direction**: the request that asks for the switch and the `101` that grants it. RFC 9110 §7.8
//! makes the upgrade headers hop-by-hop *by definition* — they describe this hop and are not to be
//! relayed — but the mechanism a WebSocket proxy implements is "terminate the switch here, then
//! carry bytes", so those headers are exactly what this hop must act on.
//!
//! Keeping that in one module means the general rule cannot be loosened by accident. There is no
//! `except_for_upgrades` branch inside [`crate::translate::prepare_request`] for a later reader to
//! mistake for the rule.
//!
//! # What is constructed rather than forwarded
//!
//! The client's `Connection` value is **not** relayed. It may be `keep-alive, Upgrade`, and
//! `keep-alive` is hop-local — relaying it is the bug §7.6.1 describes. So the request carries a
//! `Connection: upgrade` this module writes, plus the token from the client's `Upgrade`. The
//! origin learns that this client wants a switch and nothing else about the previous hop.

use hyper::header::{
    HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, HOST, UPGRADE,
};

/// The `Upgrade` token a request asks for, if it asks for one.
///
/// Reads `Connection` the way HTTP defines it — a comma-separated list of tokens, matched
/// case-insensitively — rather than testing the whole value for `"upgrade"`. `Connection: Upgrade`
/// and `Connection: keep-alive, upgrade` are the same request, and a substring test would also
/// accept `Connection: x-upgrade-y`, which is a different directive.
///
/// Returns the requested protocol token (`"websocket"`, `"h2c"`, …) with its original spelling,
/// because the origin echoes it in its `101` and a case-mismatched echo is a handshake a client
/// will reject.
///
/// `None` for every request that is not a protocol switch, including one that carries an `Upgrade`
/// header without naming it in `Connection` — RFC 9110 §7.8 makes the `Connection` token
/// mandatory, so such a request is malformed rather than an upgrade.
pub fn requested_upgrade(headers: &HeaderMap) -> Option<&str> {
    // **`Upgrade` first.** Both headers are required, so the order is free — and a request with no
    // `Upgrade` (every ordinary request, including all of wrk's) then pays one map lookup instead
    // of a scan of every `Connection` value's comma-separated tokens.
    let value = headers.get(UPGRADE)?.to_str().ok()?;
    if !connection_names_upgrade(headers) {
        return None;
    }
    // A comma-separated preference list is legal. The first token is what a client will accept if
    // the origin agrees to any of them, which is the only one this hop can express: the switch is
    // to one protocol.
    let token = value.split(',').next()?.trim();
    if token.is_empty() {
        return None;
    }
    Some(token)
}

/// Whether a `Connection:` value names the `upgrade` token.
fn connection_names_upgrade(headers: &HeaderMap) -> bool {
    headers.get_all(CONNECTION).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
    })
}

/// Whether an origin's answer is a granted protocol switch.
///
/// Both halves are required, for the same reason the request needs both: a `101` without
/// `Connection: upgrade` is malformed, and a `101` without `Upgrade` names nothing to switch to.
pub fn is_granted(headers: &HeaderMap) -> bool {
    connection_names_upgrade(headers) && headers.contains_key(UPGRADE)
}

/// The headers a switching request must carry across the hop.
///
/// Only the two the origin acts on. `Sec-WebSocket-*` is deliberately absent: those are ordinary
/// end-to-end headers, they are not on [`crate::translate::is_never_forwarded`], and copying them
/// here would duplicate what `prepare_request` already does.
pub fn upgrade_request_headers(token: &str) -> Vec<(HeaderName, HeaderValue)> {
    let mut pairs = Vec::with_capacity(2);
    // Constructed, not forwarded — see the module docs.
    pairs.push((CONNECTION, HeaderValue::from_static("upgrade")));
    // A token that is not a valid header value cannot be sent, and dropping it leaves a request
    // carrying `Connection: upgrade` with no `Upgrade` — which an origin refuses with a `400`.
    // That is a better answer than panicking on a value a client chose.
    if let Ok(value) = HeaderValue::from_str(token) {
        pairs.push((UPGRADE, value));
    }
    pairs
}

/// The headers a granted switch must carry back to the client.
///
/// Both are taken from the origin's own answer rather than reconstructed, because the client
/// validates the echo: a `101` whose `Upgrade` does not match its request, or whose
/// `Sec-WebSocket-Accept` was computed by this proxy rather than by the origin, is a handshake the
/// browser rejects.
pub fn upgrade_response_headers(headers: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
    let mut pairs = Vec::with_capacity(2);
    if let Some(value) = headers.get(CONNECTION) {
        pairs.push((CONNECTION, value.clone()));
    }
    if let Some(value) = headers.get(UPGRADE) {
        pairs.push((UPGRADE, value.clone()));
    }
    pairs
}

/// Rewrite an HTTP/1.1 protocol-switch request into RFC 8441's extended `CONNECT`.
///
/// The request keeps its URI (scheme, authority and path — RFC 8441 §4 requires `:path` for an
/// extended `CONNECT`), drops the HTTP/1.1 hop headers, and carries the upgrade token as
/// `hyper::ext::Protocol`, which hyper's h2 client emits as `:protocol`. A body is stripped of any
/// declared length because hyper's h2 client refuses a `CONNECT` with a non-zero body.
pub fn into_extended_connect<B>(request: hyper::Request<B>, token: &str) -> hyper::Request<B> {
    let (mut parts, body) = request.into_parts();
    parts.method = hyper::Method::CONNECT;
    parts.headers.remove(CONNECTION);
    parts.headers.remove(UPGRADE);
    parts.headers.remove(HOST);
    parts.headers.remove(CONTENT_LENGTH);
    parts.extensions.insert(hyper::ext::Protocol::from(token));
    hyper::Request::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).expect("a name"),
                HeaderValue::from_str(value).expect("a value"),
            );
        }
        map
    }

    #[test]
    fn a_websocket_handshake_is_recognised() {
        let map = headers(&[
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-version", "13"),
        ]);
        assert_eq!(requested_upgrade(&map), Some("websocket"));
    }

    #[test]
    fn keep_alive_beside_upgrade_is_the_same_request() {
        // The shape a browser actually sends. A substring test would pass this too, which is why
        // the negative case below matters.
        let map = headers(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
        ]);
        assert_eq!(requested_upgrade(&map), Some("websocket"));
    }

    #[test]
    fn a_directive_that_merely_contains_the_word_is_not_an_upgrade() {
        let map = headers(&[("connection", "x-upgrade-y"), ("upgrade", "websocket")]);
        assert_eq!(
            requested_upgrade(&map),
            None,
            "`Connection` is a token list; a token that contains `upgrade` is a different directive"
        );
    }

    #[test]
    fn an_upgrade_header_without_the_connection_token_is_refused() {
        // RFC 9110 §7.8: the `Connection` token is mandatory. Such a request is malformed, and
        // treating it as a switch would relay bytes for a protocol the connection never asked for.
        let map = headers(&[("connection", "keep-alive"), ("upgrade", "websocket")]);
        assert_eq!(requested_upgrade(&map), None);
    }

    #[test]
    fn no_upgrade_header_is_not_a_switch() {
        let map = headers(&[("connection", "Upgrade")]);
        assert_eq!(requested_upgrade(&map), None);
    }

    #[test]
    fn a_preference_list_yields_its_first_token() {
        let map = headers(&[("connection", "upgrade"), ("upgrade", "websocket, h2c")]);
        assert_eq!(requested_upgrade(&map), Some("websocket"));
    }

    #[test]
    fn the_request_value_is_constructed_rather_than_relayed() {
        let pairs = upgrade_request_headers("websocket");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, CONNECTION);
        assert_eq!(
            pairs[0].1, "upgrade",
            "`Connection: keep-alive` is hop-local and must not be relayed"
        );
        assert_eq!(pairs[1].0, UPGRADE);
        assert_eq!(pairs[1].1, "websocket");
    }

    #[test]
    fn a_granted_switch_echoes_the_origins_own_values() {
        let map = headers(&[("connection", "Upgrade"), ("upgrade", "websocket")]);
        assert!(is_granted(&map));
        let pairs = upgrade_response_headers(&map);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1].1, "websocket");
    }

    #[test]
    fn a_101_without_the_connection_token_is_not_a_grant() {
        let map = headers(&[("connection", "close"), ("upgrade", "websocket")]);
        assert!(!is_granted(&map));
    }
}
