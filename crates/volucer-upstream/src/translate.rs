//! Turning an inbound request into an origin's request, and an origin's answer back.
//!
//! Two functions, and they are the whole difference between this path and the CGI one. Both are
//! deliberately free of I/O so they can be tested without a socket: the assertions that matter here
//! are about *which headers survive and in what order*, and a test that needs a network to make
//! them is a test that will be skipped.
//!
//! # What is lost and what is not
//!
//! | | CGI path | this path |
//! | --- | --- | --- |
//! | header case | lowercased (a CGI variable cannot carry case) | preserved on the response leg; the request leg is normalised by `hyper`'s reader before any code sees it |
//! | duplicate headers | joined with `", "` into one variable | preserved — `HeaderMap` is a multimap |
//! | the request line | three separate variables | a method and a URI |
//! | the body | collected before dispatch | streamed |
//!
//! The request-leg case limitation is `hyper`'s, not a choice made here, and it is harmless: header
//! names are case-insensitive (RFC 9110 §5.1), so an origin reading `content-type` reads the same
//! header. A test asserting the original case on the request leg would be a test that cannot pass,
//! which is worse than not having one.

/// Format a peer address straight into a `HeaderValue`, without a heap `String` in between.
///
/// `peer.to_string()` followed by `HeaderValue::from_str` was, in perf, 0.8% of the front-end's
/// CPU on this path — mostly `core::fmt::write` and the display formatting of an `Ipv4Addr`, plus
/// an allocation and a copy. IPv6 needs at most 45 characters and IPv4 at most 15, so a fixed
/// stack buffer covers every address.
fn format_peer(peer: std::net::IpAddr) -> hyper::header::HeaderValue {
    // **IPv4 is rendered by hand.** `write!(…, "{peer}")` was still, in perf, ~1.5% of this
    // front-end's user CPU on a proxied request: going through `core::fmt` for four decimal
    // octets builds the formatter state and the `Display`/`Formatter` machinery for a value that
    // is at most fifteen ASCII digits. Four bytes, four divisions, no abstraction.
    if let std::net::IpAddr::V4(v4) = peer {
        let octets = v4.octets();
        let mut buf = [0u8; 15];
        let mut len = 0;
        for (index, octet) in octets.into_iter().enumerate() {
            if index > 0 {
                buf[len] = b'.';
                len += 1;
            }
            if octet >= 100 {
                buf[len] = b'0' + octet / 100;
                len += 1;
            }
            if octet >= 10 {
                buf[len] = b'0' + (octet / 10) % 10;
                len += 1;
            }
            buf[len] = b'0' + octet % 10;
            len += 1;
        }
        return hyper::header::HeaderValue::from_bytes(&buf[..len])
            .unwrap_or_else(|_| hyper::header::HeaderValue::from_static("0.0.0.0"));
    }

    use std::fmt::Write as _;

    struct StackString {
        buf: [u8; 64],
        len: usize,
    }
    impl std::fmt::Write for StackString {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let bytes = s.as_bytes();
            if self.len + bytes.len() > self.buf.len() {
                return Err(std::fmt::Error);
            }
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
            Ok(())
        }
    }

    let mut rendered = StackString {
        buf: [0; 64],
        len: 0,
    };
    // Writing to an in-memory string cannot fail.
    let _ = write!(&mut rendered, "{peer}");
    hyper::header::HeaderValue::from_bytes(&rendered.buf[..rendered.len])
        .unwrap_or_else(|_| hyper::header::HeaderValue::from_static("0.0.0.0"))
}
use hyper::header::{HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, HOST};
use hyper::{Method, Uri, Version};

use crate::client::{connection_named, UpstreamRequest, UpstreamResponse};

/// Headers that never cross a hop, by name.
///
/// `Content-Length` and `Transfer-Encoding` are here because `hyper` re-derives framing from the
/// body's size hint: forwarding a stale length is how a proxy desynchronises a connection, and a
/// chunked upload only works end to end if the incoming framing is dropped.
///
/// `Expect` is here for a reason of its own — see [`prepare_request`].
///
/// **`TE` is here and is the one entry with a documented exception.** RFC 9110 §7.6.1 makes it
/// hop-by-hop, so a generic proxy must drop it. gRPC is not generic: its protocol *requires* the
/// client to send `TE: trailers` and requires it to arrive, which is how a server knows the client
/// can read the trailers a gRPC reply ends with. Every gRPC-aware proxy therefore guarantees it —
/// see [`prepare_request`] for exactly what volucer does with it, which is to *construct* it rather
/// than to forward whatever arrived.
/// The same list as `HeaderName`s, for maps that hold them.
///
/// **Parsed once, at compile time.** `HeaderName::from_static` is `const`, so the names cost
/// nothing to build and comparing an incoming name against them is a byte comparison rather than a
/// `StandardHeader::from_bytes` scan. The lists are consumed by a single `HeaderMap::retain` pass
/// over each message (`http` 1.6); see [`prepare_request`].
static NEVER_FORWARDED: [HeaderName; 10] = [
    HeaderName::from_static("connection"),
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("proxy-authenticate"),
    HeaderName::from_static("proxy-authorization"),
    HeaderName::from_static("te"),
    HeaderName::from_static("trailer"),
    HeaderName::from_static("transfer-encoding"),
    HeaderName::from_static("upgrade"),
    HeaderName::from_static("expect"),
];

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");

fn never_forwarded(name: &HeaderName) -> bool {
    NEVER_FORWARDED.iter().any(|candidate| candidate == name)
}

/// [`never_forwarded`] for a name that has not been parsed into a [`HeaderName`] yet.
///
/// The same list, reached from two shapes: the proxy's own header maps hold `HeaderName`s, while a
/// worker's answer carries its headers as `String` pairs and parsing each one into a `HeaderName`
/// just to ask this question would allocate per header to answer a comparison.
pub fn is_never_forwarded(name: &str) -> bool {
    NEVER_FORWARDED
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate.as_str()))
}

/// Whether this request is a gRPC call.///
/// By `content-type`, which is the only thing that says so: gRPC's media type is `application/grpc`
/// with optional suffixes (`+proto`, `+json`, and the `-web`/`-web-text` forms), and
/// the server never parses a message — so this is a prefix
/// test and nothing more. A `:path` shaped like `/pkg.Service/Method` is *not* the test, because an
/// HTTP route can be spelled that way and must keep working.
///
/// The prefix has to be followed by the end of the value, `;`, `+`, or `-` — not by any byte. The
/// first version was a bare `starts_with("application/grpc")` and accepted `application/grpcx`,
/// which is caught by the test below: a media type is a token rather than a string, and
/// `application/grpcx` is a *different* type that happens to begin with the same letters. Treating
/// it as gRPC would route an ordinary origin's response down the h2 path.
pub fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_grpc_media_type)
}

/// Whether a `content-type` value is gRPC's media type.
///
/// Split out of [`is_grpc`] because a worker's answer carries its content type as a plain
/// `(name, value)` pair rather than as a `HeaderMap` entry, and asking the same question of a
/// `String` by rebuilding a `HeaderMap` would be a copy per request to reuse a comparison.
pub fn is_grpc_media_type(value: &str) -> bool {
    // **Byte-wise, no allocation.** This used to be `value.trim().to_ascii_lowercase()` followed by
    // a `strip_prefix`, which allocated a `String` for every request and every response — twice per
    // request on the `upstream` path, because the listener asks once before dispatch and once
    // again for the origin's answer. A media type is ASCII, so the prefix is a case-insensitive byte
    // compare and the terminator is one byte test.
    const GRPC: &[u8] = b"application/grpc";
    let bytes = value.trim().as_bytes();
    if bytes.len() < GRPC.len() || !bytes[..GRPC.len()].eq_ignore_ascii_case(GRPC) {
        return false;
    }
    // The prefix has to be followed by the end of the value, `;`, `+`, or `-` — not by any byte.
    // `application/grpcx` is a *different* type that happens to begin with the same letters, and
    // treating it as gRPC would route an ordinary origin's response down the h2 path.
    matches!(bytes.get(GRPC.len()), None | Some(b';' | b'+' | b'-'))
}

/// The rule for the `X-Forwarded-*` set: append or replace.
///
/// Owned by this crate rather than borrowed from the configuration so that three call sites — the
/// listener, `check`, and the tests — cannot disagree about which is the default. It is a mirror of
/// [`volucer_core::config::ForwardedFor`] for the reason [`ChecksumMode`] is a mirror of the worker
/// protocol's policy: `volucer-core` is the leaf crate, so the *value* lives there and the *decision*
/// lives here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForwardedFor {
    /// Keep the client's value and write this server's after it. The default, and the safe one.
    #[default]
    Append,
    /// Discard the client's family entirely and write only the resolved address.
    Replace,
}

