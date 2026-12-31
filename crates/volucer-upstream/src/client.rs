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
    /// The scheme and origin authority `destination` reuses on every request — parsed once here
    /// rather than per request by `Uri::Builder`.
    destination: Arc<DestinationBase>,
    /// **One pool per current-thread runtime, chosen by the runtime making the request.**
    ///
    /// `hyper-util`'s pool hands a connection to whichever caller asks next, and its connection
    /// task belongs to the runtime that dialled it. On the front-end's one-runtime-per-thread
    /// shape that would let a request on thread A await a connection task on thread B — a futex
    /// each way per request, the exact cost the per-thread runtimes remove everywhere else. Keying
    /// the pool by `Handle::id()` keeps every connection on the runtime that dialled it.
    ///
    /// A multi-threaded runtime keeps the single shared pool below and never takes the lock: all
    /// of its threads share one runtime id anyway, and the old contention-free path is worth
    /// The shared pool for multi-threaded runtimes, and for any runtime this client cannot
    shared: RuntimePools<B>,
    current_thread:
        std::sync::Mutex<std::collections::HashMap<tokio::runtime::Id, RuntimePools<B>>>,
    /// The configuration a new per-runtime pool is built from.
    config: Arc<PoolConfig>,
    idle_timeout: Duration,
}

/// The per-runtime pair of clients.
struct RuntimePools<B> {
    client: Client<connect::Connector, B>,
    switch_client: Option<Client<connect::Connector, B>>,
}

impl<B> std::fmt::Debug for RuntimePools<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimePools")
            .field("switch_client", &self.switch_client.is_some())
            .finish()
    }
}

/// What every per-runtime client is built from.
#[derive(Debug)]
struct PoolConfig {
    connector: connect::Connector,
    switch_connector: Option<connect::Connector>,
    idle_timeout: Option<Duration>,
    /// Client-controlled `Host` becomes the pool key; keep no idle connections per key.
    preserve_host: bool,
}

