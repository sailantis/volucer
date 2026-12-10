//! The pooled client that reaches an origin, and the request/response pair it moves.
//!
//! # The pool is `hyper-util`'s, deliberately
//!
//! A hand-rolled pool was the alternative and it loses on one row: **upgrades**. `client-legacy`'s
//! `Poolable` hands the connection's parts back as an `UpgradeableConnection` once a handshake
//! succeeds, which is the mechanism a WebSocket proxy is built on — and a pool we own cannot give
//! the raw connection back, because it has already wrapped it in its own framing. Reconnecting to
//! upgrade is not equivalent. Keep-alive, HTTP/2 multiplexing, `Upgrade: h2c` and the idle timeout
//! come along with it for free.
//!
//! One plan hazard does **not** transfer here, and it is worth saying so: the FastCGI pool keeps
//! `MAX_IDLE_CONNECTIONS = 1` because `php-fpm` counts a parked connection as an *active child*, so
//! every idle connection permanently removes one worker from the set the master dispatches to. An
//! HTTP origin does not work that way — keep-alive is exactly what it expects — so the upstream pool
//! is allowed to be what `client-legacy` defaults to.
//!
//! # The connector is ours, and that is the only custom part
//!
//! `hyper-util`'s `HttpConnector` is hardcoded to TCP and refuses any scheme but `http`. The pool,
//! the state machines and the upgrade machinery are all still its own; a connector is only asked
//! "give me an IO for this URI", so it is the one seam where a unix socket and a TLS handshake fit
//! without a second copy of the rest.

mod connect;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::Request;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

use crate::error::{Result, UpstreamError};
use crate::origin::Origin;

/// A request on its way to an origin.
///
/// The `http` crate's own types, which is not a coincidence worth hiding: an HTTP request *is* a
/// method, a URI, a version, headers and a body, and inventing a parallel representation of a type
/// already in the build would be the CGI flattening again in the other direction. `http` arrives
/// through `hyper`, so this adds no dependency.
///
/// The generic body is what makes the translation testable without a network: a test can drive
/// [`UpstreamRequest`] and [`translate_response`](crate::translate_response) with a body whose
/// frames arrive on a timer.
#[derive(Debug)]
pub struct UpstreamRequest<B> {
    /// The method, unchanged.
    pub method: hyper::Method,
    /// **Origin-form** — the path and query only. The origin is the backend's address, so it is not
    /// part of the request line; it is the pool's business instead.
    pub uri: hyper::Uri,
    /// The client's version as it arrived. `hyper` negotiates with the origin independently, so
    /// this is informational rather than the version that will be sent.
    pub version: hyper::Version,
    /// Multi-valued: `HeaderMap` is a multimap, so two headers with one name survive as two, which
    /// is the whole reason this path does not go through CGI.
    pub headers: hyper::HeaderMap,
    /// The body, still streaming.
    pub body: B,
    /// Request extensions, carried across the hop.
    ///
    /// **`Request::builder()` does not forward these, and that is why the field exists.** A
    /// `http::Extensions` map travels with a request beside its headers and its body, and `hyper`
    /// uses it for facts a header cannot express. The one that matters here is
    /// `hyper::ext::Protocol`, which marks an extended `CONNECT` (RFC 8441, so a WebSocket over
    /// HTTP/2 or HTTP/3): dropping it silently turns such a request into an ordinary `CONNECT` to
    /// an origin that never asked for one.
    ///
    /// Empty for every ordinary request, so a caller that does not care can leave it `Default`.
    pub extensions: hyper::http::Extensions,
}

impl<B> UpstreamRequest<B> {
    /// Whether this request asks for a protocol switch in the **HTTP/1.1** form.
    ///
    /// `Connection: upgrade` plus an `Upgrade` token — the message [`crate::upgrade`] exists to
    /// carry across a hop. Deliberately *not* true for RFC 8441's extended `CONNECT`, which is the
    /// other spelling of the same intent and needs the opposite treatment: it is only meaningful on
    /// an HTTP/2 hop, so a check that caught both would refuse the form that works.
    ///
    /// Read by [`UpstreamClient::request`] to refuse the one combination this client cannot carry:
    /// an HTTP/1.1 switch over a hop that turned out to be HTTP/2.
    pub fn switches_protocol(&self) -> bool {
        if self.extensions.get::<hyper::ext::Protocol>().is_some() {
            return false;
        }
        crate::upgrade::requested_upgrade(&self.headers).is_some()
    }
}