impl ForwardedFor {
    /// Whether a client-supplied address header survives this mode.
    ///
    /// `Append` keeps it — that is what "append" means, and the origin is expected to discount it.
    pub fn keeps_the_clients_value(self) -> bool {
        matches!(self, ForwardedFor::Append)
    }

    /// The mode a `[server.proxy]` table asked for, as this crate's own type.
    ///
    /// One conversion, at the boundary, so no caller has to remember that the two enums exist.
    pub fn from_config(mode: volucer_core::config::ForwardedFor) -> Self {
        match mode {
            volucer_core::config::ForwardedFor::Append => ForwardedFor::Append,
            volucer_core::config::ForwardedFor::Replace => ForwardedFor::Replace,
        }
    }
}

/// Build the request an origin should receive.
///
/// `peer` is the address the request came from, and `cleartext` whether it arrived without TLS —
/// which is not the same question as "is this deployment TLS", because `[server.tls].plain` makes a
/// cleartext request on a TLS port a real shape here. Both go into the `X-Forwarded-*` set.
///
/// # `X-Forwarded-*` is appended, never replaced, unless the deployment says otherwise
///
/// This is the one security-relevant rule in the function. An origin that trusts this server for
/// `X-Forwarded-For` must not be reachable by a client that simply sent its own: if the client's
/// value were replaced, the origin would read the attacker's claim as fact; if the client's value
/// were kept and ours dropped, the origin would read nothing true. Appending puts the real peer
/// *last*, which is the position a correct origin reads, and leaves the client's own claim visible
/// for the origin to discount.
///
/// **`ForwardedFor::Replace` is for the origin that does not know that rule.** An application that
/// reads the *first* element — which is what anything without a trusted-proxy setting does — reads
/// the client's claim under the append rule, so a client can choose its own geolocation and evade an
/// IP allow-list. Replacing leaves one element, so both readings agree. The whole family is
/// discarded, not only `X-Forwarded-For`: `X-Forwarded-Proto` and `-Host` are claims about the hop
/// in exactly the same way, and a client that kept one would only have moved the problem to another
/// name.
///
/// # `stripped` removes names the operator named
///
/// Applied to the client's map **before** this function writes its own values, so naming
/// `X-Forwarded-For` here yields exactly the resolved address rather than nothing. Names such as
/// `CF-Connecting-IP` are the truth behind the edge that sets them and a fabrication from anywhere
/// else, and only the operator knows which they have — see [`volucer_core::config::BackendConfig::strip_headers`].
///
/// # `Expect: 100-continue` is stripped
///
/// We forward on the same connection the client is waiting on and never generate an interim `100`,
/// so an `Expect` that reached the origin would make a client wait for a reply that is coming from
/// a place it is not listening. Stripping it makes the client stop waiting, which is correct.
///
/// # `TE: trailers` is constructed, not forwarded
///
/// The only place this function *adds* a header a client sent. RFC 9110 §7.6.1 makes `TE`
/// hop-by-hop, so it is in [`NEVER_FORWARDED`] and the client's own value is dropped — but gRPC's
/// protocol requires the server to receive `TE: trailers`, and the server is the origin here. Two
/// consequences worth stating:
///
/// - **Value `trailers` is enough, and is exactly what gRPC requires.** A client is not obliged to
///   spell the case or the list the same way (`te: trailers, deflate` is legal), so *forwarding* it
///   would mean forwarding a hop-by-hop header whose value this server has no reason to trust.
///   Writing the one value gRPC defines is both simpler and more correct.
/// - **It is added for every request, not only for gRPC ones.** A generic client that sets
///   `TE: trailers` means it — that is what the header says — and the origin is the next hop, so
///   telling it so is the honest forwarding of the client's *intent* rather than of its characters.
///   Restricting it to gRPC would also make the h2c path and the TLS/ALPN path disagree about what a
///   gRPC origin sees, since the former is decided here and the latter by the handshake.
///
/// The alternative — forwarding `TE` verbatim and letting the origin sort it out — was refused
/// because it is precisely the hop-by-hop leak the list exists to prevent, and because a client
/// could then ask an origin for `TE: gzip` and get a compressed reply this server would pass on
/// without ever having negotiated it.
#[allow(clippy::too_many_arguments)]
pub fn prepare_request<B>(
    mut headers: HeaderMap,
    method: Method,
    uri: Uri,
    version: Version,
    body: B,
    peer: Option<std::net::IpAddr>,
    cleartext: bool,
    forwarded_for: ForwardedFor,
    stripped: &[String],
) -> UpstreamRequest<B> {
    // **Read before the filter loop, which removes the headers it needs.** A protocol switch is the
    // one message allowed to carry `Connection: upgrade` and `Upgrade` across this hop; everywhere
    // else they stay on the hop-by-hop list. See [`crate::upgrade`] for why the exception is one
    // message rather than a mode.
    let upgrade_token = crate::upgrade::requested_upgrade(&headers).map(str::to_owned);

    // Read before filtering: `Connection: X-Private` says `X-Private` is hop-local *for this
    // message*, so it has to be dropped along with the names above. Skipping this rule is how a
    // proxy leaks hop-local headers into the next hop.
    //
    // **This list is the reason the filter below cannot use `remove` by name alone**: the names it
    // carries exist nowhere but in this one message's `Connection` header. It is normally empty —
    // `Connection: keep-alive` names a directive, not a header, and is skipped by
    // [`connection_named`] — so the usual cost is one `Vec` that is never allocated into.
    // **Fast-pathed when the message has no `Connection` header at all**, which is every ordinary
    // request: `connection_named` then yields nothing without a `Vec`, and the scan of its values
    // — a lookup and a `to_str` per value — is skipped rather than done to collect zero names.
    let named: Vec<HeaderName> = if headers.contains_key(CONNECTION) {
        connection_named(&headers)
    } else {
        Vec::new()
    };

    // An address, not a `SocketAddr`: the port of an *incoming* connection is not part of what
    // `X-Forwarded-For` carries, and a caller that has only the peer's address (which is what a
    // listener reports) must not have to invent one to satisfy this signature.
    let forwarded_for_value = peer.map(format_peer);
    // **Cloned as the `HeaderValue` it already is**, not stringified and parsed back: the value
    // came out of a validated `HeaderMap`, and `HeaderValue` is `Bytes`-backed, so the clone is one
    // refcount rather than a copy plus a re-validation. `to_str` is still checked because an
    // opaque (non-ASCII) host value must not be re-appended as `X-Forwarded-Host`.
    let forwarded_host = headers
        .get(HOST)
        .filter(|host| host.to_str().is_ok())
        .cloned();

    // **Filtered in place, in one pass over the map.** This used to be eleven `remove` lookups
    // against the fixed list plus one per `Connection`-named, stripped or replaced name — each a
    // SipHash of the name and a probe, on a map with a handful of entries. `retain` (added in
    // `http` 1.6) instead visits every entry once: no hashing, no probes, no reallocation, and the
    // headers that survive are never touched.
    //
    // The predicate covers three sources of removal:
    //
    //   1. the fixed hop-by-hop list plus `Content-Length`, by name;
    //   2. the names *this message's* `Connection` header declared hop-local;
    //   3. the names the operator's `strip_headers` and `forwarded_for = "replace"` remove.
    //
    // **`Replace` discards the client's whole claim about the hop**, not only the address. Done as
    // its own predicate so a name added to `ADDRESS_HEADERS` later cannot be stripped on the CGI
    // side and forwarded here.
    let replace_claim = !forwarded_for.keeps_the_clients_value();
    headers.retain(|name, _| {
        if never_forwarded(name) || name == CONTENT_LENGTH {
            return false;
        }
        if !named.is_empty() && named.iter().any(|candidate| candidate == name) {
            return false;
        }
        // The operator's own list, applied before this function writes anything — so naming
        // `X-Forwarded-For` here yields the resolved address and not an empty header.
        //
        // `is_stripped` compares case-insensitively, which is the same match `remove` gave after
        // `HeaderName` normalised the name to lowercase. `stripped` is empty in every ordinary
        // deployment, so the guard is what keeps that loop out of the common path.
        if !stripped.is_empty() && volucer_core::is_stripped(name.as_str(), stripped) {
            return false;
        }
        if replace_claim
            && volucer_core::config::ADDRESS_HEADERS
                .iter()
                .any(|candidate| name.as_str().eq_ignore_ascii_case(candidate))
        {
            return false;
        }
        true
    });
    let mut outgoing = headers;

    // **Constructed, not relayed.** The client's `Connection` may be `keep-alive, Upgrade`, and
    // `keep-alive` is hop-local — forwarding it is the bug RFC 9110 §7.6.1 describes. Only the two
    // headers the switch itself needs are written, and only for a request that asked for one.
    if let Some(token) = upgrade_token.as_deref() {
        for (name, value) in crate::upgrade::upgrade_request_headers(token) {
            outgoing.insert(name, value);
        }
    }

    // **Room for the four headers written below, before any of them is appended.** Without it the
    // first append past the incoming map's capacity reallocates the bucket array — on every
    // ordinary request, because the incoming map is sized exactly by its parser.
    let added =
        usize::from(forwarded_for_value.is_some()) + usize::from(forwarded_host.is_some()) + 2;
    outgoing.reserve(added);

    if let Some(value) = forwarded_for_value {
        // Appended under the default, so a client-supplied value survives *before* ours rather than
        // instead of it. Under `Replace` the loop above already discarded the client's, so this is
        // the only element.
        //
        // A name the operator stripped is not resurrected by this server's own write: the list
        // says the origin must not receive it at all, and a value this server assembled is still
        // a value the origin would read as "a proxy spoke to me".
        if !volucer_core::is_stripped(X_FORWARDED_FOR.as_str(), stripped) {
            outgoing.append(&X_FORWARDED_FOR, value);
        }
    }
    if let Some(value) = forwarded_host {
        if !volucer_core::is_stripped(X_FORWARDED_HOST.as_str(), stripped) {
            outgoing.append(&X_FORWARDED_HOST, value);
        }
    }
    // From the socket, not from a header: `X-Forwarded-Proto` describes how *this* hop was
    // received, and a client cannot be allowed to claim it was TLS when it was not.
    if !volucer_core::is_stripped(X_FORWARDED_PROTO.as_str(), stripped) {
        outgoing.append(
            &X_FORWARDED_PROTO,
            HeaderValue::from_static(if cleartext { "http" } else { "https" }),
        );
    }

    // Constructed rather than forwarded — see this function's `TE` section. Appended after the
    // filter so a client-supplied value cannot survive alongside it, and added unconditionally
    // because a generic client that set it meant it.
    outgoing.append(hyper::header::TE, HeaderValue::from_static("trailers"));

    UpstreamRequest {
        method,
        uri,
        version,
        headers: outgoing,
        body,
        // Empty here: a request extension is carried by the caller, not derived from headers.
        // `UpstreamClient::request` moves it onto the outgoing request, which is what keeps
        // `hyper::ext::Protocol` alive for an extended `CONNECT` (RFC 8441).
        extensions: hyper::http::Extensions::new(),
    }
}