impl<B> Clone for UpstreamClient<B> {
    fn clone(&self) -> Self {
        Self {
            origin: self.origin.clone(),
            destination: self.destination.clone(),
            shared: RuntimePools {
                client: self.shared.client.clone(),
                switch_client: self.shared.switch_client.clone(),
            },
            current_thread: std::sync::Mutex::new(
                self.current_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .map(|(id, pools)| {
                        (
                            *id,
                            RuntimePools {
                                client: pools.client.clone(),
                                switch_client: pools.switch_client.clone(),
                            },
                        )
                    })
                    .collect(),
            ),
            config: self.config.clone(),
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
        // **A hop that can be HTTP/2 needs a second, HTTP/1.1-only connector for a switch.** `Some`
        // exactly when ALPN (or `protocol = "h2c"`) could hand this client an h2 connection, which
        // is the only case a switch would have to avoid one. See the `switch_client` field.
        //
        // The connector is rebuilt rather than cloned so its **handshake** differs too: offering
        // `h2` in ALPN and then speaking HTTP/1.1 over it is a protocol violation RFC 9113 §3.1
        // lets an origin answer with a connection error, so the switch client must not offer `h2`
        // at all. See `Connector::http1_only`.
        let can_negotiate_h2 = origin.speaks_h2() || origin.tls().is_some_and(|tls| tls.http2());
        let switch_connector = match can_negotiate_h2 {
            true => Some(connect::Connector::http1_only(&origin)?),
            false => None,
        };
        let config = Arc::new(PoolConfig {
            connector,
            switch_connector,
            idle_timeout,
            preserve_host: origin.preserves_host(),
        });
        let shared = build_pools::<B>(&config);
        Ok(Self {
            destination: Arc::new(DestinationBase::of(&origin)),
            origin: Arc::new(origin),
            shared,
            current_thread: std::sync::Mutex::new(std::collections::HashMap::new()),
            config,
            idle_timeout: idle_timeout.unwrap_or(Duration::ZERO),
        })
    }
}

/// Build one pair of clients, on the runtime that is current when a pool is first asked for.
fn build_pools<B>(config: &PoolConfig) -> RuntimePools<B>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // The `Host` header is kept as the client sent it rather than re-derived (see
    // `translate::prepare_request`): the origin is addressed separately from the name the client
    // asked for, and only the latter is semantic to the origin.
    //
    // `set_host(true)` only fills `Host` when the request carries none; a forwarded client `Host`
    // (or `preserve_host`'s URI authority) is untouched. Leaving it off produced HTTP/1.1 requests
    // with no `Host` for callers that do not supply one (the OTLP exporter, forward-auth without a
    // `Host`), which RFC 9112 §3.2 and real Go collectors reject.
    //
    // On an h2 hop this line cannot reach `:authority`, which is hyper's own derivation from that
    // URI — which is why `preserve_host` changes the URI instead. See `destination`.
    let build = |connector: connect::Connector| -> Client<connect::Connector, B> {
        let mut builder = Client::builder(TokioExecutor::new());
        builder.pool_timer(crate::fast_timer::timer());
        builder.set_host(true);
        match config.idle_timeout {
            Some(idle_timeout) if !config.preserve_host => {
                builder.pool_idle_timeout(idle_timeout);
            }
            _ => {
                // Under `preserve_host` the pool key is the client's `Host`, so retaining idle
                // connections lets any client grow the pool without bound.
                builder.pool_max_idle_per_host(0);
            }
        }
        builder.build::<connect::Connector, B>(connector)
    };
    RuntimePools {
        client: build(config.connector.clone()),
        switch_client: config.switch_connector.clone().map(build),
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

    /// The client pair for the runtime that is current, creating it the first time that runtime
    /// asks.
    ///
    /// A **multi-threaded** runtime uses `shared`, which every worker thread shares and which is
    /// built when the `UpstreamClient` is created — its tasks may run on any of its threads, so
    /// there is no affinity to preserve and no lock to take per request. A **current-thread**
    /// runtime (one per listener thread) gets its own pair keyed by its runtime id, so every
    /// connection task it dials stays on the one thread that will await it.
    fn pools_for_current_runtime(&self) -> RuntimePools<B>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return RuntimePools {
                client: self.shared.client.clone(),
                switch_client: self.shared.switch_client.clone(),
            };
        };
        if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread {
            return RuntimePools {
                client: self.shared.client.clone(),
                switch_client: self.shared.switch_client.clone(),
            };
        }
        let id = handle.id();
        let mut pools = self
            .current_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = pools
            .entry(id)
            .or_insert_with(|| build_pools::<B>(&self.config));
        RuntimePools {
            client: entry.client.clone(),
            switch_client: entry.switch_client.clone(),
        }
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
        let switch_token = if switching {
            crate::upgrade::requested_upgrade(&request.headers).map(str::to_string)
        } else {
            None
        };
        // Read only when the origin routes on the client's name: otherwise the answer is not used,
        // and cloning the `HeaderValue` would be a refcount pair per request for nothing.
        let host = if self.origin.preserves_host() {
            request.headers.get(hyper::header::HOST).cloned()
        } else {
            None
        };
        let uri = destination(&self.destination, &self.origin, &request.uri, host.as_ref())?;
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
        // **Every client used here belongs to the runtime that is current** — see the
        // `current_thread` field. A `Client` clone is an `Arc` bump, and the map lock is held only
        // for that one lookup.
        let pools = self.pools_for_current_runtime();
        let use_extended = switching && switch_token.is_some() && self.switch_uses_http2().await?;
        let answer = if use_extended {
            // RFC 8441: an origin that speaks only HTTP/2 (or an h2c origin, which has no
            // HTTP/1.1 handshake at all) gets an extended `CONNECT` with `:protocol`.
            let token = switch_token.as_deref().unwrap_or_default();
            let extended = crate::upgrade::into_extended_connect(outgoing, token);
            let answer = self.send(&pools.client, extended).await?;
            if !answer.status.is_success()
                || answer
                    .extensions
                    .get::<hyper::upgrade::OnUpgrade>()
                    .is_none()
            {
                return Err(UpstreamError::BadResponse(format!(
                    "the origin refused the HTTP/2 protocol switch with HTTP {}",
                    answer.status
                )));
            }
            answer
        } else {
            match (switching, &pools.switch_client) {
                // Every ordinary request, and a switch over a transport that can only be HTTP/1.1.
                (false, _) | (true, None) => self.send(&pools.client, outgoing).await?,
                (true, Some(client)) => match self.send(client, outgoing).await {
                    Ok(answer) => answer,
                    Err(other) => return Err(other),
                },
            }
        };
        Ok(answer)
    }

    /// Whether a protocol switch to this origin has to use HTTP/2's extended `CONNECT`.
    ///
    /// An h2c origin (plaintext or unix socket with `protocol = "h2c"`) always does. An `https:`
    /// origin is probed once with the HTTP/1.1-only connector: `NoSharedAlpn` means it speaks only
    /// `h2`, so the request is sent as an extended `CONNECT` over the h2-capable client. An origin
    /// that still accepts `http/1.1` keeps the ordinary upgrade path.
    async fn switch_uses_http2(&self) -> Result<bool> {
        if self.origin.speaks_h2() {
            return Ok(true);
        }
        if self.origin.tls().is_none() {
            return Ok(false);
        }
        let Some(connector) = &self.config.switch_connector else {
            return Ok(false);
        };
        match connector.clone().probe().await {
            Ok(()) => Ok(false),
            Err(UpstreamError::NoSharedAlpn { .. }) => Ok(true),
            Err(other) => Err(other),
        }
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
/// **The static parts are parsed once and reused.** `Uri::Builder::scheme`/`authority` parse a
/// string on every call and copy an authority that is not a static `&'static str` into a fresh
/// `Bytes`; the scheme and the origin's authority never change between requests, and the path
/// arrives already parsed as a `PathAndQuery` on the request's own `Uri`. So `destination` clones
/// the origin's scheme+authority `Uri` (a `Bytes` refcount each) and the request's `PathAndQuery`
/// (also `Bytes`), then runs only `from_parts`' presence checks.
#[derive(Debug, Clone)]
struct DestinationBase {
    /// The origin's scheme and authority with no path, or the `unix://localhost` placeholder for a
    /// socket — where it is ignored by the connector, which has already been given the path.
    origin: hyper::Uri,
}

impl DestinationBase {
    fn of(origin: &Origin) -> Self {
        match origin {
            Origin::Network { base, .. } => Self {
                origin: base.clone(),
            },
            #[cfg(unix)]
            Origin::Socket { .. } => Self {
                origin: hyper::Uri::from_static("unix://localhost"),
            },
        }
    }
}

fn destination(
    base: &DestinationBase,
    origin: &Origin,
    path_and_query: &hyper::Uri,
    host: Option<&hyper::header::HeaderValue>,
) -> Result<hyper::Uri> {
    let path = path_and_query
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| hyper::http::uri::PathAndQuery::from_static("/"));
    let path = if path.as_str().is_empty() {
        hyper::http::uri::PathAndQuery::from_static("/")
    } else {
        path
    };

    let mut parts = base.origin.clone().into_parts();
    // The client's own name, which is what a vhost origin routes on. `header::HeaderValue` is
    // already a validated token, so this cannot fail for a reason the origin did not cause —
    // and a `Host` that is not a valid authority is refused rather than silently replaced with
    // the dialled one, because guessing would route the request to the wrong site.
    if origin.preserves_host() {
        if let Some(host) = host {
            let name = host.to_str().map_err(|_| {
                UpstreamError::BadRequest(format!(
                    "the client's Host header {:?} is not a valid authority, and this origin is \
                     configured to route on it (`preserve_host = true`)",
                    String::from_utf8_lossy(host.as_bytes())
                ))
            })?;
            parts.authority = Some(name.parse::<hyper::http::uri::Authority>().map_err(
                |source| {
                    UpstreamError::BadRequest(format!(
                        "{:?} cannot be sent to an origin: {source}",
                        path.as_str()
                    ))
                },
            )?);
        }
    }
    // Kept for the error message only; a `PathAndQuery` clone is a `Bytes` refcount, not a copy.
    let error_path = path.clone();
    parts.path_and_query = Some(path);
    hyper::Uri::from_parts(parts).map_err(|source| {
        UpstreamError::BadRequest(format!(
            "{:?} cannot be sent to an origin: {source}",
            error_path.as_str()
        ))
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
        let base = DestinationBase::of(&origin);
        let uri =
            destination(&base, &origin, &hyper::Uri::from_static("/api"), None).expect("builds");
        assert_eq!(uri.to_string(), "http://[::1]:3000/api");
    }

    #[test]
    fn the_query_survives_the_destination() {
        let origin = Origin::parse("http://127.0.0.1:3000").expect("parses");
        let base = DestinationBase::of(&origin);
        let uri = destination(
            &base,
            &origin,
            &hyper::Uri::from_static("/api?x=1&y=2"),
            None,
        )
        .expect("builds");
        assert_eq!(uri.to_string(), "http://127.0.0.1:3000/api?x=1&y=2");
    }

    #[test]
    fn a_trailing_slash_is_preserved_rather_than_normalised() {
        // `/api/` and `/api` are different routes to many frameworks, so normalising one into the
        // other here would silently change which handler the origin picks.
        let origin = Origin::parse("http://127.0.0.1:3000").expect("parses");
        let base = DestinationBase::of(&origin);
        let uri =
            destination(&base, &origin, &hyper::Uri::from_static("/api/"), None).expect("builds");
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