/// What an origin answered.
#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: hyper::StatusCode,
    pub headers: hyper::HeaderMap,
    /// **Not `BoxBody`.** `hyper`'s server bounds the response body as `B: Body + 'static` with no
    /// `Send` or `Sync`, while `hyper::body::Incoming` is not `Sync` — it can wrap an
    /// `h2::RecvStream`. `BoxBody` requires both, so boxing an origin's body into it does not
    /// compile, which makes this a one-word change with a verified reason rather than a preference.
    pub body: UpstreamBody,
    /// The version the origin answered with, not necessarily the one that was sent.
    pub version: hyper::Version,
    /// Response extensions, carried back from the origin.
    ///
    /// **This is where `hyper` puts `hyper::upgrade::OnUpgrade` on a `101 Switching Protocols`,
    /// and dropping it is what makes an upgrade impossible.** `UpstreamClient::request` used to
    /// clone only `response.headers()`, so the half of the connection needed to complete a
    /// handshake was discarded before a caller could see it. Also carries `hyper::ext::Protocol`
    /// on an extended `CONNECT`.
    pub extensions: hyper::http::Extensions,
}

/// The body type an origin's answer is boxed into.
///
/// The error is `io::Error` rather than `hyper::Error` so this can be handed to the same response
/// type the static-file and CGI paths use; `Incoming`'s error is mapped at the boundary, where the
/// only question anyone asks about it is whether the connection failed.
pub type UpstreamBody = UnsyncBoxBody<Bytes, std::io::Error>;

/// A pooled client for one origin.
///
/// Cloneable and cheap to clone: the connection pool, the connector and the configuration are all
/// behind `Arc` inside `client-legacy`'s `Client`, so a clone shares the pool rather than making a
/// second one.
#[derive(Debug)]
pub struct UpstreamClient<B> {
    origin: Arc<Origin>,
    client: Client<connect::Connector, B>,
    /// The same pool, **pinned to HTTP/1.1**, used only for a protocol switch.
    ///
    /// Two clients rather than one because a `client-legacy` pool key carries the protocol: an h1
    /// connection and an h2 one to the same authority are separate entries, and asking for
    /// `Version::HTTP_2` on a hop that negotiated `h2` is the only way to reach the h2 state machine.
    /// A switch needs the opposite — an h1 connection, whatever ALPN would prefer — and it cannot be
    /// asked for per request, because the version selects the *state machine* rather than the
    /// connection. So the second client exists, its pool is never shared with the first, and a
    /// switch gets a connection of its own. That is honest rather than wasteful: a switched
    /// connection cannot be pooled at all, since the origin hands it to the tunnel.
    ///
    /// `None` when the origin's transport is already HTTP/1.1 for certain — a plaintext origin with
    /// no `protocol = "h2c"` — in which case the first client can never produce an h2 connection and
    /// a second one would be a pool that is never used.
    switch_client: Option<Client<connect::Connector, B>>,
    idle_timeout: Duration,
}

impl<B> Clone for UpstreamClient<B> {
    fn clone(&self) -> Self {
        Self {
            origin: self.origin.clone(),
            client: self.client.clone(),
            switch_client: self.switch_client.clone(),
            idle_timeout: self.idle_timeout,
        }
    }
}

/// How long an idle pooled connection is kept when the caller names no timeout.
///
/// The same ninety seconds `client-legacy` defaults to, restated here so the number is visible in
/// this codebase rather than implied by a dependency.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