/// Make an origin's answer safe to pass to the client.
///
/// `Content-Length` is **kept**, and this is the one place the two paths deliberately differ.
/// `from_cgi` drops it and recomputes, because a CGI response's length is application-supplied and
/// can be wrong. An HTTP origin's is protocol-level framing: `hyper` re-validates it against the
/// frames it reads, so a mismatch is a clean protocol error rather than a desynchronised
/// connection — which is the failure mode to prefer.
///
/// **The map is filtered in place, in one pass.** This used to allocate a second `HeaderMap` and
/// `append` every surviving name and value into it, on the response leg of every request, and was
/// then an in-place `remove` per name. `HeaderMap::retain` (`http` 1.6) visits each entry once and
/// hashes nothing: the fixed hop-by-hop list and the names this message's own `Connection` header
/// declared hop-local are both tested per entry.
pub fn translate_response(mut response: UpstreamResponse) -> UpstreamResponse {
    // **Read before the filter loop, which removes the headers it needs.** A granted switch is the
    // one answer allowed to keep `Connection` and `Upgrade`: both are read here so the `101`'s
    // handshake echo can be re-inserted below, because a `101` whose `Upgrade` was stripped is a
    // browser-level failure with no server-side symptom.
    let upgrade_pairs = crate::upgrade::upgrade_response_headers(&response.headers);
    let granted = crate::upgrade::is_granted(&response.headers);

    let named = if response.headers.contains_key(CONNECTION) {
        connection_named(&response.headers)
    } else {
        Vec::new()
    };
    // One pass over the map rather than ten hashed lookups plus one per `Connection`-named
    // header; see the request-side filter in [`prepare_request`] for the reasoning.
    response.headers.retain(|name, _| {
        !never_forwarded(name) && !named.iter().any(|candidate| candidate == name)
    });

    if granted {
        for (name, value) in upgrade_pairs {
            response.headers.insert(name, value);
        }
    }

    // **`extensions` is carried across, never rebuilt.** This is where a `101`'s `OnUpgrade` is, so
    // a translation that produced a fresh value would strip the connection the caller needs to
    // complete the handshake. Moving the whole struct is the cheapest way to say that.
    response
}

/// The two trailer field names gRPC defines for an outcome, and the only two the server moves.
pub const GRPC_STATUS: &str = "grpc-status";
/// See [`GRPC_STATUS`].
pub const GRPC_MESSAGE: &str = "grpc-message";

/// The result of one call, as the application expressed it: a status and a message.
///
/// Taken out of a worker's response *headers*, because that is the only place an application can
/// put them: the worker protocol's `RESPONSE` head is a status and a list of headers, with no
/// trailer section of its own. The server moves the pair into the trailers, which is where gRPC
/// requires them to be — see [`grpc_reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcOutcome {
    /// The numeric status, as the application gave it.
    pub status: u8,
    /// The message, if the application sent one.
    pub message: Option<String>,
}

impl GrpcOutcome {
    /// Read the outcome an application expressed in its response headers.
    ///
    /// `None` when no `grpc-status` was sent, which is a *failure of the contract* rather than a
    /// successful call: gRPC's own rule is that an absent status is a protocol error, and the
    /// failure mode of treating it as `OK` is the worst one available — a call that failed is
    /// reported to the client as having succeeded, with an empty message. So it becomes
    /// [`GrpcStatus::Internal`] at the call site, along with a log line naming the application.
    ///
    /// A status that is not a number is `None` for the same reason: it is not a status, and
    /// guessing at what the application meant would be reporting a code it did not send.
    pub fn from_headers<'a, I>(headers: I) -> Option<Self>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut status: Option<u8> = None;
        let mut message: Option<String> = None;
        for (name, value) in headers {
            if name.eq_ignore_ascii_case(GRPC_STATUS) {
                // The *first* wins for both, matching how the CGI path resolves a duplicate header
                // and how a proxy reads a repeated one: a later duplicate must not be able to
                // overwrite the status the application stated first.
                if status.is_none() {
                    status = value.trim().parse::<u8>().ok();
                }
            } else if name.eq_ignore_ascii_case(GRPC_MESSAGE) && message.is_none() {
                message = Some(value.to_string());
            }
        }
        status.map(|status| GrpcOutcome { status, message })
    }
}

/// A gRPC reply this server constructs around an application's answer.
///
/// Four things have to be true together, and each alone is a call a client cannot read:
///
/// - **the HTTP status is `200`** — gRPC reports the outcome in the trailer section, and a client
///   that sees `500` reports "unexpected status" and never looks at the trailers;
/// - **`grpc-status` and `grpc-message` are in the trailer section, not in the headers** — gRPC's
///   specification requires it, because a streaming reply has to be able to send headers before its
///   outcome exists;
/// - **the trailer section is declared** with `Trailer:` — hyper's HTTP/1.1 encoder writes trailers
///   only for the fields that header names, and silently drops the rest (`is_valid_trailer_field`
///   and `encode_trailers` in `hyper`'s h1 `encode.rs`). Without it the reply is a chunked `200`
///   whose body ends `0\r\n\r\n` and a client reads a successful call with no message;
/// - **the body has an unknown length** — an exact size hint makes hyper conclude the body is
///   complete and never poll for a trailer section at all. That is `GrpcReplyBody::size_hint`.
///
/// The application's own bytes are passed through untouched: the server carries gRPC's
/// length-delimited framing without decoding it, which is the whole of "the schema is
/// not the server's problem". A message the application forgot to frame is a message the client
/// rejects, and that is the application's bug to see rather than one this server could fix by
/// guessing at the bytes.
pub fn grpc_reply<I>(headers: I, body: Vec<u8>) -> (hyper::StatusCode, HeaderMap, GrpcReplyBody)
where
    I: IntoIterator<Item = (String, String)>,
{
    let (headers, trailers) = grpc_headers(headers);
    (
        hyper::StatusCode::OK,
        headers,
        GrpcReplyBody {
            data: Some(bytes::Bytes::from(body)),
            trailers: Some(trailers),
        },
    )
}

/// The header block and trailer map an application's gRPC response headers become.
///
/// Shared by [`grpc_reply`] (buffered/unary) and the front-end's streamed gRPC path, so both
/// construct the same response head: outcome headers moved to the trailers, hop-by-hop and
/// `Content-Length` stripped, `Content-Type: application/grpc` ensured, and `Trailer`/`TE` declared
/// so HTTP/1.1 writes the trailer section.
pub fn grpc_headers<I>(headers: I) -> (HeaderMap, HeaderMap)
where
    I: IntoIterator<Item = (String, String)>,
{
    let headers = headers.into_iter();
    // Two passes over the application's headers are needed — one to take the outcome, one to build
    // what is left — so they are collected once rather than iterated twice. The list is a response's
    // headers, on the order of ten entries.
    let given: Vec<(String, String)> = headers.collect();

    let outcome = GrpcOutcome::from_headers(
        given
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );

    let mut outgoing = HeaderMap::with_capacity(given.len() + 1);
    let mut saw_content_type = false;
    for (name, value) in &given {
        // The outcome travels in the trailer section, so it must not also travel as a header. A
        // client that read `grpc-status: 0` from a header *and* a status from the trailers would be
        // reading two answers, and gRPC's own rule is that the header form is a protocol error.
        if name.eq_ignore_ascii_case(GRPC_STATUS) || name.eq_ignore_ascii_case(GRPC_MESSAGE) {
            continue;
        }
        // Hop-by-hop and framing headers do not cross this hop. `Content-Length` in particular has
        // to go: the body below deliberately reports an unknown length so hyper chooses chunked
        // framing, and a length that disagreed with it would be refused as a protocol error.
        //
        // The same list the response leg already uses, for the same reason and from the same place:
        // an application is the *other* side of this hop, so a header that must not cross one hop
        // must not cross this one either.
        if is_never_forwarded(name) || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            // A header the application sent that is not a header. Skipped rather than fatal, as in
            // `from_cgi`: the rest of the reply is still sendable, and a gRPC client that loses one
            // metadata entry is better served than one that gets no reply at all.
            continue;
        };
        if name == hyper::header::CONTENT_TYPE {
            saw_content_type = true;
        }
        outgoing.append(name, value);
    }

    // A gRPC reply with no content type is one a client refuses before it reads a byte of the body,
    // so the absence is filled in rather than passed on. Only the absence: an application that said
    // `application/grpc+proto` keeps it, because that is a claim about its own encoding.
    if !saw_content_type {
        outgoing.insert(
            hyper::header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc"),
        );
    }
    outgoing.insert(
        hyper::header::TRAILER,
        HeaderValue::from_static("grpc-status, grpc-message"),
    );
    outgoing.insert(hyper::header::TE, HeaderValue::from_static("trailers"));

    let trailers = match outcome {
        Some(outcome) => {
            let mut trailers = HeaderMap::new();
            trailers.insert(
                GRPC_STATUS,
                HeaderValue::from_str(&outcome.status.to_string())
                    .expect("a decimal number is a header value"),
            );
            if let Some(message) = outcome.message {
                // Percent-encoded ASCII is what the specification requires of this field, and the
                // application supplied a `String` that may not be. An unencodable message is dropped
                // rather than the call being failed: the status is the part a client branches on.
                if let Ok(value) = HeaderValue::from_str(&sanitise_grpc_message(&message)) {
                    trailers.insert(GRPC_MESSAGE, value);
                }
            }
            trailers
        }
        // No status at all is not a successful call, and reporting it as one is the failure this
        // whole function exists to prevent. `INTERNAL` is what gRPC means by "the server failed in a
        // way it cannot describe", and the application is who it happened to.
        None => grpc_trailers(GrpcStatus::Internal),
    };

    (outgoing, trailers)
}

/// Make a string safe to send as `grpc-message`.
///
/// The field is defined as percent-encoded ASCII, so anything outside the printable range —
/// including the percent sign itself, which would otherwise begin an escape sequence — has to be
/// encoded. Encoding is chosen over rejection because the message is advisory: a client shows it to
/// a developer, and a developer is better served by a mangled-but-present sentence than by nothing.
fn sanitise_grpc_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for byte in message.bytes() {
        if byte.is_ascii_graphic() || byte == b' ' {
            // `%` cannot survive verbatim: it would either be read as the start of an escape the
            // application never wrote, or make a client's decoder report a malformed field.
            if byte == b'%' {
                out.push_str("%25");
            } else {
                out.push(byte as char);
            }
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A body that yields the application's bytes and then a trailer section.
///
/// The sibling of [`GrpcErrorBody`], and the difference between them is the whole of tier B: that
/// one carries a failure and no data, this one carries data *and* an outcome. `poll_frame` yields at
/// most one data frame and then the trailers, and the two ordering rules that make trailers survive
/// hyper's HTTP/1.1 encoder are the same two — an unknown size hint while anything remains, and a
/// `Trailer` declaration on the response. Both are explained where they are implemented below.
pub struct GrpcReplyBody {
    data: Option<bytes::Bytes>,
    trailers: Option<HeaderMap>,
}

impl GrpcReplyBody {
    /// The bytes of the body, for the tests and for anything that needs to inspect them.
    pub fn data(&self) -> Option<&bytes::Bytes> {
        self.data.as_ref()
    }
}

impl hyper::body::Body for GrpcReplyBody {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<
        Option<std::result::Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>,
    > {
        // An empty data frame is skipped rather than yielded, so the two states below are "something
        // left to send" and "done" and the caller never sees a zero-length data frame before the
        // trailers — which a strict HTTP/2 client would accept but which no server needs to send.
        if let Some(data) = self.data.take() {
            if !data.is_empty() {
                return std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(data))));
            }
        }
        std::task::Poll::Ready(
            self.get_mut()
                .trailers
                .take()
                .map(|trailers| Ok(hyper::body::Frame::trailers(trailers))),
        )
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_none() && self.trailers.is_none()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        // Exactly zero only once there is genuinely nothing left, which is what `is_end_stream`
        // above already says. While anything remains the length is *unknown*, and that is not a
        // detail: `GrpcErrorBody::size_hint` carries the measurement, and the same one applies here
        // — an exact hint makes hyper write `Content-Length` and stop polling, so the trailer
        // section never exists and the call's outcome is lost. Unknown length is what selects the
        // chunked framing HTTP/1.1 has for trailers; HTTP/2 needs no chunking and is unaffected.
        if self.is_end_stream() {
            return hyper::body::SizeHint::with_exact(0);
        }
        hyper::body::SizeHint::default()
    }
}

/// A gRPC failure, as the wire spells one.
///
/// gRPC reports every outcome the same way: **HTTP 200 with a status in the trailers**, not an
/// HTTP error status. A proxy that answers `502` for a gRPC call has produced something no gRPC
/// client can read — the client sees an HTTP status it was not expecting and cannot map to a gRPC
/// status code, so the failure an operator needs to see becomes "unexpected status". This type is
/// the mapping, and it is the second of the two things a proxy needs to build for a gRPC call once
/// the transport works.
///
/// The numbers are the specification's, not invented here. Only the ones **this server can
/// actually determine** — every other code describes something that happened inside the
/// application, and a proxy that invented one would be lying about it. An application that wants
/// to say `NOT_FOUND` says it in its own trailers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcStatus {
    /// The origin could not be reached, or the connection died mid-call.
    ///
    /// `UNAVAILABLE` rather than `INTERNAL`, and the distinction matters to a client: the
    /// specification defines `UNAVAILABLE` as *transient*, and it is what makes a client retry
    /// against a different endpoint. A retryable failure reported as `INTERNAL` is a retry that
    /// never happens.
    Unavailable,
    /// The origin answered, but not in a way this server can pass on — a protocol error, or a
    /// response the pool refused.
    Internal,
    /// The route resolved to a backend that is not an upstream, or the origin's reply was not
    /// gRPC at all.
    Unimplemented,
    /// The caller has no allowance left: gRPC's `RESOURCE_EXHAUSTED`.
    ///
    /// The gRPC spelling of the HTTP `429` beside it, and the specification defines it as
    /// *retryable* — which is exactly the instruction a `Retry-After` carries on the HTTP side. A
    /// gRPC client cannot read a 429 at all, so without this a rate-limited call would reach a
    /// client as "unexpected HTTP status" and the retry would never happen.
    ResourceExhausted,
    /// The caller was refused by policy: gRPC's `PERMISSION_DENIED`.
    ///
    /// The gRPC spelling of the HTTP `403` beside it, and the pair is worth keeping apart from
    /// `RESOURCE_EXHAUSTED` for the reason the client acts differently on each: a rate-limited
    /// caller is told to come back, and a caller an access list refused is not. The specification
    /// makes `PERMISSION_DENIED` explicitly non-retryable, so a client that retries a
    /// `RESOURCE_EXHAUSTED` will not retry this.
    PermissionDenied,
    /// The caller did not say who it is, or said it wrongly: gRPC's `UNAUTHENTICATED`.
    ///
    /// The gRPC spelling of the HTTP `401`, and not `PERMISSION_DENIED`: this one is answered by
    /// sending credentials.
    Unauthenticated,
}

impl GrpcStatus {
    /// The numeric status, as gRPC defines it.
    pub fn code(self) -> u8 {
        match self {
            GrpcStatus::Unimplemented => 12,
            GrpcStatus::Internal => 13,
            GrpcStatus::Unavailable => 14,
            GrpcStatus::ResourceExhausted => 8,
            GrpcStatus::PermissionDenied => 7,
            GrpcStatus::Unauthenticated => 16,
        }
    }