impl<B> UpstreamClient<B>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    /// Build a client for an origin.
    ///
    /// `idle_timeout` of `None` disables pooling altogether — every request dials. That is the
    /// right shape for an origin that closes connections itself and is confused by reuse, and it is
    /// offered because the alternative would be an operator discovering it by experiment.
    pub fn new(origin: Origin, idle_timeout: Option<Duration>) -> Result<Self> {
        let connector = connect::Connector::new(&origin)?;
        let mut builder = Client::builder(TokioExecutor::new());
        builder.pool_timer(hyper_util::rt::TokioTimer::new());
        // The `Host` header is kept as the client sent it rather than re-derived (see
        // `translate::prepare_request`): the origin is addressed separately from the name the
        // client asked for, and only the latter is semantic to the origin.
        //
        // **Measured, and defensive rather than load-bearing.** Turning this to `true` does not
        // change the HTTP/1.1 wire while the request carries a `Host` header — `prepare_request`
        // always copies the client's, and hyper writes the URI's authority only when the header is
        // absent. `tests/host_on_the_wire.rs` asserts the header either way. It is `false` because
        // the URI's authority is the *origin*, so deriving from it would be right only by accident.
        //
        // On an h2 hop this line cannot reach `:authority`, which is hyper's own derivation from
        // that URI — which is why `preserve_host` changes the URI instead. See `destination`.
        //
        // It stays `false` rather than `true` because the distinction is real even though the
        // current wire does not show it: `true` would make hyper's own derivation the source of the
        // header whenever the client sent none, and that derivation names the origin.
        builder.set_host(false);
        match idle_timeout {
            Some(idle_timeout) => {
                builder.pool_idle_timeout(idle_timeout);
            }
            None => {
                builder.pool_max_idle_per_host(0);
            }
        }
        let client = builder.build::<connect::Connector, B>(connector);
        // **A hop that can be HTTP/2 needs a second, HTTP/1.1-only client for a switch.** `Some`
        // exactly when ALPN (or `protocol = "h2c"`) could hand this client an h2 connection, which
        // is the only case a switch would have to avoid one. See the field's own note.
        //
        // The connector is rebuilt rather than cloned so its **handshake** differs too: offering
        // `h2` in ALPN and then speaking HTTP/1.1 over it is a protocol violation RFC 9113 §3.1
        // lets an origin answer with a connection error, so the switch client must not offer `h2`
        // at all. See `Connector::http1_only`.
        let can_negotiate_h2 = origin.speaks_h2() || origin.tls().is_some_and(|tls| tls.http2());
        let switch_client = match can_negotiate_h2 {
            true => {
                let pinned = connect::Connector::http1_only(&origin)?;
                let mut builder = Client::builder(TokioExecutor::new());
                builder.pool_timer(hyper_util::rt::TokioTimer::new());
                builder.set_host(false);
                match idle_timeout {
                    Some(idle_timeout) => {
                        builder.pool_idle_timeout(idle_timeout);
                    }
                    None => {
                        builder.pool_max_idle_per_host(0);
                    }
                }
                Some(builder.build::<connect::Connector, B>(pinned))
            }
            false => None,
        };
        Ok(Self {
            origin: Arc::new(origin),
            client,
            switch_client,
            idle_timeout: idle_timeout.unwrap_or(Duration::ZERO),
        })
    }
}

impl<B> UpstreamClient<B> {
    /// The configured origin.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// How long an idle connection is kept. Zero when pooling is off.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }
}