    /// The status name, for a reader who is looking at a log rather than a client.
    pub fn name(self) -> &'static str {
        match self {
            GrpcStatus::Unimplemented => "UNIMPLEMENTED",
            GrpcStatus::Internal => "INTERNAL",
            GrpcStatus::Unavailable => "UNAVAILABLE",
            GrpcStatus::ResourceExhausted => "RESOURCE_EXHAUSTED",
            GrpcStatus::PermissionDenied => "PERMISSION_DENIED",
            GrpcStatus::Unauthenticated => "UNAUTHENTICATED",
        }
    }

    /// The message that travels beside the status.
    ///
    /// A constant rather than the failing operation's own error text, and that is a decision rather
    /// than laziness: `grpc-message` is percent-encoded ASCII (gRPC's own specification), and an
    /// origin's error message is arbitrary bytes which would have to be escaped or dropped. A
    /// client cannot act on "connection refused while dialling unix:/run/app.sock" any more than on
    /// this sentence; the operator can act on it, and the operator reads the log, where the real
    /// reason is written in full. So the wire carries a status a client can branch on and the
    /// **log** carries the reason a human needs.
    pub fn message(self) -> &'static str {
        match self {
            GrpcStatus::Unavailable => "the origin is unreachable",
            GrpcStatus::Internal => "the origin failed the call",
            GrpcStatus::Unimplemented => "this route is not served by a gRPC origin",
            // The one message a client is meant to *act* on rather than read, which is what the
            // specification asks for with a retryable code.
            GrpcStatus::ResourceExhausted => "the caller is over its rate limit",
            GrpcStatus::PermissionDenied => "this caller is not permitted",
            GrpcStatus::Unauthenticated => "this call needs valid credentials",
        }
    }
}

/// What a gRPC request's answer should be when this server produces it rather than the origin.
///
/// One constructor so the three things that must agree always do: **HTTP 200**, a `content-type` a
/// gRPC client accepts, and a trailer section carrying `grpc-status`. Any of the three alone is a
/// client that cannot read the answer — a `502` with correct trailers is unreadable, and a `200`
/// with the status in a *header* is unreadable too, because gRPC clients read the status from the
/// trailer section specifically so that a streaming reply can be answered before the status exists.
///
/// The body is empty because a failed call has no message. That is not a placeholder: a gRPC client
/// sees a zero-length body and a non-OK status and reports the status, which is exactly right.
pub fn grpc_error(status: GrpcStatus) -> (hyper::StatusCode, HeaderMap, GrpcErrorBody) {
    let mut headers = HeaderMap::new();
    // `application/grpc` with no suffix: there is no message, so there is no encoding to name.
    headers.insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("application/grpc"),
    );
    // **The declaration that makes the trailer section exist on HTTP/1.1.** hyper's h1 server writes
    // chunked framing for an unknown-length body, but it only enables its trailer-writing path when
    // the response carries a `Trailer` header naming the fields to come — read in
    // `hyper-1.12.0/src/proto/h1/role.rs`, where the `TRAILER` arm is what sets
    // `allowed_trailer_fields`. Without this header the reply is a chunked `200` whose body ends
    // `0\r\n\r\n` with **no trailers at all**, which a gRPC client reads as a successful call with an
    // empty message: the failure vanishes rather than being misreported, which is worse.
    //
    // HTTP/2 has native trailer frames and needs no declaration, so this is a no-op there — but it is
    // legal (`RFC 9113` §8.1) and it is what makes the same response correct on both transports.
    headers.insert(
        hyper::header::TRAILER,
        HeaderValue::from_static("grpc-status, grpc-message"),
    );
    headers.insert(hyper::header::TE, HeaderValue::from_static("trailers"));
    (
        hyper::StatusCode::OK,
        headers,
        GrpcErrorBody {
            trailers: Some(grpc_trailers(status)),
        },
    )
}

/// The trailer fields that carry a gRPC status.
///
/// Constructed rather than forwarded, and this is the header this tier exists to be able to write:
/// *"write `grpc-status` and `grpc-message` as trailers"* is the row
/// that needs no schema. `crates/volucer-upstream/tests/trailers.rs` had already measured the other
/// direction — that
/// an origin's trailers cross this proxy untouched — so this is the missing half.
pub fn grpc_trailers(status: GrpcStatus) -> HeaderMap {
    let mut trailers = HeaderMap::new();
    // A number as a decimal string, not a binary integer: gRPC's trailer fields are HTTP fields, and
    // `grpc-status` is defined as a decimal in ASCII.
    trailers.insert(
        "grpc-status",
        HeaderValue::from_str(&status.code().to_string())
            .expect("a decimal number is a header value"),
    );
    trailers.insert("grpc-message", HeaderValue::from_static(status.message()));
    trailers
}

/// A body that yields no data frames and then a trailer section.
///
/// Forty lines, and hand-written for the reason `crate::static_files`'s `FileBody` is: the natural
/// alternative is `http_body_util`'s adapters over a `Stream`, and the only way to build one without
/// a new dependency is `futures` — a large tree for a type whose whole content is "empty, then two
/// fields".
///
/// `poll_frame` yields `Frame::trailers` **exactly once**. `hyper` calls it again after that, and a
/// second `Some(trailers)` would be a protocol error; returning `None` is what ends the body cleanly.
pub struct GrpcErrorBody {
    /// Taken on the first poll rather than cloned, so the two states are "not yet sent" and "sent".
    trailers: Option<HeaderMap>,
}

impl hyper::body::Body for GrpcErrorBody {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<
        Option<std::result::Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>,
    > {
        std::task::Poll::Ready(
            self.get_mut()
                .trailers
                .take()
                .map(|trailers| Ok(hyper::body::Frame::trailers(trailers))),
        )
    }

    fn is_end_stream(&self) -> bool {
        // The body ends after the trailers, and `hyper` reads this to decide whether to keep the
        // connection — so it has to disagree with "no frames yet", not with "nothing to say".
        self.trailers.is_none()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        if self.trailers.is_none() {
            // Everything has been yielded, so the length really is zero and saying so lets hyper
            // frame it exactly.
            return hyper::body::SizeHint::with_exact(0);
        }
        // **Unknown, not zero, and a `with_exact(0)` here silently loses the trailers.** This is the
        // bug this test exists for: with an exact hint, hyper's HTTP/1.1 server concluded the body was
        // complete, wrote `Content-Length: 0` and never polled for a trailer section at all — so a
        // gRPC client got a `200` with no `grpc-status` anywhere and read it as an empty successful
        // call. An unknown length is what makes hyper choose chunked framing, which is the only
        // framing HTTP/1.1 has for a trailer section. (HTTP/2 needs no chunking, so this costs
        // nothing there.)
        hyper::body::SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Empty};
    use hyper::body::Body as _;
    use hyper::header::{CONNECTION, EXPECT, TRANSFER_ENCODING, UPGRADE};
    use std::net::IpAddr;

    fn peer() -> Option<IpAddr> {
        // An address with no port, which is what a listener reports and all `X-Forwarded-For`
        // carries.
        Some("203.0.113.7".parse().expect("an address"))
    }

    fn request(headers: HeaderMap) -> UpstreamRequest<Empty<bytes::Bytes>> {
        prepare_request(
            headers,
            Method::GET,
            Uri::from_static("/api?x=1"),
            Version::HTTP_11,
            Empty::new(),
            peer(),
            true,
            ForwardedFor::Append,
            &[],
        )
    }

    fn values(headers: &HeaderMap, name: &str) -> Vec<String> {
        headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn hop_by_hop_headers_do_not_cross() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert("proxy-authorization", HeaderValue::from_static("Basic x"));
        let outgoing = request(headers).headers;

        for absent in [
            "connection",
            "keep-alive",
            "transfer-encoding",
            "upgrade",
            "proxy-authorization",
        ] {
            assert!(
                !outgoing.contains_key(absent),
                "{absent} must not cross a hop"
            );
        }
    }

    #[test]
    fn a_header_named_by_connection_is_also_hop_local() {
        // The RFC 9110 §7.6.1 rule that is easy to miss, and the one a proxy test should pin:
        // `Connection: X-Private` makes `X-Private` hop-by-hop for *this* message.
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("X-Private"));
        headers.insert("X-Private", HeaderValue::from_static("secret"));
        headers.insert("x-public", HeaderValue::from_static("fine"));
        let outgoing = request(headers).headers;

        assert!(!outgoing.contains_key("x-private"), "named by Connection");
        assert!(outgoing.contains_key("x-public"), "not named");
    }

    #[test]
    fn te_trailers_is_constructed_for_every_request_and_the_clients_value_is_dropped() {
        // gRPC's protocol requires the server to see `TE: trailers`. It is hop-by-hop (RFC 9110
        // §7.6.1), so the client's own value must not cross — but the *intent* must, and exactly one
        // spelling of it, so this is the one header the proxy writes rather than forwards.
        let mut headers = HeaderMap::new();
        headers.insert(
            hyper::header::TE,
            HeaderValue::from_static("trailers, deflate"),
        );
        let outgoing = request(headers).headers;

        assert_eq!(
            values(&outgoing, "te"),
            vec!["trailers".to_string()],
            "the client's list must not survive: `deflate` would have the origin compress a reply \
             this server never negotiated"
        );

        // And it is added for a request that did not ask, because the value is what the next hop
        // needs to know rather than a copy of the characters that arrived.
        let outgoing = request(HeaderMap::new()).headers;
        assert_eq!(values(&outgoing, "te"), vec!["trailers".to_string()]);
    }

    #[test]
    fn a_grpc_failure_is_http_200_with_the_status_in_the_trailers() {
        // The mapping that is the whole of what a gRPC proxy still needs once the transport works.
        // Every
        // assertion here is a different way for a gRPC client to be unable to read the answer:
        //
        // - a `502` is unreadable, because gRPC reports outcomes in trailers and the client never
        //   sees one under an HTTP error status;
        // - a status in a *header* rather than a trailer is unreadable for a streamed reply, which
        //   is the case the trailer convention exists for;
        // - a `content-type` that is not `application/grpc` makes a client reject the reply before
        //   it ever looks at the status.
        let (status, headers, body) = grpc_error(GrpcStatus::Unavailable);

        assert_eq!(status, hyper::StatusCode::OK, "a gRPC failure is HTTP 200");
        assert_eq!(
            headers.get(hyper::header::CONTENT_TYPE).unwrap(),
            "application/grpc",
            "or a client will not read it as gRPC at all"
        );

        // The trailer section, read off the body rather than inspected as a field: the question is
        // what a client receives, and a `HeaderMap` this function also returned could agree with a
        // body that yields nothing.
        let frames = tokio_test_block_on(collect_frames(body));
        assert_eq!(frames.data, 0, "a failed call carries no message");
        let trailers = frames.trailers.expect("the status must be in the trailers");
        assert_eq!(
            trailers.get("grpc-status").map(|v| v.to_str().unwrap()),
            Some("14"),
            "UNAVAILABLE is 14, and it is the code the specification lets a client retry. Got \
             {trailers:?}, which is either no status at all or the wrong one"
        );
        assert_eq!(
            trailers.get("grpc-message").unwrap(),
            "the origin is unreachable"
        );

        // The control: the same call with a status an origin would send, so the mapping is a mapping
        // rather than one hard-coded answer.
        let (_, _, body) = grpc_error(GrpcStatus::Unimplemented);
        let trailers = tokio_test_block_on(collect_frames(body))
            .trailers
            .expect("trailers");
        assert_eq!(trailers.get("grpc-status").unwrap(), "12");

        // And no status is spelled as a *name*: `grpc-status` is defined as a decimal in ASCII, and
        // a client parsing `UNAVAILABLE` would fail or, worse, read a number out of it.
        for status in [
            GrpcStatus::Unavailable,
            GrpcStatus::Internal,
            GrpcStatus::Unimplemented,
        ] {
            let code = status.code().to_string();
            assert!(
                code.parse::<u8>().is_ok(),
                "{} must be a decimal, not a name",
                status.name()
            );
        }
    }

    /// The frames a body yields, collected without an executor.
    ///
    /// `Waker::noop()` rather than a hand-written no-op waker, which is a clippy error now
    /// (`manual_noop_waker`) and was three lines of code doing what one call does.
    ///
    /// A hand-rolled `block_on` at all because the crates that would provide one — `futures`, tokio's
    /// `test-util` — are not dependencies of this crate, and the async work here is a `poll_frame`
    /// that is `Ready` on its first call. That is worth stating: a helper that silently needed an
    /// executor would hide the fact that this body never awaits.
    fn tokio_test_block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("this body must never be pending"),
        }
    }

    /// What a body actually yields: the data bytes and the trailer fields, separately.
    struct Frames {
        data: usize,
        trailers: Option<HeaderMap>,
    }

    /// Collect `GrpcErrorBody` specifically rather than any `Body`.
    ///
    /// Concrete rather than generic because the generic version needs `Data: Buf` and `Error:
    /// Display` bounds that only this one type satisfies here — and a helper that had to be
    /// *more* general than its one caller would be a helper nobody could use again anyway.
    async fn collect_frames(body: GrpcErrorBody) -> Frames {
        let mut data = 0;
        let mut trailers = None;
        let mut body = Box::pin(body);
        loop {
            let frame = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await;
            match frame {
                None => break,
                Some(Ok(frame)) => {
                    if let Some(chunk) = frame.data_ref() {
                        data += chunk.len();
                    }
                    if let Ok(fields) = frame.into_trailers() {
                        assert!(trailers.is_none(), "trailers are yielded exactly once");
                        trailers = Some(fields);
                    }
                }
                Some(Err(err)) => panic!("the body must not fail: {err}"),
            }
        }
        Frames { data, trailers }
    }

    #[test]
    fn a_grpc_call_is_recognised_by_its_content_type_and_nothing_else() {
        // The server never parses a message, so `content-type` is the whole
        // of what identifies a gRPC call — including the `-web` and `+json` forms, which are still
        // gRPC's framing and still need the h2 path and the trailer handling.
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                hyper::header::CONTENT_TYPE,
                HeaderValue::from_str(value).expect("a header value"),
            );
            is_grpc(&headers)
        };

        assert!(with("application/grpc"));
        assert!(with("application/grpc+proto"));
        assert!(with("application/grpc+json"));
        assert!(with("application/grpc-web"));
        assert!(with("application/grpc-web+proto"));
        // Case and surrounding whitespace are not the protocol.
        assert!(with("Application/GRPC+Proto"));
        assert!(with(" application/grpc "));

        assert!(!with("application/json"));
        assert!(!with("application/grpcx"));
        assert!(!with("text/plain"));
        assert!(!is_grpc(&HeaderMap::new()), "no content-type is not gRPC");
    }

    #[test]
    fn content_length_and_expect_are_dropped_from_the_request() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("12"));
        headers.insert(EXPECT, HeaderValue::from_static("100-continue"));
        let outgoing = request(headers).headers;

        // hyper re-derives framing from the body, and a stale length desynchronises a connection.
        assert!(!outgoing.contains_key("content-length"));
        // We never emit an interim 100, so a client waiting for one would wait for nothing.
        assert!(!outgoing.contains_key("expect"));
    }

    #[test]
    fn duplicate_headers_survive_as_duplicates() {
        // The loss the CGI path makes on purpose (`build_params` joins with ", ") and this path
        // must not: two `Cookie` headers are two cookies, and a join changes their meaning.
        let mut headers = HeaderMap::new();
        headers.append("x-tag", HeaderValue::from_static("one"));
        headers.append("x-tag", HeaderValue::from_static("two"));
        let outgoing = request(headers).headers;

        assert_eq!(values(&outgoing, "x-tag"), vec!["one", "two"]);
    }

    #[test]
    fn the_clients_host_is_kept_verbatim() {
        // It is the vhost identity the origin routes on, so it must be what the client asked for
        // and not what this server dialled.
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("shop.example.com"));
        let outgoing = request(headers).headers;

        assert_eq!(values(&outgoing, "host"), vec!["shop.example.com"]);
        assert_eq!(
            values(&outgoing, "x-forwarded-host"),
            vec!["shop.example.com"]
        );
    }

    #[test]
    fn forwarded_for_is_appended_to_the_clients_own_claim() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
        let outgoing = request(headers).headers;

        // The client's claim stays visible, and the peer we actually saw is last — which is the
        // position a correct origin reads. Replacing instead would let a client forge its own
        // address to an origin that trusts this server for the header.
        assert_eq!(
            values(&outgoing, "x-forwarded-for"),
            vec!["198.51.100.9", "203.0.113.7"]
        );
    }

    #[test]
    fn forwarded_proto_comes_from_the_socket_not_from_a_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        // A cleartext request that *claims* to be https: the claim must not become the only value,
        // and ours must say what actually happened.
        let outgoing = prepare_request(
            headers,
            Method::GET,
            Uri::from_static("/"),
            Version::HTTP_11,
            Empty::<bytes::Bytes>::new(),
            peer(),
            true,
            ForwardedFor::Append,
            &[],
        )
        .headers;

        assert_eq!(
            values(&outgoing, "x-forwarded-proto"),
            vec!["https", "http"]
        );
    }

    #[test]
    fn replace_discards_the_whole_address_family_the_client_sent() {
        // The mode exists for an origin that reads the *first* element — which is what an
        // application with no trusted-proxy setting does — so the client's claim must be gone
        // entirely rather than merely preceded by ours.
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        headers.insert(
            hyper::header::HOST,
            HeaderValue::from_static("example.test"),
        );
        headers.insert("x-forwarded-host", HeaderValue::from_static("evil.test"));
        headers.insert("forwarded", HeaderValue::from_static("for=198.51.100.9"));
        // Not an address header, so it must survive: the rule is about claims on the hop, not a
        // blanket strip of anything beginning with `x-`.
        headers.insert("x-request-id", HeaderValue::from_static("abc"));

        let outgoing = prepare_request(
            headers,
            Method::GET,
            Uri::from_static("/"),
            Version::HTTP_11,
            Empty::<bytes::Bytes>::new(),
            peer(),
            true,
            ForwardedFor::Replace,
            &[],
        )
        .headers;

        assert_eq!(
            values(&outgoing, "x-forwarded-for"),
            vec!["203.0.113.7"],
            "one element, and it is the address this server saw"
        );
        assert!(
            !outgoing.contains_key("forwarded"),
            "RFC 7239 is a claim too"
        );
        assert_eq!(values(&outgoing, "x-forwarded-proto"), vec!["http"]);
        // The client cannot have named a host it was not asked to; the socket's hop decides.
        assert_eq!(values(&outgoing, "x-forwarded-host"), vec!["example.test"]);
        assert_eq!(values(&outgoing, "x-request-id"), vec!["abc"]);
    }

    #[test]
    fn a_stripped_name_is_removed_before_this_servers_own_value_is_written() {
        // The two halves of the header fix compose: `strip_headers` names a header the origin must
        // never receive, and naming `X-Forwarded-For` must therefore remove the client's claim *and*
        // stop this server writing one — an origin reading a forwarded address it never asked for is
        // the same trust decision from the other side.
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
        headers.insert("cf-connecting-ip", HeaderValue::from_static("8.8.8.8"));
        headers.insert("x-kept", HeaderValue::from_static("yes"));

        let stripped = vec![
            "X-Forwarded-For".to_string(),
            "CF-Connecting-IP".to_string(),
        ];
        let outgoing = prepare_request(
            headers,
            Method::GET,
            Uri::from_static("/"),
            Version::HTTP_11,
            Empty::<bytes::Bytes>::new(),
            peer(),
            true,
            ForwardedFor::Append,
            &stripped,
        )
        .headers;

        assert!(
            !outgoing.contains_key("x-forwarded-for"),
            "the client's claim must not survive the list"
        );
        assert!(
            !outgoing.contains_key("cf-connecting-ip"),
            "a name the operator stripped must not reach the origin"
        );
        assert_eq!(values(&outgoing, "x-kept"), vec!["yes"]);
    }

    #[test]
    fn a_request_arriving_without_a_peer_still_gets_a_proto() {
        let outgoing = prepare_request(
            HeaderMap::new(),
            Method::GET,
            Uri::from_static("/"),
            Version::HTTP_11,
            Empty::<bytes::Bytes>::new(),
            None,
            false,
            ForwardedFor::Append,
            &[],
        )
        .headers;

        assert!(!outgoing.contains_key("x-forwarded-for"));
        assert_eq!(values(&outgoing, "x-forwarded-proto"), vec!["https"]);
    }

    fn response(headers: HeaderMap) -> UpstreamResponse {
        translate_response(UpstreamResponse {
            status: hyper::StatusCode::OK,
            headers,
            body: http_body_util::Full::new(bytes::Bytes::new())
                .map_err(|never: std::convert::Infallible| match never {})
                .boxed_unsync(),
            version: Version::HTTP_11,
            extensions: hyper::http::Extensions::new(),
        })
    }

    #[test]
    fn two_set_cookie_headers_stay_two() {
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("a=1; Path=/"));
        headers.append("set-cookie", HeaderValue::from_static("b=2; Path=/"));
        let outgoing = response(headers).headers;

        assert_eq!(
            values(&outgoing, "set-cookie"),
            vec!["a=1; Path=/", "b=2; Path=/"]
        );
    }

    #[test]
    fn the_origins_content_length_is_kept() {
        // The deliberate difference from `from_cgi`: this one is protocol framing, and hyper
        // re-validates it, so a mismatch is a protocol error rather than a desync.
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
        let outgoing = response(headers).headers;

        assert_eq!(values(&outgoing, "content-length"), vec!["5"]);
    }

    #[test]
    fn the_response_side_honours_connection_naming_too() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("X-Origin-Internal"));
        headers.insert("X-Origin-Internal", HeaderValue::from_static("hop"));
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        let outgoing = response(headers).headers;

        assert!(!outgoing.contains_key("x-origin-internal"));
        assert!(!outgoing.contains_key("connection"));
        assert_eq!(values(&outgoing, "content-type"), vec!["text/plain"]);
    }

    #[test]
    fn header_names_are_compared_case_insensitively() {
        // A client sending `CONNECTION` in any case still gets the header dropped; `HeaderName`
        // normalises, so this pins that the *rule* does not depend on it.
        let mut headers = HeaderMap::new();
        headers.insert("Connection", HeaderValue::from_static("X-Y"));
        headers.insert("x-y", HeaderValue::from_static("z"));
        let outgoing = request(headers).headers;

        assert!(!outgoing.contains_key("x-y"));
    }

    fn outcome(headers: &[(&str, &str)]) -> Option<GrpcOutcome> {
        GrpcOutcome::from_headers(headers.iter().copied())
    }

    #[test]
    fn an_application_states_its_outcome_in_two_response_headers() {
        assert_eq!(
            outcome(&[("grpc-status", "0"), ("grpc-message", "OK")]),
            Some(GrpcOutcome {
                status: 0,
                message: Some("OK".to_string()),
            })
        );
        // The name is matched case-insensitively, because an application writing `Grpc-Status` has
        // sent the same field — and a PHP header block is written by the application, not by `hyper`.
        assert_eq!(
            outcome(&[("Grpc-Status", "5"), ("GRPC-MESSAGE", "not found")]),
            Some(GrpcOutcome {
                status: 5,
                message: Some("not found".to_string()),
            })
        );
        // A status with no message is legal: the status is the part a client branches on.
        assert_eq!(
            outcome(&[("grpc-status", "0")]),
            Some(GrpcOutcome {
                status: 0,
                message: None,
            })
        );
        // Whitespace around the number is not part of it.
        assert_eq!(outcome(&[("grpc-status", " 14 ")]).unwrap().status, 14);

        // **No status is not a successful call.** `None` rather than a default of `0`, because
        // defaulting would report a call that failed as having succeeded with an empty message —
        // which is the one failure mode this whole path exists to prevent.
        assert_eq!(outcome(&[]), None);
        assert_eq!(outcome(&[("grpc-message", "OK")]), None);
        // Something that is not a number is not a status. Guessing at what the application meant
        // would be reporting a code it never sent.
        assert_eq!(outcome(&[("grpc-status", "")]), None);
        assert_eq!(outcome(&[("grpc-status", "OK")]), None);
        assert_eq!(outcome(&[("grpc-status", "-1")]), None);
        assert_eq!(outcome(&[("grpc-status", "300")]), None);

        // A duplicate takes the *first*, matching how the CGI path resolves a repeated header, so a
        // later one cannot overwrite the status the application stated first.
        assert_eq!(
            outcome(&[("grpc-status", "0"), ("grpc-status", "13")])
                .unwrap()
                .status,
            0
        );
        assert_eq!(
            outcome(&[
                ("grpc-status", "13"),
                ("grpc-message", "first"),
                ("grpc-message", "second"),
            ])
            .unwrap()
            .message
            .as_deref(),
            Some("first")
        );
    }

    /// The four things a gRPC reply has to be, asserted together because each alone is a call a
    /// client cannot read.
    #[test]
    fn a_reply_puts_the_outcome_in_the_trailers_and_the_status_is_200() {
        let (status, headers, body) = grpc_reply(
            [
                (
                    "content-type".to_string(),
                    "application/grpc+proto".to_string(),
                ),
                ("grpc-status".to_string(), "0".to_string()),
                ("grpc-message".to_string(), "OK".to_string()),
                ("x-app".to_string(), "kept".to_string()),
            ],
            b"\x00\x00\x00\x00\x05hello".to_vec(),
        );

        // 1. HTTP 200, always. A gRPC client sees an error status and reports "unexpected status",
        //    never reading the trailers — so the failure it is being told about is lost.
        assert_eq!(status, hyper::StatusCode::OK);

        // 2. The status is a *trailer*, not a header. A header is sent before the body, and a streamed
        //    reply's outcome does not exist yet at that point, which is why the protocol puts it after.
        assert!(
            !headers.contains_key("grpc-status") && !headers.contains_key("grpc-message"),
            "the outcome must not also travel as headers: {headers:?}"
        );

        // 3. The trailer section is declared. hyper's h1 encoder writes only the fields this names,
        //    and silently drops the rest — so without it the reply is a chunked `200` whose body ends
        //    `0\r\n\r\n` and the client reads a successful call with an empty message.
        assert_eq!(
            headers.get(hyper::header::TRAILER).unwrap(),
            "grpc-status, grpc-message"
        );

        // 4. The application's own headers survive, including its encoding claim.
        assert_eq!(
            headers.get(hyper::header::CONTENT_TYPE).unwrap(),
            "application/grpc+proto"
        );
        assert_eq!(headers.get("x-app").unwrap(), "kept");

        // And the framing rule that makes the trailer section exist at all: an *unknown* size while
        // anything remains. An exact hint makes hyper conclude the body is complete and never poll
        // for trailers.
        assert_eq!(body.size_hint().exact(), None);

        let frames = poll_to_completion(collect_frames_of(body));
        assert_eq!(frames.data, b"\x00\x00\x00\x00\x05hello".len());
        let trailers = frames.trailers.expect("the outcome has to arrive");
        assert_eq!(trailers.get(GRPC_STATUS).unwrap(), "0");
        assert_eq!(trailers.get(GRPC_MESSAGE).unwrap(), "OK");
    }

    /// An application that sends no status is reported as a **failure**, not as success.
    ///
    /// The falsification half of the test above: `grpc_reply` would still produce a well-formed reply
    /// if it defaulted a missing status to `0`, and the difference is only visible in the trailers.
    /// A call that failed being reported as having succeeded is the worst outcome this path can
    /// produce, so it has its own assertion.
    #[test]
    fn a_reply_with_no_status_is_internal_rather_than_a_success() {
        let (status, headers, body) = grpc_reply(
            [("content-type".to_string(), "application/grpc".to_string())],
            Vec::new(),
        );

        assert_eq!(status, hyper::StatusCode::OK);
        assert!(headers.contains_key(hyper::header::TRAILER));

        let frames = poll_to_completion(collect_frames_of(body));
        let trailers = frames.trailers.expect("a status is always sent");
        assert_eq!(
            trailers.get(GRPC_STATUS).unwrap(),
            "13",
            "an absent status is INTERNAL: reporting it as 0 tells a client a failed call succeeded"
        );
    }

    /// A reply with no content type gets one, because a gRPC client refuses the answer otherwise.
    #[test]
    fn a_reply_with_no_content_type_is_given_grpcs() {
        let (_, headers, _) =
            grpc_reply([("grpc-status".to_string(), "0".to_string())], Vec::new());
        assert_eq!(
            headers.get(hyper::header::CONTENT_TYPE).unwrap(),
            "application/grpc"
        );
    }

    /// Framing and hop-by-hop headers do not cross from an application either.
    ///
    /// `Content-Length` is the load-bearing one: the body reports an unknown length so that hyper
    /// chooses chunked framing, and an application-supplied length that disagreed with it would be a
    /// protocol error rather than a reply.
    #[test]
    fn an_applications_framing_headers_do_not_cross() {
        let (_, headers, _) = grpc_reply(
            [
                ("grpc-status".to_string(), "0".to_string()),
                ("content-length".to_string(), "999".to_string()),
                ("transfer-encoding".to_string(), "chunked".to_string()),
                ("connection".to_string(), "keep-alive".to_string()),
                ("keep-alive".to_string(), "timeout=5".to_string()),
            ],
            b"body".to_vec(),
        );

        for absent in [
            "content-length",
            "transfer-encoding",
            "connection",
            "keep-alive",
        ] {
            assert!(
                !headers.contains_key(absent),
                "{absent} must not cross from the application: {headers:?}"
            );
        }
    }

    /// A `grpc-message` with bytes a header cannot hold is encoded rather than dropped or fatal.
    ///
    /// The field is percent-encoded ASCII by definition. An application's error text is arbitrary
    /// bytes, so something has to give — and the status is the part a client branches on, which is why
    /// the message is made presentable rather than the call being failed.
    #[test]
    fn a_message_with_unusual_bytes_is_percent_encoded() {
        let (_, _, body) = grpc_reply(
            [
                ("grpc-status".to_string(), "13".to_string()),
                (
                    "grpc-message".to_string(),
                    "bad \"quote\" % and a\nnewline".to_string(),
                ),
            ],
            Vec::new(),
        );

        let frames = poll_to_completion(collect_frames_of(body));
        let value = frames.trailers.unwrap();
        let message = value.get(GRPC_MESSAGE).unwrap().to_str().unwrap();
        // The newline can only be sent as an escape, and `%` cannot survive verbatim: it would be
        // read as the start of an escape the application never wrote.
        assert_eq!(message, "bad \"quote\" %25 and a%0Anewline");
    }

    /// `is_grpc_media_type` is the same rule as `is_grpc`, and both are reachable.
    ///
    /// Two entry points because the two callers hold different types — a listener has a `HeaderMap`,
    /// a worker's answer has a `String` — and the risk of splitting one rule in two is that they drift.
    #[test]
    fn the_media_type_test_is_the_same_rule_from_a_string() {
        assert!(is_grpc_media_type("application/grpc"));
        assert!(is_grpc_media_type("application/grpc+proto"));
        assert!(is_grpc_media_type(" Application/GRPC "));
        assert!(!is_grpc_media_type("application/grpcx"));
        assert!(!is_grpc_media_type("application/json"));
        assert!(!is_grpc_media_type(""));
    }

    /// Collect the frames of a `GrpcReplyBody`, the same way `collect_frames` does for the error body.
    async fn collect_frames_of(body: GrpcReplyBody) -> Frames {
        let mut data = 0;
        let mut trailers = None;
        let mut body = Box::pin(body);
        loop {
            let frame = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await;
            match frame {
                None => break,
                Some(Ok(frame)) => {
                    if let Some(chunk) = frame.data_ref() {
                        data += chunk.len();
                    }
                    if let Ok(fields) = frame.into_trailers() {
                        assert!(trailers.is_none(), "trailers are yielded exactly once");
                        trailers = Some(fields);
                    }
                }
                Some(Err(err)) => panic!("the body must not fail: {err}"),
            }
        }
        Frames { data, trailers }
    }

    /// A minimal executor, so `translate.rs`'s tests stay free of a runtime dependency.
    ///
    /// The alternative is making the whole module `#[tokio::test]`, which needs the `macros` and
    /// `rt` features on a crate whose *library* has no async runtime at all — a dev-dependency
    /// would hide that, but this is four lines and describes what these bodies actually need: **they
    /// never return `Pending`**, because every one of them answers from state it already holds.
    fn poll_to_completion<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => value,
            // A `panic!` rather than a loop: a body that suspends would be a body that never answers,
            // and looping here would turn that into a hang instead of a failure.
            Poll::Pending => panic!("these bodies never return Pending"),
        }
    }

    #[test]
    fn a_switching_request_carries_only_the_two_headers_the_switch_needs() {
        // The client's own `Connection: keep-alive, Upgrade` must not be relayed — `keep-alive` is
        // hop-local — and the `Sec-WebSocket-*` headers must survive untouched, because they are
        // ordinary end-to-end headers and this hop does not reimplement the handshake.
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            "sec-websocket-key",
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        headers.insert("sec-websocket-version", HeaderValue::from_static("13"));

        let outgoing = request(headers).headers;

        assert_eq!(values(&outgoing, "connection"), vec!["upgrade"]);
        assert_eq!(values(&outgoing, "upgrade"), vec!["websocket"]);
        assert_eq!(
            values(&outgoing, "sec-websocket-key"),
            vec!["dGhlIHNhbXBsZSBub25jZQ=="],
            "the key is end-to-end and must reach the origin unchanged"
        );
        assert_eq!(values(&outgoing, "sec-websocket-version"), vec!["13"]);
    }

    #[test]
    fn a_granted_switch_keeps_the_headers_the_client_validates() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            "sec-websocket-accept",
            HeaderValue::from_static("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        );
        let outgoing = response(headers).headers;

        assert_eq!(values(&outgoing, "connection"), vec!["Upgrade"]);
        assert_eq!(values(&outgoing, "upgrade"), vec!["websocket"]);
        assert_eq!(
            values(&outgoing, "sec-websocket-accept"),
            vec!["s3pPLMBiTxaQ9kYGzzhZRbK+xOo="],
            "the accept value is computed by the origin and must not be rewritten here"
        );
    }

    #[test]
    fn an_ordinary_response_still_has_no_upgrade_headers() {
        // The regression this pins: the exception must be scoped to a `101`. An origin that echoes
        // a stray `Upgrade` on a `200` must not have it relayed, because a browser reading one on a
        // normal response is a connection the client may try to switch.
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        let outgoing = response(headers).headers;

        assert!(!outgoing.contains_key("upgrade"));
        assert!(!outgoing.contains_key("connection"));
    }

    #[test]
    fn an_ordinary_request_still_has_no_upgrade_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(UPGRADE, HeaderValue::from_static("h2c"));
        headers.insert("host", HeaderValue::from_static("example.test"));
        let outgoing = request(headers).headers;

        assert!(
            !outgoing.contains_key("upgrade"),
            "an `Upgrade` without `Connection: upgrade` is not a switch and must not cross the hop"
        );
    }
}