impl<B> UpstreamClient<B>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    /// Send one request and hand back the origin's answer unread.
    ///
    /// The body of the answer is **not** read here: a caller that streams hands the `Incoming` on,
    /// and one that buffers collects it itself. Reading it here would decide that for both.
    pub async fn request(&self, request: UpstreamRequest<B>) -> Result<UpstreamResponse> {
        let switching = request.switches_protocol();
        let host = request.headers.get(hyper::header::HOST).cloned();
        let uri = destination(&self.origin, &request.uri, host.as_ref())?;
        let mut outgoing = Request::builder()
            .method(request.method)
            .uri(uri)
            .version(request.version);
        // `set_host(false)` below keeps this header as the client sent it, so the copy is what an
        // HTTP/1.1 origin reads and what an h2 origin reads beside `:authority`.
        if let Some(headers) = outgoing.headers_mut() {
            *headers = request.headers;
        }
        let mut outgoing = outgoing
            .body(request.body)
            .map_err(|source| UpstreamError::BadRequest(source.to_string()))?;
        // **Moved rather than rebuilt**, and this is what makes an upgrade reachable at all.
        // `hyper`'s client reads `ext::Protocol` from here to emit an extended `CONNECT`'s
        // `:protocol` pseudo-header, and a `Request::builder()` produces an empty map — so without
        // this line every extension a caller set is silently dropped, which is the bug the field on
        // `UpstreamRequest` exists to avoid.
        *outgoing.extensions_mut() = request.extensions;

        // **A protocol switch never goes through the h2 state machine**, whatever ALPN agreed.
        //
        // This client writes one kind of switch: HTTP/1.1's `Connection: upgrade`. RFC 8441's
        // extended `CONNECT` — the only switch an h2 hop allows — is not implemented towards an
        // origin, and sending the HTTP/1.1 form down an h2 connection cannot work: `hyper`'s h2
        // client strips `Upgrade` and `Connection` (`CONNECTION_HEADERS` in `proto/h2/mod.rs`) and
        // an origin cannot answer `101` in HTTP/2, so the request arrives as an ordinary `GET` and
        // the answer is a `200` page or a `400`.
        //
        // So a switch takes the HTTP/1.1-pinned client, which is the only way `client-legacy` lets
        // a caller choose a state machine.
        let answer = match (switching, &self.switch_client) {
            // Every ordinary request, and a switch over a transport that can only be HTTP/1.1.
            (false, _) | (true, None) => self.send(&self.client, outgoing).await?,
            (true, Some(client)) => match self.send(client, outgoing).await {
                Ok(answer) => answer,
                // This hop offers nothing but `h2`, so an HTTP/1.1 switch has no connection to
                // travel on. Named as the hop's limitation rather than as an unreachable origin:
                // the certificate verified and nothing was sent.
                Err(UpstreamError::NoSharedAlpn { .. }) => {
                    return Err(UpstreamError::UpgradeOverHttp2 {
                        origin: self
                            .origin
                            .host_port()
                            .unwrap_or_else(|| "the origin".to_string()),
                    });
                }
                Err(other) => return Err(other),
            },
        };
        Ok(answer)
    }

    /// Send one already-built request through one client.
    ///
    /// Split out so a switch and an ordinary request differ in *which client* and in nothing else:
    /// both take a `101`'s extensions back out of the response and both box the body the same way.
    async fn send(
        &self,
        client: &Client<connect::Connector, B>,
        outgoing: Request<B>,
    ) -> Result<UpstreamResponse> {
        // **`into_parts`, not `headers().clone()`.** A `HeaderValue` is `Bytes`-backed
        // (`http::HeaderValue { inner: Bytes }`), so cloning a map is an atomic increment per value
        // and a matching decrement when the clone dies — never a copy, but not free either.
        // `into_parts` moves the map out of a struct that is being abandoned anyway: same values,
        // no increments, no decrements, one less thing to keep in step.
        //
        // Measured on the `python-upstream` arm at c=128, against the same binary without this
        // change: this instantiation of `HeaderMap::clone` was 0.11% of the front-end's CPU and is
        // now gone, and **all** `bytes` refcount traffic (clone and drop together, because the
        // clone's values are what get dropped) fell from 3.28% to 2.78%. Throughput moved +0.5%,
        // which is the size of the effect and about the size of the noise — see below.
        //
        // **This is not where the front-end's `bytes` cost lives**, and the profile is explicit
        // about that. The rest of it is hyper's own I/O buffer: `shared_v_clone`'s recorded callers
        // are `TcpStream::poll_write_vectored_priv` and `tcp_sendmsg`, and `shared_v_*` is the
        // `BytesMut`→`Bytes` vtable — so the traffic is a read buffer being frozen and handed to
        // the write half, which is `hyper`'s design and not something a response-body handoff
        // change can reach. The response body itself is moved through untouched: `UpstreamBody` and
        // `ResponseBody` are the same type, and there is exactly one `boxed_unsync` on the path.
        //
        // The extensions come across too, and that is what keeps a `101` possible: `OnUpgrade`
        // lives there, and a `101` has no body to speak of, so the extensions are the *only* place
        // the second half of the connection is available.
        let (parts, body) = client.request(outgoing).await?.into_parts();
        Ok(UpstreamResponse {
            status: parts.status,
            headers: parts.headers,
            body: box_body(body),
            version: parts.version,
            extensions: parts.extensions,
        })
    }
}

/// Box an origin's body into the response body type.
///
/// `Incoming` carries `hyper::Error`, which the response type cannot name without making every
/// other response body depend on `hyper`. The mapping is lossless for the only thing a caller can
/// act on — `io::Error::other` keeps the display text and the source.
fn box_body(body: hyper::body::Incoming) -> UpstreamBody {
    BodyExt::map_err(body, std::io::Error::other).boxed_unsync()
}

/// Name the destination to the pool.
///
/// `client-legacy` derives both the pool key and the dialled address from this URI's scheme and
/// authority, and its own `HttpConnector` refuses a scheme it does not know — so the scheme here
/// has to be the origin's own. `client-legacy` rewrites the URI to origin-form before it goes on
/// the wire, so an absolute-form request is never actually sent.
///
/// A `unix:` origin has no authority to name, and the connector ignores the URI entirely, so the
/// placeholder is honest rather than load-bearing. The client's own `Host` header is what the
/// origin reads in that case.
///
/// # The authority is the vhost identity on an h2 hop
///
/// On HTTP/1.1 the authority here is invisible to the origin: `set_host(false)` on the client keeps
/// the forwarded `Host` header, and `client-legacy` sends origin-form, so the URI's authority is
/// only ever a pool key and a dial target. On an **h2** hop it is not invisible — hyper derives the
/// `:authority` pseudo-header from it, and RFC 9113 §8.3.1 makes that the name an origin routes on.
///
/// So an origin configured to select a virtual host has to name the *client's* authority here, which
/// is what [`Origin::preserves_host`] asks for. It cannot be inferred: an origin that validates its
/// own name would answer with a 421 Misdirected Request to a foreign one, and both deployments look
/// identical from a request.
///
/// The connector ignores the URI entirely — it dials `Origin::host_port` and verifies
/// `Origin::verification_name`, both read off the origin — so a different authority here changes what
/// the origin is *told* and nothing about where the connection goes.
fn destination(
    origin: &Origin,
    path_and_query: &hyper::Uri,
    host: Option<&hyper::header::HeaderValue>,
) -> Result<hyper::Uri> {
    let path = path_and_query
        .path_and_query()
        .map(|path| path.as_str())
        .unwrap_or("/");
    let path = if path.is_empty() { "/" } else { path };

    let builder = hyper::http::uri::Builder::new();
    // A socket path is refused at parse time on every platform that cannot dial one, so the
    // fallback is only reachable on unix — where it is a placeholder the connector ignores.
    let builder = builder.scheme(origin.scheme().unwrap_or("unix"));
    let authority = match (origin.preserves_host(), host) {
        // The client's own name, which is what a vhost origin routes on. `header::HeaderValue` is
        // already a validated token, so this cannot fail for a reason the origin did not cause —
        // and a `Host` that is not a valid authority is refused rather than silently replaced with
        // the dialled one, because guessing would route the request to the wrong site.
        (true, Some(host)) => host.to_str().map_err(|_| {
            UpstreamError::BadRequest(format!(
                "the client's Host header {:?} is not a valid authority, and this origin is \
                 configured to route on it (`preserve_host = true`)",
                String::from_utf8_lossy(host.as_bytes())
            ))
        })?,
        // Every other case, including `preserve_host` on a request with no `Host` at all: the
        // origin's own authority, which is the behaviour this client had before the key existed.
        _ => match origin.authority() {
            Some(authority) => authority.as_str(),
            // Nothing dials this; the connector has already been given the socket path.
            None => "localhost",
        },
    };
    let builder = builder.authority(authority);
    builder.path_and_query(path).build().map_err(|source| {
        UpstreamError::BadRequest(format!("{path:?} cannot be sent to an origin: {source}"))
    })
}

/// Box an inbound request body for the client, without reading any of it.
///
/// `Incoming` carries `hyper::Error`, and the client wants one body type for every request so that
/// the pool and the protocol state machines stay non-generic — so the error is mapped, which for a
/// caller is the same question it always asks about a body: did the connection fail.
///
/// Deliberately **not** `BodyExt::boxed`: that produces `BoxBody<Bytes, hyper::Error>`, a different
/// type from [`UpstreamBody`], and `BoxBody` requires `Sync` — which the body a `h2` connection
/// hands out is not.
pub fn incoming_body(body: hyper::body::Incoming) -> UpstreamBody {
    BodyExt::map_err(body, std::io::Error::other).boxed_unsync()
}

/// Read a whole body into memory.
///
/// Offered for tests and for a caller that has decided to buffer: it is *not* what the streaming
/// path uses, and the difference is what this step's streaming assertions are about.
pub async fn collect(body: UpstreamBody) -> Result<Bytes> {
    Ok(body
        .collect()
        .await
        .map_err(|source| UpstreamError::Unreachable(source.to_string()))?
        .to_bytes())
}

/// Whether a header name must not be forwarded across a hop.
///
/// The RFC 9110 §7.6.1 set, plus `Proxy-Authenticate` and `Proxy-Authorization`, which the same
/// section calls hop-by-hop in practice. `Host` is deliberately absent: it is the vhost identity the
/// origin needs. `Content-Length` and `Transfer-Encoding` are absent too — `hyper` re-derives
/// framing from the body, and forwarding a stale length is how a proxy desynchronises a connection.
///
/// **`upgrade` is in the set and stays there.** The exception is a protocol switch, which is one
/// message in each direction rather than a mode of the connection: [`crate::upgrade`] constructs the
/// two headers that switch needs, and every other message still has them removed. Loosening this
/// function would relay `Upgrade` on requests that never asked to switch.
pub fn is_hop_by_hop(name: &str) -> bool {
    const HOP_BY_HOP: [&str; 9] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ];
    HOP_BY_HOP.iter().any(|hop| name.eq_ignore_ascii_case(hop))
}

/// The header names a `Connection:` value says are hop-by-hop *for this message*.
///
/// The half of RFC 9110 §7.6.1 that is easy to skip and expensive to get wrong: `Connection:
/// X-Private` means `X-Private` is hop-local, so forwarding it leaks whatever the previous hop
/// wanted kept between itself and us.
pub fn connection_named(headers: &hyper::HeaderMap) -> Vec<hyper::header::HeaderName> {
    let mut named = Vec::new();
    for value in headers.get_all(hyper::header::CONNECTION).iter() {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',') {
            let token = token.trim();
            // `Connection: close` names a directive, not a header.
            if token.is_empty() || token.eq_ignore_ascii_case("close") {
                continue;
            }
            if let Ok(name) = hyper::header::HeaderName::from_bytes(token.as_bytes()) {
                named.push(name);
            }
        }
    }
    named
}

/// The body a streamed inbound request carries, re-exported so a caller can name it without
/// depending on `hyper` directly.
pub type IncomingBody = hyper::body::Incoming;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_origin_keeps_its_brackets_in_the_destination() {
        // `Uri`'s authority renders `[::1]:3000`, and a client that stripped the brackets would
        // send a request line naming a malformed host.
        let origin = Origin::parse("http://[::1]:3000").expect("parses");
        let uri = destination(&origin, &hyper::Uri::from_static("/api"), None).expect("builds");
        assert_eq!(uri.to_string(), "http://[::1]:3000/api");
    }

    #[test]
    fn the_query_survives_the_destination() {
        let origin = Origin::parse("http://127.0.0.1:3000").expect("parses");
        let uri =
            destination(&origin, &hyper::Uri::from_static("/api?x=1&y=2"), None).expect("builds");
        assert_eq!(uri.to_string(), "http://127.0.0.1:3000/api?x=1&y=2");
    }

    #[test]
    fn a_trailing_slash_is_preserved_rather_than_normalised() {
        // `/api/` and `/api` are different routes to many frameworks, so normalising one into the
        // other here would silently change which handler the origin picks.
        let origin = Origin::parse("http://127.0.0.1:3000").expect("parses");
        let uri = destination(&origin, &hyper::Uri::from_static("/api/"), None).expect("builds");
        assert_eq!(uri.to_string(), "http://127.0.0.1:3000/api/");
    }

    #[test]
    fn pooling_off_reports_no_idle_timeout() {
        // The assertion that makes `None` mean "do not reuse" rather than "use the default": a
        // caller reading `idle_timeout()` must not see ninety seconds when it asked for none.
        let origin = Origin::parse("http://127.0.0.1:3000").expect("parses");
        let client: UpstreamClient<http_body_util::Empty<Bytes>> =
            UpstreamClient::new(origin, None).expect("builds");
        assert_eq!(client.idle_timeout(), Duration::ZERO);
    }
}
