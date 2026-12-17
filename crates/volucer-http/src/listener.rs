//! The HTTP listener: accept connections, translate to CGI, dispatch, answer.
//!
//! Both front-ends do the same job — read a client protocol, produce the CGI
//! environment, hand it to the one dispatcher, translate the answer back. The
//! difference is the transport and the dialect. That is why this module's real
//! work is two conversions, [`to_cgi`] and [`from_cgi`], with the network
//! machinery around them being as thin as the protocols allow.
//!
//! # The async boundary
//!
//! Every backend is blocking: a worker slot is one process on a pipe serving one
//! request at a time, and `php-cgi`/`php-fpm` process requests sequentially. So
//! the dispatcher is reached through `tokio::task::spawn_blocking`, never
//! directly. This is the single line that keeps the two worlds apart, and the
//! rule not to break is: **no blocking call in an async context**.
//!
//! # Request body handling
//!
//! The body is read into memory before dispatch, up to
//! [`HttpLimits::max_body_bytes`], **unless the backend can take it as it arrives**. A CGI
//! process cannot: the CGI protocol carries a body as one `STDIN` stream preceded by its length,
//! and `php-cgi` needs `CONTENT_LENGTH` before it will read any of it, so a streaming pass-through
//! is not available *for CGI*. A worker can, and advertises `stream_request_body` at handshake —
//! then the frames are forwarded from the client's socket to the worker's pipe through a bounded
//! channel, and a 256 MiB upload costs a few hundred kilobytes rather than 256.
//!
//! Multipart parsing is not done here either way — the bytes go to the SDK, or to PHP, which owns
//! `$_FILES` and `is_uploaded_file()`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::header::{
    HeaderName, HeaderValue, ALT_SVC, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE,
    STRICT_TRANSPORT_SECURITY, VARY,
};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};

use volucer_core::sites::Sites;
use volucer_core::SiteProtocol;
use volucer_fcgi::{cgi, RequestInfo, Route, Routing};
use volucer_server::{Dispatcher, ServerError};
use volucer_watch::{RegisteredFrontEnd, Registry, SharedState, Swappable};

use crate::cache_path;
use crate::error::{HttpError, Result};
use crate::static_files;

/// The body type every response uses.
///
/// A backend answer is a `Vec` that is already in memory, while a static file is
/// a stream, so the two have to meet somewhere. Boxing is that meeting point: one
/// allocation per response, against a static file that would otherwise have to be
/// buffered whole to be expressible.
///
/// **`Unsync`, and that is the whole point of the name.** The upstream path's body is
/// `hyper::body::Incoming`, which wraps `h2::RecvStream` and is therefore `Send` but **not**
/// `Sync`; `BoxBody` requires both, so an origin's response could not be expressed in it at
/// all. `hyper`'s server is what makes the looser bound the right one rather than a
/// compromise: it accepts any `B: Body + 'static` with no `Send` or `Sync`, and every
/// existing producer here — a few bytes, a `FileBody` — is `Send` regardless. So this is
/// one word, and the alternative would be two response types for no gain.
pub type ResponseBody = UnsyncBoxBody<Bytes, std::io::Error>;

/// A body made of bytes that are already in memory.
pub fn body_of(bytes: Bytes) -> ResponseBody {
    Full::new(bytes)
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed_unsync()
}

/// The same response with its body dropped and its head untouched.
///
/// What a `HEAD` answer needs, and the reason it is a helper rather than three lines at the call site is that the
/// subtlety is easy to get wrong: the head must survive *verbatim*, `Content-Length` included, because RFC 9110
/// §9.3.2 makes the `HEAD` response the `GET` response's header section. Only the bytes go.
///
/// **Not `mem::take` on the parts**, because a response can carry an extension this must preserve — an `OnUpgrade`
/// that a granted `CONNECT` left for [`serve_connection`] to await — and rebuilding the response from a builder
/// drops it.
fn discard_body(response: Response<ResponseBody>) -> Response<ResponseBody> {
    let (parts, _) = response.into_parts();
    // `from_parts` moves the head, extensions included, so there is nothing left to copy back.
    Response::from_parts(parts, body_of(Bytes::new()))
}

/// A request body, in whichever shape the transport that accepted it delivered it.
///
/// Two shapes, because two transports deliver it in two shapes. `hyper` hands over an
/// [`Incoming`] stream, which must stay a stream for the upstream path to forward it without
/// holding it. The HTTP/3 front-end has already drained its body into memory by the time it can
/// build a request — a QUIC request stream is a thing the application reads, not a
/// `hyper` body — so what it has is bytes.
///
/// **One enum rather than a type parameter on every function below.** [`handle`], [`prepare`],
/// [`upstream`] and [`read_body`] are each entered once per request from either transport, so a
/// `B: Body` parameter would monomorphise the whole request path twice to express a difference
/// that is one match arm in [`read_body`] and one in [`Payload::into_upstream`]. It also keeps
/// the `spawn_blocking` closure from capturing a second type parameter it cannot name.
pub enum Payload {
    /// A body still on the wire, forwarded without being buffered.
    Streamed(Incoming),
    /// A body the transport has already read.
    Buffered(Bytes),
}

impl Payload {
    /// The body as the type the upstream dispatcher accepts.
    ///
    /// `UpstreamBody` and [`ResponseBody`] are the same type spelled twice — an
    /// `UnsyncBoxBody<Bytes, io::Error>` — which is why the buffered arm needs no conversion
    /// beyond [`body_of`]'s boxing. The streamed arm is handed to
    /// `volucer_upstream::incoming_body` rather than mapping its error here, so a transport's
    /// error type is translated in one place.
    fn into_upstream(self) -> volucer_upstream::UpstreamBody {
        match self {
            Payload::Streamed(body) => volucer_upstream::incoming_body(body),
            Payload::Buffered(bytes) => body_of(bytes),
        }
    }
}

/// How long an idle keep-alive connection may sit before it is closed.
///
/// The same fifteen seconds the FastCGI listener uses. Without it, an idle
/// connection holds one of the capped slots for ever.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// A protocol switch that has been asked for and not yet granted.
///
/// # Why this travels in the response extensions
///
/// A `101 Switching Protocols` is the only HTTP response whose *body* is a raw socket. `hyper`
/// models that as two futures — the client's [`OnUpgrade`] and, for a proxy, the origin's — which
/// both resolve only after the `101` has been written and the connection's framing is finished.
/// The head and the two halves therefore have to leave [`prepare`] and [`upstream`] together, and
/// [`Response::extensions_mut`] is the one place an HTTP response can carry anything beside headers
/// and a body.
///
/// [`serve_connection`] takes it back out after the connection future has resolved, and only then
/// runs the splice — which is what keeps the connection's own slot alive for the tunnel's lifetime.
/// Nothing downstream ever sees a body for a switching response, which is what keeps
/// `finish_response`/compression/`Content-Length` from having to learn about upgrades at all.
/// `Clone` because `http::Extensions` requires every value it stores to be `Clone`: an extension map
/// is cloned whenever a message is cloned, and both halves of a switch are `Clone` futures by
/// design (that is what lets `OnUpgrade` be taken by one task and awaited by another).
#[derive(Clone)]
pub struct Tunnel {
    /// The client's half of this hop.
    client: OnUpgrade,
    /// What to run once the `101` has been written.
    after: After,
    /// The host the switch was requested for, for the log line at close.
    host: Option<String>,
    /// The token that was requested, for the log line at close.
    protocol: String,
    /// The site whose connection cap this socket is counted against, and the registry that holds it.
    ///
    /// `None` for a proxied switch, which is byte-transparent and belongs to whatever origin granted
    /// it — the origin has its own answer about who is connected, and counting here as well would
    /// make `max_connections` describe two different things depending on the backend kind. It is
    /// `Some` for a switch this server grants, because then the socket *is* the server's.
    owned: Option<Owned>,
}

/// What a granted switch does once `hyper` has handed over the socket.
///
/// Two shapes rather than a flag, because they are different programs: a proxy joins two transports
/// and never looks at a byte, while a server-owned switch parses frames and talks to a worker pool.
/// A boolean would make one of them look like a mode of the other.
#[derive(Clone)]
pub enum After {
    /// Join this connection to an origin's, copying bytes until either side ends. The origin's half
    /// is `None` when the request never reached an origin, which `splice` reports as a bug.
    Proxy(Option<OnUpgrade>),
    /// Serve a WebSocket this server owns, on a transport that hands over a future: HTTP/1.1's
    /// `101`, and HTTP/2's extended `CONNECT` as `hyper` models it.
    WebSocket(Arc<WebSocketRoute>),
}

/// The pieces a server-granted WebSocket needs at the moment the socket is handed over.
///
/// Assembled by [`websocket_upgrade`] from the site's configuration and the shared registry, so that
/// [`splice`] does not have to look anything up — and so the values it uses are the ones the handshake
/// was accepted under, rather than whatever a reload put in place in between.
pub struct WebSocketRoute {
    /// The site that owns the connection, for the cap and the fan-out.
    pub site: String,
    /// The endpoint's bounds, already resolved.
    pub limits: volucer_websocket::Limits,
    /// How long an idle connection may sit before a ping is written. `None` disables it.
    pub idle_ping: Option<Duration>,
    /// The registry this connection is registered in, shared with the `websocket` namespace.
    pub registry: Arc<volucer_websocket::ConnectionRegistry>,
    /// The pool that serves this endpoint's events.
    pub dispatcher: Arc<volucer_server::Dispatcher>,
    /// Which backend's workers are asked.
    pub backend: String,
    /// The handshake's URI, so an application can authenticate once, at `Open`.
    pub uri: String,
    /// The client's headers, in the order received, for the same reason.
    pub headers: Vec<(String, String)>,
    /// The subprotocol that was negotiated, if any.
    pub protocol: Option<String>,
    /// This connection's registry id, so an `Open` event can name the connection an application will
    /// later address with `websocket.send`.
    pub connection: volucer_websocket::ConnectionId,
}

/// The identity a server-granted connection was registered under.
#[derive(Clone)]
pub struct Owned {
    /// The channel whose `Drop` removes the connection from the registry.
    ///
    /// Created here rather than by [`splice`] so that the connection exists from the instant the `101`
    /// is granted: a publish that arrives between the handshake and the task starting would otherwise
    /// find no connection, and would report "nobody is listening" for a client that is already
    /// connected. An async mutex because the loop below holds it across an `await` on a queue with no
    /// frame waiting, which a `std` mutex could not do without parking a runtime thread.
    pub channel: Arc<tokio::sync::Mutex<volucer_websocket::Channel>>,
}

impl Tunnel {
    /// A proxied switch: the client's half and the origin's half.
    pub fn proxied(
        client: OnUpgrade,
        origin: OnUpgrade,
        host: Option<String>,
        protocol: String,
    ) -> Self {
        Tunnel {
            client,
            after: After::Proxy(Some(origin)),
            host,
            protocol,
            owned: None,
        }
    }

    /// A switch this server grants itself: the client's half, and the endpoint that will serve it.
    pub fn owned(
        client: OnUpgrade,
        route: Arc<WebSocketRoute>,
        channel: volucer_websocket::Channel,
        host: Option<String>,
        protocol: String,
    ) -> Self {
        Tunnel {
            client,
            after: After::WebSocket(route),
            host,
            protocol,
            owned: Some(Owned {
                channel: Arc::new(tokio::sync::Mutex::new(channel)),
            }),
        }
    }

    /// Whether this is a proxied switch rather than one this server grants.
    pub fn is_proxied(&self) -> bool {
        matches!(self.after, After::Proxy(_))
    }

    /// The endpoint a switch this server granted will serve, if it is one of those.
    ///
    /// Read by the HTTP/3 request path, which has no connection future to take a `Tunnel` out of:
    /// it looks the endpoint up here and pumps the stream itself.
    pub fn websocket_route(&self) -> Option<Arc<WebSocketRoute>> {
        match &self.after {
            After::WebSocket(route) => Some(Arc::clone(route)),
            After::Proxy(_) => None,
        }
    }
}

/// How a WebSocket request arrived.
///
/// The three facts the hand-off depends on, together because they are one decision. A caller with a
/// TCP request passes its `OnUpgrade`; one on HTTP/3 passes `None` and `on_http3: true`, and the
/// hand-off goes to [`Tunnel3`] instead of [`Tunnel`].
pub struct SwitchTransport {
    /// The client's half of a switch, for a transport that resolves one. `None` on HTTP/3.
    pub upgrade: Option<OnUpgrade>,
    /// Whether the request was RFC 8441's extended `CONNECT` rather than an HTTP/1.1 upgrade. Its
    /// handshake has no `Upgrade`/`Connection`/`Version` and its answer is a `200`.
    pub extended_connect: bool,
    /// Whether the transport was HTTP/3, where `h3` already holds the stream and there is nothing to
    /// await.
    pub on_http3: bool,
}

/// A WebSocket this server granted on **HTTP/3**, where there is no `OnUpgrade` to await.
///
/// # Why this is not a `Tunnel`
///
/// `hyper` models a protocol switch as a future: the head is written, and then a handle resolves with
/// the raw socket. HTTP/3 has no such step ? `h3` hands the application the request stream for every
/// request, so by the time a `CONNECT` has been resolved the tunnel *already exists*. A `Tunnel` that
/// carried a placeholder `OnUpgrade` would be a type whose one invariant ("this half will resolve")
/// was false, and `serve_connection` would be the place that had to know.
///
/// So HTTP/3's switch is its own marker, put in the same response extensions: `http3.rs` takes it out,
/// writes the `200`, and hands its own stream to the same [`serve_websocket`].
#[derive(Clone)]
pub struct Tunnel3 {
    /// The endpoint whose registry and limits apply.
    pub route: Arc<WebSocketRoute>,
    /// The registry entry, whose `Drop` removes the connection.
    pub owned: Owned,
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `OnUpgrade`'s own debug prints nothing useful, so the fields that identify the switch are
        // the ones worth showing.
        f.debug_struct("Tunnel")
            .field("proxied", &self.is_proxied())
            .field("owned", &self.owned.is_some())
            .field("host", &self.host)
            .field("protocol", &self.protocol)
            .finish()
    }
}

/// Run a protocol switch once both halves have resolved.
///
/// # Where this runs, and why it is not a spawned task
///
/// It is awaited by [`serve_connection`] **after** the connection future has finished, which is the
/// moment the `101` has been written. That placement is the whole accounting story:
///
/// - `hyper` completes the upgrade only once its writer has flushed the head, so the halves cannot
///   be joined any earlier.
/// - `serve_connection` is the future the accept loop owns. Awaiting the splice *there* means the
///   connection slot — one increment of `stats.connections`, one `ConnectionRegistry` entry, one
///   unit of `max_connections` — is held for the tunnel's whole life with no transfer to arrange.
///   A spawned task would return the slot the instant the head was written, and `max_connections`
///   would then stop bounding the one thing that holds a file descriptor for hours.
///
/// # What it does *not* do
///
/// No framing of its own. A proxied switch is byte-transparent by definition: the origin speaks the
/// protocol (WebSocket, or anything else that upgrades), and reimplementing any of it here would be
/// a proxy that can be wrong about a protocol it was asked to relay. Only the two directions are
/// copied.
async fn splice(tunnel: Tunnel, stop: tokio_util::sync::CancellationToken, stats: Arc<HttpStats>) {
    let Tunnel {
        client,
        after,
        host,
        protocol,
        owned,
    } = tunnel;

    // The client's half is awaited once, whichever kind of switch this is: `hyper` completes it as
    // soon as its writer has flushed the `101`, and until it does there is no socket to serve.
    let client = match client.await {
        Ok(upgraded) => upgraded,
        Err(err) => {
            stats
                .websocket_upgrade_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(%err, ?host, %protocol, "the client half of a switch did not complete");
            return;
        }
    };

    // **A switch this server owns is a different program from a proxy**, so the two are separate
    // functions rather than one with a flag. A proxy never looks at a byte; a WebSocket endpoint
    // parses frames and asks a worker pool. Sharing `splice` past this point would make each one
    // read as an exception to the other.
    if let After::WebSocket(route) = after {
        serve_websocket(
            TokioIo::new(client),
            route,
            owned.expect("a server-owned switch carries its registry entry"),
            stop,
            stats,
            host,
            protocol,
        )
        .await;
        return;
    }

    let After::Proxy(Some(origin)) = after else {
        // A proxied switch with no origin half, which no caller constructs: `Tunnel::proxied` always
        // carries one. Closing the client is the only correct thing to do, and it is stated rather
        // than left to a `todo!()`.
        tracing::error!(
            ?host,
            %protocol,
            "a proxied switch arrived without an origin half; closing the connection"
        );
        return;
    };

    let origin = match origin.await {
        Ok(upgraded) => upgraded,
        Err(err) => {
            stats
                .websocket_upgrade_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(%err, ?host, %protocol, "the origin half of a switch did not complete");
            return;
        }
    };

    stats.websocket_open.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();

    // `TokioIo` is the adapter between `hyper`'s `Read`/`Write` and `tokio`'s `AsyncRead`/`AsyncWrite`:
    // an `Upgraded` is a `hyper` runtime type, so `copy_bidirectional` cannot take it directly. It
    // is the same adapter the connection itself arrived through, which is what makes the two halves
    // symmetric.
    let mut client = TokioIo::new(client);
    let mut origin = TokioIo::new(origin);

    // **The drain reaches inside the tunnel.** A graceful stop closes the tunnel rather than
    // abandoning it at the deadline, which is the difference between a client reconnecting at once
    // and one waiting for a TCP timeout it cannot predict. `copy_bidirectional` runs until one side
    // closes, so the token is what ends a quiet connection that would otherwise hold the slot for
    // as long as the client is willing.
    let copied = tokio::select! {
        biased;
        () = stop.cancelled() => None,
        copied = tokio::io::copy_bidirectional(&mut client, &mut origin) => Some(copied),
    };

    stats.websocket_open.fetch_sub(1, Ordering::Relaxed);
    match copied {
        Some(Ok((to_origin, to_client))) => tracing::debug!(
            ?host,
            %protocol,
            to_origin,
            to_client,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "a protocol switch closed"
        ),
        Some(Err(err)) => tracing::debug!(
            ?host,
            %protocol,
            %err,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "a protocol switch ended with an error"
        ),
        // The stop token fired, so this is the drain closing a live tunnel rather than a failure.
        None => tracing::debug!(
            ?host,
            %protocol,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "a protocol switch was closed by the graceful stop"
        ),
    }
}

/// Serve a WebSocket this server owns: read frames, ask the pool, write frames.
///
/// # The two directions, and the one that costs a worker
///
/// The socket is read and written by this task, in both directions, for as long as the client stays.
/// A message does **not** hold a worker slot: it becomes an ordinary `REQUEST` that is answered and
/// released, so a thousand idle connections hold no worker at all. That property is the whole reason
/// this design exists rather than a process per connection, and it is visible here: the loop below
/// awaits a worker only between a message arriving and its reply, and between them a connection is a
/// socket and a registry entry.
///
/// # Why the writer and the reader are not one loop
///
/// A frame that arrives from `websocket.publish` or from another connection's handler must reach this
/// client while this task is waiting for a worker to answer the *previous* message. So the writer owns
/// its own task: the loop below selects between the socket, the registry's queue, the liveness
/// deadline and the graceful stop.
///
/// # What ends it
///
/// A close frame from either side, a protocol failure (which is answered with the close code the error
/// names before the socket closes), a full outbound queue (answered with `1011`, so a client that
/// cannot keep up is told to reconnect rather than silently losing frames), or the graceful stop.
///
/// # The three events, and where each one is dispatched
///
/// `Open` is asked for here, **before** the frame loop starts, because it is the application's only
/// chance to answer the handshake with a decision — an authentication check, a `join` for a room, a
/// greeting — and a handler that wants to refuse the connection has to be reached while a refusal is
/// still expressible. Its reply is a frame, which is legal: a greeting is the ordinary case.
///
/// `Close` is asked for after the loop and **on every exit path**, including an error and the
/// graceful stop, because "the connection ended" is exactly the fact a handler cannot otherwise
/// observe. Its reply is dropped rather than written: the socket it would travel on is the one being
/// closed, and RFC 6455 gives no way to send a data frame after a close.
///
/// A failure of either one is deliberately **not** fatal. The connection is already granted by the
/// time `Open` runs, so refusing it here would be this server closing a socket the client believes it
/// negotiated; and `Close` has no peer left to tell. Both are logged and the loop runs regardless,
/// which is the same rule `dispatch_websocket_event` applies to a message.
pub(crate) async fn serve_websocket<S>(
    socket: S,
    route: Arc<WebSocketRoute>,
    channel: Owned,
    stop: tokio_util::sync::CancellationToken,
    stats: Arc<HttpStats>,
    host: Option<String>,
    protocol: String,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    stats.websocket_open.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let (reader, mut writer) =
        volucer_websocket::conn::WsConnection::new(socket, route.limits).split();

    // `Open` first, before the frame loop, so a handler's greeting cannot arrive behind a message the
    // client sent while the greeting was being dispatched.
    let greeting =
        dispatch_websocket_event(&route, volucer_worker::message::WsKind::Open, false, None).await;
    if let Some(frame) = greeting {
        // A failed greeting write is not a handshake failure — the client is already connected — so it
        // is reported and the loop starts anyway. The loop's next write surfaces a genuinely dead
        // socket.
        if let Err(err) = writer.write(&frame).await {
            tracing::debug!(%err, site = %route.site, connection = %route.connection,
                "a WebSocket greeting was not written");
        }
    }

    let outcome = run_websocket(reader, &mut writer, &route, channel, &stop).await;

    // `Close` on every path, before the accounting: the application is told the connection ended
    // whether it ended normally, with a protocol failure or by the drain.
    let _ =
        dispatch_websocket_event(&route, volucer_worker::message::WsKind::Close, false, None).await;

    stats.websocket_open.fetch_sub(1, Ordering::Relaxed);
    match outcome {
        Ok(closed) => tracing::debug!(
            ?host,
            %protocol,
            site = %route.site,
            connection = %route.connection,
            code = ?closed.code,
            delivered = closed.was_delivered(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "a WebSocket closed"
        ),
        Err(err) => {
            stats
                .websocket_upgrade_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                ?host,
                %protocol,
                site = %route.site,
                %err,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "a WebSocket ended with an error"
            );
        }
    }
}

/// The connection's own loop, split out so the accounting above runs on every exit path.
///
/// `reader` and `writer` are the two halves of one socket, and the writer arrives already borrowed
/// because [`serve_websocket`] has to answer `Open` on it before the loop begins. Keeping the
/// borrow rather than returning the writer means the greeting and the loop cannot each hold a
/// different copy, and the `Open` reply cannot be reordered after a message that arrived while it was
/// being dispatched.
async fn run_websocket<S>(
    mut reader: volucer_websocket::conn::WsReader<tokio::io::ReadHalf<S>>,
    writer: &mut volucer_websocket::conn::WsWriter<tokio::io::WriteHalf<S>>,
    route: &Arc<WebSocketRoute>,
    channel: Owned,
    stop: &tokio_util::sync::CancellationToken,
) -> std::io::Result<volucer_websocket::conn::Closed>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let channel = Arc::clone(&channel.channel);
    let ping = route.idle_ping;
    let mut ticker = match ping {
        Some(interval) => {
            let mut ticker = tokio::time::interval(interval);
            // A connection that has just opened is not idle yet; without this the first tick fires
            // immediately and every client is pinged on arrival.
            ticker.tick().await;
            Some(ticker)
        }
        None => None,
    };

    loop {
        tokio::select! {
            biased;
            // The drain first, so a shutting-down deployment closes deliberately rather than
            // discovering a dead socket. `1001` is a code a client is expected to reconnect after.
            () = stop.cancelled() => {
                let _ = writer.close(volucer_websocket::CloseCode::GoingAway).await;
                return Ok(volucer_websocket::conn::Closed::server(volucer_websocket::CloseCode::GoingAway.as_u16()));
            }
            // A frame from the registry: a publish, a directed send, or a close.
            item = async {
                let mut channel = channel.lock().await;
                channel.recv().await
            } => {
                match item {
                    Some(volucer_websocket::Outbound::Frame(frame)) => writer.write(&frame).await.map_err(to_io)?,
                    Some(volucer_websocket::Outbound::Close(code)) => {
                        let _ = writer.close(code).await;
                        return Ok(volucer_websocket::conn::Closed::server(code.as_u16()));
                    }
                    // The registry dropped its sender, which means this connection was deregistered
                    // out from under the loop. Ending is the only honest answer.
                    None => return Ok(volucer_websocket::conn::Closed::transport()),
                }
            }
            // The liveness probe. Written by this server and answered by this server, with no
            // application involved ? which is what makes an idle connection cost nothing to keep.
            _ = async {
                match ticker.as_mut() {
                    Some(ticker) => ticker.tick().await,
                    // No interval: park this arm for as long as the process lives, so the `select!`
                    // has a member that never fires rather than an arm that has to be built
                    // conditionally.
                    None => std::future::pending().await,
                }
            } => {
                writer.ping(b"volucer").await.map_err(to_io)?;
            }
            // A frame from the client.
            frame = reader.read() => {
                match frame.map_err(to_io)? {
                    // The transport ended without a close frame: a browser tab closed, a network
                    // dropped. Not an error.
                    None => return Ok(volucer_websocket::conn::Closed::transport()),
                    Some(volucer_websocket::Frame::Close { code, .. }) => {
                        // ?5.5.1's echo, with the peer's own code where it gave one.
                        let answer = code
                            .and_then(close_code_from_wire)
                            .unwrap_or(volucer_websocket::CloseCode::Normal);
                        let _ = writer.close(answer).await;
                        return Ok(volucer_websocket::conn::Closed::peer(code));
                    }
                    Some(volucer_websocket::Frame::Ping(payload)) => {
                        writer.write(&volucer_websocket::Frame::Pong(payload)).await.map_err(to_io)?;
                    }
                    // A pong is the answer to a probe this server wrote. Nothing to do: the loop's
                    // liveness guarantee is that the *socket* is still moving, which a pong proves
                    // by having arrived at all.
                    Some(volucer_websocket::Frame::Pong(_)) => {}
                    Some(volucer_websocket::Frame::Text(payload)) => {
                        let reply = dispatch_websocket_event(
                            route,
                            volucer_worker::message::WsKind::Message,
                            false,
                            Some(payload),
                        )
                        .await;
                        if let Some(frame) = reply {
                            writer.write(&frame).await.map_err(to_io)?;
                        }
                    }
                    Some(volucer_websocket::Frame::Binary(payload)) => {
                        let reply = dispatch_websocket_event(
                            route,
                            volucer_worker::message::WsKind::Message,
                            true,
                            Some(payload),
                        )
                        .await;
                        if let Some(frame) = reply {
                            writer.write(&frame).await.map_err(to_io)?;
                        }
                    }
                }
            }
        }
    }
}

/// Ask the pool to serve one WebSocket event, and turn its answer into a frame.
///
/// `Ok(None)` means the application produced no body, which is legal and is not an error: a handler
/// that decides not to reply sends nothing. `Err` is a protocol failure this connection reports.
async fn dispatch_websocket_event(
    route: &Arc<WebSocketRoute>,
    kind: volucer_worker::message::WsKind,
    binary: bool,
    payload: Option<bytes::Bytes>,
) -> Option<volucer_websocket::Frame> {
    match route
        .dispatcher
        .dispatch_websocket(
            &route.backend,
            &route.site,
            route.connection.get(),
            kind,
            binary,
            &route.uri,
            &route.headers,
            route.protocol.as_deref(),
            payload,
        )
        .await
    {
        Ok(Some(answer)) => Some(answer),
        Ok(None) => None,
        Err(reason) => {
            // **A failed event does not close the connection by itself.** The application may have
            // failed to answer one message ? a timeout, a crash the pool already replaced ? and the
            // client is still connected and still able to send. Closing here would turn one slow
            // request into a reconnect; the error is logged by the dispatcher, which knows the
            // backend and the slot.
            tracing::debug!(%reason, "a WebSocket event was not served");
            None
        }
    }
}

/// Turn a framing failure into an `io::Error`, which is the error the surrounding `Result` carries.
///
/// A free function rather than `From` because `From<FrameError> for io::Error` would be a blanket
/// conversion every `?` in the crate could reach for, and the places that *should* keep a typed
/// `FrameError` are exactly the ones that report a close code.
fn to_io(error: volucer_websocket::FrameError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
}

/// The close code a peer sent, if this server may echo it.
///
/// A client may send codes in `3000..=4999`, which are application-defined, and the standard ones. It
/// may **not** send `1005`/`1006`/`1015`, which describe a local outcome, so an echo of one would be
/// this server emitting a code it may not send ? and a client's bogus code is answered with `1000`
/// rather than repeated.
fn close_code_from_wire(code: u16) -> Option<volucer_websocket::CloseCode> {
    use volucer_websocket::CloseCode;
    match code {
        1000 => Some(CloseCode::Normal),
        1001 => Some(CloseCode::GoingAway),
        1002 | 1003 | 1007 | 1008 | 1009 | 1010 | 1011 => Some(CloseCode::Normal),
        // An application-defined code (`3000..=4999`) is echoed as `1000`: this server has no
        // vocabulary for it, and repeating a number it does not understand would tell the peer the
        // server agreed with an interpretation it never made.
        _ => Some(CloseCode::Normal),
    }
}

/// Whether a request is RFC 8441's extended `CONNECT` for a WebSocket.
///
/// Three facts, all required, and each one is a way to get this wrong:
///
/// - **The method is `CONNECT`.** An ordinary `GET` with an `Upgrade` header is the HTTP/1.1 form, and
///   it reaches the same endpoint by the other branch.
/// - **`:protocol` is `websocket`.** `hyper` surfaces it as [`hyper::ext::Protocol`], which is the
///   extension the client half writes ? one spelling for one fact, in both directions. A `CONNECT`
///   without it is a request to tunnel TCP, which this server does not do.
/// - **The version is HTTP/2.** Over HTTP/1.1 a `CONNECT` means the same tunnel request, and the
///   `:protocol` extension cannot have come from a header ? so accepting one would be inventing a
///   protocol that no client speaks.
fn is_websocket_connect(parts: &hyper::http::request::Parts) -> bool {
    parts.method == hyper::Method::CONNECT
        && parts.version == hyper::Version::HTTP_2
        && parts
            .extensions
            .get::<hyper::ext::Protocol>()
            .is_some_and(|protocol| protocol.as_str().eq_ignore_ascii_case("websocket"))
}

/// Answer the opening handshake for a configured endpoint, or say why not.
///
/// # Order of decisions, and why each is where it is
///
/// 1. **Is this a WebSocket handshake at all?** A plain `GET /ws` ? a health check, a browser
///    navigating to the URL ? reaches a configured path and is *not* an upgrade. Answering `400`
///    with the reason is the correct response; answering `101` with no socket behind it would not
///    be, and neither would leaving it to the ordinary route, which has no backend for this path.
/// 2. **Which backend, and can it hold a connection?** Checked here as well as at startup, because
///    a worker that never advertised `websocket` cannot serve one, and a handshake is the last
///    moment before a client believes it is connected.
/// 3. **The site's cap.** Taken by the registry itself, under one lock, so two handshakes arriving
///    together cannot both see room for one.
/// 4. **The subprotocol.** Before registering, so a refused negotiation does not leave an entry.
async fn websocket_upgrade(
    front_end: &Arc<FrontEnd>,
    config: &volucer_core::config::WebSocketConfig,
    site: &str,
    parts: hyper::http::request::Parts,
    remote_addr: Option<&str>,
    // **How this request arrived**, which is three facts that only ever travel together: the client's
    // half of a TCP/h2 switch, whether the request was an extended `CONNECT`, and whether the
    // transport was HTTP/3. Grouped rather than passed separately because a caller that got one wrong
    // would get the hand-off wrong in a way no signature would catch ? and because eight arguments is
    // where clippy is right.
    transport: SwitchTransport,
) -> Result<Response<ResponseBody>> {
    // 1. The protocol question, answered by the protocol crate ? for an HTTP/1.1 handshake only.
    //
    // **RFC 8441 has no `Upgrade`, no `Connection` and no `Sec-WebSocket-Version`.** The method,
    // `:protocol` and `:path` *are* the request; the key is still required (`RFC 8441 ?5` keeps
    // `Sec-WebSocket-Key`), and the accept value is computed from it exactly as before. So an
    // extended `CONNECT` is validated for its key and its version-of-record is taken to be 13,
    // which is the only version RFC 8441 defines. Running the HTTP/1.1 checks here would refuse
    // every extended `CONNECT` for a missing `Upgrade` ? the bug this branch exists to avoid.
    let request = if transport.extended_connect {
        volucer_websocket::Request::validate_connect(&parts.headers)
            .map_err(|err| HttpError::WebSocket(Box::new(err)))?
    } else {
        volucer_websocket::Request::validate(&parts.method, &parts.headers)
            .map_err(|err| HttpError::WebSocket(Box::new(err)))?
    };

    // 2. The backend has to be one whose workers advertised the capability.
    let backend = &config.backend;
    if !front_end.dispatcher.serves_websockets(backend) {
        return Err(HttpError::WebSocket(Box::new(
            volucer_websocket::HandshakeError::NotAnUpgrade(format!(
                "backend {backend:?} has no worker that advertised WebSocket support, so this \
                 endpoint has nothing to ask; make sure the backend is a `worker` or `attach` and \
                 that its SDK sets `websocket` in the handshake"
            )),
        )));
    }

    // The client's half and, without it, there is nothing to switch: `serve_connection` only offers
    // one on a connection that asked for an upgrade, so `None` here means the request reached a
    // backend that could not have carried the switch anyway. **On HTTP/3 there is nothing to
    // await** ? `h3` gives the caller the request stream ? so that transport needs none.
    let client = if transport.on_http3 {
        None
    } else {
        Some(match transport.upgrade {
            Some(client) => client,
            None => {
                return Err(HttpError::WebSocket(Box::new(
                    volucer_websocket::HandshakeError::NotAnUpgrade(
                        "this connection offered no upgrade, so a switch would have no socket behind it"
                            .to_string(),
                    ),
                )))
            }
        })
    };

    // 3. The registry, and the cap it enforces. `register` is where the count is checked and taken
    //    under one lock, so a burst cannot exceed the cap by the size of the burst.
    let Some(registry) = front_end.dispatcher.connections() else {
        return Err(HttpError::WebSocket(Box::new(
            volucer_websocket::HandshakeError::AtCapacity {
                limit: config.max_connections,
            },
        )));
    };
    let registry = Arc::clone(registry);
    let channel = registry.register(site).map_err(|_| {
        HttpError::WebSocket(Box::new(volucer_websocket::HandshakeError::AtCapacity {
            limit: config.max_connections,
        }))
    })?;
    let connection = channel.id();

    // 4. The subprotocol, before anything else can fail: a refused negotiation that had already
    //    registered a connection would leave an entry for a client that was never told `101`.
    let accept = match request.accept(&config.subprotocols) {
        Ok(accept) => accept,
        Err(err) => {
            drop(channel);
            return Err(HttpError::WebSocket(Box::new(err)));
        }
    };
    let protocol = accept.protocol.clone();
    let mut headers = accept.headers().map_err(|err| {
        HttpError::WebSocket(Box::new(volucer_websocket::HandshakeError::BadKey {
            reason: err.to_string(),
        }))
    })?;
    // The headers the handshake's `101` must carry, plus nothing else: `Sec-WebSocket-Extensions` is
    // deliberately absent, because this server negotiates none.

    let route = Arc::new(WebSocketRoute {
        site: site.to_string(),
        limits: config.frame_limits(),
        idle_ping: config.idle_ping(),
        registry,
        dispatcher: Arc::clone(&front_end.dispatcher),
        backend: config.backend.clone(),
        uri: parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| parts.uri.path().to_string()),
        headers: parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_string(), value.to_string()))
            })
            .collect(),
        protocol,
        connection,
    });

    let host = request_host(&parts.headers, &parts.uri).map(str::to_owned);

    // **`200`, not `101`, on HTTP/2.** RFC 8441 ?4 defines a granted extended `CONNECT` as a
    // successful response, and `101` has no meaning in HTTP/2 ? a client that received one would
    // report a protocol error. `hyper` completes the upgrade off the *status being successful* on
    // either transport, so the rest of this function is unchanged.
    let status = if transport.extended_connect {
        hyper::http::StatusCode::OK
    } else {
        hyper::http::StatusCode::SWITCHING_PROTOCOLS
    };
    let mut response = Response::builder()
        .status(status)
        .body(body_of(Bytes::new()))
        .expect("a granted switch with the handshake headers is a valid response");
    *response.headers_mut() = std::mem::take(&mut headers);

    // **The hand-off differs by transport, and only here.** A TCP switch leaves a `Tunnel` for
    // `serve_connection` to await; an HTTP/3 switch leaves a `Tunnel3` for `http3.rs` to take apart,
    // because the stream it needs already exists.
    if transport.on_http3 {
        response.extensions_mut().insert(Tunnel3 {
            route,
            owned: Owned {
                channel: Arc::new(tokio::sync::Mutex::new(channel)),
            },
        });
    } else {
        response.extensions_mut().insert(Tunnel::owned(
            client.expect("a TCP switch has a client half"),
            route,
            channel,
            host,
            "websocket".to_string(),
        ));
    }

    // `remote_addr` and `front_end` are read above; keeping them named makes the log line and the
    // `Open` dispatch available to a future change without re-plumbing the signature.
    let _ = remote_addr;
    Ok(response)
}

/// How long `accept` waits before the shutdown flag is checked again.
///
/// `hyper` and `tokio` between them need no runtime configuration, and adding a
/// signal stream just to interrupt an `accept` would be the only reason to pull
/// one in. Polling matches the FastCGI listener, and 200 ms is far below the time
/// an operator notices.
const ACCEPT_POLL: Duration = Duration::from_millis(200);

/// Limits on the HTTP listener.
#[derive(Debug, Clone, Copy)]
pub struct HttpLimits {
    /// Maximum concurrent connections. One accepted connection holds a slot for
    /// as long as it is open, keep-alive included.
    pub max_connections: usize,
    /// Maximum request body, in bytes.
    ///
    /// The body is buffered so its length can be declared to the backend. PHP's
    /// own `post_max_size` is a separate, later limit; this one exists so an
    /// unauthenticated client cannot make the server allocate without bound.
    pub max_body_bytes: usize,
    /// How many bytes of a backend's response may be buffered before it is relayed instead.
    ///
    /// **`0` means never relay**, which is the pre-existing behaviour expressed as a setting rather
    /// than as an absence: an operator who would rather have compression and a declared length than
    /// unbounded downloads says so here. See
    /// [`volucer_core::config::ServerConfig::stream_threshold_bytes`] for why the default is a
    /// threshold rather than a switch.
    pub max_stream_bytes: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        HttpLimits {
            max_connections: 512,
            // The one constant, rather than the same literal spelled twice. The FastCGI front-end's
            // `Limits::default()` reads it too, which is what makes "32 MiB" a single decision
            // instead of two that happen to agree.
            max_body_bytes: volucer_core::config::DEFAULT_MAX_BODY_BYTES,
            max_stream_bytes: volucer_core::config::DEFAULT_STREAM_THRESHOLD_BYTES,
        }
    }
}

/// What the listener reports about its own behaviour.
#[derive(Debug, Default)]
pub struct HttpStats {
    pub connections: AtomicUsize,
    pub requests: AtomicUsize,
    pub rejected: AtomicUsize,
    pub failed: AtomicUsize,
    /// Handshakes that completed. Zero on a deployment without TLS.
    pub handshakes: AtomicUsize,
    /// Handshakes that failed.
    ///
    /// Counted rather than only logged because a TLS misconfiguration is the one failure that
    /// is invisible from the client's side: the client sees a handshake error and never reaches
    /// the server's logs. A non-zero count on a port that should be idle is the signal.
    pub handshake_failures: AtomicUsize,
    /// Cleartext connections answered on a TLS port.
    ///
    /// Only possible with `[server.tls].plain`, which is off by default and logged at startup.
    /// Counted so a deployment can see it happening rather than inferring it.
    pub plaintext_on_tls_port: AtomicUsize,
    /// The last `rejected` value that was announced in the log.
    ///
    /// **Not a counter, and deliberately separate from [`Self::rejected`].** `rejected` is the
    /// exact number and has to stay exact — it is exported as a metric and printed at shutdown.
    /// This is only "how far the log has caught up", so a refusal *storm* is written as a
    /// handful of lines with a running total instead of one line per refused connection.
    ///
    /// The flood was measured, not imagined: a single listener held at its 512-connection
    /// ceiling by 600 clients wrote **1,722,771 warning lines and 143 MB** in twelve seconds,
    /// against 902 bytes for the same cell under the ceiling. On a deployment with a
    /// conservative `max_connections` and a keep-alive-heavy client pool that is a disk-fill
    /// vector reachable by anyone who can open sockets, and it is exactly backwards — the
    /// server logs loudest at the moment it can least afford the work.
    pub rejections_reported: AtomicUsize,
    /// QUIC handshakes that completed. Zero unless `[server.http3]` is configured.
    ///
    /// Separate from [`Self::handshakes`] because the two are different protocols over different
    /// sockets: one counter would make "the TLS listener is failing" and "the QUIC listener is
    /// failing" the same number, which is the one thing an operator has to be able to tell apart.
    ///
    /// The names these are exposed under are `volucer_http3_*` rather than `rr_http_*`: the
    /// `rr_` set is an interface with dashboards that already exist and is asserted literally in
    /// `volucer-metrics`, so a new counter cannot join it without breaking that test — and an
    /// HTTP/3 counter is this project's decision, not RoadRunner's.
    pub h3_connections: AtomicUsize,
    /// Requests served over HTTP/3.
    pub h3_requests: AtomicUsize,
    /// QUIC handshakes that failed.
    pub h3_handshake_failures: AtomicUsize,
    /// Requests whose header section exceeded `[server.http3].max_field_section_size`.
    ///
    /// **The counter that makes the amplification mitigation observable.** `h3` answers a
    /// too-large section with a 431 by itself, so without a count a deployment being probed looks
    /// exactly like one that is not — the client gets a refusal and the log says nothing.
    pub h3_oversized_headers: AtomicUsize,
    /// Protocol switches currently open.
    ///
    /// **The number that decides a deployment's capacity**, and the reason it is a gauge rather
    /// than a counter: a WebSocket holds a socket, a file descriptor and an entry in the tunnel
    /// registry for its whole life, and none of that is released until it closes. A counter would
    /// say how many had ever been opened, which is the one number an operator cannot act on.
    ///
    /// Distinct from [`Self::connections`] because a switched connection is counted in both: the
    /// accept-loop slot is held for the tunnel's lifetime *and* this gauge says how much of that
    /// ceiling is websockets rather than ordinary requests.
    pub websocket_open: AtomicUsize,
    /// Protocol switches that were asked for and granted. Monotonic.
    pub websocket_upgrades: AtomicUsize,
    /// Protocol switches that failed after the client was promised one.
    ///
    /// **A non-zero value here is a real defect rather than a client's bad luck**, and it is the
    /// only signal that survives the failure: once a `101` has been written the client believes the
    /// switch happened, so a half that never resolves leaves it waiting with no server-side
    /// symptom. Counted separately from the two halves' own debug lines so it can be alerted on.
    pub websocket_upgrade_failures: AtomicUsize,
}

impl HttpStats {
    /// Should this refusal be written to the log?
    ///
    /// True for the first refusal, then once per doubling of the running total. A storm is
    /// therefore narrated in ~20 lines whether it refuses a hundred connections or a million,
    /// and the line always carries the true total, so nothing is lost by dropping the rest.
    /// The exact per-connection record is [`Self::rejected`], which is unaffected.
    pub fn should_report_rejection(&self) -> bool {
        let refused = self.rejected.load(Ordering::Relaxed);
        let reported = self.rejections_reported.load(Ordering::Relaxed);
        if reported == 0 {
            // First one ever, or the first of a new storm.
            return self
                .rejections_reported
                .compare_exchange(0, refused, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok();
        }
        // Powers of two: 2, 4, 8, ... Each compare_exchange is a claim on that exact point in
        // the sequence, so concurrent refusals across runtime threads cannot all log the same
        // milestone.
        let next = reported.saturating_mul(2).max(reported + 1);
        if refused < next {
            return false;
        }
        self.rejections_reported
            .compare_exchange(reported, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// End a storm, if one is in progress, by resetting the report watermark.
    ///
    /// **Hysteresis is the whole point.** A listener held at its ceiling admits and refuses
    /// alternately: a client finishes, a slot frees, the next accept is admitted, the one after
    /// is refused. Resetting the watermark on every admitted connection would re-enable
    /// per-connection logging on every refusal and reproduce the flood this exists to prevent —
    /// so the storm is only declared over once the listener is at or below *half* its ceiling.
    pub fn close_rejection_storm(&self, active: usize, limit: usize) {
        // One relaxed load on the ordinary path, which the ceiling check above already pays.
        if self.rejections_reported.load(Ordering::Relaxed) == 0 {
            return;
        }
        if limit != 0 && active.saturating_mul(2) > limit {
            return;
        }
        if self.rejections_reported.swap(0, Ordering::Relaxed) != 0 {
            let refused = self.rejected.load(Ordering::Relaxed);
            tracing::info!(
                active,
                refused,
                "back under the connection ceiling; refusals stopped"
            );
        }
    }

    /// The counters as a tuple, for logging at shutdown.
    pub fn snapshot(&self) -> (usize, usize, usize, usize) {
        (
            self.connections.load(Ordering::Relaxed),
            self.requests.load(Ordering::Relaxed),
            self.rejected.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
        )
    }

    /// How many connections are still open, for the drain to wait on.
    ///
    /// `connections` is decremented by the connection task itself, immediately after
    /// `serve_connection` returns — so this reads zero exactly when the last connection has
    /// finished writing, which is the condition a drain is waiting for.
    pub fn open_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    /// The TLS counters, for logging at shutdown.
    pub fn tls_snapshot(&self) -> (usize, usize, usize) {
        (
            self.handshakes.load(Ordering::Relaxed),
            self.handshake_failures.load(Ordering::Relaxed),
            self.plaintext_on_tls_port.load(Ordering::Relaxed),
        )
    }

    /// The HTTP/3 counters, for logging at shutdown.
    ///
    /// A named tuple rather than a fourth positional one: there are four of them, they are all
    /// `usize`, and a caller that transposed `h3_requests` and `h3_connections` would be a log line
    /// nobody could check. See [`H3Counters`].
    pub fn h3_snapshot(&self) -> H3Counters {
        H3Counters {
            connections: self.h3_connections.load(Ordering::Relaxed),
            requests: self.h3_requests.load(Ordering::Relaxed),
            handshake_failures: self.h3_handshake_failures.load(Ordering::Relaxed),
            oversized_headers: self.h3_oversized_headers.load(Ordering::Relaxed),
        }
    }

    /// The WebSocket counters, for logging at shutdown.
    ///
    /// Printed rather than only traced for the reason the HTTP/3 counters are: `websocket_open` above
    /// zero when the process has stopped serving is a socket a client still believes in, and
    /// `websocket_upgrade_failures` above zero is a switch that was promised and never completed —
    /// neither is visible anywhere else, because the client sees only its own side.
    pub fn websocket_snapshot(&self) -> WebSocketCounters {
        WebSocketCounters {
            open: self.websocket_open.load(Ordering::Relaxed),
            upgrades: self.websocket_upgrades.load(Ordering::Relaxed),
            upgrade_failures: self.websocket_upgrade_failures.load(Ordering::Relaxed),
        }
    }
}

/// The HTTP/3 counters, named.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct H3Counters {
    pub connections: usize,
    pub requests: usize,
    pub handshake_failures: usize,
    pub oversized_headers: usize,
}

/// The WebSocket counters, named.
///
/// A struct rather than a tuple for [`H3Counters`]'s reason: three `usize`s in a row, where a
/// transposed pair would be a log line nobody could check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebSocketCounters {
    /// Connections currently open. Zero after a clean drain, and the number a capacity plan is sized
    /// from.
    pub open: usize,
    /// Switches granted since this listener started. Monotonic.
    pub upgrades: usize,
    /// Switches that failed after the client was promised one.
    pub upgrade_failures: usize,
}

/// TLS settings for a listener, borrowed from the configuration.
#[derive(Clone, Copy)]
pub struct TlsSettings<'a> {
    /// The validated configuration, read for `[server.tls]` and the per-site tables.
    pub config: &'a volucer_core::config::Config,
    /// Where a relative `certificate`/`key` resolves.
    pub config_dir: &'a std::path::Path,
}

/// How one listener is set up: whether *it* speaks TLS, and whether it redirects.
///
/// The two are deliberately separate, because they come apart in the shape a real deployment
/// uses. With `http` on :80 and `https` on :443, the plaintext listener has **no TLS of its
/// own** — it must not build an acceptor — and still carries the redirect. Deriving the
/// redirect from the presence of a certificate would have made that listener a TLS port, which
/// is a mistake that only shows up as a client that cannot connect at all.
#[derive(Clone, Copy)]
pub struct ListenerSettings<'a> {
    /// TLS for this listener, or `None` for a plaintext one.
    pub tls: Option<TlsSettings<'a>>,
    /// The port a redirect should name, when it is not this listener's own.
    ///
    /// **Whether** to redirect is not a listener setting: it is a site's, resolved from
    /// `redirect_to_https` on the site or on `[server]`. A listener only contributes the facts a
    /// redirect needs — this port, and whether the connection arrived over TLS — because those are
    /// properties of the socket rather than of any site.
    pub https_port: Option<u16>,
    /// The HTTP/3 endpoint this listener should advertise in `Alt-Svc`, when one is configured.
    ///
    /// The **port** the UDP listener is bound on, which is why it is passed in rather than read
    /// from `[server.http3].listen`: a deployment that asked for port 0 has a port only that
    /// socket knows, and the value goes into a header a browser acts on. `None` on a deployment
    /// with no `[server.http3]`, and `None` on the HTTP/3 listener itself — a response arriving
    /// over QUIC must not advertise the connection it is already using.
    pub alt_svc_port: Option<u16>,
    /// How long a stop may spend finishing in-flight requests.
    ///
    /// Taken from the configuration rather than a field of its own, so a `ListenerSettings::default()`
    /// in a test drains for the documented default instead of for zero — a test that asserts a
    /// response arrives complete would be flaky in the one direction that matters if its budget
    /// were absent.
    pub shutdown_timeout: Duration,
    /// Worker threads for this listener's runtime, or `None` to size it from the machine.
    ///
    /// Taken from `[server] threads` and validated there (`0` is refused), so a `Some(n)` here is
    /// always `n >= 1`. `None` is the behaviour every deployment had before the key existed:
    /// `tokio` sizes its multi-threaded runtime from `available_parallelism()`, which is the
    /// *machine's* CPU count rather than this process's share of it.
    pub threads: Option<usize>,
}

impl Default for ListenerSettings<'_> {
    /// The defaults a test or a bare `start()` gets: no TLS, no HTTP/3, and the documented drain
    /// budget rather than zero.
    ///
    /// Written out rather than derived, and that is the whole point of removing the derive: a
    /// derived `Default` would give `shutdown_timeout` a duration of zero, so every connection would
    /// be abandoned the instant a stop was requested — silently reintroducing the bug the field
    /// exists to fix, in exactly the tests that would otherwise catch it.
    fn default() -> Self {
        ListenerSettings {
            tls: None,
            https_port: None,
            alt_svc_port: None,
            shutdown_timeout: Duration::from_millis(
                volucer_core::config::DEFAULT_SHUTDOWN_TIMEOUT_MS,
            ),
            // `None` rather than a number: a test or a bare `start()` should get the runtime
            // `tokio` would build for the machine, which is what every caller got before the key
            // existed. Writing a literal here would size a test's runtime to the test author's
            // laptop.
            threads: None,
        }
    }
}

/// Stops the listener from another thread.
///
/// A plain flag, exactly as the FastCGI listener uses, so the Ctrl-C handler
/// lives on an ordinary thread and no runtime handle has to be passed around.
#[derive(Clone)]
pub struct HttpShutdown {
    flag: Arc<AtomicBool>,
}

impl HttpShutdown {
    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

/// Every connection this listener is currently serving, and the signal that asks each one to finish.
///
/// # Why a registry rather than a `JoinSet`
///
/// A `JoinSet` can only be awaited to completion, which is the wrong shape here: a stop has a
/// **deadline**, so the two things needed are "ask every connection to finish politely" and "how
/// many are still open", both answerable at any instant. A `JoinSet` answers neither without
/// consuming the tasks.
///
/// # Why a `CancellationToken` per connection
///
/// `hyper-util`'s `Connection::graceful_shutdown` is `Pin`-based and must be driven from inside the
/// task that owns the connection future — it cannot be called from outside, because the future is
/// owned by the task. So the outside half is a signal the task selects on, and the task itself does
/// the graceful shutdown when it fires. `tokio_util::sync::CancellationToken` is already in the tree
/// under `tokio-util`'s `rt` feature, whose `io` half the static layer already uses for
/// `poll_read_buf`, so this is one workspace entry rather than a new dependency.
///
/// # What "graceful" means here, and what it does not
///
/// It stops the connection from accepting *new* requests and lets the one in flight finish. It does
/// **not** close an idle keep-alive connection immediately, which is deliberate: `hyper` finishes an
/// idle connection as soon as it observes the shutdown, so an idle client costs nothing to drain.
pub(crate) struct ConnectionRegistry {
    /// The tokens for connections that are still open, each with the id that identifies it.
    ///
    /// A `Mutex<Vec<(u64, CancellationToken)>>` rather than a map: the operations are "push one",
    /// "remove one" and "cancel all", all of which are O(n) on a `Vec` and all of which happen at
    /// most once per *connection* rather than once per request. A `HashMap` would allocate an entry
    /// per connection for no benefit here.
    ///
    /// The id exists because `CancellationToken` deliberately implements neither `PartialEq` nor a
    /// pointer-identity comparison — two tokens are distinct by construction, so there is no
    /// "same token" test to use. A counter is what makes "forget *this* one" expressible.
    open: std::sync::Mutex<Vec<(u64, tokio_util::sync::CancellationToken)>>,
    /// The next connection id. Monotonic and never reused, so a stale id cannot match a live one.
    next_id: AtomicU64,
}

impl ConnectionRegistry {
    fn new() -> Self {
        ConnectionRegistry {
            open: std::sync::Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Register a connection, returning its id and the token its task selects on.
    ///
    /// The token is cancelled immediately if a stop has already been requested, which is the race
    /// this has to get right: a connection accepted in the same instant the signal arrives must not
    /// be admitted to a listener that is draining.
    fn register(&self, stopping: &AtomicBool) -> (u64, tokio_util::sync::CancellationToken) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = tokio_util::sync::CancellationToken::new();
        if stopping.load(Ordering::SeqCst) {
            token.cancel();
        }
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((id, token.clone()));
        (id, token)
    }

    /// Forget a connection that has finished. Idempotent.
    fn forget(&self, id: u64) {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        open.retain(|(held, _)| *held != id);
    }

    /// Ask every open connection to finish its current request and stop.
    fn cancel_all(&self) {
        let open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, token) in open.iter() {
            token.cancel();
        }
    }

    fn open_count(&self) -> usize {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// Everything one connection needs, shared across tasks.
///
/// `pub(crate)` because the HTTP/3 listener is a sibling module that must hand a request to the
/// same request path: a second copy of the fields there is a second `HttpStats` and therefore two
/// sets of counters for one process. The fields stay private to the module, and what the sibling
/// needs is reached through the accessors in `impl FrontEnd` below.
pub(crate) struct FrontEnd {
    /// Shared without a lock of its own: the dispatcher and its backends
    /// synchronise internally, per backend slot, so requests to different
    /// workers genuinely run at the same time.
    dispatcher: Arc<Dispatcher>,
    /// The process's one registry, which a reload applies through.
    ///
    /// Held so this listener's [`ReloadHandle`] can move *every* front-end rather than only its
    /// own snapshot-holder. Without it a reload would be correct for one protocol and wrong for
    /// the other, which no single-protocol test can see.
    registry: Arc<Registry>,
    /// Everything this listener derives from the table, behind **one** pointer.
    ///
    /// One handle rather than one per field, and that is the whole correctness of a reload
    /// under load: three separate swaps would let a request take the new site table and the
    /// old routing map, which is two answers to one question. The failure would not look
    /// like a race — it would look like a site serving the wrong document root, once, under
    /// load, and be blamed on the filesystem.
    ///
    /// See [`Reloaded`] for what is in it and [`FrontEnd::state`] for how the request path
    /// reads it.
    state: Arc<Swappable<Reloaded>>,
    /// TLS, when this listener speaks it.
    ///
    /// The **resolver**, not the acceptor: rustls owns the acceptor and the
    /// [`rustls::ServerConfig`] inside it for the life of the listener, so those cannot be
    /// replaced. The resolver can, and it is what decides which certificate a handshake is
    /// served — so a certificate that arrives while the process is running is presented on the
    /// next handshake rather than the next restart. See [`crate::tls::SniResolver`].
    tls: Option<Arc<crate::tls::SniResolver>>,
    limits: HttpLimits,
    stats: Arc<HttpStats>,
    shutdown: Arc<AtomicBool>,
    /// The port this listener is bound to, for `SERVER_PORT` when the client
    /// sends no `Host`.
    ///
    /// `None` on a unix socket listener. See [`LocalAddress`].
    server_port: Option<u16>,
    /// The port a redirect should name, when it differs from this listener's own.
    ///
    /// Here rather than resolved per request because it is a property of the socket: a redirect
    /// must name the endpoint that actually speaks TLS, and only the listener knows where that is.
    /// Whether any given request *is* redirected is a site's answer, not this one's.
    ///
    /// **`None` means this listener cannot redirect at all**, which is a unix socket's answer.
    https_port: Option<Option<u16>>,
    /// Request identity and the access log, shared with the FastCGI front-end.
    ///
    /// One `Arc` for the process rather than one per listener, for the reason the site table is:
    /// a deployment behind nginx runs both front-ends, and two access logs would mean the same
    /// application's requests appear in two files depending on which front-end received them.
    observe: Arc<volucer_observe::Observability>,
    /// Whose forwarded headers are believed. Off resolves every request to its own peer.
    ///
    /// Beside `observe` because it is the same kind of thing — a process-wide decision both
    /// front-ends share — and because the two are read at the same point in the request path: the
    /// address that is logged is the address the policy resolved.
    client_ip: Arc<volucer_core::ClientIpPolicy>,
    /// The rate limit, when the deployment asked for one.
    ///
    /// **One instance for the process**, shared with the FastCGI front-end: two limiters would give
    /// a client twice the configured allowance depending on which protocol took the request. It is
    /// `None` — not a policy that allows everything — when no `[server.rate_limit]` table exists, so
    /// the request path does one `Option` check and touches no map, no clock and no lock.
    ///
    /// An [`RateLimitCell`] rather than a plain `Option<Arc<…>>` because the limit is **reloadable**
    /// — see [`ReloadHandles::rate_limit`]. The load is one pointer read, which is the same cost the
    /// `None` check had.
    rate_limit: Arc<RateLimitCell>,
    /// Which client addresses may reach this server at all, when the deployment asked.
    ///
    /// **The same cell both front-ends hold**, and read before anything else in the request path —
    /// see [`AccessCell`] for why it is process-wide rather than per site. `None` when there is no
    /// `[server.access]` table, so an unconfigured deployment's request path costs one pointer read.
    access: Arc<AccessCell>,
    /// The `Alt-Svc` header value that advertises this process's HTTP/3 endpoint, if there is one.
    ///
    /// **Without this header no browser ever finds the UDP listener.** A page served over
    /// TCP returns normally and the browser has no reason to try QUIC; `Alt-Svc` is the only
    /// mechanism that says "this name is also reachable at that address, over that protocol, for
    /// this long". So a `[server.http3]` table without it is a listener that exists and is never
    /// used — "supported" rather than "used".
    ///
    /// `None` on every deployment without `[server.http3]`, and on the HTTP/3 listener itself (a
    /// response over QUIC must not advertise the connection the client is already using).
    ///
    /// Stored as a rendered [`HeaderValue`] rather than as a port and a lifetime, because the value
    /// is written on every response and formatting it per request would allocate on the hot path
    /// for a string that never changes.
    alt_svc: Option<HeaderValue>,
    /// Every connection this listener is serving, so a stop can ask them to finish.
    connections: ConnectionRegistry,
    /// The listener-wide stop signal, for work that outlives a connection task.
    ///
    /// **A protocol switch needs this and a connection token cannot serve.** A splice is spawned by
    /// the request task and outlives it, so the token that task holds says "this connection is
    /// done" at exactly the moment the tunnel is *starting*. This one says "the listener is
    /// stopping", which is the event a tunnel actually needs to react to.
    ///
    /// Cancelled by [`drain_until`], in the same pass that cancels every connection: the drain asks
    /// the whole listener to stop, and both kinds of holder respond. A tunnel that starts after the
    /// stop was requested finds it already cancelled and closes at once, which is the right answer
    /// for a switch arriving during a drain.
    stop: tokio_util::sync::CancellationToken,
    /// How long a stop may wait for those connections to finish.
    ///
    /// Here rather than read from the configuration at stop time, because the configuration a
    /// listener was built with is the one its drain budget was chosen from — and a reload cannot
    /// change a shutdown decision, which is the same rule the restart-only list states.
    /// Set by whichever runtime thread logs the shutdown summary, so N threads print one line.
    stop_reported: AtomicBool,
    shutdown_timeout: Duration,
}

impl FrontEnd {
    /// Everything one listener needs, assembled in one place.
    ///
    /// A constructor rather than a struct literal because there are now two listeners — TCP and
    /// QUIC — and a literal in each would let one be given the other's port, or a field be added
    /// to one and forgotten in the other. The two differences that *should* exist are arguments
    /// here: `https_port` is `None` on QUIC (a redirect is a cleartext answer and QUIC has no
    /// cleartext), and `tls` is always `Some` there (QUIC is TLS 1.3 by definition).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dispatcher: Arc<Dispatcher>,
        registry: Arc<Registry>,
        state: Arc<Swappable<Reloaded>>,
        tls: Option<Arc<crate::tls::SniResolver>>,
        limits: HttpLimits,
        local: LocalAddress,
        observe: Arc<volucer_observe::Observability>,
        client_ip: Arc<volucer_core::ClientIpPolicy>,
        rate_limit: Arc<RateLimitCell>,
        access: Arc<AccessCell>,
        alt_svc: Option<HeaderValue>,
        shutdown_timeout: Duration,
    ) -> Self {
        FrontEnd {
            dispatcher,
            registry,
            state,
            tls,
            limits,
            stats: Arc::new(HttpStats::default()),
            shutdown: Arc::new(AtomicBool::new(false)),
            server_port: local.port,
            https_port: local.https_port,
            observe,
            client_ip,
            rate_limit,
            access,
            alt_svc,
            connections: ConnectionRegistry::new(),
            stop: tokio_util::sync::CancellationToken::new(),
            stop_reported: AtomicBool::new(false),
            shutdown_timeout,
        }
    }

    /// The listener-wide stop token, for a splice that outlives its connection task.
    pub(crate) fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.stop.clone()
    }

    /// A snapshot of the reloadable state, taken once per request.
    ///
    /// The single load is the point: everything downstream — site resolution, the routing
    /// map, the static layer — reads from the value this returns, so a request is served
    /// under exactly one configuration even if a reload lands while it is in flight. A
    /// reload therefore affects the *next* request, which is the only ordering that can be
    /// explained to an operator.
    pub(crate) fn state(&self) -> Arc<Reloaded> {
        self.state.load()
    }

    /// The statistics handle, shared with the accept loops.
    ///
    /// An `Arc` rather than a `&HttpStats` because both accept loops hand a clone to the per-
    /// connection task, and the HTTP/3 listener keeps one to report at shutdown.
    #[cfg(feature = "http3")]
    pub(crate) fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.stats)
    }

    /// The connection counter, for the accept loops to increment and decrement.
    #[cfg(feature = "http3")]
    pub(crate) fn connections(&self) -> &AtomicUsize {
        &self.stats.connections
    }

    /// The refused-connection counter.
    #[cfg(feature = "http3")]
    pub(crate) fn rejected(&self) -> &AtomicUsize {
        &self.stats.rejected
    }

    /// A stop handle for this front-end, so a second listener shares the process's one signal.
    #[cfg(feature = "http3")]
    pub(crate) fn shutdown_handle(&self) -> HttpShutdown {
        HttpShutdown {
            flag: Arc::clone(&self.shutdown),
        }
    }
}

/// `Reloaded`, `Resolved` and the site table's derived maps live in `volucer-watch`, because both
/// front-ends build them and a reload has to be able to. Re-exported here because this is where a
/// reader looks for them.
pub use volucer_watch::{AccessCell, RateLimitCell, Reloaded, Resolved};

/// What one front-end needs in hand to serve a request.
///
/// Built by `serve` and handed to whichever listener binds, rather than constructed by each: the
/// registry is the process's single reload path, and a listener that built its own would be a
/// front-end no `SIGHUP` reaches.
#[derive(Clone)]
pub struct ReloadHandles {
    /// The live site table, shared by every front-end.
    pub shared: SharedState,
    /// The process's one registry, which a reload applies through.
    pub registry: Arc<Registry>,
    /// TLS, when a listener speaks it, so a certificate can be replaced too.
    ///
    /// Separate from the registry because it *has* to be: the resolver is installed into a
    /// `rustls::ServerConfig` that rustls owns, so the resolver is the stable part and its table
    /// is what moves. It is `None` on a deployment with no `[server.tls]`, and a plaintext
    /// listener therefore carries no TLS state at all.
    pub tls: Option<Arc<crate::tls::SniResolver>>,
    /// The gRPC grants every backend starts with, as the configuration gave them.
    ///
    /// On the handles rather than derived from the site table, because grants come from
    /// `[backends.*]` and a [`Sites`] is built from `[server]` and `[sites.*]`. A listener builds its
    /// first [`Reloaded`] from this, and a reload replaces it — both through
    /// [`Reloaded::from_sites`], so there is one constructor and no way for the two paths to pair
    /// grants with a table from different generations.
    ///
    /// Defaults to empty, so a caller that never speaks gRPC keeps costing nothing.
    pub grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
    /// Request identity and the access log, shared by **every** front-end.
    ///
    /// Here rather than on the listener, and here rather than as another argument, because this
    /// struct already means "what a front-end must be handed that a reload may also move". A
    /// deployment behind nginx runs the HTTP listener *and* the FastCGI one, so a request id that
    /// only one assigned, or an access log only one wrote, would make the same application's
    /// requests appear differently depending on which front-end received them — the same
    /// one-front-end-only failure the shared site table exists to prevent.
    ///
    /// Defaults to disabled, so `ReloadHandles::new` keeps costing nothing.
    pub observe: Arc<volucer_observe::Observability>,
    /// Whose forwarded headers are believed, when a reverse proxy is in front.
    ///
    /// Here for the same reason `observe` is: it is a process-wide decision both front-ends have to
    /// agree on, and it is not reloadable. **Restart-only**, unlike the site table — the same
    /// treatment `[server.tls]`'s `alpn` gets and for the same kind of reason: it is a statement
    /// about the deployment's topology rather than about a request, and a reload that appeared to
    /// apply it while a running connection kept the old answer would be worse than one that
    /// refused. `serve`'s `restart_only` list names it on every reload.
    ///
    /// Defaults to off, so every existing caller keeps resolving to the peer address.
    pub client_ip: Arc<volucer_core::ClientIpPolicy>,
    /// The rate limit, when the deployment asked for one.
    ///
    /// Here for the same reason `client_ip` is: it is a process-wide decision both front-ends must
    /// share, so that one client's allowance does not depend on which protocol received its request.
    ///
    /// **Reloadable**, unlike `client_ip`, and the buckets are why it took work rather than a swap:
    /// replacing the policy naively would hand every caller a fresh allowance, which is a limit that
    /// can be escaped by asking the operator to reload. [`volucer_core::RateLimitPolicy::adopt_buckets`]
    /// is the answer — a reload that changes the rate keeps every bucket and its token count, and
    /// only a change of *identity* (the key mode or the header name) starts over, because there is
    /// no honest way to map one caller's bucket onto another's.
    ///
    /// A cell rather than a plain `Option` so the one instance `serve` builds is the one a reload
    /// writes into: the FastCGI listener holds a clone of this `Arc`, not a copy of the policy, so
    /// replacing it moves both front-ends. See [`RateLimitCell`].
    pub rate_limit: Arc<RateLimitCell>,
    /// Which client addresses may reach this server at all, when the deployment asked.
    ///
    /// Here for the same reason `rate_limit` is: it is a process-wide decision both front-ends must
    /// share, because a client refused on one protocol and admitted on the other has not been
    /// refused at all — an access list that reached one front-end would be a suggestion.
    ///
    /// **Reloadable**, and unlike the rate limit there is nothing to carry across a replacement: an
    /// address list is not a running total. See [`AccessCell`].
    pub access: Arc<AccessCell>,
    /// configuration file's directory.
    ///
    /// A plain map rather than the configuration type: this is what a listener needs, and the
    /// resolution is the reload's job because only it knows where the file was. On the handles
    /// rather than derived from the site table for the reason `grpc_grants` is — the paths come from
    /// `[server]` and a `Sites` is built from `[server]` and `[sites.*]`, so a listener builds its
    /// first snapshot from this and a reload replaces it.
    ///
    /// Empty by default, so a deployment that wrote no pages costs one `BTreeMap::get` per error
    /// response and nothing per request.
    pub error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    /// The directories a backend may serve a file from, when the deployment allows it.
    ///
    /// On the handles for the reason `error_pages` is: it comes from `[server]`, so a listener builds
    /// its first generation from this and a reload replaces it. `None` means the feature is off, and
    /// an `X-Sendfile` is then stripped and logged rather than honoured.
    pub sendfile: Option<volucer_core::SendfilePolicy>,
    /// Every site's cache policy, and the process's pools.
    ///
    /// **Both, and neither alone.** A listener's first generation needs the policy it is to serve under and the stores
    /// its sites were assigned to; a policy without pools would consult a store no site names, and pools without a
    /// policy would hold memory nothing reads. Requiring the pair here is what makes the half-configured listener
    /// unrepresentable — the same reason [`Reloaded::with_cache`] takes both.
    ///
    /// The policy is replaced by every reload, through the registry. The **pools are not**, deliberately: they own bytes,
    /// and a reload that emptied the cache would be a stampede nobody asked for. `[server.cache.pools]` is
    /// restart-only, which is what this split expresses.
    pub cache: Option<(volucer_core::cache::SiteCache, Arc<volucer_cache::Pools>)>,
}

impl ReloadHandles {
    /// Handles built around a site table, with no TLS and no observability.
    pub fn new(registry: Arc<Registry>) -> Self {
        ReloadHandles {
            shared: registry.shared().clone(),
            registry,
            tls: None,
            observe: Arc::new(volucer_observe::Observability::disabled()),
            client_ip: Arc::new(volucer_core::ClientIpPolicy::off()),
            rate_limit: Arc::new(RateLimitCell::new(None)),
            access: Arc::new(AccessCell::new(None)),
            grpc_grants: Arc::new(volucer_watch::GrpcGrantsMap::new()),
            error_pages: std::collections::BTreeMap::new(),
            sendfile: None,
            cache: None,
        }
    }

    /// The same, with a generation's cache policy and the process's pools.
    ///
    /// A builder beside the others, so every existing caller keeps working with no cache — which is also
    /// the correct default: a deployment that wrote no `[server.cache]` must not cache anything.
    #[must_use]
    pub fn with_cache(
        mut self,
        cache: volucer_core::cache::SiteCache,
        pools: Arc<volucer_cache::Pools>,
    ) -> Self {
        self.cache = Some((cache, pools));
        self
    }

    /// The same, with the directories a backend may serve a file from.
    ///
    /// A builder beside the others, so every existing caller keeps the feature off — which is also
    /// the correct default: a table that allowed a root by omission would be the disclosure primitive
    /// `volucer_core::sendfile` exists to prevent.
    #[must_use]
    pub fn with_sendfile(mut self, sendfile: Option<volucer_core::SendfilePolicy>) -> Self {
        self.sendfile = sendfile;
        self
    }

    /// The same, with the error pages the configuration gave.
    #[must_use]
    pub fn with_error_pages(
        mut self,
        pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    ) -> Self {
        self.error_pages = pages;
        self
    }

    /// The same, applying `[server.sendfile]` through this listener's reload path.
    ///
    /// The error-page setter above goes through `apply`; this one does too, so a root added to the
    /// file reaches the generation a request is served under. `None` keeps the feature off.
    #[must_use]
    pub fn with_resolved_sendfile(
        mut self,
        sendfile: Option<volucer_core::SendfilePolicy>,
    ) -> Self {
        self.sendfile = sendfile;
        self
    }

    /// `[server.sendfile]`, applied through this listener's reload path.
    ///
    /// **`Ok(None)` when the table is absent**, which turns the feature off. `Err` carries the reason
    /// with the offending root named, so `serve` can refuse to start rather than run with a root that
    /// silently does not resolve.
    pub fn with_sendfile_from(
        mut self,
        config: &volucer_core::config::ServerConfig,
        config_dir: &std::path::Path,
    ) -> std::result::Result<Self, String> {
        self.sendfile = volucer_core::SendfilePolicy::new(config.sendfile.as_ref(), config_dir)?;
        Ok(self)
    }

    /// The same, with the gRPC grants the configuration gave.
    ///
    /// A builder beside the others, so every existing caller keeps working with no grants — which
    /// is also the correct default: a backend that named no service is granted none.
    #[must_use]
    pub fn with_grpc_grants(mut self, grants: Arc<volucer_watch::GrpcGrantsMap>) -> Self {
        self.grpc_grants = grants;
        self
    }

    /// The same, with request identity and an access log.
    #[must_use]
    pub fn with_observability(mut self, observe: Arc<volucer_observe::Observability>) -> Self {
        self.observe = observe;
        self
    }

    /// The same, with a trust list for the peers whose forwarded headers are believed.
    ///
    /// A builder beside [`ReloadHandles::with_observability`] rather than an argument on `new`, for
    /// the reason that one is: every existing caller and every test constructs these handles without
    /// a policy, and those must keep compiling and keep resolving to the peer address.
    #[must_use]
    pub fn with_client_ip(mut self, client_ip: Arc<volucer_core::ClientIpPolicy>) -> Self {
        self.client_ip = client_ip;
        self
    }

    /// The same, around a rate-limit cell `serve` already built.
    ///
    /// The two-front-end case: the cell is created once and handed to both, so replacing it moves
    /// both. There is deliberately no builder that takes a bare policy: a caller that built its own
    /// cell would give the FastCGI listener a *second* one, and two cells are two allowances for one
    /// client.
    #[must_use]
    pub fn with_rate_limit(mut self, rate_limit: Arc<RateLimitCell>) -> Self {
        self.rate_limit = rate_limit;
        self
    }

    /// The same, around an access cell `serve` already built.
    ///
    /// Builder-shaped for the reason [`ReloadHandles::with_rate_limit`] is, and it takes the `Arc`
    /// both front-ends are given rather than building one: two cells would be two lists, and a
    /// client refused over HTTP would be admitted over FastCGI.
    #[must_use]
    pub fn with_access(mut self, access: Arc<AccessCell>) -> Self {
        self.access = access;
        self
    }

    /// The same, for a listener that speaks TLS.
    #[must_use]
    pub fn with_tls(mut self, resolver: Arc<crate::tls::SniResolver>) -> Self {
        self.tls = Some(resolver);
        self
    }
}

impl std::fmt::Debug for ReloadHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReloadHandles")
            .field("tls", &self.tls.is_some())
            .field("grpc_grants", &self.grpc_grants.len())
            .finish_non_exhaustive()
    }
}

/// A handle that replaces a running listener's reloadable state.
///
/// Cloned into whatever watches for a reload — a signal handler, a filesystem watcher, or a
/// test — so the listener itself does not have to know where the trigger comes from. That
/// separation is deliberate: the mechanism for *noticing* a change is a platform question
/// (there is no `SIGHUP` on Windows), while the mechanism for *applying* one is not.
///
/// Applying is whole-or-nothing by construction. There is no setter for a single field,
/// because a reload that changed half of what the file says would be worse than one that
/// refused the file: the operator would have no way to tell which half took effect.
#[derive(Clone)]
pub struct ReloadHandle {
    state: Arc<Swappable<Reloaded>>,
    /// The process-wide registry: the shared table and every other front-end.
    ///
    /// Held so [`ReloadHandle::apply`] moves *all* the front-ends rather than only this one, which
    /// is the difference between one server and one protocol.
    registry: Arc<Registry>,
    /// TLS, when this listener speaks it, so a certificate can be replaced too.
    ///
    /// Independent of the registry, so a reload that changes sites and certificates applies both
    /// and a reload that changes neither installs nothing.
    tls: Option<Arc<crate::tls::SniResolver>>,
    /// The rate-limit cell both front-ends consult, so a reload can replace the policy too.
    ///
    /// Independent of the registry for the reason `tls` is: the FastCGI front-end is not a registry
    /// client, and the limit is not derived from the site table. Both holders share one [`Arc`], so
    /// replacing through this moves the HTTP and the FastCGI listener together — which is the whole
    /// reason there is one policy rather than one per front-end.
    /// Held so a reload can swap it. See [`RateLimitCell`].
    rate_limit: Arc<RateLimitCell>,
    /// The sendfile allow-list this listener is serving with, so `apply` can preserve it.
    ///
    /// Held on the handle rather than re-read from the registry because a call that only changes the
    /// site table must leave a working allow-list alone: `None` there would turn the feature off as a
    /// side effect of reloading routes, which is the kind of coupling a reload is not allowed to have.
    sendfile: Option<volucer_core::SendfilePolicy>,
}

impl ReloadHandle {
    /// The state being served right now.
    ///
    /// For diagnostics and for tests: what a request made at this instant would see.
    pub fn current(&self) -> Arc<Reloaded> {
        self.state.load()
    }

    /// The site table being served right now, shared across front-ends.
    pub fn shared(&self) -> SharedState {
        self.registry.shared().clone()
    }

    /// The process-wide registry, so a caller can see how many reloads have been applied.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The certificate resolver, when this listener speaks TLS.
    ///
    /// The handle a certificate reload goes through — see
    /// [`SniResolver::refresh`](crate::tls::SniResolver::refresh) for a pair on disk and
    /// [`SniResolver::replace`](crate::tls::SniResolver::replace) for one already in memory.
    /// `None` on a plaintext listener.
    pub fn tls(&self) -> Option<&Arc<crate::tls::SniResolver>> {
        self.tls.as_ref()
    }

    /// Replace the shared site table and the gRPC grants, rebuilding every front-end's derived maps.
    ///
    /// Both are replaced through the [`Registry`], so **every** front-end moves at once. This
    /// listener's own state is the one the registry rebuilt for it, rather than a second rebuild
    /// here — two rebuilds of one table is how the two front-ends would come to disagree.
    ///
    /// The grants travel with the table rather than as a second call, because a route names a
    /// backend and a grant says whether that backend may serve a service: a reload that installed
    /// one without the other would admit a call through a route that no longer selects it.
    ///
    /// Returns the state that was replaced, so a caller can report what changed rather than
    /// only that something did — the difference between "site `api` document_root changed"
    /// and "configuration reloaded", after which an operator has to go and diff the file.
    ///
    /// In-flight requests are unaffected: each holds a snapshot of the state it started
    /// under, which is what makes this safe to call while the listener is serving.
    #[must_use]
    pub fn apply(
        &self,
        sites: Sites,
        grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
        error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
    ) -> Arc<Reloaded> {
        self.apply_with_sendfile(sites, grpc_grants, error_pages, self.sendfile.clone())
    }

    /// [`HttpListener::apply`] with this generation's sendfile allow-list made explicit.
    ///
    /// Separate rather than a fourth argument on `apply`, because `apply` has a dozen call sites that
    /// serve no files from an allow-list — and a caller that *forgot* the argument would have turned
    /// the feature off silently. The reload path passes what the configuration resolved; `apply`
    /// passes whatever this listener last held, which is what makes a call that only changes the site
    /// table leave a working allow-list alone.
    #[must_use]
    pub fn apply_with_sendfile(
        &self,
        sites: Sites,
        grpc_grants: Arc<volucer_watch::GrpcGrantsMap>,
        error_pages: BTreeMap<String, BTreeMap<u16, std::path::PathBuf>>,
        sendfile: Option<volucer_core::SendfilePolicy>,
    ) -> Arc<Reloaded> {
        self.registry
            .apply_with_sendfile(sites, grpc_grants, error_pages, sendfile)
            .unwrap_or_else(|| {
                // Unreachable while `bind` registers this listener before handing out a handle, and
                // expressed as a fresh snapshot rather than a panic so removing that could never
                // become a crash in a signal handler.
                self.state.load()
            })
    }

    /// Replace the rate limit both front-ends consult.
    ///
    /// Delegates to [`RateLimitCell::replace`], which owns the rule about carrying buckets across;
    /// this exists so a reload does not have to reach into the listener's fields to find the cell.
    ///
    /// Returns `true` when every caller's bucket survived.
    #[must_use]
    pub fn replace_rate_limit(&self, next: Option<volucer_core::RateLimitPolicy>) -> bool {
        self.rate_limit.replace(next)
    }
}

/// The key the default site's routing is stored under.
///
/// A name that cannot collide with a site's own, because a site name comes from a TOML
/// table key and `<>` is not valid in a bare TOML key.
pub const DEFAULT_SITE_KEY: &str = "<default>";

/// A running HTTP listener.
pub struct HttpListener {
    /// The endpoint as configured, for the startup line and for the case a unix socket path
    /// describes better than any address could.
    address: String,
    listener: BoundListener,
    front_end: Arc<FrontEnd>,
    /// TLS, when `[server.tls]` is configured. `None` is a plaintext listener, and that is
    /// the whole of the cost when TLS is off: no accept wrapping, no peek, no TLS type built.
    tls: Option<Arc<tokio_rustls::TlsAcceptor>>,
    /// Also answer cleartext on the TLS port (`[server.tls].plain`).
    ///
    /// Only ever true with `tls` set. The first byte decides which of the two paths a
    /// connection takes, which is what nginx's `ssl_preread` does — a TLS record always begins
    /// `0x16`, a plaintext request begins an ASCII method letter.
    accept_plain: bool,
}

/// The socket an HTTP listener bound, over either transport.
///
/// Two shapes and one accept loop: the front-end is reached at `host:port` by a client or at
/// `unix:/run/volucer.sock` by the reverse proxy it is benchmarked against, and every step after
/// `accept` — the TLS peek, the drain registry, site resolution, the static layer — is identical. A
/// second copy of that loop per transport is how a fix lands on a TCP socket and not on a unix one.
///
/// The unix arm is absent on Windows, where there is no unix socket to bind. The `Listener` config
/// type still parses the spelling, because a shared settings file has to be *readable* everywhere;
/// what changes is that `bind` refuses it here, with the message the operator needs.
///
/// `local_addr` is deliberately an `Option` rather than a sentinel: a unix socket has no port and no
/// IP, and both are read by something that must not see a fake. `sites.addresses`,
/// `redirect_to_https` and `SERVER_PORT` all derive from the local address, and a listener that
/// reported `0` would emit `https://host:0` to every client a redirect touched.
enum BoundListener {
    Tcp(tokio::net::TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, std::path::PathBuf),
}

impl BoundListener {
    /// Accept one connection, over whichever transport this listener bound.
    async fn accept(&self) -> std::io::Result<Accepted> {
        match self {
            BoundListener::Tcp(listener) => listener
                .accept()
                .await
                .map(|(stream, _peer)| Accepted::from_tcp(stream)),
            #[cfg(unix)]
            BoundListener::Unix(listener, _) => listener
                .accept()
                .await
                .map(|(stream, _peer)| Accepted::from_unix(stream)),
        }
    }

    /// The port this listener answers on, when it has one.
    fn port(&self) -> Option<u16> {
        match self {
            BoundListener::Tcp(listener) => {
                listener.local_addr().ok().map(|address| address.port())
            }
            #[cfg(unix)]
            BoundListener::Unix(..) => None,
        }
    }

    /// The local address, for a caller that asked for port 0 or wants to log where it bound.
    ///
    /// `None` for a unix socket. This is the same shape `crates/volucer-server/src/rpc.rs` uses, and
    /// for the same reason: there is no honest `SocketAddr` to return.
    fn local_addr(&self) -> Option<SocketAddr> {
        match self {
            BoundListener::Tcp(listener) => listener.local_addr().ok(),
            #[cfg(unix)]
            BoundListener::Unix(..) => None,
        }
    }

    /// Remove the socket file, once nothing is answering on it any more.
    fn unlink(&self) {
        #[cfg(unix)]
        if let BoundListener::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What a listener's own socket says about the requests arriving on it.
///
/// Grouped rather than passed as three arguments, because the three travel together and one of them
/// changes shape: a TCP listener has a port and a reachable IP, and a unix socket has neither. A
/// request served over a socket with no port must not be told a port — `SERVER_PORT` reaching PHP as
/// an invented number is the kind of value an application builds an absolute URL from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalAddress {
    /// The port this listener is bound to, for `SERVER_PORT` and for a redirect's authority.
    ///
    /// `None` on a unix socket. It is threaded through as an `Option` all the way to
    /// [`split_host`] rather than defaulted, because the fallback for a request that sent no `Host`
    /// is `localhost`, and `localhost:` with no port is the truthful answer for a socket that has
    /// none.
    pub(crate) port: Option<u16>,
    /// The port a redirect should name, when it differs from this listener's own.
    ///
    /// `None` here means "this listener cannot redirect at all", which is the unix socket's answer:
    /// there is no `https://` endpoint on a path, so a cleartext request to a site that asks for TLS
    /// has nowhere to be sent. `Some(None)` would be a third state with no meaning, so the outer
    /// `Option` is the listener's capability and the inner one is the target port.
    pub(crate) https_port: Option<Option<u16>>,
}

/// A running HTTP listener on a dedicated runtime thread.
///
/// This is how a blocking caller — `volucer serve`, whose FastCGI listener owns
/// the main thread — runs an HTTP front-end: the runtime is created here, lives on
/// a thread that exists only for it, and is torn down by [`RunningHttp::stop`].
/// The alternative would be an async `main`, which drags the whole program into
/// the runtime instead of leaving it at this boundary.
///
/// The runtime is deliberately *not* stored: it is moved onto the listener's
/// thread and dropped there, which is what the runtime requires. The handle kept
/// here is the shutdown flag and the threads, which is all a caller needs.
pub struct RunningHttp {
    shutdown: HttpShutdown,
    /// One join handle per runtime thread. `serve` runs one per `threads` when the listener can
    /// give each its own `SO_REUSEPORT` socket (see [`RunningHttp::start_with_tls`]), and one
    /// multi-threaded runtime otherwise.
    threads: Vec<std::thread::JoinHandle<()>>,
    /// The bound TCP address, or `None` for a unix socket.
    address: Option<SocketAddr>,
    /// The endpoint as configured, which is what a unix socket has in place of an address.
    ///
    /// Kept rather than derived, because a socket path is not an address: `serve` prints this when
    /// `address` is absent, and inventing a `SocketAddr` to print instead would name a port that
    /// does not exist.
    configured: String,
    stats: Arc<HttpStats>,
    /// What a reload replaces, taken before the listener moved onto its thread.
    reload: ReloadHandle,
}

impl RunningHttp {
    /// Bind a listener and start it on a dedicated runtime thread.
    ///
    /// Returns once the listener is bound and the thread is accepting, so a port
    /// conflict is reported to the caller rather than to a thread.
    ///
    /// A listener on its own still gets a registry of its own, because that is what a reload
    /// applies through — a reload is a property of the process, not of having two listeners.
    pub fn start(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
    ) -> Result<Self> {
        let registry = Arc::new(Registry::new(SharedState::new((*sites).clone())));
        Self::start_with_tls(
            address,
            dispatcher,
            ReloadHandles::new(registry),
            limits,
            ListenerSettings::default(),
        )
    }

    /// [`RunningHttp::start`], with TLS and/or a redirect.
    ///
    /// The handles are the process's reload path, passed in rather than built here: a listener
    /// that built its own registry would be one no reload reaches.
    pub fn start_with_tls(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        // **On unix, with a thread count `tokio` would have run as a multi-threaded pool, the
        // front-end runs one single-threaded runtime per thread, each with its own `SO_REUSEPORT`
        // socket bound to the same address.**
        //
        // This is the architecture fix for the two measured costs of the multi-threaded runtime:
        // every request's client task and its pooled upstream connection task could be scheduled
        // on different worker threads, and the wake between them is a futex each way (four per
        // request at c=128); and the timers both tasks use share one driver whose handle lock
        // contended. On a current-thread runtime every task and its I/O live on the same thread,
        // so neither wake crosses a thread, and `threads` threads still write to `threads` sockets
        // in parallel — the same shape nginx's worker processes have.
        //
        // `threads` is read from the settings; `None` (the default, and `TOKIO_WORKER_THREADS`'s
        // path) keeps the single multi-threaded runtime `tokio` sizes itself, and a unix-socket
        // listener cannot share one path across sockets, so it keeps that shape too.
        #[cfg(all(
            unix,
            not(any(
                target_os = "solaris",
                target_os = "illumos",
                target_os = "cygwin",
                target_os = "nuttx"
            ))
        ))]
        if let Some(threads) = settings.threads.filter(|threads| *threads > 1) {
            if let Ok(volucer_core::config::Listener::Tcp(bound)) =
                volucer_core::config::parse_listener(address)
            {
                return Self::start_one_runtime_per_thread(
                    address, bound, dispatcher, handles, limits, settings, threads,
                );
            }
        }

        // **`worker_threads` is set only when the deployment asked.** Passing it unconditionally
        // would replace `tokio`'s own `available_parallelism()` default with a number this crate
        // chose, and the two agree only on a machine with no cgroup quota and no affinity mask —
        // which is exactly the case the key exists for, so the default has to stay `tokio`'s.
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        if let Some(threads) = settings.threads {
            builder.worker_threads(threads);
        }
        let runtime = builder.build().map_err(HttpError::Runtime)?;

        let listener = runtime.block_on(HttpListener::bind_with_resolver(
            address, dispatcher, handles, limits, settings,
        ))?;
        // The configured endpoint, and the bound address beside it: a unix socket has the former and
        // not the latter, and reporting `(unix:/run/volucer.sock)` where a `SocketAddr` is expected
        // would be a number nobody could match to their file.
        let configured = listener.configured_address().to_string();
        let bound = listener.local_addr();
        let shutdown = listener.shutdown_handle();
        let stats = listener.stats();
        // Before `run` consumes the listener, and that is the only moment it can be taken.
        let reload = listener.reload_handle();

        let thread = std::thread::spawn(move || {
            // The runtime is owned by this thread and dropped when the listener
            // stops, which is the order `tokio` requires.
            if let Err(err) = runtime.block_on(listener.run()) {
                tracing::warn!(%err, "http listener stopped with an error");
            }
        });

        Ok(RunningHttp {
            shutdown,
            threads: vec![thread],
            address: bound,
            configured,
            stats,
            reload,
        })
    }

    /// One single-threaded runtime per thread, each accepting on its own `SO_REUSEPORT` socket.
    ///
    /// The front-end — stats, connection registry, shutdown flag, reloadable state — is built
    /// **once**, by the first listener, and every other socket shares it through an `Arc`, so
    /// `max_connections`, the drain and the statistics are process-wide exactly as they were on
    /// one runtime.
    ///
    /// Every socket is bound inside the runtime that will poll it: a `tokio` listener's
    /// registration belongs to the runtime that created it.
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    fn start_one_runtime_per_thread(
        address: &str,
        bound: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
        threads: usize,
    ) -> Result<Self> {
        let build = || -> Result<tokio::runtime::Runtime> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(HttpError::Runtime)
        };

        let first_runtime = build()?;
        // The first socket is bound with `SO_REUSEPORT` too, so the later sockets can join it on
        // the same address. With port 0 the kernel picks the port here and the others join that
        // one.
        let first = first_runtime.block_on(HttpListener::bind_with_resolver_reuse(
            address, dispatcher, handles, limits, settings, true,
        ))?;
        let configured = first.configured_address().to_string();
        let bound = first.local_addr().unwrap_or(bound);
        let shutdown = first.shutdown_handle();
        let stats = first.stats();
        let reload = first.reload_handle();

        let mut runtimes: Vec<(tokio::runtime::Runtime, HttpListener)> =
            Vec::with_capacity(threads);
        runtimes.push((first_runtime, first));
        for _ in 1..threads {
            let runtime = build()?;
            // Shares the first listener's `FrontEnd`; only the socket is new.
            let listener = runtime.block_on(runtimes[0].1.additional_reuse_socket(bound))?;
            runtimes.push((runtime, listener));
        }

        let mut spawned = Vec::with_capacity(threads);
        for (runtime, listener) in runtimes {
            spawned.push(std::thread::spawn(move || {
                // A current-thread runtime is entered by `block_on` for its whole life; every task
                // spawned by the listener runs on this thread.
                if let Err(err) = runtime.block_on(listener.run()) {
                    tracing::warn!(%err, "http listener stopped with an error");
                }
            }));
        }

        Ok(RunningHttp {
            shutdown,
            threads: spawned,
            address: Some(bound),
            configured,
            stats,
            reload,
        })
    }

    /// The address actually bound.
    ///
    /// `None` for a unix socket, which has no address. See [`RunningHttp::configured_address`].
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.address
    }

    /// The endpoint as configured, which is what a unix socket has in place of an address.
    pub fn configured_address(&self) -> &str {
        &self.configured
    }

    /// A handle that replaces what this listener is serving, without a restart.
    ///
    /// What a signal handler holds. Cloned rather than borrowed because the caller usually
    /// wants to move it into a closure that outlives this struct's use as a listener.
    pub fn reload_handle(&self) -> ReloadHandle {
        self.reload.clone()
    }

    /// Statistics, for logging at shutdown.
    pub fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.stats)
    }

    /// Stop the listener and wait for its thread to finish.
    ///
    /// Waiting matters: the dispatcher lives inside the listener, and the worker
    /// pool reaps its processes when it is dropped. Returning before that would
    /// leave PHP processes behind.
    pub fn stop(self) {
        drop(self);
    }

    fn stop_inner(&mut self) {
        self.shutdown.shutdown();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for RunningHttp {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

impl HttpListener {
    /// Bind a listener.
    ///
    /// An async function because a `tokio` socket can only be created inside a
    /// runtime — which is the visible tip of the boundary this crate exists to
    /// draw. Binding happens before `run` so a port conflict is reported before
    /// any backend is reached.
    ///
    /// The site table is wrapped in its own [`SharedState`], so a caller with a single listener
    /// has nothing extra to build. A caller with more than one front-end must use
    /// [`HttpListener::bind_with_resolver`] with handles it shares, or a reload would move only
    /// the HTTP listener's copy.
    ///
    /// A listener on its own still gets a registry of its own, because that is what a reload
    /// applies through — a reload is a property of the process, not of having two listeners.
    pub async fn bind(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
    ) -> Result<Self> {
        Self::bind_with_tls(
            address,
            dispatcher,
            sites,
            limits,
            ListenerSettings::default(),
        )
        .await
    }

    /// [`HttpListener::bind`], with the TLS settings and the directory certificate paths
    /// resolve against.
    ///
    /// The resolver is built here rather than per connection, and a certificate that cannot
    /// load fails this call — before the port is bound — so a misconfigured deployment is
    /// reported once rather than as a listener that accepts and then fails every handshake.
    pub async fn bind_with_tls(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        sites: Arc<Sites>,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        // A listener on its own still needs a registry, because that is what a reload applies
        // through — and a reload is a property of the process, not of having several front-ends.
        let registry = Arc::new(Registry::new(SharedState::new((*sites).clone())));
        let mut handles = ReloadHandles::new(registry);
        if let Some(tls) = settings.tls {
            handles = handles.with_tls(Arc::new(
                crate::tls::SniResolver::from_config(tls.config, tls.config_dir).map_err(
                    |source| HttpError::Tls {
                        reason: source.to_string(),
                    },
                )?,
            ));
        }
        Self::bind_with_resolver(address, dispatcher, handles, limits, settings).await
    }

    /// [`HttpListener::bind_with_tls`], around a site table and resolver another listener shares.
    ///
    /// The table arrives as a [`SharedState`] because it is **shared**, not owned: a deployment
    /// runs an HTTP listener and possibly a FastCGI one, and a reload that moved only one of them
    /// would take effect on one protocol and not the other. A listener that built its own table
    /// from the config would be exactly that one.
    ///
    /// The resolver comes from the handle rather than as a separate argument, because the resolver
    /// and the registry have to travel together: they are the two things a reload replaces, and a
    /// listener that took one from the caller and built the other itself would be half-reachable.
    ///
    /// The resolver's own documentation covers the certificate side: the table this starts with is
    /// the one passed in, and **no certificate file is read**. That is what lets a deployment whose
    /// certificate does not exist yet — ACME — bind its port, and the resolver is then the handle a
    /// renewal goes through.
    ///
    /// `settings.tls` is still read: `min_version` and `alpn` are properties of the
    /// [`rustls::ServerConfig`], not of a certificate, and they are restart-only (§ the
    /// [`crate::tls`] module doc). A resolver with a `settings.tls` of `None` is refused rather
    /// than ignored, because a resolver nothing consults is a certificate table the caller
    /// believes is serving.
    pub async fn bind_with_resolver(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        Self::bind_with_resolver_reuse(address, dispatcher, handles, limits, settings, false).await
    }

    /// [`HttpListener::bind_with_resolver`], optionally binding its socket with `SO_REUSEPORT` so
    /// sibling listeners can share the address — one per single-threaded runtime.
    ///
    /// `reuse_port` is only meaningful on unix; on other platforms it is ignored, and the socket is
    /// bound exactly as `bind_with_resolver` binds it.
    pub(crate) async fn bind_with_resolver_reuse(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
        reuse_port: bool,
    ) -> Result<Self> {
        // The redirect *target* comes from the listener's own settings, so a plaintext listener in
        // a split :80/:443 deployment can name the `https` port with no TLS of its own — which is
        // exactly why this is separate from `tls` rather than derived from it.
        let requested_https_port = settings.https_port;
        let resolver = handles.tls.clone();

        // The `Alt-Svc` value, rendered once here rather than per response. `None` when this
        // process serves no HTTP/3, or when this *is* the HTTP/3 listener.
        //
        // The `ma=` lifetime comes from `[server.http3].alt_svc_max_age`; the port from the
        // caller, because only a bound socket knows which port it got.
        let alt_svc = settings.alt_svc_port.and_then(|port| {
            let http3 = settings.tls?.config.server.http3.as_ref()?;
            HeaderValue::from_str(&http3.alt_svc_value(port)).ok()
        });

        if resolver.is_some() && settings.tls.is_none() {
            return Err(HttpError::Tls {
                reason: "a certificate resolver was given to a listener with no TLS settings, so \
                         nothing would consult it"
                    .to_string(),
            });
        }

        // The acceptor is built before the port is bound, and its failure is reported as a
        // configuration error: a certificate that cannot be read must not become a listener.
        //
        // The order is the point rather than a detail. Binding first and loading afterwards fails
        // safely but *late*, and it fails after `serve` has already printed the listener lines —
        // so an operator on a `:80`/`:443` deployment reads that both ports came up and then reads
        // an error, and a service manager that restarts on failure takes and releases the port in
        // a loop, with every client arriving in the window getting nothing. Nothing is bound here
        // until the certificate table that would serve it is in place.
        //
        // The resolver is kept as well as the acceptor, and that pair is not redundant: the
        // acceptor holds a `ServerConfig` that rustls will not let us rebuild, while the
        // resolver behind it is what a reload replaces. Keeping only the acceptor would make a
        // renewed certificate wait for a restart.
        let (acceptor, resolver, accept_plain) = match (settings.tls, resolver) {
            (Some(tls), Some(resolver)) => {
                let server =
                    crate::tls::server_config(tls.config, tls.config_dir, Arc::clone(&resolver))
                        .map_err(|source| HttpError::Tls {
                            reason: source.to_string(),
                        })?;
                tracing::info!(
                    named_certificates = resolver.named_certificates(),
                    alpn = ?server.alpn_protocols.iter()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .collect::<Vec<_>>(),
                    plaintext_accepted = tls.config.server.tls.as_ref()
                        .is_some_and(|t| t.plain),
                    "TLS enabled"
                );
                (
                    Some(Arc::new(tokio_rustls::TlsAcceptor::from(server))),
                    Some(resolver),
                    tls.config.server.tls.as_ref().is_some_and(|t| t.plain),
                )
            }
            // Refused above, so this cannot be reached; kept as an explicit arm rather than an
            // `unreachable!()` so that removing that check could never become a panic in a
            // listener.
            (None, Some(_)) => {
                return Err(HttpError::Tls {
                    reason: "a certificate resolver was given to a listener with no TLS settings"
                        .to_string(),
                })
            }
            (None, None) => (None, None, false),
            // TLS settings with no resolver: the caller wanted TLS and supplied no certificate
            // table. Building one here would mean reading a file, which is the call that refuses
            // a certificate that is not there *yet*.
            (Some(_), None) => {
                return Err(HttpError::Tls {
                    reason: "TLS is configured but no certificate table was supplied; use \
                             `bind_with_tls` to load one from the configuration"
                        .to_string(),
                })
            }
        };

        let listener = bind_listener_with(address, reuse_port).await?;
        // The bound port, which matters when port 0 was requested. The port is needed here rather
        // than by the caller because only the listener knows what it got, and it is `None` for a
        // unix socket — which has no port to report and must not be given one to report.
        let port = listener.port();

        // A redirect names the `https` port when there is a separate one, and this listener's own
        // port when TLS shares it. `requested_https_port.unwrap_or(port)` covers both, because
        // `bind` sets `https_port` only for the split case — and with TLS on this port, redirecting
        // cleartext to `https://host:this-port` is a real redirect to a real endpoint, not a loop,
        // since the client comes back speaking TLS.
        //
        // `None` for the whole value on a listener with no port: a unix socket cannot be redirected
        // to an `https://` endpoint, so the capability is absent rather than false. Every reader
        // below treats that as "no redirect", which is the truthful answer.
        let local = LocalAddress {
            port,
            https_port: port.map(|port| Some(requested_https_port.unwrap_or(port))),
        };

        // Which sites redirect is the *site table's* answer, so the report is derived from the
        // same table the request path reads rather than from a listener flag. A listener only
        // knows whether it can redirect at all: it must be able to receive cleartext.
        let table = handles.shared.sites();
        let redirecting: Vec<&str> = std::iter::once(table.default_site())
            .chain(table.named().values())
            .filter(|site| site.redirect_to_https)
            .map(|site| site.name.as_str())
            .collect();
        if accept_plain && !redirecting.is_empty() {
            tracing::info!(
                https_port = ?local.https_port,
                sites = %redirecting.join(", "),
                "cleartext requests will be answered with a 301 to https for these sites"
            );
        }

        // This listener's maps, built once here from a snapshot of the shared table. `port` is the
        // bound port, which a reload cannot change — the socket is already listening on it.
        //
        // The snapshot is built from the shared handle's table, and the holder is *registered*, so
        // a reload reaches this listener as well as every other one. Registering is the step that
        // makes a reload reach a listener at all: a snapshot-holder nobody registered is a
        // front-end the process's own reload path cannot see, which is how a reload comes to take
        // effect on one protocol and not another.
        // The grants a listener starts with, in order of what the caller actually said: the handles'
        // own value when it was set, and otherwise the dispatcher's — which is the configuration the
        // deployment was built from. The fallback matters because a listener built round a dispatcher
        // (every test, and the shorthand binders) must not silently serve nothing, which is
        // indistinguishable from a backend whose `grpc_services` is empty.
        let grpc_grants = if handles.grpc_grants.is_empty() {
            dispatcher.grpc_grants()
        } else {
            Arc::clone(&handles.grpc_grants)
        };
        let mut state = Reloaded::from_sites_with_sendfile(
            handles.shared.sites(),
            local.port,
            grpc_grants,
            handles.error_pages.clone(),
            handles.sendfile.clone(),
        );
        // **The cache, when this deployment configured one.** Both halves move together, so a listener either has a
        // policy and the stores it names or has neither — the same reason `with_cache` takes a pair.
        if let Some((cache, pools)) = &handles.cache {
            state = state.with_cache(
                cache.clone(),
                Arc::clone(pools),
                handles.registry.generation(),
            );
        }
        let state = Arc::new(Swappable::new(state));
        handles
            .registry
            .register(RegisteredFrontEnd::new(Arc::clone(&state), local.port));

        // The drain budget is a *socket* decision, like the ports above: it belongs to the
        // listener an operator stopped rather than to any site it serves, so it travels on the
        // settings rather than on the site table a reload replaces.
        let shutdown_timeout = settings.shutdown_timeout;

        Ok(HttpListener {
            address: address.to_string(),
            listener,
            front_end: Arc::new(FrontEnd::new(
                dispatcher,
                Arc::clone(&handles.registry),
                state,
                resolver,
                limits,
                local,
                Arc::clone(&handles.observe),
                Arc::clone(&handles.client_ip),
                Arc::clone(&handles.rate_limit),
                Arc::clone(&handles.access),
                alt_svc,
                shutdown_timeout,
            )),
            tls: acceptor,
            accept_plain,
        })
    }

    /// A second listener socket for the same front-end, for another single-threaded runtime.
    ///
    /// Binds `bound` with `SO_REUSEPORT` and shares everything else — the `FrontEnd` (stats,
    /// connection registry, stop token, reloadable state), the TLS acceptor — so the two accept
    /// loops are one server. The new listener is deliberately **not** registered with the reload
    /// registry: the front-end is the same `Arc`, so a reload reaches both through the one
    /// registration the first listener made.
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    pub(crate) async fn additional_reuse_socket(&self, bound: SocketAddr) -> Result<Self> {
        let listener = bind_reuse_socket(&self.address, bound).await?;
        Ok(HttpListener {
            address: self.address.clone(),
            listener,
            front_end: Arc::clone(&self.front_end),
            tls: self.tls.clone(),
            accept_plain: self.accept_plain,
        })
    }

    /// A handle that replaces this listener's reloadable state.
    ///
    /// The listener's own state is the handle's `Arc`, so a replacement made through it is
    /// immediately visible to the accept loop and to every request after the one in flight.
    pub fn reload_handle(&self) -> ReloadHandle {
        ReloadHandle {
            state: Arc::clone(&self.front_end.state),
            registry: Arc::clone(&self.front_end.registry),
            tls: self.front_end.tls.clone(),
            rate_limit: Arc::clone(&self.front_end.rate_limit),
            sendfile: self.front_end.state.load().sendfile().cloned(),
        }
    }

    /// The certificate resolver this listener is deciding handshakes with.
    ///
    /// `None` on a listener with no TLS, which is the visible half of "TLS costs nothing when
    /// it is off": there is no resolver to refresh. A caller that wants to install a
    /// certificate has to go through this, so a plaintext deployment cannot be handed one by
    /// mistake.
    pub fn resolver(&self) -> Option<Arc<crate::tls::SniResolver>> {
        self.front_end.tls.clone()
    }

    /// The address actually bound, which matters when port 0 was requested.
    ///
    /// `None` for a unix socket, which has no address to report. The caller that prints a startup
    /// line names the configured path in that case — see [`HttpListener::configured_address`].
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.listener.local_addr()
    }

    /// The endpoint as configured, which is what a unix socket has in place of an address.
    pub fn configured_address(&self) -> &str {
        &self.address
    }

    /// A handle that stops the listener from another thread.
    pub fn shutdown_handle(&self) -> HttpShutdown {
        HttpShutdown {
            flag: Arc::clone(&self.front_end.shutdown),
        }
    }

    /// Statistics, for logging.
    pub fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.front_end.stats)
    }

    /// Accept and serve connections until the shutdown handle is used.
    ///
    /// A connection is a task rather than a thread, which is the whole reason
    /// this front-end is async: thousands of mostly-idle connections share a
    /// handful of threads, where the FastCGI listener's thread-per-connection
    /// model costs a kernel stack each. The number of connections that can be
    /// *doing work* is still the number of backend slots — async does not change
    /// that, and does not pretend to.
    pub async fn run(self) -> Result<()> {
        let HttpListener {
            listener,
            front_end,
            tls,
            accept_plain,
            ..
        } = self;

        while !front_end.shutdown.load(Ordering::Relaxed) {
            match tokio::time::timeout(ACCEPT_POLL, listener.accept()).await {
                Ok(Ok(stream)) => {
                    let active = front_end.stats.connections.fetch_add(1, Ordering::Relaxed) + 1;
                    // `0` means no ceiling, which is what `--max-connections 0` and
                    // `[server] max_connections = 0` both document. Without this test the
                    // comparison below refuses *every* connection, so "no ceiling" would be the
                    // one setting that admits nobody.
                    let over = front_end.limits.max_connections != 0
                        && active > front_end.limits.max_connections;
                    if over {
                        // **This must undo the increment above.** It used to only `continue`, so
                        // every rejected connection leaked a slot and the listener could never
                        // recover: once `active` passed the limit by the number of connections ever
                        // refused, every subsequent accept was refused too, including the ones the
                        // refusals had freed room for. A single burst retired the listener for the
                        // life of the process — measured at `active=1276805` against a limit of 512,
                        // serving zero requests, on a deployment that had been healthy a minute
                        // earlier. The decrement lives here rather than being deferred to the task
                        // below because this connection never becomes a task.
                        front_end.stats.connections.fetch_sub(1, Ordering::Relaxed);
                        front_end.stats.rejected.fetch_add(1, Ordering::Relaxed);
                        // **A refusal storm is a few lines, not one line per connection.**
                        // The exact count is `rejected`, which is a counter and an exported
                        // metric; this only decides how often that count is *narrated*. First
                        // refusal, then powers of two, so ~20 lines cover a million refusals,
                        // plus one line the moment the storm ends so a reader is never left
                        // believing the server is still saturated.
                        //
                        // Without this, 600 keep-alive clients against a default 512-connection
                        // ceiling wrote 1,722,771 lines / 143 MB in twelve seconds while serving
                        // the connections it had admitted — measured on this box.
                        if front_end.stats.should_report_rejection() {
                            let seen = front_end.stats.rejected.load(Ordering::Relaxed);
                            tracing::warn!(
                                active,
                                refused = seen,
                                "refusing an HTTP connection: at the limit"
                            );
                        }
                        drop(stream);
                        continue;
                    }
                    // Back under the ceiling: close the storm's accounting with one line, so
                    // the log says when the pressure ended rather than stopping mid-count.
                    front_end
                        .stats
                        .close_rejection_storm(active, front_end.limits.max_connections);

                    // **The local address, read from the accepted socket.** This is the address the
                    // client actually reached, which is what a site's `addresses` binding compares
                    // against. The configured address is not a substitute: a listener on
                    // `0.0.0.0:8080` reports the wildcard, and the whole point of the binding is to
                    // tell `135.181.172.123` from `192.168.9.123` on that same socket. Reading it
                    // here rather than in `prepare` keeps it off the request path — it is one
                    // `getsockname` per *connection*, and keep-alive means many requests each.
                    //
                    // `None` on a unix socket, which has no local IP: a site bound to an address
                    // cannot match it, which is correct — there is no address, so a binding by
                    // address has nothing to match.
                    let local = stream.local_addr_ip();

                    // Nagle's algorithm is disabled on the raw socket, which is the one place
                    // it can be: the stream is wrapped by TLS from here on, and a `TlsStream`
                    // has no `set_nodelay`.
                    stream.set_nodelay();
                    let front_end_run = Arc::clone(&front_end);
                    // Registered **before** the task is spawned, so a stop that arrives between
                    // these two lines still finds the connection in the registry. The reverse order
                    // would leave a connection that the drain neither waits for nor cancels — and
                    // it would be the one accepted at the instant of the signal, which is exactly
                    // the request a rolling deploy is most likely to lose.
                    let (connection_id, token) =
                        front_end.connections.register(&front_end.shutdown);
                    let tls = tls.clone();
                    tokio::spawn(async move {
                        serve_accepted(
                            stream,
                            tls,
                            accept_plain,
                            Arc::clone(&front_end_run),
                            local,
                            token,
                        )
                        .await;
                        front_end_run.connections.forget(connection_id);
                        front_end_run
                            .stats
                            .connections
                            .fetch_sub(1, Ordering::Relaxed);
                    });
                }
                Ok(Err(source)) => {
                    // A transient accept failure must not stop the listener,
                    // which is what the FastCGI listener does too.
                    tracing::warn!(%source, "http accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // The poll elapsed with no connection: loop so the shutdown flag
                // is read again.
                Err(_elapsed) => {}
            }
        }

        // **Every runtime thread drains its own tasks, and one of them reports.** A per-thread
        // runtime must stay inside `block_on` until its own connections have finished, so each
        // thread waits here; the counters and the stop token are shared, so the cancels are
        // idempotent and the wait is on the same total. Only the `info!` line is elected, so N
        // threads print one shutdown summary.
        drain_connections(&front_end).await;
        listener.unlink();
        if front_end
            .stop_reported
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let (connections, requests, rejected, failed) = front_end.stats.snapshot();
            tracing::info!(
                connections,
                requests,
                rejected,
                failed,
                "http listener stopped"
            );
        }
        Ok(())
    }
}

/// Finish the requests that are already running, then give up on the rest.
///
/// Two phases, and the order is the correctness of it:
///
/// 1. **Cancel every connection's token.** Each connection task is selecting on it and responds by
///    calling `hyper`'s `graceful_shutdown`, which stops the connection accepting *new* requests and
///    lets the one in flight write its whole response. Nothing is closed abruptly in this phase.
/// 2. **Wait, up to the deadline.** The connection count reaching zero is the signal that the last
///    response has been written. An idle keep-alive connection also finishes here, because `hyper`
///    completes an idle connection as soon as it observes the shutdown rather than waiting for the
///    deadline — so the common case is a drain that takes microseconds, not thirty seconds.
///
/// When the deadline expires, whatever is left is *reported and then abandoned*: the caller drops
/// the runtime, which cancels the remaining tasks. Abandoning silently would make a truncated
/// response indistinguishable from a fast one; the `warn` is the whole difference.
///
/// `shutdown_timeout = 0` skips the wait entirely, which is a deliberate way to say "recycle
/// instantly and accept the truncation".
async fn drain_connections(front_end: &FrontEnd) {
    // **Both kinds of holder, in one pass.** Connection tokens stop an in-flight request; the
    // listener-wide token stops the splices that outlived their connection task. A drain that
    // cancelled only the first would wait out the whole deadline on every open WebSocket and then
    // report them as abandoned requests, which they are not.
    front_end.stop.cancel();
    drain_until(&front_end.connections, front_end.shutdown_timeout).await;
}

/// The drain, over the two things it actually reads.
///
/// Split from [`drain_connections`] so it can be driven by a test without a socket, a runtime thread
/// or an accept loop — the timing that made the first version of this test pass against a listener
/// with the drain commented out. What is under test is the *rule* (cancel, then wait, then report),
/// not the plumbing that reaches it.
async fn drain_until(connections: &ConnectionRegistry, deadline: Duration) {
    connections.cancel_all();
    if deadline.is_zero() {
        let open = connections.open_count();
        if open > 0 {
            tracing::warn!(
                open,
                "shutdown_timeout is zero, so {open} in-flight request(s) were abandoned"
            );
        }
        return;
    }

    // Polled rather than notified: the count is a `Mutex<Vec<…>>` the connection task shrinks on
    // its way out, and a notification would need a second piece of state to avoid the lost-wakeup
    // window between "check the count" and "start waiting". Ten milliseconds is far below the
    // resolution of the deadline and costs one lock when the registry is already empty.
    const POLL: Duration = Duration::from_millis(10);
    let started = tokio::time::Instant::now();
    loop {
        let open = connections.open_count();
        if open == 0 {
            tracing::debug!(
                waited_ms = started.elapsed().as_millis() as u64,
                "in-flight requests drained"
            );
            return;
        }
        if started.elapsed() >= deadline {
            tracing::warn!(
                open,
                deadline_ms = deadline.as_millis() as u64,
                "shutdown deadline reached, abandoning {open} in-flight request(s)"
            );
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The first byte of a TLS record header: `ContentType: handshake`.
///
/// A plaintext HTTP request cannot begin with this byte — it begins with an ASCII method letter
/// (`G` = `0x47`, `P` = `0x50`, …) — so one byte separates the two protocols unambiguously.
/// This is the same test nginx's `ssl_preread` applies.
const TLS_HANDSHAKE_BYTE: u8 = 0x16;

/// Decide the protocol for one accepted connection, then serve it.
///
/// With no TLS configured this is `serve_connection` on the raw stream — no peek, no branch,
/// no TLS value constructed, which is the whole of the claim that TLS costs nothing when it is
/// off.
///
/// With TLS configured and `plain` off, every connection is a TLS handshake: a client that
/// sends cleartext gets a handshake failure, which is what a TLS-only port should do.
///
/// With `plain` on, the first byte decides. That is a **detection, not a downgrade**: a
/// connection goes down one path or the other, and a client that offers TLS and fails the
/// handshake still fails. There is no retry as cleartext.
async fn serve_accepted(
    stream: Accepted,
    tls: Option<Arc<tokio_rustls::TlsAcceptor>>,
    accept_plain: bool,
    front_end: Arc<FrontEnd>,
    local: Option<std::net::IpAddr>,
    stop: tokio_util::sync::CancellationToken,
) {
    let peer = stream.peer();
    let Some(acceptor) = tls else {
        if let Err(err) = serve_connection(stream, front_end, peer, local, true, stop).await {
            tracing::debug!(peer = ?peer, %err, "http connection ended");
        }
        return;
    };

    if accept_plain && !stream.starts_with_tls_handshake().await {
        front_end
            .stats
            .plaintext_on_tls_port
            .fetch_add(1, Ordering::Relaxed);
        if let Err(err) = serve_connection(stream, front_end, peer, local, true, stop).await {
            tracing::debug!(peer = ?peer, %err, "http connection ended");
        }
        return;
    }

    match acceptor.accept(stream).await {
        Ok(tls_stream) => {
            front_end.stats.handshakes.fetch_add(1, Ordering::Relaxed);
            // `false`: this connection is already encrypted, so a redirect would loop it.
            if let Err(err) =
                serve_connection(tls_stream, front_end, peer, local, false, stop).await
            {
                tracing::debug!(peer = ?peer, %err, "https connection ended");
            }
        }
        // A failed handshake is not an error worth propagating: it is a client that could not
        // negotiate, and it is counted so a port that nothing can connect to is visible rather
        // than silent.
        Err(err) => {
            front_end
                .stats
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(peer = ?peer, %err, "tls handshake failed");
        }
    }
}

/// A connection the accept loop produced, over either transport.
///
/// `peer` is an `Option` because a unix socket has no peer address: the kernel reports none, and a
/// client on the same host is not reachable at an address in the sense `REMOTE_ADDR` means. `None`
/// is threaded all the way to the CGI environment rather than filled with a stand-in, because
/// `0.0.0.0` would tell an application that a request came from a host that cannot exist — the same
/// reason [`LocalAddress::port`] is absent rather than zero.
enum Accepted {
    Tcp(tokio::net::TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl Accepted {
    /// From whichever socket the listener accepted.
    fn from_tcp(stream: tokio::net::TcpStream) -> Self {
        Accepted::Tcp(stream)
    }

    #[cfg(unix)]
    fn from_unix(stream: tokio::net::UnixStream) -> Self {
        Accepted::Unix(stream)
    }

    /// The peer's address, when the transport has one.
    fn peer(&self) -> Option<SocketAddr> {
        match self {
            Accepted::Tcp(stream) => stream.peer_addr().ok(),
            // A unix socket peer is unnamed, and there is no address to report. This is not a
            // failure of `peer_addr` — there is nothing to fail to read.
            #[cfg(unix)]
            Accepted::Unix(_) => None,
        }
    }

    /// The local IP this connection arrived on, for a site's `addresses` binding.
    ///
    /// `None` for a unix socket, which has no IP. A site bound to an address then matches nothing,
    /// which is the truthful answer: the connection did not arrive on an address.
    fn local_addr_ip(&self) -> Option<std::net::IpAddr> {
        match self {
            Accepted::Tcp(stream) => stream.local_addr().ok().map(|address| address.ip()),
            #[cfg(unix)]
            Accepted::Unix(_) => None,
        }
    }

    /// `TCP_NODELAY` where there is a TCP stack to set it on.
    ///
    /// A unix socket has none, and the option is `ENOPROTOOPT` there. Called before TLS wraps the
    /// stream, which is the only point it can be: a `TlsStream` has no `set_nodelay`.
    fn set_nodelay(&self) {
        // `match` rather than `if let`: on Windows the `Unix` arm is compiled out, so an `if let`
        // would be an irrefutable pattern there and a warning on every build.
        match self {
            Accepted::Tcp(stream) => {
                let _ = stream.set_nodelay(true);
            }
            #[cfg(unix)]
            Accepted::Unix(_) => {}
        }
    }

    /// Whether the first byte is a TLS handshake record, without consuming it.
    async fn starts_with_tls_handshake(&self) -> bool {
        let mut first = [0u8; 1];
        match self {
            Accepted::Tcp(stream) => {
                matches!(stream.peek(&mut first).await, Ok(1) if first[0] == TLS_HANDSHAKE_BYTE)
            }
            // Refused by `Config::validate` and by `bind_listener` before a socket exists, so this is
            // unreachable — written as `false` rather than `unreachable!()` so that loosening either
            // check could never become a panic inside a connection task.
            #[cfg(unix)]
            Accepted::Unix(_) => false,
        }
    }
}

impl tokio::io::AsyncRead for Accepted {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Accepted {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Accepted::Tcp(stream) => stream.is_write_vectored(),
            #[cfg(unix)]
            Accepted::Unix(stream) => stream.is_write_vectored(),
        }
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Accepted::Tcp(stream) => std::pin::Pin::new(stream).poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            Accepted::Unix(stream) => std::pin::Pin::new(stream).poll_write_vectored(cx, bufs),
        }
    }
}

/// Bind the endpoint a listener was configured with.
///
/// A unix path is a *file*: a path left behind by a crash makes the next bind fail with `EADDRINUSE`
/// and the restarted server could never come up, so it is unlinked first. That is safe because this
/// process is meant to be the only listener on that path — a live server holds the socket, and the
/// bind fails rather than two processes sharing one address.
///
/// TLS and HTTP/3 refuse `unix:` before this is reached, in `Config::validate`: neither has a
/// meaningful unix-socket story here, and refusing in the configuration is what keeps `volucer check`
/// honest.
/// Bind the listener, with `SO_REUSEPORT` when asked and when the platform has it.
async fn bind_listener_with(address: &str, reuse_port: bool) -> Result<BoundListener> {
    let parsed =
        volucer_core::config::parse_listener(address).map_err(|reason| HttpError::Bind {
            address: address.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, reason),
        })?;
    match parsed {
        volucer_core::config::Listener::Tcp(socket) if reuse_port => {
            bind_tcp_reuse(address, socket).await
        }
        volucer_core::config::Listener::Tcp(socket) => tokio::net::TcpListener::bind(socket)
            .await
            .map(BoundListener::Tcp)
            .map_err(|source| HttpError::Bind {
                address: address.to_string(),
                source,
            }),
        volucer_core::config::Listener::Unix(path) => bind_unix_listener(address, &path).await,
    }
}

/// Bind one TCP socket with `SO_REUSEPORT` set before `bind`, so several listeners in one process
/// can accept on the same address.
///
/// `set_reuseport` is only available on unix platforms that have the option; elsewhere this is
/// the plain bind (and the caller's multi-runtime path is compiled out).
async fn bind_tcp_reuse(address: &str, socket: SocketAddr) -> Result<BoundListener> {
    let bind_err = |source: std::io::Error| HttpError::Bind {
        address: address.to_string(),
        source,
    };
    let tcp = if socket.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else {
        tokio::net::TcpSocket::new_v6()
    }
    .map_err(bind_err)?;
    tcp.set_reuseaddr(true).map_err(bind_err)?;
    #[cfg(all(
        unix,
        not(any(
            target_os = "solaris",
            target_os = "illumos",
            target_os = "cygwin",
            target_os = "nuttx"
        ))
    ))]
    tcp.set_reuseport(true).map_err(bind_err)?;
    tcp.bind(socket).map_err(bind_err)?;
    tcp.listen(1024).map(BoundListener::Tcp).map_err(bind_err)
}

/// [`bind_tcp_reuse`] for an address already resolved to a socket — used by the additional
/// listeners that join the first one on the same port.
#[cfg(all(
    unix,
    not(any(
        target_os = "solaris",
        target_os = "illumos",
        target_os = "cygwin",
        target_os = "nuttx"
    ))
))]
async fn bind_reuse_socket(address: &str, socket: SocketAddr) -> Result<BoundListener> {
    bind_tcp_reuse(address, socket).await
}
#[cfg(unix)]
async fn bind_unix_listener(address: &str, path: &std::path::Path) -> Result<BoundListener> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(HttpError::Bind {
                address: address.to_string(),
                source,
            })
        }
    }
    // The kernel truncates a longer `sun_path` rather than failing, which would bind a path nobody
    // asked for — so the bound path and the written one would differ and the difference would be
    // invisible.
    let length = path.as_os_str().len();
    if length > volucer_core::config::UNIX_SOCKET_PATH_MAX {
        return Err(HttpError::Bind {
            address: address.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "this path is {length} bytes and the platform allows at most {}",
                    volucer_core::config::UNIX_SOCKET_PATH_MAX
                ),
            ),
        });
    }
    tokio::net::UnixListener::bind(path)
        .map(|listener| BoundListener::Unix(listener, path.to_path_buf()))
        .map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })
}

/// Refuse a unix socket on a platform that has none, naming the alternative.
#[cfg(not(unix))]
async fn bind_unix_listener(address: &str, path: &std::path::Path) -> Result<BoundListener> {
    let _ = path;
    Err(HttpError::Bind {
        address: address.to_string(),
        source: std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unix sockets are not available on this platform; use a loopback address such as \
             127.0.0.1:8080",
        ),
    })
}

/// Serve every request on one connection until it closes.
///
/// Generic over the stream so that one code path serves both protocols. The TLS handshake is
/// the caller's business: by the time a stream arrives here it is already decrypted (or was
/// never encrypted), and everything below — the request loop, dispatch, site resolution, the
/// static layer — is identical. `hyper`'s auto-detection still picks HTTP/2 from the ALPN
/// result, which it reads off the `TlsStream` through the `TokioIo` wrapper.
async fn serve_connection<S>(
    stream: S,
    front_end: Arc<FrontEnd>,
    peer: Option<SocketAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    stop: tokio_util::sync::CancellationToken,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // The peer address as the client's, which is the answer whenever no trust list is configured —
    // and the answer for a peer that is not on the list, whatever the list says. Only the IP is kept
    // and not the port: the policy is about the *host*, and the client's port is not sent to the
    // backend at all, so a `REMOTE_PORT` that was really the proxy's is a reader this deliberately
    // does not create.
    //
    // `None` on a unix socket: there is no peer address, so there is no address to trust and no
    // header to read — the policy resolves to itself, and "itself" does not exist. That is the
    // honest answer, and it is why the value travels as an `Option` all the way to the CGI
    // environment instead of being defaulted to a loopback address an application would believe.
    let peer_ip = peer.map(|peer| peer.ip());
    // **The switch, if this connection grants one.** Set by the service closure while answering and
    // read after the connection future resolves — which is exactly one `101` per connection, since
    // `hyper` finishes framing the connection when it writes one.
    //
    // A `Mutex` rather than an `Arc<AtomicBool>`-plus-storage because there are exactly two accesses
    // on one task and the value is not `Copy`. Contention is impossible: the closure runs on this
    // task's own poll and the read is after the future has completed.
    let switched: Arc<std::sync::Mutex<Option<Tunnel>>> = Arc::new(std::sync::Mutex::new(None));
    let switched_for_service = Arc::clone(&switched);
    // A handle of its own: `front_end` is moved into the service closure below, and the splice needs
    // the stats, the shutdown token and the registry after the connection future has finished.
    let front_end_for_splice = Arc::clone(&front_end);
    let service = service_fn(move |request: Request<Incoming>| {
        let front_end = Arc::clone(&front_end);
        // Cloned per request because the closure is `Fn`: it runs once per request on a keep-alive
        // connection, so a captured `Arc` moved out on the first call would not compile — and the
        // clone is a refcount bump.
        let switched = Arc::clone(&switched_for_service);
        // Infallible because a failure is turned into an error page, not
        // propagated: a 502 the client can read beats a dropped connection.
        async move {
            // **Resolved here, once, from the request's own headers.** Two readers depend on the
            // answer — `REMOTE_ADDR` for the backend and the access log's `peer` — and resolving them
            // separately is how the two come to disagree, which is a log that contradicts what the
            // application was told. It is inside the closure rather than outside because the headers
            // are what it reads.
            //
            // `Option`: a unix socket has no peer address, so there is nothing to trust and no
            // forwarded header this server may believe. The policy is only consulted when there is a
            // peer to consult it about — which is the same answer it would give for an untrusted
            // peer, arrived at without pretending an address exists.
            let resolved = peer_ip.map(|peer_ip| {
                front_end
                    .client_ip
                    .resolve(peer_ip, &HttpHeaders(request.headers()))
            });
            // The one place this transport's body is named. `hyper`'s server accepts any body
            // type, so `Incoming` reaching `handle` would have been fine too — it is wrapped so
            // that the request path below has exactly one body type to be written against.
            //
            // **The upgrade half is taken out before the body is replaced.** `OnUpgrade` is a
            // request extension and `.map()` discards the extensions along with the type, so a
            // switch whose half was left in place would arrive at `prepare` with nothing to
            // complete. `hyper` inserts it only for a request that set `Connection: upgrade`, so
            // this is `None` for every ordinary one and costs a map lookup.
            let upgrade = request.extensions().get::<OnUpgrade>().cloned();
            let request = request.map(Payload::Streamed);
            let mut response =
                handle(request, front_end, resolved, local, cleartext, upgrade).await;
            // **Taken out of the response here rather than in `handle`**, so the extension never
            // travels on a response the client sees and the ordering is explicit: the closure
            // answers, the connection future finishes writing the `101`, then this task splices.
            if let Some(tunnel) = response.extensions_mut().remove::<Tunnel>() {
                *switched
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tunnel);
            }
            Ok::<_, Infallible>(response)
        }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    // **The date is written by volucer, not by hyper.** `hyper` calls `T::update_date()` on every
    // poll of the connection future, and its implementation reads `SystemTime::now()` each time —
    // six or so clock reads per request on a machine where a clock read lands in the kernel.
    // `auto_date_header(false)` stops hyper *writing* the header but not that unconditional
    // `update_date()` call (2% of this front-end's CPU in perf), so the header is written by
    // `handle_over` from a value refreshed once a second.
    builder.http1().auto_date_header(false);
    builder.http2().auto_date_header(false);
    // A connection that sends a partial request and stops must not hold a slot
    // for ever. This is the timeout `hyper` offers for HTTP/1; a fully idle
    // keep-alive connection is bounded by `max_connections` instead, because
    // `hyper` has no per-connection idle timeout and inventing one would mean
    // wrapping the IO stream rather than configuring the server.
    //
    // The timer is not decoration: once any deadline is configured `hyper` panics
    // with "no timer" rather than silently not applying it, so the timer is what
    // makes the timeout real.
    builder
        .http1()
        .timer(volucer_upstream::fast_timer::timer())
        .keep_alive(true)
        .header_read_timeout(Some(KEEPALIVE_TIMEOUT));

    // **RFC 8441: an HTTP/2 client may ask for a WebSocket with `CONNECT` and `:protocol`.** One
    // builder call is the whole of the server's consent ? it makes the connection advertise
    // `SETTINGS_ENABLE_CONNECT_PROTOCOL`, which is what tells a client the extended form is on
    // offer. Without it a browser that supports RFC 8441 would not even try.
    //
    // The handshake itself is unchanged: `hyper` resolves a granted `CONNECT` into the same
    // `OnUpgrade` a `101` produces, so `websocket_upgrade` and the frame loop serve it with no branch
    // of their own. Only the *status* differs ? an h2 switch is a `200`, because RFC 8441 ?4 defines
    // it that way, and `101` has no meaning in HTTP/2.
    builder.http2().enable_connect_protocol();

    // **`serve_connection_with_upgrades`, not `serve_connection`.** A protocol switch is completed
    // by `hyper` handing the raw IO back through `OnUpgrade`, and only the upgrade-capable future
    // drives that: plain `serve_connection` sees a `101` and ends the connection without resolving
    // the half the caller is waiting on. It is the same gap this crate's docs record for `h2c`,
    // and the reason the offer is now accepted for a switch rather than ignored.
    //
    // Everything else is unchanged — keep-alive, the header timeout and the drain all apply, and
    // `graceful_shutdown` exists on both connection types.
    let mut connection =
        std::pin::pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));

    // **The drain, from the inside.** This future is owned by this task, so the graceful shutdown
    // can only be initiated here — that is why the registry hands out a token rather than cancelling
    // the connection from outside. `select!` is the whole mechanism: whichever finishes first ends
    // the connection, and the loop exits normally either way.
    //
    // `graceful_shutdown` stops the connection accepting *new* requests and lets the one already
    // in flight write its entire response. Without this the token would only be a way to notice the
    // stop, and the response would still be cut — which is the bug this exists to fix.
    let outcome = {
        let shutdown = &mut connection;
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                shutdown.as_mut().graceful_shutdown();
                // Polled to completion *after* asking: a connection whose in-flight response is
                // already finished resolves on the next poll, and one that is mid-write runs until
                // the write completes. The outer drain deadline is what bounds this, because the
                // runtime is dropped when it expires.
                shutdown.await
            }
            outcome = shutdown.as_mut() => outcome,
        }
    };

    outcome.map_err(|source| HttpError::BadGateway(format!("connection failed: {source}")))?;

    // **The splice runs here, after the connection future, and that placement is the accounting.**
    // A granted switch resolves `connection` the moment the `101` is written, so this is the
    // earliest point the two halves can be joined — and because `serve_connection` is the future
    // the accept loop owns, awaiting the tunnel *here* is what keeps the connection's slot
    // (`stats.connections`, the registry entry, one unit of `max_connections`) for its whole life.
    //
    // A tunnel is one connection, not one per frame, which is the property a deployment's capacity
    // plan depends on: 512 by default bounds sockets rather than messages.
    let switched = switched
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(tunnel) = switched {
        let front_end = &front_end_for_splice;
        front_end
            .stats
            .websocket_upgrades
            .fetch_add(1, Ordering::Relaxed);
        splice(
            tunnel,
            front_end.shutdown_token(),
            Arc::clone(&front_end.stats),
        )
        .await;
    }

    Ok(())
}

/// Serve one request that arrived over a transport whose body is already in memory.
///
/// The HTTP/3 entry point, and the reason it exists rather than `http3.rs` calling [`handle`]:
/// [`handle`] is `hyper`-shaped — it takes the peer address the accept loop already had — while a
/// QUIC connection's remote address belongs to the connection, not to the request stream. So the
/// address is passed in here and the client-IP policy is applied at exactly the same point it is
/// applied for TCP: **once, from the request's own headers**, so `REMOTE_ADDR` and the access
/// log's `peer` cannot disagree.
///
/// `cleartext` is `false` and is not a parameter: QUIC has no cleartext mode, so a
/// `[server.redirect_to_https]` site must not redirect an HTTP/3 request — that would send the
/// client from a secure transport to the same name over TCP, which is a downgrade dressed as a
/// policy. The site table still sees `SiteProtocol::Https`, which is what its `protocols` list
/// should be matched against.
///
/// **HTTP/3 needs no `OnUpgrade`.** RFC 8441 over HTTP/3 is a `CONNECT` whose *request stream* is the
/// tunnel, and `h3` hands this function that stream for every request ? so a granted switch leaves
/// `handle` as an [`After::WebSocket3`] rather than a `Tunnel`, and the caller pumps the frames itself.
/// That is a different shape from the TCP path only because the transport is: `hyper` models an h2
/// switch as a future that resolves, and `h3` models it as a stream that already exists.
#[cfg(feature = "http3")]
pub(crate) async fn handle_http3(
    request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    peer: SocketAddr,
    local: Option<std::net::IpAddr>,
) -> Response<ResponseBody> {
    let resolved = front_end
        .client_ip
        .resolve(peer.ip(), &HttpHeaders(request.headers()));
    handle_over(request, front_end, Some(resolved), local, false, None, true).await
}

/// Serve one request, mapping any failure to an error page.
///
/// `resolved_peer` is the client's address as `[server.proxy]` resolved it, or `None` when the
/// transport has no peer address at all — a unix socket. It is an `Option` rather than a sentinel
/// because three readers use it and each has a different honest answer for its absence: the access
/// log writes no peer, the rate limiter keys on nothing rather than on a shared bucket, and
/// `REMOTE_ADDR` is omitted rather than handed an address that cannot exist.
async fn handle(
    request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    // The client's half of a protocol switch, when this connection offered one. `None` for every
    // ordinary request, so the parameter is ignored by the whole path below except at the one
    // place a `101` is recognised.
    upgrade: Option<OnUpgrade>,
) -> Response<ResponseBody> {
    // **HTTP/3 switches without an `OnUpgrade`**, so the transport has to be told to `prepare`: an
    // extended `CONNECT` arriving there would otherwise be recognised as a switch and refused for
    // having no client half. `false` is the answer for every TCP request, which is what
    // `handle_http3` is the only caller to override.
    handle_over(
        request,
        front_end,
        resolved_peer,
        local,
        cleartext,
        upgrade,
        false,
    )
    .await
}

/// [`handle`], with the transport named.
#[allow(clippy::too_many_arguments)]
async fn handle_over(
    request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    upgrade: Option<OnUpgrade>,
    on_http3: bool,
) -> Response<ResponseBody> {
    // Identity first, before anything can fail. A request that is rejected, redirected or 404s
    // still needs an id — those are precisely the requests an operator correlates against a
    // client's report — so this is taken before `prepare`, not inside it.
    //
    // Gated, because minting an identity is 40 random bytes and two `Instant::now()` calls, and the
    // ordinary deployment consumes none of it: an access log is opt-in, spans are opt-in, and an id
    // header is opt-in. `begin` itself stays unconditional in its contract — its tests pin that it
    // always resolves a caller's id and trace — so the decision to skip it lives here, where the
    // consumers are known.
    let identity = front_end.observe.needs_request_identity();
    let context = identity.then(|| {
        front_end.observe.begin(
            || header_str(request.headers(), volucer_observe::REQUEST_ID_HEADER),
            || header_str(request.headers(), volucer_observe::TRACEPARENT_HEADER),
        )
    });
    // The request parts are needed for the record afterwards, so they are taken now rather than
    // inside `prepare`: consuming the request there would leave nothing to log.
    //
    // All six are behind `is_active`, because they are read by nothing else. `prepare` takes only
    // the `context`, and the `context` reaches the CGI environment through
    // `outbound_traceparent`, never through these. They used to be six unconditional `String`
    // allocations per request — 2% of the front-end's CPU at 17 bytes, and in `perf` as `_rjem_malloc`,
    // `memset` and `memmove`, for a record that a deployment without an access log never writes.
    let active = front_end.observe.is_active();
    let method = active.then(|| request.method().as_str().to_owned());
    let target = active.then(|| {
        request
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string())
    });
    let protocol = active.then(|| format!("{:?}", request.version()));
    // Taken from the headers *or* the URI, because an HTTP/2 or HTTP/3 request carries the name
    // in `:authority` and has no `Host` at all — see [`request_host`].
    let host = active.then(|| request_host(request.headers(), request.uri()).map(str::to_owned));
    let user_agent = active.then(|| header_str(request.headers(), "user-agent").map(str::to_owned));
    let referer = active.then(|| header_str(request.headers(), "referer").map(str::to_owned));

    let mut hsts: Option<volucer_core::config::HstsPolicy> = None;
    let cache_report = cache_path::Report::new();
    // **The method, before `prepare` consumes the request.** A `HEAD` must be answered with the header section and
    // no body on every transport, and only HTTP/1.1 enforces that for us: `hyper`'s h1 role drops the frames itself
    // (`proto/h1/role.rs`), and its h2 role does not — it forwards every data frame the body produces. So a `HEAD`
    // answered by a producer that supplies a body (a static file's `GET` path, an origin's reply, a cache entry)
    // wrote that body over HTTP/2 and HTTP/3, where the client either discards it or reports a protocol error.
    // Taken here rather than in `prepare` because this is the one point every response passes through.
    let head_request = request.method() == hyper::Method::HEAD;
    // Which site answered, and the generation it was resolved from. Both are filled in by `prepare`
    // once the table is resolved, so the page for an error this request produced is that site's —
    // from that *same* snapshot, rather than from whatever `FrontEnd::state()` holds when the error
    // is rendered. A reload landing in between would otherwise pair one generation's site name with
    // another generation's page, or lose the page entirely if the site was removed. `None` for a
    // failure before resolution, which belongs to no site and takes the default's pages.
    let mut resolved_error_pages: Option<(Arc<Reloaded>, String)> = None;
    let mut response = match prepare(
        request,
        &front_end,
        resolved_peer,
        local,
        cleartext,
        &mut hsts,
        &cache_report,
        &mut resolved_error_pages,
        // The request's identity, taken in `handle` before anything could fail. `None` when
        // observability consumes none, so the path costs no clock read, no random and no header
        // scan; every reader below is already behind a guard that implies `Some`.
        context.as_ref(),
        // **Cloned, because the tunnel test below needs the original.** `OnUpgrade` is a cheap
        // handle over a shared oneshot rather than the connection itself, so this is a refcount
        // bump: the first holder to await it consumes the resolution and any later poll sees the
        // same result. That is what lets `handle` both hand it to `prepare` and keep it for the
        // splice it decides to start.
        upgrade.clone(),
        on_http3,
    )
    .await
    {
        Ok(response) => {
            front_end.stats.requests.fetch_add(1, Ordering::Relaxed);
            response
        }
        Err(err) => {
            front_end.stats.failed.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(status = err.status(), %err, "http request failed");
            // **The page comes from the snapshot the site was resolved from**, held by `prepare`
            // rather than re-loaded here. Re-reading `FrontEnd::state()` would let a reload land
            // between "which site" and "which page" and pair one generation's site with another's
            // table — or drop the page if the site was removed. A failure before resolution has no
            // site and therefore no snapshot, and takes the deployment's own pages from whichever
            // generation is current, which is the only claim such a failure can make.
            let page = match &resolved_error_pages {
                Some((state, site)) => state
                    .error_page(site, err.status())
                    .map(std::path::PathBuf::from),
                None => front_end
                    .state()
                    .error_page(volucer_watch::DEFAULT_SITE_KEY, err.status())
                    .map(std::path::PathBuf::from),
            };
            error_response(&err, page.as_deref())
        }
    };

    // **A granted protocol switch leaves the ordinary response path entirely.** `hyper` has already
    // written the `101` and finished framing this connection; the body is a raw socket, and every
    // rule below — `Strict-Transport-Security`, `Alt-Svc`, the span, the access log — describes a
    // response that is *complete* when it is returned.
    //
    // The `Tunnel` is therefore left in the extensions for [`serve_connection`] to take out and
    // await. **Not spawned from here**: `serve_connection` is the future the accept loop owns, so a
    // splice awaited there keeps the connection's slot — `stats.connections`, the registry entry,
    // one unit of `max_connections` — for the tunnel's whole life. Spawning would release all three
    // the instant the head was written, and the ceiling would stop bounding the sockets it exists
    // to bound.
    if response.extensions().get::<Tunnel>().is_some() {
        return response;
    }

    // **The id is echoed on every answer, including error pages.** A client that sends an id and
    // cannot find it on the response has no way to quote it, and an error is the case where they
    // most need to. Written after the handler so it cannot be overwritten by a backend that
    // happened to send its own.
    //
    // Gated on the same condition `begin` used to skip minting: a deployment with no id header gets
    // an all-zero placeholder id from `begin`, and rendering 32 hex characters per request to echo
    // a header nobody configured is the kind of cost that only shows up in a benchmark.
    if let (Some(name), Some(context)) = (front_end.observe.id_header(), context.as_ref()) {
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            let rendered = context.id.as_str();
            if let Ok(value) = HeaderValue::from_str(rendered.as_ref()) {
                response.headers_mut().insert(name, value);
            }
        }
    }
    // **`Strict-Transport-Security`, on every answer over TLS.** Here rather than in `prepare`
    // because this is the one point every response passes through — including the ones
    // `error_response` built from an `Err`, which matters: a policy belongs to the *name*, so a 404
    // or a 500 has as much business telling the browser about it as a 200 does. `nginx` spells this
    // `add_header … always`, and it is the behaviour an operator migrating from it expects.
    //
    // `hsts` is `None` for a cleartext connection, which is not a missing case but the rule: RFC
    // 6797 §7.2 forbids the header over a non-secure transport. It is also `None` for a site with no
    // policy, and for the redirect answer, which returns before `prepare` resolves anything — also
    // correct, since a redirect is cleartext by definition.
    if let Some(policy) = &hsts {
        if let Ok(value) = HeaderValue::from_str(&policy.header_value()) {
            response
                .headers_mut()
                .insert(STRICT_TRANSPORT_SECURITY, value);
        }
    }

    // **`Alt-Svc`, so a browser learns the HTTP/3 endpoint exists.** Written here for the same
    // reason `Strict-Transport-Security` is: this is the one point every response passes through,
    // including the error pages `error_response` built from an `Err`.
    //
    // Two conditions, and both are requirements rather than preferences. **Only over a secure
    // transport**: a browser ignores `Alt-Svc` from a cleartext response, so writing it there is a
    // header that costs bytes and teaches nobody. **Only when `[server.http3]` is configured** —
    // `alt_svc` is `None` otherwise, and a deployment that does not serve HTTP/3 must not tell
    // clients to look for it, because a failed QUIC attempt is a visible delay for every visitor.
    if let Some(value) = &front_end.alt_svc {
        if !cleartext {
            response
                .headers_mut()
                .entry(ALT_SVC)
                .or_insert_with(|| value.clone());
        }
    }

    // **A `HEAD` answer carries no body, whatever the producer supplied.** RFC 9110 §9.3.2: the response must be
    // the `GET` response's header section, and the payload is omitted entirely. HTTP/1.1 enforces this in the
    // protocol layer — `hyper`'s h1 role counts the bytes and drops them — but HTTP/2 and HTTP/3 do not, so before
    // this the body went out as data frames on both. A client either discards it (wasting the bytes the request
    // existed to avoid) or, for h3, reports a protocol error.
    //
    // **`Content-Length` is left as it is**, and that is the whole point of the header section being identical: it
    // describes the bytes a `GET` would have returned. The static layer's own `head_response` does the same, and
    // this is the backstop for every other producer.
    //
    // Placed before the span and the access log so the byte count those record is the one actually sent.
    if head_request {
        response = discard_body(response);
    }

    // **The cache's word, when this deployment asked for one.** Written here for the same reason
    // `Strict-Transport-Security` and the id echo are: this is the one point every response passes through, so the
    // word reaches a redirect, a static file, a worker's answer, a relayed body, a gRPC reply and an error page alike.
    // A response the cache already spoke for keeps that word; every other one is settled from what the request
    // recorded, and a request that recorded nothing is `UNCACHED` — the honest answer rather than an absent header.
    cache_report.finish(&mut response);

    // The server span, when a `[telemetry]` table asked for one. **After the id echo and before the
    // access log**, so the exported span's status is the one the client sees — the same value the
    // log records — rather than the status a backend returned before the front-end rewrote it.
    //
    // Gated on the span recorder rather than on `is_active()`: `record_server_span` is a no-op
    // without one, but `target` and `method` are only built when a record is being written, and
    // `is_active()` is true for an access-log-only deployment that exports no spans.
    //
    // The path is logged, not the query: a query string is unbounded and often a secret, and this is
    // a *trace* attribute that a backend indexes.
    if front_end.observe.has_spans() {
        if let (Some(path), Some(context)) = (
            target.as_deref().and_then(|t| t.split('?').next()),
            context.as_ref(),
        ) {
            front_end.observe.record_server_span(
                context,
                context.started_at,
                std::time::SystemTime::now(),
                volucer_observe::ServerSpanAttributes {
                    method: method.as_deref().unwrap_or_default(),
                    path,
                    host: host.as_ref().and_then(|h| h.as_deref()),
                    status: response.status().as_u16(),
                    name: "http.request",
                    status_message: None,
                    extra: &[],
                },
            );
        }
    }

    // `is_active` and not `is_enabled`: the two sinks are separately configured, and a deployment
    // with `[telemetry]` and no `[server.access_log]` — the ordinary way to try tracing first — must
    // still export spans. The access log keeps its own guard below.
    if front_end.observe.is_active() {
        // Taken here rather than on entry: the only reader is the access log below, so a deployment
        // without one was paying a clock read per request for a duration nothing consumed. On this
        // host that read is not free — the clocksource is `xen`, so `clock_gettime` lands in the
        // kernel at ~245 ns instead of the vDSO.
        let started = Instant::now();
        // The body's exact length when the body knows it, and `0` when it does not. A `Full<Bytes>`
        // answer from a backend knows it; a streamed static file or an origin's `Incoming` does not,
        // and the count only exists after the write. Wrapping every response body in a counter to
        // get the real figure would put a task on the hot path for one log field, so this reports
        // what is known and the README says which bodies report zero.
        let bytes_sent = response.body().size_hint().exact().unwrap_or(0);
        if front_end.observe.is_enabled() {
            // Rendered inside the guard: the hex form is an allocation, and a deployment with
            // tracing but no access log must not pay for one it discards.
            let context = context.as_ref().expect("an access log implies an identity");
            let id = context.id.as_str();
            let trace_id = context.trace.trace_id_hex();
            front_end
                .observe
                .access_log()
                .record(&volucer_observe::access_log::Record {
                    id: id.as_ref(),
                    method: method.as_deref().unwrap_or_default(),
                    target: target.as_deref().unwrap_or("/"),
                    protocol: protocol.as_deref().unwrap_or_default(),
                    peer: resolved_peer,
                    host: host.as_ref().and_then(|h| h.as_deref()),
                    user_agent: user_agent.as_ref().and_then(|u| u.as_deref()),
                    referer: referer.as_ref().and_then(|r| r.as_deref()),
                    status: response.status().as_u16(),
                    total_seconds: started.elapsed().as_secs_f64(),
                    origin_seconds: None,
                    bytes_sent,
                    trace_id: Some(&trace_id),
                });
        }
    }
    // **`Date`, when the answer does not already carry one.** `hyper` would have added it — it is
    // required of an origin server by RFC 9110 §6.6.1 — but its implementation reads
    // `SystemTime::now()` on *every poll* of the connection future, which on this host is a kernel
    // clock read several times per request. `serve_connection` disables that and this writes the
    // same header from a value refreshed once a second.
    if !response.headers().contains_key(hyper::header::DATE) {
        response
            .headers_mut()
            .insert(hyper::header::DATE, crate::date::current());
    }
    response
}

/// One request header as text, if it is present and is valid UTF-8.
///
/// A header with an invalid byte is not a reason to refuse the request: it simply cannot be a
/// request id or a trace context, so `None` is the honest answer.
fn header_str<'a>(headers: &'a hyper::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Ask one rate limit whether this request may proceed.
///
/// `Ok(())` admits it, `Err` is the refusal the caller returns. Shared by the process-wide limit
/// (consulted before routing) and by the site and route limits (consulted after), which is the point:
/// a second gate that computed its identity, its gRPC mapping or its `Retry-After` differently from
/// the first would be a second policy rather than a second limit.
///
/// **A limited gRPC call is refused as a gRPC failure, not as an HTTP 429.** The protocol is known
/// here and cannot be recovered later — `error_response` sees only the error — so the branch is
/// decided while the headers are still in hand. `RESOURCE_EXHAUSTED` is the specification's retryable
/// code, which is the same instruction the HTTP side's `Retry-After` carries; a 429 is unreadable to
/// a gRPC client, which reports "unexpected HTTP status" and never retries. `Retry-After` has no gRPC
/// equivalent and is not lost: it goes to the log with the rest of the failure.
fn check_limit(
    limit: &volucer_core::RateLimitPolicy,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<()> {
    let identity = match limit.key() {
        volucer_core::KeyMode::Global => Some(volucer_core::Identity::Global),
        volucer_core::KeyMode::Ip => resolved_peer.map(volucer_core::Identity::Address),
        volucer_core::KeyMode::Header => Some(volucer_core::Identity::Header(
            limit
                .header()
                .and_then(|name| header_str(headers, name))
                .unwrap_or_default(),
        )),
    };
    // An IP-keyed limit with no peer address has no identity, so there is no bucket and no decision
    // to make. The alternative would be one bucket shared by every caller on a unix socket, which
    // reads as a working per-caller limit and is a global one.
    let Some(verdict) = identity.map(|identity| limit.check(identity, Instant::now())) else {
        return Ok(());
    };
    let volucer_core::Verdict::Limited { retry_after, .. } = verdict else {
        return Ok(());
    };

    if volucer_upstream::is_grpc(headers) {
        return Err(HttpError::Grpc {
            status: volucer_upstream::GrpcStatus::ResourceExhausted,
            reason: format!(
                "the {} rate limit refused this call; retry in {}s",
                limit.key().as_str(),
                retry_after.as_secs().max(1)
            ),
        });
    }
    Err(HttpError::RateLimited {
        key: limit.key(),
        retry_after,
    })
}

/// The name this request was addressed to: `Host`, or the URI's authority when there is no
/// `Host`.
///
/// **`Host` alone is not enough, and that was a live bug.** `hyper` gives HTTP/1.1 a `Host`
/// header, but HTTP/2 and HTTP/3 carry the name in the `:authority` pseudo-header, and `h2`
/// converts that into [`Uri::authority`] *without* synthesising a `Host`
/// (`h2/src/server.rs`, `convert_poll_message`). So every browser request over `h2` — which is
/// every browser request to a TLS listener — read `None` here and fell through to the default
/// site, serving another site's document root. Invisible until now because the only assertion on
/// the `h2` path was that a SETTINGS frame arrives.
///
/// **`Host` wins when both are present and disagree.** A proxy that rewrites the name a request
/// is for writes `Host` and leaves the authority alone, so the authority it forwarded is the
/// proxy's own address rather than the site's. RFC 9113 §8.3.1 says a server *should* treat such
/// a request as malformed; this server resolves it in favour of `Host` instead, because the
/// alternative is a 400 for a request every reverse proxy in front of this one is entitled to
/// produce, and the *site* a request reaches is the security-relevant half. The authority is
/// still used when there is no `Host`, which is the h2 and h3 case this exists for.
///
/// Returned borrowed from the request rather than as an owned `String`: this runs on every
/// request, and the callers either read it or hand it straight to `select_route`.
pub(crate) fn request_host<'a>(
    headers: &'a hyper::HeaderMap,
    uri: &'a hyper::Uri,
) -> Option<&'a str> {
    headers
        .get(hyper::header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| uri.authority().map(hyper::http::uri::Authority::as_str))
        // An empty `Host` means "no name", not a site called "". `resolve_request` treats the two
        // the same, but `split_host` would otherwise hand the backend an empty `SERVER_NAME`.
        .filter(|host| !host.trim().is_empty())
}

/// Set one CGI parameter on a request that is about to be dispatched, replacing any entry of the
/// same name.
///
/// **Replacing rather than appending is the whole point.** `build_params` has already turned the
/// client's `traceparent` header into `HTTP_TRACEPARENT`, and a second entry of the same name would
/// leave the backend's parent decided by whichever the application reads first — an ambiguity that
/// would show up as a trace that is sometimes joined correctly and sometimes not.
///
/// Written as bytes rather than through a `String` round trip because the value is a rendered
/// header, not text a caller assembled, and the parameter block is bytes on the wire.
fn set_cgi_param(request: &mut volucer_fcgi::Request, name: &str, value: &str) {
    let key = name.as_bytes();
    let value = value.as_bytes();
    match request
        .params
        .iter_mut()
        .find(|(existing, _)| existing.as_slice() == key)
    {
        Some(pair) => pair.1 = value.to_vec(),
        None => request.params.push((key.to_vec(), value.to_vec())),
    }
}

/// The HTTP side of [`volucer_core::HeaderLookup`].
///
/// A newtype rather than an `impl` on `HeaderMap`, because `HeaderMap` is `hyper`'s type and the
/// trait is ours: the orphan rule would refuse it, and wrapping keeps the resolution rule in
/// `volucer-core` with one set of tests covering both front-ends.
pub(crate) struct HttpHeaders<'a>(&'a hyper::HeaderMap);

impl<'a> HttpHeaders<'a> {
    /// The lookup for one request's headers.
    pub(crate) fn new(headers: &'a hyper::HeaderMap) -> Self {
        HttpHeaders(headers)
    }
}

impl volucer_core::HeaderLookup for HttpHeaders<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        // `HeaderMap`'s own lookup is case-insensitive, so the canonicalisation the policy did is
        // for deduplication and for the FastCGI side rather than for correctness here.
        header_str(self.0, name)
    }
}

/// The authority a redirect should name.
///
/// The `Host` header carries the *client's* spelling, including whatever port it reached us on —
/// and a redirect must not send the client to `https://host:80`, which is the port it just used.
/// So the port is replaced rather than kept: the target's own port when one is configured, the
/// listener's own when TLS shares this port, and none at all when it is the default 443 (a bare
/// authority is what a browser expects, and `:443` in a URL is noise).
///
/// `own_port` is `None` on a listener with no port — a unix socket. That cannot be reached here,
/// because such a listener has no redirect capability at all and `prepare` returns before building
/// a target; it is `Option` so the arithmetic above cannot be handed a number that does not exist.
fn redirect_authority(host: &str, https_port: Option<u16>, own_port: Option<u16>) -> String {
    // Everything before the port, so an IPv6 literal's brackets and colons survive.
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            name
        }
        _ => host,
    };
    let name = if name.is_empty() { "localhost" } else { name };

    let Some(port) = https_port.or(own_port) else {
        return name.to_string();
    };
    if port == 443 {
        name.to_string()
    } else {
        format!("{name}:{port}")
    }
}

/// Why a CGI dispatch produced no response.
///
/// **Two kinds, because they need different answers and only one of them is a backend's fault.** A
/// request that never became a CGI request — a path naming no script, one the configuration forbids —
/// is answered `404`/`403` whatever the protocol, because there is no call to report a gRPC status
/// about: nothing was dispatched, so nothing failed. A backend that was asked and failed is where the
/// gRPC mapping applies.
///
/// Collapsing them would mean either answering a missing script with a `grpc-status`, which claims a
/// service was consulted where none was, or answering a dead worker with a `404`, which hides a
/// failure an operator needs.
enum BackendFailure {
    /// The request never became a CGI request; nothing reached a backend.
    Request(HttpError),
    /// A backend was asked, and did not answer.
    Backend(volucer_server::ServerError),
}

impl From<HttpError> for BackendFailure {
    fn from(err: HttpError) -> Self {
        BackendFailure::Request(err)
    }
}

/// Read the body, build the CGI environment, dispatch, and translate the answer.
#[allow(clippy::too_many_arguments)]
async fn prepare(
    request: Request<Payload>,
    front_end: &Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    hsts: &mut Option<volucer_core::config::HstsPolicy>,
    // This request's cache outcome and diagnostic header, filled in as each becomes known. A shared handle
    // beside `hsts` and for the same reason: the header has to reach the response `handle_over` returns,
    // including the ones built from an `Err`, and `handle_over` is the one point every response passes through.
    report: &cache_path::Report,
    // Which site answered **and the generation it was resolved from**, filled in as soon as it is
    // known, for the same reason `hsts` is a parameter rather than a return value: `handle` renders
    // the errors this function returns as `Err`, and a 404 a *site* produced has to be the page that
    // site configured — from the same snapshot the site came from. `None` because a failure before
    // resolution — a refused body, a bad request — belongs to no site and takes the default's pages.
    resolved_error_pages: &mut Option<(Arc<Reloaded>, String)>,
    // `None` when observability consumes no identity — see `handle_over`. Every reader is guarded
    // by `needs_request_identity`, so the absent case is the one that reads nothing.
    context: Option<&volucer_observe::RequestContext>,
    // The client's half of a protocol switch, when this connection offered one.
    upgrade: Option<OnUpgrade>,
    // Whether this request arrived on HTTP/3, where a switch has no client half to hand over.
    on_http3: bool,
) -> Result<Response<ResponseBody>> {
    let (parts, body) = request.into_parts();
    // **The formatted address is deferred.** The origin path needs the `IpAddr` itself and formats
    // it itself, so building a `String` here and parsing it back was two avoidable allocations per
    // request; only the CGI and WebSocket paths read a string, and they take one from here.
    let remote_addr = std::sync::OnceLock::new();
    let remote_addr = || -> Option<&str> {
        remote_addr
            .get_or_init(|| resolved_peer.map(|address| address.to_string()))
            .as_deref()
    };

    // **The access list is the first thing consulted, above even the rate limit.** Both exist to
    // stop a request costing something, but they answer different questions and the difference
    // decides the order: a rate limit says "you have had enough *for now*" and expects the caller
    // back, while an access list says "not you, ever". Checking the limit first would let a blocked
    // caller spend a token out of a bucket it can never use, and would answer a 429 to a client an
    // operator has already decided to refuse — a retryable status for a permanent decision.
    //
    // `resolved_peer` and not the socket peer: the list is applied to the address `[server.proxy]`
    // resolved, which is the same identity the rate limit and the access log use. That makes a
    // trusted `X-Forwarded-For` an admission decision, which is why `trusted_subnets` has to name
    // the proxy — a client that can set the header itself can claim an allowed address.
    //
    // `None` (a unix socket) is decided by the policy's default rather than skipped, and
    // `validate` is what stops a `deny` default being written beside a socket listener.
    if let Some(policy) = front_end.access.load().as_ref() {
        if !policy.is_empty() || policy.default_action() == volucer_core::Action::Deny {
            if let Some(refusal) = policy.refusal(resolved_peer) {
                // A refused gRPC call is refused as a gRPC failure for the same reason a limited
                // one is: the protocol is known here and cannot be recovered by `error_response`,
                // and an HTTP 403 is unreadable to a gRPC client — it reports "unexpected HTTP
                // status" and the operator sees nothing. `PERMISSION_DENIED` is the code, and it is
                // deliberately *not* retryable, which is what distinguishes it from the rate
                // limit's `RESOURCE_EXHAUSTED` beside it.
                if volucer_upstream::is_grpc(&parts.headers) {
                    return Err(HttpError::Grpc {
                        status: volucer_upstream::GrpcStatus::PermissionDenied,
                        reason: refusal.to_string(),
                    });
                }
                return Err(HttpError::Forbidden(refusal.to_string()));
            }
        }
    }

    // **The rate limit is the first thing consulted, and before anything that costs work.**
    // Before the redirect, before the site table, before the static layer's `stat`, and above all
    // before the body is read: a limited request must cost a map lookup and a clock read, not a
    // file lookup or a buffered body. The whole purpose of the feature is to stop a caller
    // spending the server's work, so a check that ran after some of that work would be a limit on
    // the *remainder*.
    //
    // `resolved_peer` and not the socket peer: the identity is the address `[server.proxy]`
    // resolved, which is why that table was built before this one. A limit keyed on the socket peer
    // behind nginx would throttle the proxy and could not tell two clients apart.
    //
    // With no peer — a unix socket — there is no address to key on, so an IP-keyed limit has no
    // identity and the request is not counted. The alternative would be one bucket shared by every
    // caller on the socket, which reads as a working per-caller limit and is a global one.
    if let Some(limit) = front_end.rate_limit.load().as_ref() {
        check_limit(limit, &parts.headers, resolved_peer)?;
    }

    // The site is resolved before the redirect, because **the redirect is per site**: a site bound
    // to an internal address with `protocols = ["http"]` is deliberately cleartext, and bouncing it
    // to `https` would send its clients to a scheme it does not serve. `[server.redirect_to_https]`
    // is what a site that states nothing inherits, so the deployment-wide key keeps its meaning and
    // a site that wants to differ says so.
    //
    // Still before anything that costs work — one map probe plus a comparison, with nothing read
    // from the body. `cleartext` is what makes it safe when TLS shares the port: a connection that
    // arrived over TLS has already done what the redirect asks for, so redirecting it would loop
    // the client for ever. That flag is per connection, not per listener, because with
    // `plain = true` one listener carries both.
    let host = request_host(&parts.headers, &parts.uri);
    let state = front_end.state();
    // The protocol is decided by the **connection**, not by a header: `cleartext` is the listener's
    // own fact, and `X-Forwarded-Proto` is a client's claim. A site restricted to `https` must not
    // be selectable by a cleartext request that says otherwise — the same argument that makes the
    // local address the trustworthy half of the binding.
    let protocol = if cleartext {
        SiteProtocol::Http
    } else {
        SiteProtocol::Https
    };
    let resolved = state.resolve_request(host, local, protocol);
    let site = resolved.site;
    // Recorded before anything below can fail, so an error this site produced is rendered with the
    // page *this site* configured — and, crucially, from *this* snapshot: `state` is moved in beside
    // the name, so a reload between here and the renderer cannot pair one generation's site with
    // another's pages.
    *resolved_error_pages = Some((Arc::clone(&state), site.name.clone()));
    let (routing, statics, site_compression, site_error_pages) = (
        resolved.routing,
        resolved.statics,
        resolved.compression,
        resolved.error_pages,
    );

    if cleartext && site.redirect_to_https {
        // **A listener with no port cannot redirect at all**, and a unix socket is that listener.
        // There is no `https://host:port` on a path, so there is nowhere to send the client: the
        // answer is the request as it stands rather than a `Location` naming a port that does not
        // exist. `None` here is the outer capability, not a missing port.
        let Some(https_port) = front_end.https_port else {
            // Refused configuration, not a runtime choice: `validate` refuses `redirect_to_https`
            // with nothing that serves cleartext, and this listener is cleartext. Reached only if a
            // site table was built by hand with the key set, so it falls through to serving.
            return Err(HttpError::BadGateway(
                "this listener has no port, so it cannot redirect to https; remove \
                 redirect_to_https for a site served over a unix socket"
                    .to_string(),
            ));
        };
        let authority =
            redirect_authority(host.unwrap_or_default(), https_port, front_end.server_port);
        let target = format!(
            "https://{authority}{}",
            parts
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/")
        );
        // The redirect is a cleartext answer, so it carries no `Strict-Transport-Security`: RFC 6797
        // §7.2 forbids the header on a non-secure transport, and the client learns the policy on the
        // TLS response that follows instead.
        return Ok(Response::builder()
            .status(301)
            .header(hyper::header::LOCATION, target)
            .header(hyper::header::CONTENT_LENGTH, "0")
            .body(body_of(Bytes::new()))
            .expect("a 301 with a location is a valid response"));
    }

    // The policy travels out of `prepare` as a **value** rather than being applied here, because
    // `handle` is where every answer is stamped — including the error pages this function returns
    // as `Err`. A policy on a 404 matters as much as one on a 200: both tell the browser what this
    // name is. `resolved` borrows the snapshot, so it cannot be returned.
    *hsts = if cleartext { None } else { site.hsts.clone() };

    // Static content is decided before the body is read: a `GET` for a file has
    // no body worth buffering, and refusing to buffer one it will never use is
    // the point of a limit.
    //
    // `serve_only` decides whether this happens at all. A site that serves only a
    // backend skips it, which is the difference between "static files first" and "no
    // static layer": the first still stats on every request to discover there is no
    // file, and for an application host there never is one.
    // The route is selected *before* the static decision.
    // It used to be selected after, so a route's `policy` could not affect the layering at all
    // and the two layers could disagree about which subtree they were serving. One selection,
    // used by both, is the same rule the `skip_stat` work established: two answers to one
    // question is the drift.
    let (route, route_index) =
        match volucer_core::config::select_route_indexed(&site.routes, host, parts.uri.path()) {
            Some((route, index)) => (Some(route), Some(index)),
            None => (None, None),
        };

    // **The second gate, and it is deliberately here rather than beside the first.** The process-wide
    // limit was consulted before the site was known, so that a refused request cost a map lookup
    // rather than the `stat` and the body it meant to spend. These limits cannot be consulted there —
    // they are named by the site and the route, which *are* the routing decision — so they are
    // applied the moment routing produces an answer and before anything else costs work.
    //
    // Additive: the deployment's limit is still in force above, and this only ever adds a bucket. See
    // `volucer_core::route_limits` for why a route can narrow the allowance but never loosen it.
    //
    // The route's limit wins over its site's when both exist, and the reason is the route table's
    // own — the more specific answer applies — rather than both applying, which would make the
    // site's limit an unavoidable floor under every route that tried to be tighter.
    if let Some(limit) = state.route_limits().effective(resolved.site, route_index) {
        check_limit(limit, &parts.headers, resolved_peer)?;
    }

    // A redirect answers the request here and reaches neither layer below. It is placed **after
    // the route is selected and before the static layer**, which is the only position that makes
    // both halves of its meaning true: it wins over a file that happens to exist at the old path
    // (which is the whole point of a migration — the file is what you are retiring), and it costs
    // no `stat` and no dispatch.
    //
    // **Before the body is read, deliberately.** A `307`/`308` preserves the method, so a redirected
    // `POST` is answered without this server ever buffering its body: the client is told where to go
    // and sends it there. Buffering first would spend the upload on an answer that never needed it.
    if let Some(redirect) = route.and_then(|route| route.redirect.as_ref()) {
        // `location_for` rather than `location`: the route's own `path_prefix` is what `{rest}`
        // subtracts, and only the route knows it. The path handed over is the request's
        // path-and-query verbatim, which is what `{path}` and `{query}` expand to.
        let target = redirect.location_for(
            parts
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or(parts.uri.path()),
            route.and_then(|route| route.path_prefix.as_deref()),
        );
        let location = HeaderValue::from_str(&target).map_err(|_| {
            // Refused by `validate` for a control character, so this is a table built by hand.
            // Answered rather than panicking: a 500 names the value, and a panic would take the
            // connection task down with the request.
            HttpError::BadGateway(format!(
                "the route's redirect target {target:?} is not a valid Location header value"
            ))
        })?;
        return Ok(Response::builder()
            .status(redirect.status)
            .header(hyper::header::LOCATION, location)
            .header(hyper::header::CONTENT_LENGTH, "0")
            // `no-store` on a temporary redirect only: a `301`/`308` is *meant* to be cached — that
            // is what permanent means — but a `302`/`303`/`307` that a cache kept would outlive the
            // condition it described.
            .header(
                hyper::header::CACHE_CONTROL,
                if matches!(redirect.status, 301 | 308) {
                    "public"
                } else {
                    "no-store"
                },
            )
            .body(body_of(Bytes::new()))
            .expect("a redirect with a location is a valid response"));
    }

    // A route's policy is the site's `serve_only` for one subtree -- the only place a
    // deployment can say "/assets is files, /api is the application" without splitting the
    // site in two. A route that states nothing gets the site's behaviour, because `policy`
    // defaults to `all`.
    let policy = route.map(|route| route.policy).unwrap_or_default();
    let serves_files = policy.serves_files() && site.serve_only.serves_files();
    let serves_backend = policy.serves_backend() && site.serve_only.serves_backend();

    // **The cache is consulted here**, and the position is the whole of its contract:
    //
    // - *after* the site is resolved, because a cache key names the site — one entry must never be served across two
    //   sites that happen to share a path;
    // - *after* the route redirect above, because a redirect is a complete answer that sets its own `Cache-Control`
    //   and must not be replaced by an entry stored under a rule the operator has since changed;
    // - *before* the static layer's `stat` and before a backend is chosen, because a hit must reach neither. That is
    //   the entire benefit: a page answered in memory costs no `open`, no pipe and no interpreter.
    //
    // The decision is computed from the request alone — method, path, host, headers — so it does not depend on which
    // producer answers. That is what lets one rule set govern a worker, a FastCGI pool and an `upstream` origin
    // identically, and why the static layer is the only producer with a condition of its own (`allow_static`).
    //
    // **Awaited, because request collapse waits here.** A miss joins an in-flight fill of the same key for at most
    // the pool's `lock_wait`, and that wait is the only place in this path where a request can be held on the cache's
    // behalf — bounded, and failing open to the origin, which is what makes it an optimisation rather than a
    // dependency.
    // **The pool and the header's policy are taken here, before the lookup.** Both are properties of the site, so a
    // request answered by a route redirect or by a file the policy refuses is counted and stamped like any other —
    // and neither of those reaches the lookup at all, which is exactly why this cannot be decided there.
    report.attach(state.pools().for_site(&site.name).cloned());
    if let Some(site_cache) = state.site_cache(&site.name) {
        if site_cache.diagnostic {
            report.enable();
        }
        // **The same switch that lets the origin's tags be read also stops them reaching a client**, and it is asked
        // here — before the lookup — because the responses that most need the strip are the ones a fill never sees.
        // A request carrying `Cookie` or `Authorization` is bypassed before any fill exists, so a strip in the fill
        // covered the stored copy and left the header on every logged-in user's response.
        if site_cache.enable_tags {
            report.hide_tags();
        }
    }
    let decision = cache_path::lookup(
        state.site_cache(&site.name),
        state.pools(),
        &site.name,
        if cleartext { "http" } else { "https" },
        host,
        state.generation(),
        &parts.method,
        parts.uri.path(),
        parts.uri.query().unwrap_or(""),
        &parts.headers,
        report,
    )
    .await;
    if let Some(response) = decision.served {
        return Ok(response);
    }
    let cache_fill = decision.fill;

    if serves_files {
        let static_request = static_files::Request {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            host,
        };
        // A route that states `root` serves *this subtree* from that directory while its scripts still
        // resolve against the site's, which is why the root travels beside the site's layer rather than
        // replacing it. The route's own prefix is passed too: a root is a mount point, so the prefix is
        // stripped before the path is joined — nginx's `alias`, which is what the key exists to be.
        // `None` is the ordinary case: the site's own `document_root`, where the prefix is part of the path.
        let route_root =
            route.and_then(|route| route.root.as_deref().zip(route.path_prefix.as_deref()));
        if let Some(answer) =
            static_files::respond_with_root(static_request, statics, route_root).await
        {
            // **A configured page replaces the static layer's bare 404 and 403 too**, and this is
            // the code that matters most in practice: a missing file is the common way a deployment
            // reaches a 404 at all, and `static_files::respond` answers it with a status and no
            // body — deliberately, because that layer exists so PHP never sees a request for a file
            // that is not there. Substituting here rather than inside that layer keeps its contract
            // (every error it returns is a complete answer) and puts the decision where the
            // generation being served is in hand.
            return match answer {
                Ok(response) => {
                    // **A static answer is offered to the cache only when the policy opted in.** With
                    // `allow_static = false` — the default — the file layer keeps its existing behaviour entirely: the
                    // same `stat`, the same ETag, the same precompressed variant, and no entry that could outlive the
                    // deploy that replaced the file.
                    let response = with_error_page(response, site_error_pages);
                    match cache_fill.filter(|fill| fill.allows_static()) {
                        Some(fill) => {
                            let status = status_u16(&response);
                            Ok(fill.store(response, status, &parts.headers).await)
                        }
                        None => Ok(response),
                    }
                }
                Err(err) => Err(err),
            };
        }
    }

    // A site that serves only files has no backend to fall through to, and the honest
    // answer for a path naming no file is then 404 — not a dispatch, and not a 500 from
    // a backend the deployment never configured.
    if !serves_backend {
        return Err(HttpError::NotFound(parts.uri.path().to_string()));
    }

    // **A configured WebSocket endpoint claims the upgrade here**, and the position is the whole
    // rule. It is after the site is resolved (a path belongs to a site, and the same `/ws` on two
    // sites may be two endpoints or one endpoint and one ordinary route), after the static layer has
    // had its chance (so `/ws` beside a file of that name still serves the file), and before the
    // backend is chosen and ? above all ? before `read_body`: a handshake has no body, and reading
    // one would read the client's first frames as though they were a request body.
    //
    // A path that does not match is untouched by this: `websockets` is `None` for every site that
    // configured no endpoint, so the cost on an ordinary deployment is one `Option` test.
    // **RFC 8441's extended `CONNECT` reaches the same endpoint by a different name.** An HTTP/2
    // client asks for a WebSocket with `CONNECT` and `:protocol: websocket`, and `hyper` surfaces
    // that as a [`hyper::ext::Protocol`] in the request's extensions ? the same extension the
    // *client* side writes from `client-legacy`. So the two spellings are recognised here, once,
    // and everything after this point is one path: the same handshake, the same registry, the same
    // frame loop.
    //
    // The path is still the endpoint's, because `CONNECT` carries one when it is extended (RFC 8441
    // ?4 requires `:path` and `:scheme`), which is what lets a deployment put two endpoints on two
    // paths of one site. A bare `CONNECT` ? a tunnel request with no `:protocol` ? is *not* this:
    // it is not a WebSocket, and this server does not proxy arbitrary TCP.
    let extended_connect = is_websocket_connect(&parts);
    if let Some(websocket) = site
        .websockets
        .as_ref()
        .filter(|websocket| websocket.path == parts.uri.path())
    {
        return websocket_upgrade(
            front_end,
            websocket,
            &site.name,
            parts,
            remote_addr(),
            SwitchTransport {
                upgrade,
                extended_connect,
                on_http3,
            },
        )
        .await;
    }

    let backend = route
        .and_then(|route| route.backend.clone())
        .unwrap_or_else(|| front_end.dispatcher.default_backend().to_string());

    // **The one place a route may change the path a backend receives.** Validated at startup to be
    // impossible for a backend that resolves scripts, so this cannot produce a `SCRIPT_FILENAME` for
    // a file the client did not name — it only ever applies on the two paths that read the path as a
    // URL. Computed once, here, because both of them start from this decision.
    let strip_prefix: Option<String> = route.filter(|route| route.strip_prefix).and_then(|route| {
        let target = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");
        volucer_core::config::strip_route_prefix(target, route.path_prefix.as_deref())
    });

    // A gRPC call leaves this function twice as often as a plain request does, so the one answer is
    // decided here rather than at each of them.
    let is_grpc = volucer_upstream::is_grpc(&parts.headers);
    // The request's `PathAndQuery` is cloned for the URI, so an unchanged client path never goes
    // through a string parse; a rewritten target (`strip_prefix`) still does, because it was
    // edited here and a malformed rewrite is a backend failure rather than a client's fault.
    let original_path = parts.uri.path_and_query().cloned();

    // The header this server wants the backend to treat as its parent, or `None` when
    // `[server].trace_context` says not to write one. Computed here — before either request path
    // starts — and from the same `context` the span and the log use, so the exported span id and
    // the id a backend was told are necessarily the same string.
    let outbound_traceparent =
        context.and_then(|context| front_end.observe.outbound_traceparent(context));

    // The one branch between the two request paths, and it is here rather than inside the
    // dispatcher on purpose: every other backend is a blocking process on a pipe, so making the
    // dispatcher's *type* async to accommodate the one that is not would drag `spawn_blocking`
    // into the type system of all four.
    //
    // It is *before* `read_body`, which is the whole difference between the paths: the CGI body
    // has to be a `Vec` because the environment carries its length, and an origin's must not be
    // touched at all.
    if front_end.dispatcher.is_upstream(&backend) {
        // **The origin's answer is offered to the cache**, and only after the response exists: policy is decided
        // from the request, but storability depends on the status and the headers. An unknown-length answer was
        // never a candidate — `CacheFill::store` checks the size hint and returns a relayed body untouched.
        //
        // Cloned only when there is a fill to store into — the common deployment has no cache
        // configured, and an unconditional clone was a map allocation and a refcount per header on
        // every request for a value that was then dropped unused.
        let cache_headers = cache_fill.is_some().then(|| parts.headers.clone());
        let response = upstream(
            front_end,
            &backend,
            parts,
            body,
            resolved_peer,
            cleartext,
            is_grpc,
            original_path,
            outbound_traceparent,
            strip_prefix,
            site_compression,
            upgrade,
        )
        .await;
        return match (response, cache_fill) {
            (Ok(response), Some(fill)) => {
                let status = status_u16(&response);
                let headers = cache_headers.as_ref().expect("a fill implies a clone");
                Ok(fill.store(response, status, headers).await)
            }
            // **The origin could not be reached at all.** RFC 5861 §4's other half: `stale-if-error` covers a
            // connection failure as well as a `5xx`, and this is where that arrives — before any response exists,
            // so there is nothing for `store` to have been given. The entry the lookup carried is the answer, and
            // if it has aged out of its window the origin's failure stands.
            (Err(failure), Some(fill)) => match fill.stale_on_failure() {
                Some(stale) => Ok(stale),
                None => Err(failure),
            },
            (response, _) => response,
        };
    }

    // **A backend that cannot answer asynchronously keeps the blocking path, and it is decided
    // here rather than inside the dispatcher.** `answers_asynchronously` is the gate, and today the
    // only kind that can fail it is a `spawn_cgi` slot whose address is a Windows named pipe — a
    // transport no runtime can register.
    //
    // The other three kinds that used to fail it have each been moved across, and the reason was
    // always the same one: a blocking exchange parks a thread, and on this front-end that thread is
    // a runtime thread.
    //
    // `external` was the first. It used to be blocking on the grounds that `volucer-fcgi` had no
    // `async fn`. It does now (`volucer_fcgi::AsyncClient`), and the reason it was worth writing is
    // measured: a FastCGI backend answered through `spawn_blocking` held one thread per in-flight
    // request — 185 threads against nginx's 5 at concurrency 100 — and cost 78.9 us of front-end CPU
    // per request against 46.3 for the awaited worker path, for 44.4k rps against 95.7k.
    //
    // `spawn_cgi` was the last, and it needed a change to the slot lifecycle rather than to a socket:
    // its permit was taken with a `Condvar`, which parks whichever thread asks, so twelve concurrent
    // requests would have parked all twelve runtime threads and left nothing running to release one.
    // `CgiPool` now waits on that same count with `tokio::sync::Notify` when the request is awaited,
    // and drives the connections it already owned from a runtime of its own.
    let awaits_its_backend = front_end.dispatcher.answers_asynchronously(&backend);

    // **A gRPC call this backend was not granted is refused here**, and every part of that sentence
    // is load-bearing.
    //
    // *Before the body is read*: a gRPC call is delivered to an application, and this server is not
    // one. Reading a request body for a call that will not be dispatched is work an attacker asked
    // for, on a path whose whole purpose is refusing.
    //
    // *Before any backend is reached*: `services` is what a worker may call, `grpc_services` is what
    // it may be asked to do, and both are per-backend because a worker facing the public and one
    // serving an internal tool are different trust boundaries. Checking after dispatch would mean
    // the boundary was advisory.
    //
    // *From this request's own snapshot*: the grants are part of the configuration generation, so a
    // reload that widens one is visible to the next request and a call in flight keeps the grant it
    // started under. Asking the dispatcher or the pool would answer with whatever the process
    // started with — the restart-only behaviour this replaced.
    //
    // *`UNIMPLEMENTED`, not a 404 or a 501*: gRPC's own code for "this server does not implement that
    // service", and the code a client already handles for every other non-reflective server. It is
    // also not transient, so a client does not retry a call that will never be served.
    //
    // The reason names the grant that would have been needed and the one that was missing, because
    // the operator reading the log is the person who has to fix the file — and `parse_grpc_path` is
    // asked directly rather than through the grant check so that "not a method path" and "the wrong
    // service" are told apart in the sentence rather than both reading as a refusal.
    if is_grpc
        && state
            .granted_grpc_call(&backend, parts.uri.path())
            .is_none()
    {
        let path = parts.uri.path();
        let reason = match volucer_core::config::parse_grpc_path(path) {
            None => format!(
                "{path:?} is not a gRPC method path; a call addresses its service as \
                 `/pkg.Service/Method`"
            ),
            Some(_) if !front_end.dispatcher.accepts_grpc(&backend) => format!(
                "backend {backend:?} is not a kind that can serve gRPC; only a worker backend \
                 (including an attach) is handed method bytes"
            ),
            Some(call) => format!(
                "backend {backend:?} does not list the service {:?} in its grpc_services, so this \
                 call was not delivered to it",
                call.service
            ),
        };
        return Err(grpc_refusal(
            volucer_upstream::GrpcStatus::Unimplemented,
            reason,
        ));
    }

    // **A worker that can take a body of unknown length is handed it as it arrives**, and this is
    // the whole of request-body streaming.
    //
    // Streaming is not a property of the body but of *both* ends: the bytes can be forwarded
    // incrementally only if the party receiving them does not need the length first. A CGI process
    // does — its environment carries `CONTENT_LENGTH` and it will not read `STDIN` without it — so
    // `streams_request_bodies` answers `false` for every CGI backend, and those keep the buffered
    // path below byte for byte. An `upstream` took its own branch above and never reaches here.
    //
    // The memory is the point: without this a 1 GB upload is 1 GB of server heap before the
    // application sees a byte.
    //
    // **The capability is not the question.** `streams_request_bodies` answers "can this backend be
    // handed a body of unknown length", which is a property of the pool, not of this request. Every
    // request starts as `Payload::Streamed` (see `Payload`'s own note: the HTTP transport has no
    // other body type), so asking it alone opened a pump — and therefore took the blocking path
    // below — for a `GET /` with no body at all.
    //
    // Measured on a hello-world `attach` arm at c=100: the blocking pool grew from 20 threads idle
    // to 132 under load, at 8.4 futex and 4.25 `sched_switch` per request, and stopped gaining
    // throughput at ~62k where the same front-end serving `upstream` reached ~99k. A body that has
    // already ended cannot be streamed, so it is read here — `drain` returns an empty `Vec` without
    // awaiting a frame — and the request takes the hop-less path.
    let limit = front_end.limits.max_body_bytes;
    let streaming = front_end.dispatcher.streams_request_bodies(&backend);
    let (body, pump) = match body {
        Payload::Streamed(inner) if pumps_this_body(&inner, streaming) => {
            (None, Some(BodyPump::start(inner, limit)))
        }
        body => (Some(read_body(body, limit).await?), None),
    };

    // A route that proves its pattern names a script may skip the router's own `stat`:
    let skips_stat = route.is_some_and(|route| {
        // A route with no backend cannot reach one, so `interprets_path` has nothing to
        // answer about: `true` here means "does not interpret", which would skip the stat that
        // is the only thing resolving a files-only subtree.
        let interprets = route
            .backend
            .as_deref()
            .is_some_and(|name| front_end.dispatcher.interprets_path(name));
        volucer_core::config::skip_stat(route, interprets, &site.script_extensions)
    });

    // Everything from here on blocks: routing stats the filesystem to resolve
    // SCRIPT_FILENAME, and the backend reads and writes pipes. Both must happen
    // off the runtime's threads.
    let front_end = Arc::clone(front_end);
    // The sendfile branch needs the front end *after* the blocking task has taken its own clone, so
    // the one it uses is a second handle rather than the one moved into the closure.
    let sendfile_front_end = Arc::clone(&front_end);
    // Taken before `parts` moves into the blocking task: the compression decision needs the
    // request's own `Accept-Encoding`, and a header map is a cheap clone beside the body copy
    // that already happens on this path.
    let request_headers = parts.headers.clone();
    // The three facts the sendfile branch needs, taken here because `parts` moves into the blocking
    // task below and a static-file answer depends on the method, the raw path and the `Host` — the
    // same three the static layer's own `Request` carries.
    let static_method = parts.method.clone();
    let static_path = parts.uri.path().to_string();
    let static_host: Option<String> = request_host(&parts.headers, &parts.uri).map(str::to_string);
    let routing = routing.clone();
    let routes = site.routes.clone();
    // **How large a response this deployment is willing to buffer**, read once here rather than
    // inside the blocking task: it is a property of the configuration generation the request is
    // being served under, and a streamed response has to be started under the same one.
    let stream_threshold = front_end.limits.max_stream_bytes;
    let streaming_dispatch = pump.is_some();
    // **The request is prepared on a blocking thread and answered without parking one.**
    //
    // Both halves are load-bearing, and each is the fix for a different measured cost:
    //
    // - *Preparation* stats the filesystem to resolve `SCRIPT_FILENAME`, which must not happen on a
    //   runtime thread, so it is handed to the blocking pool exactly as before.
    // - *The exchange* must not park a thread at all. A worker reads a request and writes a response
    //   on its own exchange thread; there is nothing for this process to do meanwhile, and parking a
    //   thread for it cost 31 µs of every request and one thread per in-flight connection. Measured:
    //   a `c=100` run carried 150 threads for 12 workers and stopped gaining throughput at the thread
    //   count. So the exchange is awaited instead.
    //
    // A request whose body is still arriving (`pump`) keeps the old path below: its body crosses to
    // the exchange thread a frame at a time by construction, so what it costs is the client's upload
    // rather than the server's throughput. So does a backend that cannot be awaited at all — see
    // `awaits_its_backend`, which is the gate the blocking path was always implicitly assuming.
    if !streaming_dispatch && awaits_its_backend {
        // **A request whose path cannot name a script is prepared and dispatched without leaving
        // the runtime thread.**
        //
        // `routes_without_a_stat` answers the one question the hop exists for — "will routing this
        // path touch the filesystem?" — from the path and the site's extensions alone. For a
        // front-controller deployment, which is every PHP application that is not a directory of
        // scripts, the answer for an application path is *no*: `/`, `/items`, `/api/orders` are
        // `PATH_INFO` for one front controller, and the router never stats any of them. So the
        // request is built and routed here and only the exchange is awaited, which removes the
        // `spawn_blocking` round trip — two thread wakeups — from every such request.
        //
        // The hop is kept for every path that really does have to be resolved on disk: a
        // script-shaped path, a `..` traversal, a dotfile, and any deployment with no front
        // controller. That is the conservative direction — paying a hand-off when unsure costs
        // what it costs today, where moving a `stat` onto a runtime thread would be a correctness
        // problem rather than a performance one.
        let path_cannot_name_a_script =
            routes_without_a_stat(parts.uri.path(), &routing, &site.script_extensions);

        let prepared = if path_cannot_name_a_script {
            // Nothing in `prepare_request` blocks on this path: the router is given a path it
            // cannot resolve, so it goes straight to the front controller (see
            // `cgi::dispatch_fallback`, which reads no file), and the rest is encoding.
            prepare_request(
                &parts,
                body,
                &routing,
                &routes,
                front_end.server_port,
                remote_addr(),
                outbound_traceparent.as_deref(),
                &front_end,
                skips_stat,
                strip_prefix.as_deref(),
            )
        } else {
            // Taken before `front_end` is cloned into the closure: `Arc::clone` needs a reference,
            // and the closure shadows the name for the duration of the preparation.
            let prepare_front_end = Arc::clone(&front_end);
            let prepare_routing = routing.clone();
            let prepare_routes = routes.clone();
            let prepare_parts = parts.clone();
            // **Moved, not cloned.** The `else` arm is the only one that runs here, and `body` is not
            // read afterwards in it — the original stayed alive for nothing, costing a full
            // upload-sized allocation and copy on every POST that reaches the blocking preparation
            // path.
            let prepare_body = body;
            let prepare_remote = remote_addr().map(str::to_owned);
            let prepare_traceparent = outbound_traceparent.clone();
            let prepare_strip = strip_prefix.clone();
            tokio::task::spawn_blocking(move || {
                prepare_request(
                    &prepare_parts,
                    prepare_body,
                    &prepare_routing,
                    &prepare_routes,
                    prepare_front_end.server_port,
                    prepare_remote.as_deref(),
                    prepare_traceparent.as_deref(),
                    &prepare_front_end,
                    skips_stat,
                    prepare_strip.as_deref(),
                )
            })
            .await
            .unwrap_or_else(|err| {
                Err(BackendFailure::Request(HttpError::BadGateway(format!(
                    "the dispatch task failed: {err}"
                ))))
            })
        };

        let delivery = match prepared {
            // **Moved, not borrowed.** This is the hot path — a front-controller request that needs no
            // `stat` — and `cgi_request` is not read again after this point, so handing it over costs a
            // move. The `clone()` this replaces was measured at 40 allocations and 1,225 ns on a
            // twenty-entry request, the largest single stage of host work around the interpreter.
            Ok((selected, cgi_request)) => front_end
                .dispatcher
                .dispatch_to_relayed_async(
                    &selected,
                    cgi_request,
                    stream_threshold,
                    volucer_fcgi::Relay::for_threshold(stream_threshold),
                )
                .await
                .map_err(BackendFailure::Backend),
            Err(failure) => Err(failure),
        };

        let response = match delivery {
            Ok(volucer_server::Delivery::Buffered(response)) => response,
            Ok(volucer_server::Delivery::Relayed(relayed)) => {
                if !relayed.stderr().is_empty() {
                    tracing::debug!(
                        stderr = %String::from_utf8_lossy(&relayed.stderr()).trim_end(),
                        "backend wrote to STDERR"
                    );
                }
                // A relayed response is never stored: its length is unknown, which is the property that put it on
                // this path, and reading it to find out would turn a stream into an out-of-memory.
                return relayed_response(relayed, site_compression);
            }
            Err(BackendFailure::Request(err)) => return Err(err),
            Err(BackendFailure::Backend(err)) => return Err(map_backend_failure(err, is_grpc)),
        };

        let answered = finish_response(
            response,
            is_grpc,
            &sendfile_front_end,
            statics,
            &request_headers,
            &static_method,
            &static_path,
            static_host.as_deref(),
            site_compression,
        )
        .await?;
        return match cache_fill {
            // A gRPC reply is refused here rather than inside the cache: its encoding is negotiated inside the
            // protocol, and its status travels in trailers a stored entry has nowhere to put.
            Some(fill) if !is_grpc => {
                let status = status_u16(&answered);
                Ok(fill.store(answered, status, &request_headers).await)
            }
            _ => Ok(answered),
        };
    }

    let blocking =
        tokio::task::spawn_blocking(move || -> std::result::Result<_, BackendFailure> {
            // Formatted here, inside the blocking path, for the same reason the awaited one is
            // deferred: only the CGI environment reads a string.
            let remote_addr = resolved_peer.map(|address| address.to_string());
            let mut cgi_request = if streaming_dispatch {
                // The body is on the channel, so the frame carries only the client's own declared
                //length. `None` for a chunked upload, which then has no `CONTENT_LENGTH` — the
                //honest answer rather than a fabricated one.
                let declared_len = declared_body_len(&parts);
                if skips_stat {
                    to_cgi_routed_streaming(
                        &parts,
                        &routing,
                        front_end.server_port,
                        remote_addr.as_deref(),
                        declared_len,
                    )?
                } else {
                    to_cgi_streaming(
                        &parts,
                        &routing,
                        front_end.server_port,
                        remote_addr.as_deref(),
                        declared_len,
                    )?
                }
            } else if skips_stat {
                to_cgi_routed(
                    &parts,
                    body.unwrap_or_default(),
                    &routing,
                    front_end.server_port,
                    remote_addr.as_deref(),
                )?
            } else {
                to_cgi(
                    &parts,
                    body.unwrap_or_default(),
                    &routing,
                    front_end.server_port,
                    remote_addr.as_deref(),
                )?
            };
            // Replaces whatever `HTTP_TRACEPARENT` the client's own header produced, rather than
            // being added beside it: two `HTTP_TRACEPARENT` entries in one `PARAMS` block is a
            // request whose parent is chosen by whichever entry a backend happens to read first.
            if let Some(traceparent) = &outbound_traceparent {
                set_cgi_param(&mut cgi_request, "HTTP_TRACEPARENT", traceparent);
            }
            // The call plane's address, when this backend's application may reach it. The same rule
            // the FastCGI front-end applies, reached from the other side: one helper, so the two
            // cannot disagree about which backends have a grant.
            let selected = front_end
                .dispatcher
                .backend_for_routes(&routes, &cgi_request)
                .to_string();
            front_end
                .dispatcher
                .inject_rpc_params(&selected, &mut cgi_request);
            // The site's own table, so the routing decision above and the dispatch agree.
            //
            // Mapped rather than mapped to an HTTP status here, because *which* mapping applies depends
            // on the protocol and the protocol is not known on this side of the thread: a gRPC failure is
            // a 200 with a status in the trailers, and a `502` is unreadable to a gRPC client.
            //
            // **A large response is relayed rather than returned**, and the threshold is the
            // deployment's own. That is the only branch between the two: a caller that gets
            // `Relayed` has a header block and a body still being produced.
            match pump {
                // The request body is on the channel, so the exchange thread pulls it a frame at a
                // time. `request_streaming` returns a complete *response*, so it is wrapped as
                // `Buffered` and the relay threshold above still applies to what came back.
                Some(pump) => front_end
                    .dispatcher
                    .dispatch_to_streaming(&selected, &cgi_request, pump.into_closure())
                    .map(volucer_server::Delivery::Buffered)
                    .map_err(BackendFailure::Backend),
                None => front_end
                    .dispatcher
                    .dispatch_to_relayed(
                        &selected,
                        &cgi_request,
                        stream_threshold,
                        volucer_fcgi::Relay::for_threshold(stream_threshold),
                    )
                    .map_err(BackendFailure::Backend),
            }
        });

    let response = match blocking.await {
        Ok(Ok(response)) => response,
        // A request that never reached a backend: a 404 and a 403 mean what they always meant,
        // because there is no call whose outcome a gRPC status could describe.
        Ok(Err(BackendFailure::Request(err))) => return Err(err),
        Ok(Err(BackendFailure::Backend(err))) => return Err(map_backend_failure(err, is_grpc)),
        Err(err) => {
            return Err(HttpError::BadGateway(format!(
                "the dispatch task failed: {err}"
            )))
        }
    };

    // **A relayed response is answered from its head, then streamed from the channel.** It cannot be
    // either of the two branches below: `Relay::unknown_length` already refused to relay a response
    // that declared its own length — which is what a `X-Sendfile` answer does — and refused one that
    // was not 2xx, so nothing here can be a sendfile or a gRPC reply.
    let response = match response {
        volucer_server::Delivery::Buffered(response) => response,
        volucer_server::Delivery::Relayed(relayed) => {
            if !relayed.stderr().is_empty() {
                tracing::debug!(
                    stderr = %String::from_utf8_lossy(&relayed.stderr()).trim_end(),
                    "backend wrote to STDERR"
                );
            }
            return relayed_response(relayed, site_compression);
        }
    };

    let answered = finish_response(
        response,
        is_grpc,
        &sendfile_front_end,
        statics,
        &request_headers,
        &static_method,
        &static_path,
        static_host.as_deref(),
        site_compression,
    )
    .await?;
    match cache_fill {
        // A gRPC reply is refused here rather than inside the cache: its encoding is negotiated inside the
        // protocol, and its status travels in trailers a stored entry has nowhere to put.
        Some(fill) if !is_grpc => {
            let status = status_u16(&answered);
            Ok(fill.store(answered, status, &request_headers).await)
        }
        _ => Ok(answered),
    }
}

/// An HTTP status as the number a cache rule names.
///
/// A free function because it is used at four call sites and a `StatusCode` conversion written four times is four
/// chances to write `as_str().parse()` and pay for it.
fn status_u16(response: &Response<ResponseBody>) -> u16 {
    response.status().as_u16()
}

/// The tail both dispatch paths share: diagnostics, gRPC, `X-Sendfile`, then the response.
///
/// A function rather than a block so the async and the streaming paths cannot drift: every rule
/// below — which failures are a `413` rather than a `502`, that a gRPC outcome travels in trailers,
/// that a named file is resolved and the produced body discarded — is one that used to be written
/// once and would now be written twice.
#[allow(clippy::too_many_arguments)]
async fn finish_response(
    response: volucer_fcgi::Response,
    is_grpc: bool,
    sendfile_front_end: &FrontEnd,
    statics: &static_files::StaticFiles,
    request_headers: &hyper::HeaderMap,
    static_method: &hyper::Method,
    static_path: &str,
    static_host: Option<&str>,
    site_compression: &volucer_core::config::CompressionSetting,
) -> Result<Response<ResponseBody>> {
    if !response.stderr.is_empty() {
        // Where a developer looks first when PHP complains, exactly as in the
        // FastCGI front-end.
        tracing::debug!(
            stderr = %String::from_utf8_lossy(&response.stderr).trim_end(),
            "backend wrote to STDERR"
        );
    }

    if is_grpc {
        return grpc_answer(response);
    }

    // **A backend that named a file instead of producing one**, checked before the body is turned
    // into a response: the header is stripped either way, and when it is honoured the body the
    // backend produced is discarded rather than sent. See `volucer_core::sendfile` for why the
    // allow-list is separate from the document root.
    //
    // One `stat` and no dispatch: the file layer answers from here, which is the whole of the
    // feature — a 1 GB download costs 64 KiB of memory rather than the whole file twice.
    if let Some((header, named)) = sendfile_header(&response.stdout) {
        let policy = sendfile_front_end.state().sendfile().cloned();
        match policy.as_ref().map(|policy| policy.resolve(&named)) {
            Some(Ok(resolved)) => {
                // The static layer is consulted even when the *site* turned it off: that setting
                // governs whether a request path is answered from disk, and this is an answer the
                // application already decided to give.
                let files = statics.clone();
                return static_files::sendfile(
                    static_files::Request {
                        method: static_method,
                        path: static_path,
                        headers: request_headers,
                        host: static_host,
                    },
                    &files,
                    resolved,
                )
                .await;
            }
            Some(Err(refusal)) => {
                // **The reason goes to the log and not to the client.** Whether a path exists, is a
                // directory, or is simply not in an allow-list are the same answer to whoever asked,
                // and the difference is only useful to somebody probing for shape.
                tracing::warn!(
                    header,
                    named = %named,
                    %refusal,
                    "a backend asked for a file that server.sendfile does not allow"
                );
                return Err(HttpError::Forbidden(
                    "the application asked for a file this server does not serve".to_string(),
                ));
            }
            None => {
                // The feature is off, so the header is refused rather than published: a filesystem
                // path in a client's address bar is a disclosure, and an application that believed
                // nginx in front would honour it would otherwise leak the path it meant to keep
                // internal.
                tracing::warn!(
                    header,
                    named = %named,
                    "a backend asked to send a file, but server.sendfile is not configured"
                );
                return Err(HttpError::Forbidden(
                    "the application asked for a file this server does not serve".to_string(),
                ));
            }
        }
    }

    from_cgi(response, site_compression, request_headers)
}

/// Turn a relayed backend response into an HTTP response whose body arrives as it is produced.
///
/// # Nothing here can be a sendfile or a gRPC reply, and that is enforced upstream
///
/// `Relay::admits` refuses a response that states a `Content-Length` (which a `X-Sendfile` answer
/// must, and does) or names a file at all, and refuses anything that is not 2xx (which a gRPC
/// failure never is). So by the time a response reaches this function it is a plain body to forward,
/// and this function does not have to re-ask.
///
/// # Why compression is not offered
///
/// Compression needs the whole body: `Content-Encoding` has to be chosen before the first byte, and
/// `Content-Length` is then whatever the compressed body measures. A relayed response exists
/// precisely because the whole body is not available, so the honest answer is the application's own
/// bytes with no `Content-Encoding` of ours. The trade is stated where the threshold is defined — see
/// [`volucer_core::config::ServerConfig::stream_threshold_bytes`].
fn relayed_response(
    relayed: volucer_server::Relayed,
    compression: &volucer_core::config::CompressionSetting,
) -> Result<Response<ResponseBody>> {
    let (status, headers) = relayed.parse();
    let settings = crate::compress::Settings::from(compression);

    // The application's headers, as a builder sequence because repeats are meaningful: two
    // `Set-Cookie` headers are two cookies. `Content-Length` is dropped — this response has no length
    // to declare, and `hyper` frames a body of unknown size as chunked.
    let mut builder = Response::builder().status(status);
    let pairs: Vec<(HeaderName, HeaderValue)> = headers
        .iter()
        .filter_map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
            if is_hop_by_hop(name.as_str()) || name == CONTENT_LENGTH {
                return None;
            }
            let value = HeaderValue::from_bytes(value.as_bytes()).ok()?;
            Some((name, value))
        })
        .collect();
    for (name, value) in &pairs {
        builder = builder.header(name, value);
    }

    // **`Vary` is still owed to a cache** even though this response is not compressed: a later request
    // that did not send `Accept-Encoding` must not be answered from it. It is written only when the
    // deployment compresses at all, because a `Vary: Accept-Encoding` on a server that never varies
    // by it is a header that splits a cache for nothing.
    if settings.enabled {
        if let Some(vary) = crate::compress::vary_value(&pairs) {
            builder = builder.header(VARY, vary);
        }
    }

    let finished = relayed.finished_flag();
    builder
        .body(crate::relay_body::RelayBody::new(relayed.body, finished).boxed())
        .map_err(|err| HttpError::BadGateway(format!("the backend sent an unusable header: {err}")))
}

/// The `X-Sendfile`/`X-Accel-Redirect` a backend's response carries, if any.
///
/// Read from the raw `STDOUT` rather than from the parsed header list, because that list drops
/// hop-by-hop headers and `Content-Length` and is not available before `from_cgi` builds it. The
/// parse here is the same one `parse_response` does, so there is no second implementation of where
/// the header block ends.
///
/// Returns the header's own name so a log line can say which spelling was used — an application
/// migrating between servers needs to know which one it is relying on.
fn sendfile_header(stdout: &[u8]) -> Option<(&'static str, String)> {
    let (_, headers, _) = volucer_fcgi::parse_response(stdout);
    for (name, value) in headers.iter() {
        for candidate in volucer_core::SENDFILE_HEADERS {
            if name.eq_ignore_ascii_case(candidate) {
                return Some((candidate, value.trim().to_string()));
            }
        }
    }
    None
}

/// Send a request to an HTTP origin and turn its answer into this front-end's response.
///
/// **Nothing here blocks, and nothing is buffered that arrived unbuffered.** The body is a
/// [`Payload`] and is handed to the origin in whatever shape it arrived in: a `hyper` request's
/// `Incoming` is passed straight through, which is what makes a large upload, a streamed download
/// and an SSE feed work without a byte of either being held. The HTTP/3 front-end has already read
/// its body into memory (it must, to have a request at all), so its `Buffered` arm re-boxes bytes
/// it already owns. The CGI path buffers unconditionally by necessity, so the two must not share a
/// body type and do not.
///
/// The body cap is deliberately *not* applied here. An upstream is strictly more capable than worker
/// mode, and a reverse proxy silently imposing a limit its own client never set is a bug report
/// waiting; the limit to configure is the origin's. That is a real change in this server's exposure
/// and it is stated in the README beside the limit rather than only here — with one exception that
/// is stated where it happens: the HTTP/3 transport has no choice but to buffer, so its own
/// `max_body_bytes` does apply there, and `http3.rs` says so.
///
/// `strip_prefix` carries a route's rewritten target, or `None` when the client's path is forwarded
/// as asked. It is a parameter rather than resolved here because the route table is the caller's:
/// this function sees one backend and no routes, which is the same reason `backend` arrives by name.
#[allow(clippy::too_many_arguments)]
async fn upstream(
    front_end: &Arc<FrontEnd>,
    backend: &str,
    parts: hyper::http::request::Parts,
    body: Payload,
    // The peer's address as an `IpAddr`, not the formatted string the CGI path wants: formatting
    // it and parsing it back was an allocation plus a parse per request for a value that is only
    // ever formatted into `X-Forwarded-For`.
    peer: Option<std::net::IpAddr>,
    cleartext: bool,
    is_grpc: bool,
    // The client's path and query, already parsed; `None` only when the request's URI had none, in
    // which case the origin-form target is `/`.
    original_path: Option<hyper::http::uri::PathAndQuery>,
    outbound_traceparent: Option<String>,
    strip_prefix: Option<String>,
    compression: &volucer_core::config::CompressionSetting,
    // The client's half of a protocol switch. `None` for every ordinary request, and the whole
    // function is written so that `None` is the uninteresting case.
    upgrade: Option<OnUpgrade>,
) -> Result<Response<ResponseBody>> {
    // The path the origin is asked for. A route with `strip_prefix` has already removed its own
    // prefix — see `prepare` — so this is the client's path or the rewritten one, never both. The
    // parse is of the *rewritten* string, because an origin receiving a malformed target is a
    // backend failure rather than a client's fault once we have edited it.
    let uri = match strip_prefix.as_deref() {
        // **A rewritten target is parsed**, because this server edited it: a malformed rewrite is a
        // backend failure rather than a client's fault.
        Some(target) => target.parse::<hyper::Uri>().map_err(|err| {
            HttpError::BadRequest(format!("the request path is not a URI: {err}"))
        })?,
        // **The client's own path is not re-parsed.** It is already a validated `PathAndQuery`, and
        // `Uri::from` moves it into an origin-form URI without the string scan `parse()` did on
        // every request. `/` when the request carried no path at all.
        None => hyper::Uri::from(
            original_path.unwrap_or_else(|| hyper::http::uri::PathAndQuery::from_static("/")),
        ),
    };

    // The listener carries the peer's *address* — an IP with no port, and the port of an incoming
    // connection is not part of what this header carries anyway. `None` on a unix socket, where
    // there is no client address to forward: an origin told `X-Forwarded-For: ` with an empty value
    // would resolve the client as the empty string, which is worse than being told nothing.
    // **Taken before the header map moves into the request**, because the answer may be compressed
    // and the choice of encoding is the client's. A `HeaderValue` clone rather than a `&str`,
    // because the map it borrows from is handed to the origin below: `HeaderValue` is refcounted, so
    // this is a pointer bump rather than the copy re-assembling a map around a string would be.
    let accept_encoding = parts.headers.get(hyper::header::ACCEPT_ENCODING).cloned();
    // **The header is set before `prepare_request` filters the map**, so the injection goes through
    // the same never-forwarded rule as everything else rather than around it: `traceparent` is not
    // on that list, and a value this server assembled cannot be one a client chose. Replacing rather
    // than appending is the same rule the CGI path follows — two `traceparent` entries would make an
    // origin's parent depend on which one it reads first.
    let mut request_headers = parts.headers;
    if let Some(traceparent) = &outbound_traceparent {
        if let Ok(value) = hyper::header::HeaderValue::from_str(traceparent) {
            request_headers.insert(volucer_observe::TRACEPARENT_HEADER, value);
        }
    }
    // The call plane's address and token, as **headers** rather than as CGI params — the same grant,
    // the same rule, reached by an origin that already speaks HTTP. One origin's application reading
    // `X-Volucer-Rpc` and a FastCGI application reading `VOLUCER_RPC` are then the same deployment
    // decision, and neither can be handed either one without the backend having granted something.
    //
    // **Both names are removed from what the client sent first**, unconditionally, and this is the
    // difference from the CGI path rather than a symmetry: a CGI variable is `VOLUCER_RPC` and a
    // client's header becomes `HTTP_VOLUCER_RPC`, so the namespaces cannot collide there. Here they
    // can — `prepare_request` forwards a client's `X-Volucer-Rpc-Token` verbatim — so an origin that
    // trusted the header would trust whatever a public caller sent. Stripped before the injection,
    // so what arrives is either this server's value or nothing at all.
    const RPC_ENDPOINT_HEADER: hyper::header::HeaderName =
        hyper::header::HeaderName::from_static("x-volucer-rpc");
    const RPC_TOKEN_HEADER: hyper::header::HeaderName =
        hyper::header::HeaderName::from_static("x-volucer-rpc-token");
    request_headers.remove(&RPC_ENDPOINT_HEADER);
    request_headers.remove(&RPC_TOKEN_HEADER);
    // Set before `prepare_request` filters the map, for the reason the traceparent above is.
    for (name, value) in front_end.dispatcher.rpc_params(backend) {
        let name = match name {
            volucer_core::config::RPC_ENDPOINT_PARAM => &RPC_ENDPOINT_HEADER,
            volucer_core::config::RPC_TOKEN_PARAM => &RPC_TOKEN_HEADER,
            // Unreachable: `rpc_params` returns exactly those two. Skipped rather than panicked,
            // because a header name this match does not know is not a reason to fail a request.
            _ => continue,
        };
        if let Ok(value) = hyper::header::HeaderValue::from_str(&value) {
            request_headers.insert(name, value);
        }
    }
    let request = volucer_upstream::prepare_request(
        request_headers,
        parts.method,
        uri,
        // **Not `parts.version`, because `HTTP_3` is not a version this client can send.** The
        // request reached us over QUIC, but the hop to the origin is a different connection with
        // its own negotiated protocol, and `hyper-util`'s pooled client accepts only HTTP/1.0, 1.1
        // and 2 on it — an `HTTP_3` request is refused with `UserUnsupportedVersion` *before* a
        // connection is even dialled, which surfaced as a 502 "could not reach its origin" for
        // every HTTP/3 request to an `upstream` backend. See `upstream_version` for why the value
        // is not a protocol *preference*: that is `protocol = "h2c"` and ALPN, already applied.
        upstream_version(parts.version),
        // The *upstream* crate's body type, not `http_body_util::BodyExt::boxed`, which would give
        // `BoxBody<Bytes, hyper::Error>` — a different type from the one the dispatcher's client
        // accepts, and one that could not be `Sync` anyway. `Payload::into_upstream` is where the
        // two shapes meet, so this call site does not branch on the transport.
        body.into_upstream(),
        peer,
        cleartext,
        front_end.dispatcher.forwarded_for(),
        front_end.dispatcher.stripped_headers(backend),
    );
    // **The `Protocol` extension, when the request carries one.** It is how `hyper` marks an
    // extended `CONNECT` (RFC 8441): the client's pseudo-header says which protocol the tunnel
    // carries, and the origin has to see the same marker or it receives an ordinary `CONNECT` it
    // never asked for. `prepare_request` leaves the map empty because a request extension cannot be
    // derived from headers; this is the one place that can supply it.
    let mut request = request;
    if let Some(protocol) = parts.extensions.get::<hyper::ext::Protocol>() {
        request.extensions.insert(protocol.clone());
    }

    // A gRPC call, so a failure has to be reported the way gRPC reports one: HTTP 200 with a status
    // in the trailers, never an HTTP error status. See `grpc_failure`.
    //
    // **The one `is_grpc` on this path, and its answer is reused for the response leg.** It is a
    // `content-type` scan, and it was previously performed twice on this path — once in `prepare`
    // and once here — for the same request, which had not changed. `prepare_request` does not
    // alter `content-type`, so the answer `prepare` took still holds here; it is passed in rather
    // than recomputed.

    let answer = match front_end
        .dispatcher
        .dispatch_upstream(backend, request)
        .await
    {
        Ok(answer) => answer,
        Err(err) => {
            return Err(if is_grpc {
                grpc_failure(err)
            } else {
                map_server_error(err)
            })
        }
    };

    let answer = volucer_upstream::translate_response(answer);

    // **An origin's answer is buffered only when it declared its own length and that length fits the
    // deployment's budget.** Every other answer — a chunked export, an SSE feed, a 1 GB download —
    // is passed through untouched, because compressing it would mean holding it, which is the one
    // thing the streaming path exists to avoid.
    let answer = match crate::compress::compress_upstream(
        &crate::compress::Settings::from(compression),
        accept_encoding
            .as_ref()
            .and_then(|value| value.to_str().ok()),
        answer,
        front_end.limits.max_stream_bytes,
    )
    .await
    {
        Ok(answer) => answer,
        // The connection failed while a body whose length the origin had declared was being read.
        // `translate_response` has already decided 502 is the answer for an unusable origin, and
        // this is one: what it promised to send never arrived, so the client would otherwise be
        // handed a response whose `Content-Length` it cannot trust.
        Err(err) => return Err(HttpError::BadGateway(err.to_string())),
    };

    // **A granted protocol switch ends the request here.** The `101` has no body, so building one
    // would be a lie, and the two halves of the connection belong in the response extensions rather
    // than in a response type that cannot express them. `handle` takes the `Tunnel` back out,
    // spawns the splice and returns this same head.
    //
    // The origin's half is taken from `answer.extensions` — where `UpstreamClient::request` put it,
    // and where `translate_response` carried it. Its absence means the origin answered `101` without
    // `hyper` treating it as an upgrade, which is an origin that granted something it did not
    // implement: refused rather than half-completed, because a client told "101" and then given no
    // tunnel waits for a response that never comes.
    if answer.status == hyper::StatusCode::SWITCHING_PROTOCOLS {
        let Some(origin) = answer.extensions.get::<OnUpgrade>().cloned() else {
            return Err(HttpError::BadGateway(
                "the origin answered 101 without completing an upgrade".to_string(),
            ));
        };
        let Some(client) = upgrade else {
            // A `101` for a request that never asked to switch. The origin is confused, and the
            // client has no tunnel to receive.
            return Err(HttpError::BadGateway(
                "the origin granted a protocol switch the client did not request".to_string(),
            ));
        };
        let protocol = answer
            .headers
            .get(hyper::header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("unknown")
            .to_string();
        let host = answer
            .headers
            .get(hyper::header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut outgoing = Response::builder().status(answer.status);
        if let Some(headers) = outgoing.headers_mut() {
            *headers = answer.headers;
        }
        // An empty body: `hyper` finished the connection's framing at the `101`, and anything put
        // here would be bytes the client reads as the new protocol's first frames.
        let mut response = outgoing
            .body(body_of(Bytes::new()))
            .map_err(|err| HttpError::BadGateway(err.to_string()))?;
        response
            .extensions_mut()
            .insert(Tunnel::proxied(client, origin, host, protocol));
        return Ok(response);
    }

    let mut outgoing = Response::builder().status(answer.status);
    if let Some(headers) = outgoing.headers_mut() {
        *headers = answer.headers;
    }
    // `UnsyncBoxBody` is the reason this needs no conversion: an origin's body is exactly what the
    // response type is now.
    outgoing
        .body(answer.body)
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}

/// Which HTTP version to state when forwarding a request to an origin.
///
/// **The inbound version is not the outbound one.** Each hop negotiates its own protocol, and this
/// hop's client — `hyper-util`'s pooled `Client` — accepts only HTTP/1.0, HTTP/1.1 and HTTP/2. An
/// HTTP/3 request forwarded with its own version was refused with `UserUnsupportedVersion` *before*
/// a connection was dialled, which reached the client as a 502 naming a dead origin: every HTTP/3
/// request to an `upstream` backend failed, and the message blamed the origin rather than the proxy.
///
/// The rule is that only a version this client can *send* is carried through, and everything else
/// becomes HTTP/1.1:
///
/// - **HTTP/1.0 and HTTP/1.1 pass through unchanged.** Rewriting them would change what the
///   request means rather than how it is framed — `HTTP/1.0` in particular asks an origin for
///   connection-close semantics.
/// - **HTTP/2 and HTTP/3 become HTTP/1.1**, and this is deliberately *not* the place to express a
///   preference. How an origin is spoken to is `[backends.<n>].protocol = "h2c"` or the ALPN result
///   for an `https:` origin, and both are already decided by the connector before this value is
///   read: on an h2c or ALPN-`h2` connection `hyper-util` sends an HTTP/1.1-versioned request as
///   HTTP/2 anyway (measured — `an_h2c_origins_trailers_reach_an_http_3_client` asserts the origin
///   answers `HTTP/2.0` to a request stated as HTTP/1.1). Letting the inbound version choose would
///   make an origin's protocol depend on which transport a caller happened to use, which is the
///   coupling `OriginSpec::protocol` exists to avoid.
///
/// gRPC needs no special case here, and that is worth stating because it looks like it should.
/// gRPC's transport *is* HTTP/2, but it gets there through `protocol = "h2c"` or ALPN like any
/// other preference — a gRPC call to an origin that speaks only HTTP/1.1 is misconfigured, and
/// quietly upgrading the request version would hide the misconfiguration instead of surfacing it.
///
/// # The version is not what decides the hop's protocol, but it does decide the state machine
///
/// `client-legacy` reads `Connected::negotiated_h2()` to dispatch, so a connection that negotiated
/// `h2` speaks HTTP/2 whatever this value says. It also *rejects* the mismatch in one direction: an
/// `HTTP/2`-versioned request on an HTTP/1.1 connection is `UserUnsupportedVersion` rather than a
/// silent downgrade. That is why a protocol switch — which must reach the HTTP/1.1 state machine —
/// is always sent as `HTTP/1.1`, and why `UpstreamClient` gives it a client whose connections cannot
/// report `h2` at all. See `volucer_upstream::client::UpstreamClient`.
fn upstream_version(inbound: hyper::Version) -> hyper::Version {
    match inbound {
        hyper::Version::HTTP_10 | hyper::Version::HTTP_11 => inbound,
        _ => hyper::Version::HTTP_11,
    }
}

/// Read the request body, refusing anything over the limit.
///
/// Both shapes are checked against the same limit, and a `Buffered` body is checked rather than
/// trusted: the transport that buffered it applied its own cap, but a body that arrives here is
/// about to be handed to a backend with its length in `CONTENT_LENGTH`, and "somebody upstream
/// already checked" is the kind of invariant that is true until a second transport is added. The
/// check is a comparison, not a copy.
///
/// The frames of a `Streamed` body are counted as they arrive rather than checked afterwards, so
/// an oversized upload is refused without being buffered first.
async fn read_body(body: Payload, limit: usize) -> Result<Vec<u8>> {
    match body {
        Payload::Streamed(body) => drain(body, limit).await,
        Payload::Buffered(bytes) => {
            if bytes.len() > limit {
                Err(HttpError::BodyTooLarge { limit })
            } else {
                Ok(bytes.to_vec())
            }
        }
    }
}

/// The length the *client* declared, for a request whose body is not in hand.
///
/// `None` when it declared none, which is what a `Transfer-Encoding: chunked` upload does. Returning
/// `None` rather than `0` is load-bearing: `build_params_for` omits `CONTENT_LENGTH` entirely for a
/// zero length, so a chunked upload gets no variable instead of a wrong one, and PHP's SDK — which
/// builds the same value from the bytes it actually receives — is not contradicted.
fn declared_body_len(parts: &hyper::http::request::Parts) -> Option<u64> {
    parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse().ok())
}

/// How many request-body frames may be queued between the socket and a worker.///
/// Four of [`MAX_BODY_CHUNK`], so the queue holds at most 256 KiB — enough that a worker which is a
/// frame behind does not stall the read, small enough that the backpressure reaches the client while
/// it still matters. An unbounded queue would accept a whole upload into memory, which is the bug
/// this feature exists to remove.
const STREAM_BODY_FRAMES: usize = 4;

/// A request body being forwarded to a worker as the client produces it.
///
/// The join between the two halves of request-body streaming: an async pump on the runtime reads the
/// client's `Incoming` and pushes frames into a **bounded** `tokio::sync::mpsc` channel, and the
/// pool's exchange thread drains it with `blocking_recv`. Bounded is the whole feature — when the
/// worker falls behind, `send().await` parks the pump, the client's socket stops being polled, and
/// its own buffer fills. An unbounded channel would accept the whole upload into memory and
/// reproduce the bug this exists to remove.
struct BodyPump {
    frames: tokio::sync::mpsc::Receiver<std::result::Result<Vec<u8>, volucer_worker::WorkerError>>,
}

impl BodyPump {
    /// Start reading `body`, refusing anything over `limit` in total.
    fn start(body: Incoming, limit: usize) -> Self {
        let (sender, frames) = tokio::sync::mpsc::channel(STREAM_BODY_FRAMES);
        tokio::spawn(async move {
            let mut body = body;
            let mut total = 0usize;
            while let Some(frame) = body.frame().await {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        // The failure travels **in band** rather than being swallowed by a dropped
                        // sender: a dropped sender and a finished body are both `None`, and a worker
                        // told the body ended when it was truncated would answer it as complete.
                        let _ = sender
                            .send(Err(volucer_worker::WorkerError::Closed(format!(
                                "reading the request body: {err}"
                            ))))
                            .await;
                        return;
                    }
                };
                let Some(data) = frame.data_ref() else {
                    continue;
                };
                total = total.saturating_add(data.len());
                if total > limit {
                    // Its own variant, so the front-end can answer `413` rather than the `502` a
                    // protocol failure produces. The client is the one who can act on this.
                    let _ = sender
                        .send(Err(volucer_worker::WorkerError::BodyTooLarge { limit }))
                        .await;
                    return;
                }
                // Parks while the worker is behind. That is the backpressure.
                if sender.send(Ok(data.to_vec())).await.is_err() {
                    // The pool gave up on this request. Nothing more can be delivered, and the slot
                    // is being killed, so stop reading rather than drain a body nobody wants.
                    return;
                }
            }
            // Dropping the sender is the "body ended" signal, and every exit above does it too.
        });
        BodyPump { frames }
    }

    /// The pull closure the exchange thread drives.
    ///
    /// # Why this waits with `futures` rather than `blocking_recv`
    ///
    /// The pull half of request-body streaming is deliberately synchronous — one thread per upload,
    /// and blocking on it *is* the backpressure. `Receiver::blocking_recv` looks like exactly that,
    /// but it panics unless it is given a **fresh** blocking region, and this closure cannot always
    /// have one:
    ///
    /// - On an exchange thread (`pipe` workers) there is no runtime at all, so it works.
    /// - On an **awaited** worker's connection — every `attach` slot, and now a spawned `socket`
    ///   worker too — the pool bridges to it with `block_in_place` + `Handle::block_on`, and the
    ///   second of those already holds the blocking region, so a nested one panics with "Cannot
    ///   block the current thread from within a runtime". That turned **every** request against
    ///   such a worker into a `502`, not only uploads: the pump is built for every request to a
    ///   worker that advertises `stream_request_body`.
    ///
    /// `futures::executor::block_on` has no such precondition. It parks the thread on a
    /// `ThreadNotify` waker instead of asking a runtime for a blocking region, so it is legal on a
    /// plain thread, inside `spawn_blocking`, and inside `Handle::block_on` alike. Parking is
    /// acceptable on all three because each is already a thread dedicated to this upload: an
    /// exchange thread, or a runtime thread that `block_in_place` has replaced.
    ///
    /// The backpressure is unchanged — the channel is bounded, so a slow worker parks the pump task
    /// in `send().await` and the client's socket stops being polled.
    fn into_closure(
        mut self,
    ) -> Box<dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send>
    {
        Box::new(
            move || match futures::executor::block_on(self.frames.recv()) {
                Some(Ok(bytes)) => Ok(Some(bytes)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            },
        )
    }
}

/// The counting half of [`read_body`], over any `hyper` body.
///
/// Separate from `read_body` so the frame loop can be driven from a test with a `Full<Bytes>`
/// rather than needing a live connection to produce an [`Incoming`]: an upload limit that only
/// a socket can exercise is a limit whose off-by-one nobody checks.
async fn drain<B>(body: B, limit: usize) -> Result<Vec<u8>>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut body = body;
    let mut out: Vec<u8> = Vec::new();

    while let Some(frame) = body.frame().await {
        let frame = frame
            .map_err(|err| HttpError::BadRequest(format!("reading the request body: {err}")))?;
        if let Some(data) = frame.data_ref() {
            if out.len().saturating_add(data.len()) > limit {
                return Err(HttpError::BodyTooLarge { limit });
            }
            out.extend_from_slice(data);
        }
    }

    Ok(out)
}

/// Whether this request's body should be pumped rather than read.
///
/// Two independent questions, and conflating them was a measured regression:
///
/// - **Can** this backend take a body of unknown length? That is
///   [`Dispatcher::streams_request_bodies`], a property of the pool, not of this request.
/// - **Does** this request have a body still to arrive? Every request starts as a streamed payload
///   because the HTTP transport has no other body type, so `GET /` is streamed too — with a body
///   that has already ended.
///
/// A body that has ended cannot be streamed, and opening a pump for it forced the blocking path for
/// an otherwise bodyless request. Kept as a named predicate rather than a match guard so the rule is
/// testable against `Full<Bytes>`, which is the only body a test can construct — [`Incoming`] needs a
/// live connection.
fn pumps_this_body<B: Body>(body: &B, can_stream: bool) -> bool {
    can_stream && !body.is_end_stream()
}

/// Build the CGI request and decide which backend serves it.
///
/// One function for both branches in [`prepare`]: the hop-less path calls it on a runtime thread and
/// the blocking path inside `spawn_blocking`, and the two must not be able to drift. Everything in
/// it is encoding — the router is given a path that either cannot name a script or the caller has
/// already decided must be resolved on a blocking thread — so it is only the *caller* that knows
/// whether blocking is acceptable.
///
/// The body is taken by value rather than borrowed: it is the request's own `Vec`, and both call
/// sites have already cloned it once if they needed to keep a copy.
#[allow(clippy::too_many_arguments)]
fn prepare_request(
    parts: &hyper::http::request::Parts,
    body: Option<Vec<u8>>,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    outbound_traceparent: Option<&str>,
    front_end: &FrontEnd,
    skips_stat: bool,
    strip_prefix: Option<&str>,
) -> std::result::Result<(String, volucer_fcgi::Request), BackendFailure> {
    let mut cgi_request = if skips_stat {
        to_cgi_routed(
            parts,
            body.unwrap_or_default(),
            routing,
            server_port,
            remote_addr,
        )?
    } else {
        to_cgi(
            parts,
            body.unwrap_or_default(),
            routing,
            server_port,
            remote_addr,
        )?
    };
    if let Some(traceparent) = outbound_traceparent {
        set_cgi_param(&mut cgi_request, "HTTP_TRACEPARENT", traceparent);
    }
    let selected = front_end
        .dispatcher
        .backend_for_routes(routes, &cgi_request)
        .to_string();
    // **The path a `worker` or `attach` backend reads, rewritten once the route has decided.** The
    // CGI environment carries the target twice — `REQUEST_URI` is what the client asked for and
    // `PATH_INFO` is what the application dispatches on — and both have to move together or an
    // application that builds a URL from one and routes on the other disagrees with itself.
    //
    // `SCRIPT_FILENAME` and `SCRIPT_NAME` are deliberately untouched: `Config::validate` refuses
    // `strip_prefix` on a backend that resolves scripts, so a request reaching here named no file
    // for the router to have resolved. A backend kind that did would be a startup error, not a
    // request-time surprise.
    if let Some(target) = strip_prefix {
        set_cgi_param(&mut cgi_request, "REQUEST_URI", target);
        // The path half only: `PATH_INFO` is not a URI and a query in it would make an application
        // that appends it to a link produce `/api/send?x=1?y=2`.
        let path_only = target.split('?').next().unwrap_or(target);
        set_cgi_param(&mut cgi_request, "PATH_INFO", path_only);
    }
    // **The header the client may not assert, dropped before the backend reads it.** Applied here
    // rather than inside `to_cgi` because the list is a property of the *backend*, and the backend
    // is only known once the route table has chosen it — which happens on the line above. This is
    // also the one point both preparation branches pass through, so the hop-less path and the
    // `spawn_blocking` path cannot strip differently.
    //
    // The rule itself lives in `volucer-core` because the FastCGI front-end applies it to the same
    // names in the same CGI spelling, and one implementation is what makes "stripped" mean the same
    // thing on both protocols.
    let stripped = front_end.dispatcher.stripped_headers(&selected);
    let removed = volucer_core::strip::remove_from_params(&mut cgi_request.params, stripped);
    if removed > 0 {
        tracing::debug!(
            backend = %selected,
            removed,
            "dropped client-supplied request headers before dispatch"
        );
    }
    front_end
        .dispatcher
        .inject_rpc_params(&selected, &mut cgi_request);
    Ok((selected, cgi_request))
}

/// Build the CGI request a backend understands.
///
/// The request is expressed as the CGI environment plus a body, which is what
/// every backend in the configuration already speaks. Doing it here rather than
/// teaching each front-end its own dialect is what makes `dispatch` one path.
///
/// Public, with `Parts` in the signature, so that the allocation cost of translating one
/// request can be measured in a test binary of its own — a `#[global_allocator]` is
/// per-binary, and this is the only place the translation can be driven from outside.
#[doc(hidden)]
pub fn to_cgi(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_with(parts, body, routing, server_port, remote_addr, false)
}

/// Build the CGI request for a path a route has already claimed.
///
/// Identical to [`to_cgi`] except that a path naming no script is handed to the backend
/// rather than answered 404 here — see [`cgi::route_or_dispatch`] for why that is safe.
/// Called only when a route's `skip_stat` says so, because skipping the check
/// unconditionally would send every unmatched path to a backend.
#[doc(hidden)]
pub fn to_cgi_routed(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_with(parts, body, routing, server_port, remote_addr, true)
}

/// Whether routing this request can be answered without touching the filesystem.
///
/// The router calls `is_file` to decide which script a path names, and that is the only reason
/// the front-end hands a whole request to a blocking thread. Most requests cannot name a script
/// at all: a path whose last segment has no script extension is application input, and the front
/// controller — not the path — decides which file runs. Asking *that* before the hand-off is what
/// lets such a request be prepared on the runtime thread instead, and it is deliberately the same
/// predicate the router itself applies first, in [`cgi::route`], so the two cannot disagree about
/// which paths are "looks like a script" and which are not.
///
/// # Why this is safe to decide from the path alone
///
/// The answer depends only on the request's path and the site's configured extensions — no I/O, no
/// clock, no mutable state — so evaluating it here and again inside the router gives the same
/// answer. It is a *permission*, not an optimisation that changes what the router does:
/// [`to_cgi_routed`] is still what runs, and it still routes; this only says the routing will not
/// block.
///
/// A path that names no front controller is `false`, because then a script-shaped path really does
/// have to be resolved on disk before the answer is known.
///
/// # The three cases it must refuse
///
/// - **A path that could name a script.** `cgi::route` stats it, so the hop stays. This is the
///   conservative direction: a wrong `false` costs a thread hand-off, a wrong `true` would move a
///   `stat` onto a runtime thread.
/// - **A path with `..` in it.** `climbs_out` refuses it before any stat, but the refusal has to
///   be reachable, and answering `true` here would skip the very routing that produces it.
/// - **A path with a dotfile segment.** `cgi::route_or_dispatch` refuses it in its fallback, and
///   that fallback is reached *through* the routing this would skip.
///
/// # Every segment, not just the last
///
/// `cgi::split_at_script` walks the path's boundaries looking for a *prefix* that names a script,
/// which is what makes `/index.php/foo/bar` resolve `SCRIPT_NAME = /index.php` and
/// `PATH_INFO = /foo/bar`. It therefore stats a path whose **last** segment has no extension at
/// all — `/app/index.php/orders` ends in `orders` — whenever an earlier segment is script-shaped.
/// Checking only the final segment would have waved that through and moved its `stat` onto a
/// runtime thread, so every segment is tested here.
pub(crate) fn routes_without_a_stat(
    path: &str,
    routing: &Routing,
    extensions: &volucer_core::ScriptExtensions,
) -> bool {
    // No front controller: an unmatched path is a 404 the router only learns by statting.
    if routing.front_controller.is_none() {
        return false;
    }

    let path = path.split(['?', '#']).next().unwrap_or(path);
    // Refusals happen before the stat, but they happen *inside* the routing, which is the thing
    // being skipped — so a path that would be refused keeps its hop.
    if cgi::climbs_out(path) {
        return false;
    }
    let decoded = cgi::percent_decode_cow(path);
    let relative = decoded.trim_start_matches('/');

    // A segment is a prefix boundary for `split_at_script` and the last one is what `route` tests
    // first, so this is the same set of candidates the router will walk.
    let mut statable = false;
    for segment in relative.split('/') {
        if segment.starts_with('.') {
            return false;
        }
        if extensions.matches(segment) {
            statable = true;
        }
    }
    !statable
}

/// Build the CGI request for a **streamed** body, whose length is the client's own declaration.
///
/// Identical to [`to_cgi`] except for two things that follow from the body not being in hand:
///
/// - `RequestInfo::body_len` is the client's `Content-Length`, or `0` when it sent none (a chunked
///   upload). `build_params_for` therefore emits a `CONTENT_LENGTH` exactly when the client declared
///   one, which is the honest answer — PHP's SDK builds the same value from the bytes it receives,
///   and inventing a number here would make the two disagree.
/// - `volucer_fcgi::Request::body` is empty, because the bytes are still on the socket. The worker
///   path never reads it; a CGI backend is never offered a streamed request at all (see
///   `Backend::streams_request_bodies`).
#[doc(hidden)]
pub fn to_cgi_routed_streaming(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_streaming_with(parts, routing, server_port, remote_addr, declared_len, true)
}

#[doc(hidden)]
pub fn to_cgi_streaming(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_streaming_with(
        parts,
        routing,
        server_port,
        remote_addr,
        declared_len,
        false,
    )
}

fn to_cgi_streaming_with(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let len = declared_len
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0);
    build_cgi(
        parts,
        Vec::new(),
        len,
        routing,
        server_port,
        remote_addr,
        allow_no_script,
    )
}

fn to_cgi_with(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let body_len = body.len();
    build_cgi(
        parts,
        body,
        body_len,
        routing,
        server_port,
        remote_addr,
        allow_no_script,
    )
}

/// The shared half of every `to_cgi*`: the environment, the route, and the frame.
///
/// `body_len` is passed rather than read from `body` because the streamed case has an empty body and
/// a length the client declared — the two are genuinely separate facts, and conflating them is how a
/// streamed request would end up telling PHP it had no body.
fn build_cgi(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    body_len: usize,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let path = parts.uri.path();
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let query = parts.uri.query().unwrap_or("");

    // Resolved once, before building the environment, so a missing or forbidden path
    // can be told apart from a backend failure. `build_params` would report both as a
    // bad request, which is right for FastCGI and wrong for HTTP: a path that names no
    // script is a 404.
    //
    // The answer is then handed to `build_params_for`, which does not route again. Doing
    // it twice walked the path and called `is_file` on its candidates a second time on
    // every request, for a result already in hand.
    let route = match if allow_no_script {
        cgi::route_or_dispatch(path, routing)
    } else {
        cgi::route(path, routing)
    } {
        Route::NotFound => return Err(HttpError::NotFound(path.to_string())),
        Route::Forbidden => return Err(HttpError::Forbidden(path.to_string())),
        resolved => resolved,
    };

    let host = request_host(&parts.headers, &parts.uri);
    let (server_name, server_port) = split_host(host, server_port);

    let body_len_used = body_len;
    let mut headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| !is_hop_by_hop(name.as_str()))
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();

    // **The authority becomes a synthetic `Host`.** `HTTP_HOST` is not something this crate can
    // omit: it is what PHP reads (`$_SERVER['HTTP_HOST']`) to build absolute URLs and to decide
    // which virtual host it is serving, and `sites`/`routes` matching below depends on the name
    // existing. An `h2` or `h3` request carries no `Host` header at all — the name is in
    // `:authority` — so without this line such a request reached the application with
    // `SERVER_NAME` set and `HTTP_HOST` absent, which is a state no HTTP/1.1 request can produce.
    //
    // Only when absent: a real `Host` is the name a proxy rewrote and outranks the authority (see
    // [`request_host`]), so it is never overwritten.
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        if let Some(authority) = parts.uri.authority() {
            headers.push(("Host".to_string(), authority.as_str().to_string()));
        }
    }

    let info = RequestInfo {
        method: parts.method.as_str().to_string(),
        uri: target.to_string(),
        query_string: query.to_string(),
        protocol: protocol_name(parts.version).to_string(),
        headers,
        remote_addr: remote_addr.map(str::to_string),
        server_name,
        server_port,
        body_len: body_len_used,
        // Nothing can arrive here over HTTPS yet.
        https: false,
    };

    let params = cgi::build_params_for(&info, routing, &route).map_err(map_cgi_error)?;

    Ok(volucer_fcgi::Request {
        params,
        body,
        // The front-end decides keep-alive from its own protocol, so the
        // backend is always asked to stay up.
        keep_conn: true,
        // **Never an event.** This is the FastCGI front-end's translation of an HTTP request, and a
        // FastCGI exchange has no upgraded socket behind it — a WebSocket endpoint naming this backend
        // is refused by name at validation. Stated rather than defaulted so the one place that builds a
        // `Request` without an event says why.
        websocket: None,
    })
}

/// Where the body starts within a FastCGI `STDOUT` payload.
///
/// One subtraction rather than a second header scan: `split_response_body` already locates the
/// terminator and returns the tail, so the offset is what the tail is not. Written as a helper
/// because `from_cgi` needs the offset *and* the parsed headers, and computing them from one borrow
/// would mean parsing twice.
fn body_offset_of(stdout: &[u8]) -> usize {
    stdout.len() - volucer_fcgi::split_response_body(stdout).len()
}

/// Turn a backend response into an HTTP response.
///
/// `Content-Length` is always set from the body that is actually sent, and an
/// application-supplied one is dropped. The two cannot both be right, and only
/// one of them can break framing: declaring more than is sent desynchronises the
/// connection, while declaring less is merely conservative. `HEAD` is handled by
/// `hyper`, which suppresses the body and keeps the length — which is exactly
/// what `HEAD` is for.
///
/// # One copy, not two
///
/// `Response::stdout` is an owned `Vec<u8>` that already holds a `Status:` block, the headers and
/// the body. This used to copy the body out of it — `let body = body.to_vec()` — which meant a 30 MiB
/// worker response existed twice at the moment it became an HTTP response. Instead the whole
/// `stdout` is moved into `Bytes` once, and the body is a **slice** of it: `Bytes::slice` is a
/// refcounted view, so the copy is gone and the response costs exactly what the backend allocated.
///
/// The header block stays alive inside that `Bytes` for as long as the body does, which is a few
/// hundred bytes — the trade is one `Vec` allocation's worth of retention against a full duplicate of
/// every response this server has ever answered.
pub fn from_cgi(
    response: volucer_fcgi::Response,
    compression: &volucer_core::config::CompressionSetting,
    request_headers: &hyper::header::HeaderMap,
) -> Result<Response<ResponseBody>> {
    let settings = crate::compress::Settings::from(compression);
    // **A `Bytes` view of the whole payload, moved rather than copied.** `Bytes::from(Vec)` takes
    // ownership and the body is then a refcounted slice of it, so a 30 MiB worker response is one
    // allocation rather than two. The header block stays alive inside that `Bytes` for as long as
    // the body does, which is a few hundred bytes of retention against a full duplicate.
    let stdout = Bytes::from(response.stdout);
    // Located on the `Bytes` rather than on a borrow of the `Vec`, so the split is one subtraction
    // and no rescan.
    let body_offset = body_offset_of(&stdout);
    let (status, headers) = volucer_fcgi::parse_response_headers(&stdout);
    let body = stdout.slice(body_offset..);

    // The application's headers, kept as an **ordered list of pairs** because repeats are
    // meaningful: two `Set-Cookie` headers are two cookies, and folding them into one corrupts
    // both. A `HeaderMap` is used only for the *decision* below, where collapsing is what the
    // question needs; the response is built from this list.
    let mut outgoing: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            // An unusable header from the application used to panic, because
            // `Builder::header` panics on a name or value `hyper` rejects: the connection was
            // dropped with no response at all. Skipping is what a gateway should do ? the rest
            // of the response is still sendable.
            continue;
        };
        if is_hop_by_hop(name.as_str()) || name == CONTENT_LENGTH {
            continue;
        }
        let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        outgoing.push((name, value));
    }

    // Compression is decided from what the application sent, before `Body` is built: the
    // encoding, the length and `Vary` are header facts, and a body handed to `hyper` cannot be
    // replaced afterwards.
    //
    // **The view map is built only when compression can actually happen.** `compress` returns
    // `Unchanged` immediately when the feature is off or the body is under the threshold, but the
    // map was assembled before the call: a `HeaderMap::new()` plus a clone of every header, per
    // request, to be discarded. `static_files` and every `attach`/`worker` site with
    // `[server.compression] enabled = false` (the default) paid it for nothing.
    let original = body;
    let decision = if settings.enabled && original.len() >= settings.min_length {
        let view = {
            let mut map = hyper::header::HeaderMap::new();
            for (name, value) in &outgoing {
                map.append(name.clone(), value.clone());
            }
            map
        };
        let content_type = view
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        crate::compress::compress(
            &settings,
            request_headers,
            &view,
            content_type.as_deref(),
            original.clone(),
        )
    } else {
        crate::compress::Outcome::Unchanged
    };

    let body = match decision {
        crate::compress::Outcome::Compressed(compressed, encoding) => {
            outgoing.retain(|(name, _)| *name != CONTENT_ENCODING && *name != VARY);
            outgoing.push((
                CONTENT_ENCODING,
                HeaderValue::from_static(encoding.as_str()),
            ));
            if let Some(vary) = crate::compress::vary_value(&outgoing) {
                outgoing.push((VARY, vary));
            }
            compressed
        }
        // The clone is only live on the path that keeps the original, so a pass-through costs
        // one `Bytes` refcount and no copy.
        crate::compress::Outcome::Unchanged => original,
    };

    // The length of the body that is actually sent. An application-supplied `Content-Length`
    // was dropped above: the two cannot both be right, and declaring more than is sent
    // desynchronises the connection while declaring less is merely conservative.
    outgoing.push((
        CONTENT_LENGTH,
        HeaderValue::from_str(&body.len().to_string()).expect("a decimal length"),
    ));

    let mut builder = Response::builder().status(status);
    for (name, value) in outgoing {
        builder = builder.header(name, value);
    }

    builder
        .body(body_of(body))
        .map_err(|err| HttpError::BadGateway(format!("the backend sent an unusable header: {err}")))
}

/// A worker's answer to a gRPC call, put on the wire the way gRPC requires.
///
/// This is tier B's construction side, and it is the same job [`error_response`] does for a
/// *failure* this server produces: take what the application said and move the outcome into the
/// trailer section, where a gRPC client reads it. The difference is that this one carries the
/// application's bytes too — a successful call has a message.
///
/// The application expresses its outcome as two ordinary response headers, because the worker
/// protocol's `RESPONSE` head has nowhere else to put them; `volucer_upstream::grpc_reply` moves
/// them. Everything that can go wrong with that is explained there; what matters here is that the
/// application is never asked to know gRPC's wire format, only to name a status and a message.
///
/// **A refusal to even try.** The body has to be a `Vec` rather than the borrowed slice `from_cgi`
/// relays, because an HTTP/1.1 body with a trailer section is chunked and hyper needs it as frames;
/// and a gRPC message is small enough that the copy is not the interesting cost. A *streamed* gRPC
/// reply — a server-streaming method — is not supported yet, and it is where this type would have to
/// change.
fn grpc_answer(response: volucer_fcgi::Response) -> Result<Response<ResponseBody>> {
    let (status, headers, body) = response.parse();

    if status != 200 {
        // The application answered a gRPC call with a non-200 HTTP status. `grpc_reply` below forces
        // 200 and would therefore *hide* the application's own status line — so the one case where
        // the application said something this server cannot represent is reported rather than
        // silently rewritten. It is almost always a PHP error page, which is a bug in the
        // application, and a 200 with an `INTERNAL` status is the honest translation of it.
        tracing::warn!(
            status,
            "an application answered a gRPC call with an HTTP status other than 200; \
                      reporting it as INTERNAL in the trailers, because a gRPC client reads the \
                      outcome there and has no HTTP status to branch on"
        );
        return Err(grpc_refusal(
            volucer_upstream::GrpcStatus::Internal,
            format!(
                "the application answered a gRPC call with HTTP {status} rather than a gRPC status \
                 in the trailers"
            ),
        ));
    }

    let owned: Vec<(String, String)> = headers
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let (status, headers, body) = volucer_upstream::grpc_reply(owned, body.to_vec());

    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    builder.body(ResponseBody::new(body)).map_err(|err| {
        HttpError::BadGateway(format!("the application sent an unusable header: {err}"))
    })
}

/// A plain-text error page for a failure that never reached the application.
///
/// **Except for a gRPC call, whose failure must not be an error page at all.** A gRPC client reads the
/// outcome from the trailer section, so an HTML or plain-text body under a `502` is unreadable to it
/// — it reports "unexpected HTTP status" and the failure this server is trying to report is lost. So
/// the one case where the status is in the trailers produces a `200` with a trailer-carrying body,
/// and everything else produces the page it always did — unless the deployment wrote one for that
/// status.
///
/// **`front_end` is passed for the configured page**, and the reason it is not a parameter of its own
/// is that the page has to come from the *same* generation the request is being answered under. A
/// page read from a snapshot taken elsewhere would let a reload land between "which status" and
/// "which page", which is the two-answers-to-one-question shape the whole `Reloaded` design exists to
/// prevent.
pub(crate) fn error_response(
    err: &HttpError,
    page: Option<&std::path::Path>,
) -> Response<ResponseBody> {
    if let HttpError::Grpc { status, .. } = err {
        let (code, headers, body) = volucer_upstream::grpc_error(*status);
        let mut builder = Response::builder().status(code);
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        // The body yields no data frames and then the trailers — which is why it has to be boxed as
        // an `UnsyncBoxBody` like every other response body here rather than assembled from bytes.
        return builder
            .body(ResponseBody::new(body))
            .expect("a trailer-carrying gRPC failure is a valid response");
    }

    let status = err.status();
    // A page the deployment wrote for this status, when there is one and it can be read. **Read
    // through the same function the static layer's substitution uses**, so a page is typed, capped
    // and reported identically whichever layer decided to send it.
    if let Some(page) = page {
        return replace_body(plain_error_page(status, Some(err)), page);
    }

    plain_error_page(status, Some(err))
}

/// The body this server has always sent for a failure, with no page configured.
///
/// `no-store`, for the same reason RoadRunner sets it: a 429 is the one response a cache must never
/// keep, and a shared proxy that stored it would serve the refusal to every other client of the same
/// URL — one caller's limit turned into an outage. A 404 earns it for the mirror-image reason: a
/// heuristically cacheable miss keeps missing after the file is deployed.
///
/// `err` is `None` when the answer was an error *page* that could not be read, which is the one case
/// the reason is not available: the status is still the answer, and inventing a sentence for it
/// would be reporting a failure that did not happen.
fn plain_error_page(status: u16, err: Option<&HttpError>) -> Response<ResponseBody> {
    let body = match err {
        Some(err) => format!("{err}\n"),
        None => format!("{} {}\n", status, crate::error::reason_phrase(status)),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header(CONTENT_LENGTH, body.len());
    // `Retry-After` in whole seconds, which is the only form RFC 9110 §10.2.3 defines for a delay.
    // Carried from the limiter's own arithmetic so the number the client is told is the number the
    // bucket will honour.
    if let Some(HttpError::RateLimited { retry_after, .. }) = err {
        builder = builder.header(hyper::header::RETRY_AFTER, retry_after.as_secs().max(1));
    }
    builder
        .body(body_of(Bytes::from(body)))
        .expect("a plain-text error page is a valid response")
}

/// The response header a page's own extension implies.
///
/// A configured page is chosen by status, not by media type, so the extension is the only signal
/// there is — and it is a better one than a second configuration key would be, because the file an
/// operator wrote already says what it is. An extension with no entry keeps the HTML default, which
/// is what every page written before this was typed by extension got.
fn page_content_type(page: &std::path::Path) -> &'static str {
    volucer_core::config::error_page_content_type(page)
}

/// A page the deployment wrote for an error status, read from disk.
///
/// **Read per response rather than cached**, which is the honest trade for a page that is served when
/// something is already wrong: an operator fixes a broken 502 page and the next request uses it. The
/// cost is one `open`+`read` per error response, and an error response is by definition not the
/// common path. Caching it would need invalidation on `SIGHUP` *and* on a file edit, and getting that
/// wrong means the page an operator is looking at is not the one being served.
///
/// A cap on the size, because this body is read into memory and an operator could point the key at a
/// 2 GiB file by mistake. The limit is the same one the request body uses, so a page is bounded by
/// something a deployment already knows.
fn read_error_page(page: &std::path::Path) -> std::io::Result<Bytes> {
    let meta = std::fs::metadata(page)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > volucer_core::config::DEFAULT_MAX_BODY_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} bytes is larger than the {} byte limit an error page may have",
                meta.len(),
                volucer_core::config::DEFAULT_MAX_BODY_BYTES
            ),
        ));
    }
    std::fs::read(page).map(Bytes::from)
}

/// Replace a bodiless error answer with the page the deployment configured for its status.
///
/// The static layer answers a missing file with a status and no body, which is right for the layer
/// and wrong for the deployment: an operator who wrote `"404" = "pages/404.html"` expects it on the
/// request that actually 404s, and that is a file that is not there.
///
/// **Only for `404` and `403`**, which are the two the static layer produces, and only when it
/// produced no body. A rule that rewrote any error response would also rewrite a range refusal's
/// `416` or a byte-range answer's headers, and those carry meaning the page would erase.
///
/// The table is the *requesting site's*, already merged and expanded by the generation being served,
/// so two brands sharing one server send two different pages — see [`Reloaded::error_page`].
fn with_error_page(
    response: Response<ResponseBody>,
    pages: &BTreeMap<u16, std::path::PathBuf>,
) -> Response<ResponseBody> {
    let status = response.status().as_u16();
    if !matches!(status, 403 | 404) {
        return response;
    }
    let Some(page) = pages.get(&status) else {
        return response;
    };
    replace_body(response, page)
}

/// Swap a bodiless error answer for the page's bytes, keeping the status.
///
/// Shared by the two substitution sites — the static layer's answer above, and the renderer for the
/// errors this server raises — so a page is read, typed and logged by one implementation. A page
/// that cannot be read is **reported and then ignored**: the status is the answer and the body is
/// decoration, so an operator who deleted a page must not turn a 404 into a 500.
fn replace_body(
    response: Response<ResponseBody>,
    page: &std::path::Path,
) -> Response<ResponseBody> {
    match read_error_page(page) {
        Ok(body) => {
            let (mut parts, _) = response.into_parts();
            parts.headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static(page_content_type(page)),
            );
            parts.headers.insert(
                hyper::header::CONTENT_LENGTH,
                HeaderValue::from_str(&body.len().to_string())
                    .expect("a length is a valid header value"),
            );
            Response::from_parts(parts, body_of(body))
        }
        Err(err) => {
            // **The answer keeps everything the replacement was going to erase.** `no-store`, and a
            // `Retry-After` for the 429 whose page this was, are already on the response and belong
            // to the *status*, not to the body — rebuilding a plain page from nothing would drop
            // them and turn a rate limit into a response a client retries immediately.
            let (mut parts, _) = response.into_parts();
            tracing::warn!(
                status = parts.status.as_u16(),
                page = %page.display(),
                %err,
                "an error page could not be read; the plain-text page is sent instead"
            );
            let body = format!(
                "{} {}\n",
                parts.status.as_u16(),
                crate::error::reason_phrase(parts.status.as_u16())
            );
            parts.headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            parts.headers.insert(
                hyper::header::CONTENT_LENGTH,
                HeaderValue::from_str(&body.len().to_string())
                    .expect("a length is a valid header value"),
            );
            Response::from_parts(parts, body_of(Bytes::from(body)))
        }
    }
}

/// Which HTTP status a dispatch failure deserves.
///
/// The distinction a gateway exists to make: a backend that is unreachable is a
/// 502, one that is reachable but silent is a 504, and one that has no capacity
/// is a 503. Collapsing them into one status throws away the only information
/// the operator gets.
///
/// A deployment with no backends at all is the exception, and it is checked first: it has no
/// capacity *to be* exhausted, and answering 503 would tell a load balancer to take a healthy
/// node out of rotation. It maps to a 500 through [`HttpError::NoBackend`].
/// Map a backend failure to the status the client is owed.
///
/// Protocol first, then component, and the order is the point: for a gRPC call the failure is a
/// status in the trailers rather than a `502`, so the protocol decides before the component does.
/// The one exception is a client that overran `max_body_bytes`, which is checked first and mapped
/// per protocol — see the note in the body.
fn map_backend_failure(err: ServerError, is_grpc: bool) -> HttpError {
    // **A client that sent too much is told so, on either protocol, and before the protocol's own
    // mapping.** It is not the origin's failure and not a gateway's: the client exceeded
    // `max_body_bytes` and is the only party who can act on it. For gRPC that makes
    // `RESOURCE_EXHAUSTED` the right code — the specification's *retryable* "come back with less",
    // which is the same instruction the HTTP side's `413` carries, and the same code the rate
    // limiter already answers with. Mapping it through `grpc_failure` would produce `INTERNAL`,
    // which tells a gRPC client its own oversized upload was the server's fault and that retrying
    // unchanged is futile.
    if let ServerError::WorkerProtocol {
        source: volucer_worker::WorkerError::BodyTooLarge { limit },
        ..
    } = &err
    {
        let limit = *limit;
        if is_grpc {
            return HttpError::Grpc {
                status: volucer_upstream::GrpcStatus::ResourceExhausted,
                reason: format!("the request body exceeded max_body_bytes ({limit})"),
            };
        }
        return HttpError::BodyTooLarge { limit };
    }
    if is_grpc {
        return grpc_failure(err);
    }
    map_server_error(err)
}

fn map_server_error(err: ServerError) -> HttpError {
    if matches!(err, ServerError::NoBackend) {
        HttpError::NoBackend(err.to_string())
    } else if err.is_timeout() {
        HttpError::GatewayTimeout(err.to_string())
    } else if err.is_busy() {
        HttpError::Overloaded
    } else {
        HttpError::BadGateway(err.to_string())
    }
}

/// A failed gRPC call, mapped to the status a gRPC client can actually read.
///
/// The mapping is a *refusal* rather than a translation, and that is the whole point: a gRPC client
/// reads the outcome from the trailer section, so every one of `map_server_error`'s statuses —
/// 502, 503, 504 — is unreadable to it. It would report "unexpected HTTP status 502" and the
/// operator would have no way to tell a dead origin from a slow one. So the status travels where the
/// client looks for it, and the HTTP status is a plain 200.
///
/// **A proxy can only determine a few of the sixteen codes**, which is why [`GrpcStatus`] has the
/// variants it has and no more:
///
/// - An origin that could not be **reached**, and one that was reached but did not answer in time,
///   are both [`GrpcStatus::Unavailable`]. That is the code the specification defines as *transient*
///   and the one a client is permitted to retry, and it is the honest answer: the call did not fail,
///   the transport did. `DEADLINE_EXCEEDED` would be wrong — that code is reserved for a deadline the
///   *caller* set, and this server imposes none on an upstream of its own.
/// - A full pool is also `UNAVAILABLE`, for the same reason: transient, and a retry is the correct
///   response. `RESOURCE_EXHAUSTED` is the other candidate and is wrong, because that code is about
///   the *caller's* quota.
/// - A route that reaches no HTTP origin at all — a gRPC client sent to a `worker` or CGI backend —
///   is [`GrpcStatus::Unimplemented`], which is what a gRPC client expects from a server that does
///   not serve the method it asked for. Not transient, so a client does not retry it.
/// - Anything else is [`GrpcStatus::Internal`]: the origin answered and the answer was the problem,
///   so a retry would get the same thing.
///
/// The distinction is deliberately *not* the 502/504 one. That split exists to tell an operator which
/// component to look at; this one exists to tell a client whether retrying can help.
fn grpc_failure(err: ServerError) -> HttpError {
    let status = match &err {
        // A route with no HTTP path at all — a gRPC client hitting a `worker` or CGI backend. That is
        // literally what gRPC's `UNIMPLEMENTED` means: this server does not implement the service
        // asked for. It is the code a client expects from a server that does not serve a method, and
        // it is *not* transient, so a client does not retry it.
        ServerError::WrongProtocol { .. } => volucer_upstream::GrpcStatus::Unimplemented,
        // Transient failures, and the three the specification gives a client permission to retry.
        _ if err.is_timeout() || err.is_busy() || err.is_unreachable_upstream() => {
            volucer_upstream::GrpcStatus::Unavailable
        }
        // The origin answered, and the answer was the problem.
        _ => volucer_upstream::GrpcStatus::Internal,
    };
    grpc_refusal(status, map_server_error(err).to_string())
}

/// A gRPC call this server refused, as the client has to be told about it.
///
/// One constructor for both refusals, so the log line cannot disagree with the wire: the status is
/// what the client reads and the reason is what the operator reads, and they are written together
/// here or not at all.
///
/// `reason` names what happened in the deployment's vocabulary. It deliberately does **not** reach
/// the wire — `grpc-message` carries [`GrpcStatus::message`], which is a fixed sentence a client
/// could act on. The reason's home is the log, which is the one place a full explanation survives.
fn grpc_refusal(status: volucer_upstream::GrpcStatus, reason: String) -> HttpError {
    tracing::warn!(status = status.name(), %reason, "a gRPC call was refused");
    HttpError::Grpc { status, reason }
}

/// A CGI-environment failure, in HTTP terms.
fn map_cgi_error(err: volucer_fcgi::FcgiError) -> HttpError {
    match err {
        volucer_fcgi::FcgiError::BadRequest(reason) => HttpError::BadRequest(reason),
        other => HttpError::BadGateway(other.to_string()),
    }
}

/// Split a `Host` header into a name and a port.
///
/// A `Host` without a port is the common case, and an IPv6 literal needs its
/// brackets stripped before the port can be found, so the naive `rsplit_once`
/// is not enough on its own.
///
/// `fallback_port` is `None` on a listener with no port, and the answer is then a bare name rather
/// than one with an invented number: `SERVER_PORT` becomes `80` (the CGI default, which is what an
/// application that reads it as a number already expects), while the host stays exactly as the client
/// wrote it.
fn split_host(host: Option<&str>, fallback_port: Option<u16>) -> (String, u16) {
    let Some(host) = host else {
        return ("localhost".to_string(), fallback_port.unwrap_or(80));
    };
    let host = host.trim();
    if host.is_empty() {
        return ("localhost".to_string(), fallback_port.unwrap_or(80));
    }

    if let Some(rest) = host.strip_prefix('[') {
        // `[::1]:8080` or `[::1]`
        if let Some((address, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|port| port.parse().ok())
                .unwrap_or_else(|| fallback_port.unwrap_or(80));
            return (address.to_string(), port);
        }
        return (host.to_string(), fallback_port.unwrap_or(80));
    }

    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => (
            name.to_string(),
            port.parse().unwrap_or_else(|_| fallback_port.unwrap_or(80)),
        ),
        _ => (host.to_string(), fallback_port.unwrap_or(80)),
    }
}

/// The CGI name for an HTTP version.
fn protocol_name(version: hyper::Version) -> &'static str {
    match version {
        hyper::Version::HTTP_09 => "HTTP/0.9",
        hyper::Version::HTTP_10 => "HTTP/1.0",
        hyper::Version::HTTP_2 => "HTTP/2.0",
        hyper::Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

/// Headers that belong to one hop and must not be forwarded.
///
/// `Host` is deliberately absent: it becomes `HTTP_HOST`, which is what PHP reads
/// and what the route table matches on. `Content-Type` is absent too — it becomes
/// `CONTENT_TYPE`, which `build_params` does.
fn is_hop_by_hop(name: &str) -> bool {
    const HOP_BY_HOP: [&str; 7] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ];
    HOP_BY_HOP.iter().any(|hop| name.eq_ignore_ascii_case(hop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HOST;
    use std::path::PathBuf;

    /// A request with no body must not open a pump, even when the backend can stream.
    ///
    /// This is the regression that cost the `attach` arm its throughput: every request starts as a
    /// streamed payload, so asking only "can this backend stream" opened a pump for `GET /` and
    /// pushed a bodyless request onto the blocking path. The pool then grew a thread per concurrent
    /// request — 20 threads idle against 132 at c=100 — because the hop is `spawn_blocking`.
    ///
    /// `Full<Bytes>` is what a test can build; it reports `is_end_stream()` for an empty body, which
    /// is the same answer `Incoming` gives for a request that sent none. That equivalence is the
    /// assumption this test rests on, and it is the reason the production call site passes the real
    /// `Incoming` rather than re-deriving the answer from headers.
    #[test]
    fn an_empty_body_is_never_pumped_even_when_the_backend_can_stream() {
        let empty = Full::new(Bytes::new());
        assert!(
            !pumps_this_body(&empty, true),
            "a body that has already ended cannot be streamed, so a backend's streaming \
             capability must not turn `GET /` into a pumped request"
        );
    }

    /// A request that does have a body must still be pumped — the fix must not trade the regression
    /// for buffering every upload in heap.
    ///
    /// `Full` over non-empty bytes reports `!is_end_stream()` on the first call, which is the shape
    /// an upload has before its frames are read.
    #[test]
    fn a_body_that_is_still_arriving_is_pumped_when_the_backend_can_stream() {
        let upload = Full::new(Bytes::from_static(b"0123456789"));
        assert!(
            pumps_this_body(&upload, true),
            "a backend that advertised streaming must still be handed an upload as it arrives"
        );
    }

    /// And a backend that cannot stream never gets a pump, whatever the body looks like.
    ///
    /// The capability half of the predicate: `spawn_cgi` and `external` cannot accept a body of
    /// unknown length, so they keep the buffered path exactly as before.
    #[test]
    fn a_backend_that_cannot_stream_is_never_pumped() {
        let upload = Full::new(Bytes::from_static(b"0123456789"));
        assert!(
            !pumps_this_body(&upload, false),
            "a CGI backend needs CONTENT_LENGTH before it reads STDIN, so it must never be \
             handed a streamed body"
        );
    }

    fn routing() -> Routing {
        Routing {
            document_root: PathBuf::from("."),
            front_controller: Some("index.php".to_string()),
            forbidden_extensions: vec![".htaccess".to_string()],
            ..Routing::default()
        }
    }

    /// The predicate that decides whether a request keeps its blocking hop must agree with what
    /// the router would actually do.
    ///
    /// This is the whole safety argument for the hop-less path, so it is asserted as an
    /// equivalence rather than as a list of expected booleans: for every path below, "I claimed
    /// routing cannot stat" must be true exactly when the router, run for real against a document
    /// root that contains no file at all, answers without a filesystem lookup.
    ///
    /// A root with nothing in it is what makes that observable: with no file present, `route` can
    /// only reach its fallback by statting and rejecting, so any path it resolves to the front
    /// controller without a `Script` variant is a path whose answer did not depend on the disk.
    /// The paths that *do* name a script are the ones this function must refuse, and the
    /// assertions that follow name them explicitly.
    #[test]
    fn a_path_that_cannot_name_a_script_is_exactly_one_the_router_resolves_in_the_fallback() {
        let routing = routing();
        let extensions = volucer_core::ScriptExtensions::default();

        for path in [
            "/",
            "/items",
            "/api/orders",
            "/api/orders/42",
            "/about",
            "/a/b/c/d",
            // Uppercase and mixed case: the extension test is case-insensitive, so `.PHP` is a
            // script and `PHP` without a dot is not.
            "/Items",
            "/reports/2026",
        ] {
            assert!(
                routes_without_a_stat(path, &routing, &extensions),
                "{path:?} names no script and the router resolves it in the front-controller \
                 fallback, so it must not pay a filesystem hop"
            );
            // And the router's own answer for it is the front controller, reached without a
            // file existing anywhere.
            match cgi::route_or_dispatch(path, &routing) {
                Route::Script { script_name, .. } => assert_eq!(script_name, "/index.php"),
                other => panic!("{path:?} should fall back to the front controller, got {other:?}"),
            }
        }
    }

    /// Everything that has to be resolved on disk, and every path whose refusal lives inside the
    /// routing, must keep the hop.
    ///
    /// These are the cases where a wrong `true` would put a `stat` on a runtime thread, or skip a
    /// refusal that only exists because the router runs. A wrong `false` is merely the cost this
    /// change already pays today, so the list is deliberately generous.
    #[test]
    fn a_path_that_might_name_a_script_or_be_refused_keeps_its_hop() {
        let routing = routing();
        let extensions = volucer_core::ScriptExtensions::default();

        for path in [
            // Script-shaped, by extension.
            "/index.php",
            "/about.php",
            "/deep/dir/thing.PHP",
            "/index.phtml",
            "/thing.php3",
            // Script-shaped after percent-decoding, which the router decodes before testing.
            "/index%2Ephp",
            // Traversals: refused by the router, so the routing must not be skipped.
            "/../secret",
            "/a/../../etc/passwd",
            "/%2e%2e/secret",
            // Dotfiles: refused in the front-controller fallback.
            "/.env",
            "/.git/config",
            "/a/.hidden/b",
            // A script-shaped *intermediate* segment: `split_at_script` walks prefixes, so the
            // router stats these even though the last segment names no extension.
            "/app/index.php/orders",
            "/index.php/foo/bar",
            "/a/thing.PHP/deeper/path",
        ] {
            assert!(
                !routes_without_a_stat(path, &routing, &extensions),
                "{path:?} must keep the blocking hop: either the router stats it or its \
                 refusal only happens when the router runs"
            );
        }
    }

    /// The intermediate-segment case is the one a last-segment check gets wrong, and the way to
    /// show it is that the router really does reach the filesystem for it.
    ///
    /// A document root is built with a real `index.php` in it, and `/index.php/orders` must resolve
    /// to that script with `/orders` as `PATH_INFO` — which it can only do by finding the file.
    #[test]
    fn a_script_shaped_intermediate_segment_is_resolved_on_disk() {
        let root =
            std::env::temp_dir().join(format!("volucer-listener-nostat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        std::fs::write(root.join("index.php"), b"<?php echo 1;").expect("script");

        let routing = Routing {
            document_root: root.clone(),
            front_controller: Some("index.php".to_string()),
            ..routing()
        };
        let extensions = volucer_core::ScriptExtensions::default();

        assert!(
            !routes_without_a_stat("/index.php/orders", &routing, &extensions),
            "the router resolves this by statting the script-shaped prefix, so the hop is needed"
        );
        match cgi::route_or_dispatch("/index.php/orders", &routing) {
            Route::Script {
                script_name,
                path_info,
                ..
            } => {
                assert_eq!(script_name, "/index.php");
                assert_eq!(path_info, "/orders");
            }
            other => panic!("expected the real script, got {other:?}"),
        }

        // And the same path with the file absent is still script-shaped, so it is still not a
        // candidate for the hop-less path — the decision cannot depend on what happens to be on
        // disk, or it would differ between the two evaluators.
        std::fs::remove_file(root.join("index.php")).expect("remove fixture");
        assert!(!routes_without_a_stat(
            "/index.php/orders",
            &routing,
            &extensions
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With no front controller a path naming no script is a 404 the router only learns by
    /// statting, so nothing may take the hop-less path.
    #[test]
    fn a_deployment_serving_only_real_files_never_takes_the_hop_less_path() {
        let routing = Routing {
            front_controller: None,
            ..routing()
        };
        let extensions = volucer_core::ScriptExtensions::default();
        for path in ["/", "/items", "/about"] {
            assert!(
                !routes_without_a_stat(path, &routing, &extensions),
                "{path:?} must be resolved on disk when there is no front controller"
            );
        }
    }

    /// A site's own extension list widens what counts as script-shaped, so a path the default list
    /// would wave through has to keep its hop when the site names its extension.
    #[test]
    fn a_site_that_widened_its_script_list_keeps_the_hop_for_those_paths() {
        let extensions =
            volucer_core::ScriptExtensions::from_config(&["py".to_string()], "test").unwrap();
        let routing = routing();
        assert!(
            !routes_without_a_stat("/app.py", &routing, &extensions),
            "`/app.py` is a script for this site"
        );
        assert!(
            routes_without_a_stat(
                "/app.py",
                &routing,
                &volucer_core::ScriptExtensions::default()
            ),
            "and is application input for a site that did not widen the list -- which is what \
             makes the hop a property of the site rather than of the path"
        );
    }

    /// The outbound version must be one `hyper-util`'s client can send, whatever arrived.
    ///
    /// This is the bug this helper was extracted for: an HTTP/3 request forwarded with its own
    /// version was refused by the pooled client with `UserUnsupportedVersion` *before* a connection
    /// was dialled, so every HTTP/3 request to an `upstream` backend answered `502` and blamed an
    /// origin that had never been contacted. The assertion is a property of the whole function
    /// rather than one case at a time, because a future transport is exactly what would arrive with
    /// a version nobody thought about.
    #[test]
    fn the_version_sent_to_an_origin_is_always_one_the_client_can_send() {
        for inbound in [
            hyper::Version::HTTP_10,
            hyper::Version::HTTP_11,
            hyper::Version::HTTP_2,
            hyper::Version::HTTP_3,
        ] {
            let outbound = upstream_version(inbound);
            assert!(
                matches!(
                    outbound,
                    hyper::Version::HTTP_10 | hyper::Version::HTTP_11 | hyper::Version::HTTP_2
                ),
                "{inbound:?} produced {outbound:?}, which `hyper-util`'s client refuses before \
                 dialling — the request would fail as an unreachable origin"
            );
        }
    }

    /// The rule itself: a sendable version passes through, anything else is HTTP/1.1.
    ///
    /// Stated separately from the property test above so a rewrite cannot lose the half that says
    /// which version is *chosen* — that HTTP/2 does not become HTTP/2, and that HTTP/1.0 is not
    /// silently rounded up to 1.1.
    #[test]
    fn a_sendable_version_is_carried_through_and_anything_else_becomes_http_1_1() {
        // HTTP/1.x is already sendable, and rewriting it would change what the request means:
        // `HTTP/1.0` asks the origin for connection-close semantics.
        assert_eq!(
            upstream_version(hyper::Version::HTTP_10),
            hyper::Version::HTTP_10
        );
        assert_eq!(
            upstream_version(hyper::Version::HTTP_11),
            hyper::Version::HTTP_11
        );
        // HTTP/2 and HTTP/3 become HTTP/1.1. The outbound hop's protocol is the connector's
        // decision — `protocol = "h2c"` or ALPN — and `hyper-util` sends an HTTP/2 request over an
        // h2c connection regardless of this value.
        assert_eq!(
            upstream_version(hyper::Version::HTTP_2),
            hyper::Version::HTTP_11
        );
        assert_eq!(
            upstream_version(hyper::Version::HTTP_3),
            hyper::Version::HTTP_11
        );
    }

    /// `Parts` as a front-end would produce them, with no `FrontEnd` involved:
    /// none of these tests should start a backend.
    fn parts(method: &str, target: &str, host: Option<&str>) -> hyper::http::request::Parts {
        let mut builder = Request::builder().method(method).uri(target);
        if let Some(host) = host {
            builder = builder.header(HOST, host);
        }
        builder.body(()).expect("a valid request").into_parts().0
    }

    fn param<'a>(request: &'a volucer_fcgi::Request, name: &str) -> &'a [u8] {
        request
            .params
            .iter()
            .find(|(key, _)| key.as_slice() == name.as_bytes())
            .map(|(_, value)| value.as_slice())
            .unwrap_or_else(|| panic!("{name} is missing from the environment"))
    }

    #[test]
    fn the_environment_carries_what_php_reads() {
        let request = to_cgi(
            &parts("GET", "/about?x=1", Some("example.test")),
            Vec::new(),
            &routing(),
            Some(8080),
            Some("10.0.0.5"),
        )
        .expect("a request that routes");

        assert_eq!(param(&request, "REQUEST_METHOD"), b"GET");
        assert_eq!(param(&request, "REQUEST_URI"), b"/about?x=1");
        assert_eq!(param(&request, "QUERY_STRING"), b"x=1");
        assert_eq!(param(&request, "SERVER_PROTOCOL"), b"HTTP/1.1");
        assert_eq!(param(&request, "REMOTE_ADDR"), b"10.0.0.5");
        assert_eq!(param(&request, "SERVER_NAME"), b"example.test");
        assert_eq!(param(&request, "SERVER_PORT"), b"8080");
        assert_eq!(param(&request, "HTTP_HOST"), b"example.test");
        assert_eq!(param(&request, "SCRIPT_NAME"), b"/index.php");
        assert_eq!(param(&request, "PATH_INFO"), b"/about");
        assert_eq!(param(&request, "GATEWAY_INTERFACE"), b"FastCGI/1.0");
        // The front controller is what serves an unrouted path, so PHP must be
        // told to run it rather than to 404 in the SAPI.
        assert_eq!(param(&request, "REDIRECT_STATUS"), b"200");
    }

    #[test]
    fn a_body_is_declared_to_the_backend() {
        let request = to_cgi(
            &parts("POST", "/submit", Some("example.test")),
            b"a=1&b=2".to_vec(),
            &routing(),
            Some(80),
            Some("127.0.0.1"),
        )
        .expect("a request that routes");

        // Without CONTENT_LENGTH PHP leaves php://input empty and never runs its
        // body parser, so this is the parameter that makes a POST work at all.
        assert_eq!(param(&request, "CONTENT_LENGTH"), b"7");
        assert_eq!(request.body, b"a=1&b=2");
    }

    #[test]
    fn a_request_without_a_host_falls_back_to_the_bound_port() {
        let request = to_cgi(
            &parts("GET", "/", None),
            Vec::new(),
            &routing(),
            Some(9090),
            Some("127.0.0.1"),
        )
        .expect("a request that routes");

        assert_eq!(param(&request, "SERVER_NAME"), b"localhost");
        assert_eq!(param(&request, "SERVER_PORT"), b"9090");
    }

    #[test]
    fn a_host_with_a_port_is_split_into_name_and_port() {
        assert_eq!(
            split_host(Some("example.test:8443"), Some(80)),
            ("example.test".to_string(), 8443)
        );
        assert_eq!(
            split_host(Some("example.test"), Some(80)),
            ("example.test".to_string(), 80)
        );
        assert_eq!(
            split_host(Some("[::1]:8443"), Some(80)),
            ("::1".to_string(), 8443)
        );
        assert_eq!(split_host(Some("[::1]"), Some(80)), ("::1".to_string(), 80));
        assert_eq!(split_host(None, Some(80)), ("localhost".to_string(), 80));
        assert_eq!(
            split_host(Some(""), Some(80)),
            ("localhost".to_string(), 80)
        );
    }

    /// An authority-only request names its site, which is what an `h2` or `h3` request looks like.
    ///
    /// `hyper` gives HTTP/1.1 a `Host` header; `h2` puts the name in `:authority` and converts it
    /// to `Uri::authority` *without* synthesising `Host`. So this is the shape every browser
    /// request over TLS reaches `prepare` in — and before `request_host` existed it read `None`
    /// and served the default site.
    #[test]
    fn an_authority_resolves_the_host_when_there_is_no_host_header() {
        let request = parts("GET", "https://a.test/whoami.txt", None);
        assert_eq!(request_host(&request.headers, &request.uri), Some("a.test"));

        // A port in the authority is kept here and stripped by `strip_port`/`split_host`, which
        // is where that decision already lives.
        let request = parts("GET", "https://a.test:8443/x", None);
        assert_eq!(
            request_host(&request.headers, &request.uri),
            Some("a.test:8443")
        );
    }

    /// `Host` wins when both are present, because that is the name a proxy rewrote.
    #[test]
    fn host_wins_over_the_authority_when_they_disagree() {
        let request = parts("GET", "https://proxy.internal/x", Some("a.test"));
        assert_eq!(request_host(&request.headers, &request.uri), Some("a.test"));
    }

    /// An HTTP/1.1 request with no authority and no `Host` still means "no name".
    #[test]
    fn a_request_with_neither_is_none() {
        let request = parts("GET", "/relative", None);
        assert_eq!(request_host(&request.headers, &request.uri), None);

        // An empty `Host` is "no name" rather than a site called "".
        let request = parts("GET", "/relative", Some(""));
        assert_eq!(request_host(&request.headers, &request.uri), None);
    }

    /// The backend is told the right `SERVER_NAME` from an authority, which is the bug's
    /// consequence one layer down: PHP builds URLs from this value.
    #[test]
    fn the_cgi_environment_names_the_authority_when_there_is_no_host_header() {
        let request = to_cgi(
            &parts("GET", "https://a.test/about", None),
            Vec::new(),
            &routing(),
            Some(443),
            Some("10.0.0.5"),
        )
        .expect("a request that routes");

        assert_eq!(param(&request, "SERVER_NAME"), b"a.test");
        assert_eq!(param(&request, "SERVER_PORT"), b"443");
        assert_eq!(param(&request, "HTTP_HOST"), b"a.test");
    }

    #[test]
    fn hop_by_hop_headers_are_not_forwarded() {
        let request = Request::builder()
            .method("POST")
            .uri("/submit")
            .header(HOST, "example.test")
            .header("Connection", "keep-alive")
            .header("Transfer-Encoding", "chunked")
            .header(CONTENT_TYPE, "application/json")
            .header("X-Custom", "yes")
            .body(())
            .expect("a valid request")
            .into_parts()
            .0;

        let built = to_cgi(
            &request,
            b"{}".to_vec(),
            &routing(),
            Some(80),
            Some("127.0.0.1"),
        )
        .expect("a request that routes");

        assert_eq!(param(&built, "HTTP_X_CUSTOM"), b"yes");
        // Content-Type keeps its CGI name; it is not a hop-by-hop header.
        assert_eq!(param(&built, "CONTENT_TYPE"), b"application/json");
        let names: Vec<&[u8]> = built.params.iter().map(|(key, _)| key.as_slice()).collect();
        assert!(
            !names.contains(&b"HTTP_CONNECTION".as_slice()),
            "Connection is hop-by-hop"
        );
        assert!(
            !names.contains(&b"HTTP_TRANSFER_ENCODING".as_slice()),
            "Transfer-Encoding is hop-by-hop"
        );
    }

    #[test]
    fn a_missing_script_is_reported_as_not_found() {
        let routing = Routing {
            document_root: PathBuf::from("a-directory-that-does-not-exist"),
            front_controller: None,
            forbidden_extensions: Vec::new(),
            ..Routing::default()
        };
        let err = to_cgi(
            &parts("GET", "/nope.php", Some("example.test")),
            Vec::new(),
            &routing,
            Some(80),
            Some("127.0.0.1"),
        )
        .expect_err("no script exists under that root");

        assert_eq!(err.status(), 404);
    }

    #[test]
    fn a_forbidden_path_is_reported_as_forbidden() {
        let routing = Routing {
            document_root: PathBuf::from("a-directory-that-does-not-exist"),
            front_controller: Some("index.php".to_string()),
            forbidden_extensions: vec![".htaccess".to_string()],
            ..Routing::default()
        };
        let err = to_cgi(
            &parts("GET", "/.htaccess", Some("example.test")),
            Vec::new(),
            &routing,
            Some(80),
            Some("127.0.0.1"),
        )
        .expect_err("the path names a forbidden extension");

        assert_eq!(err.status(), 403);
    }

    #[test]
    fn a_status_header_becomes_the_http_status_and_the_body_survives() {
        let response = volucer_fcgi::Response {
            stdout: b"Status: 404 Not Found\r\nContent-Type: text/plain\r\n\r\nmissing\n".to_vec(),
            ..volucer_fcgi::Response::default()
        };
        let built = from_cgi(
            response,
            &volucer_core::config::CompressionSetting::default(),
            &hyper::header::HeaderMap::new(),
        )
        .expect("a well-formed response");

        assert_eq!(built.status(), 404);
        assert_eq!(
            built
                .headers()
                .get(CONTENT_TYPE)
                .expect("content type is kept"),
            "text/plain"
        );
    }

    #[test]
    fn the_declared_length_is_the_body_that_is_sent() {
        // An application that declares a length it does not send would
        // desynchronise the connection, so the front-end's own count wins.
        let response = volucer_fcgi::Response {
            stdout: b"Content-Length: 9999\r\n\r\nshort".to_vec(),
            ..volucer_fcgi::Response::default()
        };
        let built = from_cgi(
            response,
            &volucer_core::config::CompressionSetting::default(),
            &hyper::header::HeaderMap::new(),
        )
        .expect("a well-formed response");

        assert_eq!(built.headers().get(CONTENT_LENGTH).expect("a length"), "5");
        assert_eq!(built.status(), 200, "no Status header means 200");
    }

    #[test]
    fn a_repeated_header_is_not_collapsed() {
        // `Set-Cookie` is the reason: two cookies are two headers, and folding
        // them into one corrupts both.
        let response = volucer_fcgi::Response {
            stdout: b"Set-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n".to_vec(),
            ..volucer_fcgi::Response::default()
        };
        let built = from_cgi(
            response,
            &volucer_core::config::CompressionSetting::default(),
            &hyper::header::HeaderMap::new(),
        )
        .expect("a well-formed response");

        let cookies: Vec<&str> = built
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().expect("valid UTF-8"))
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }

    #[test]
    fn a_backend_timeout_is_a_504_and_an_unreachable_backend_a_502() {
        let timeout = ServerError::WorkerProtocol {
            backend: "app".to_string(),
            source: volucer_worker::WorkerError::Timeout(Duration::from_secs(30)),
        };
        assert_eq!(map_server_error(timeout).status(), 504);

        let unreachable = ServerError::Misconfigured {
            backend: "fpm".to_string(),
            reason: "cannot connect".to_string(),
        };
        assert_eq!(map_server_error(unreachable).status(), 502);

        let busy = ServerError::NoWorker {
            backend: "app".to_string(),
        };
        assert_eq!(map_server_error(busy).status(), 503);
    }

    /// A deployment with no backends is not "busy": it has nothing to be busy with, and saying
    /// 503 would take a healthy node out of a load balancer's rotation because of a
    /// configuration that will not change until somebody edits it.
    #[test]
    fn a_static_only_deployment_is_a_500_and_not_the_503_a_full_pool_gets() {
        let static_only = map_server_error(ServerError::NoBackend);
        assert_eq!(static_only.status(), 500);
        assert_eq!(static_only.reason(), "Internal Server Error");
        // The page must name the real cause rather than borrowing "too many connections" from
        // the capacity variant, which is what made this unreadable.
        assert!(
            static_only.to_string().contains("no backend is configured"),
            "{static_only}"
        );
        assert!(
            !static_only.to_string().contains("too many connections"),
            "{static_only}"
        );
    }

    #[test]
    fn an_error_page_names_its_own_status() {
        // `None` for the front-end, which is the case a deployment with no `[server.error_pages]`
        // has — so this is the assertion that the plain page is unchanged by the feature.
        let response = error_response(&HttpError::BadGateway("worker died".to_string()), None);
        assert_eq!(response.status(), 502);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/plain; charset=utf-8"
        );
    }

    /// **A configured page replaces the body of its own status and nothing else.**
    ///
    /// The property an operator is buying: their `502` page is what a client sees, with the status
    /// preserved — a page that answered 200 would be an outage dressed as success — and a status they
    /// wrote no page for still gets the plain text.
    #[test]
    fn a_configured_error_page_replaces_the_body_and_keeps_the_status() {
        let dir = std::env::temp_dir().join(format!(
            "volucer-error-page-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        let page = dir.join("502.html");
        std::fs::write(&page, "<h1>the application is down</h1>").expect("write the page");

        let response = error_response(
            &HttpError::BadGateway("worker died".to_string()),
            Some(&page),
        );
        assert_eq!(response.status(), 502, "the status must not change");
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/html; charset=utf-8",
            "an operator's page is HTML, and saying text/plain would make a browser show the markup"
        );
        assert_eq!(
            response.headers().get(hyper::header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
            "a configured page is still an error a cache must not keep"
        );

        // **The renderer serves the page it is given, whatever the status.** Choosing *which* page
        // belongs to a status is `Reloaded::error_page`'s job — one lookup in one generation — and
        // duplicating it here would be a second place that could disagree. This asserts the split
        // rather than the lookup.
        let response = error_response(&HttpError::NotFound("/x".to_string()), Some(&page));
        assert_eq!(response.status(), 404);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/html; charset=utf-8",
            "the renderer does not second-guess the page it was handed"
        );

        // And with no page at all — the ordinary case — the plain text body is what is sent.
        let response = error_response(&HttpError::NotFound("/x".to_string()), None);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/plain; charset=utf-8",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A page that cannot be read must not turn a 502 into a 500.**
    ///
    /// The status is the answer and the body is decoration: a page deleted after `check` passed, or
    /// one an operator pointed at a directory, has to fall back to the plain page rather than become
    /// a second failure on the path that reports the first.
    #[test]
    fn an_unreadable_error_page_falls_back_to_the_plain_page() {
        let missing = std::env::temp_dir().join("volucer-no-such-error-page.html");
        let _ = std::fs::remove_file(&missing);
        let response = error_response(&HttpError::Overloaded, Some(&missing));
        assert_eq!(
            response.status(),
            503,
            "an unreadable page must not change the status the error means"
        );
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/plain; charset=utf-8",
        );

        // A directory is the second shape: it exists, so `metadata` succeeds, but reading it is not
        // a page. Refused by name rather than read.
        let dir = std::env::temp_dir().join(format!("volucer-error-dir-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let response = error_response(&HttpError::Overloaded, Some(&dir));
        assert_eq!(response.status(), 503);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/plain; charset=utf-8",
            "a directory is not a page"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **The fallback keeps every header the status earned, not just the status.**
    ///
    /// A `429` whose configured page is missing still owes the client a `Retry-After`: that header is
    /// the *status's* meaning, not the body's. Rebuilding the answer from nothing — which is what the
    /// fallback used to do — told the client to retry immediately against a bucket that was still
    /// empty, and dropped the `no-store` that stops a cache serving the refusal to everybody else.
    #[test]
    fn a_missing_page_keeps_the_headers_the_status_carries() {
        let missing = std::env::temp_dir().join("volucer-no-such-429-page.html");
        let _ = std::fs::remove_file(&missing);
        let limited = HttpError::RateLimited {
            key: volucer_core::KeyMode::Ip,
            retry_after: std::time::Duration::from_secs(42),
        };

        let response = error_response(&limited, Some(&missing));
        assert_eq!(response.status(), 429);
        assert_eq!(
            response.headers().get(hyper::header::RETRY_AFTER),
            Some(&HeaderValue::from_static("42")),
            "a 429 without `Retry-After` is a client that retries immediately, for ever"
        );
        assert_eq!(
            response.headers().get(hyper::header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
            "a cacheable refusal would be served to every other client"
        );
        assert_eq!(
            response.headers().get(CONTENT_TYPE).expect("content type"),
            "text/plain; charset=utf-8",
            "the body still falls back to the plain page"
        );
    }

    #[test]
    fn the_protocol_name_matches_the_cgi_spelling() {
        assert_eq!(protocol_name(hyper::Version::HTTP_10), "HTTP/1.0");
        assert_eq!(protocol_name(hyper::Version::HTTP_11), "HTTP/1.1");
        assert_eq!(protocol_name(hyper::Version::HTTP_2), "HTTP/2.0");
    }

    /// **A gRPC call that overran the body cap is `RESOURCE_EXHAUSTED`, not `INTERNAL`.**
    ///
    /// The body-cap branch sits above the gRPC mapping in `map_backend_failure`, and it has to: a client
    /// that sent too much is the only party who can act on it, and the gRPC spelling of "come back with
    /// less" is `RESOURCE_EXHAUSTED` — the specification's *retryable* code, and the same one the rate
    /// limiter already answers with.
    ///
    /// Reading the cap through `grpc_failure` instead would produce `INTERNAL`, which tells a gRPC
    /// client that the server failed and that retrying unchanged is futile. That is the wrong
    /// instruction twice over: the fault is the client's and the remedy is a smaller body.
    ///
    /// Asserted on the status, not on the presence of a `grpc-status` trailer, because both paths write
    /// trailers — the difference is entirely the code inside.
    #[test]
    fn an_oversized_grpc_body_is_resource_exhausted_rather_than_internal() {
        let body_too_large = || ServerError::WorkerProtocol {
            backend: "app".to_string(),
            source: volucer_worker::WorkerError::BodyTooLarge { limit: 1024 },
        };

        let mapped = map_backend_failure(body_too_large(), true);
        match &mapped {
            HttpError::Grpc { status, .. } => assert_eq!(
                *status,
                volucer_upstream::GrpcStatus::ResourceExhausted,
                "a gRPC body over the cap must be RESOURCE_EXHAUSTED (retryable), not INTERNAL: \
                 {mapped}"
            ),
            other => {
                panic!("a gRPC failure must travel in trailers, not as an HTTP status: {other}")
            }
        }
        assert_eq!(
            mapped.status(),
            200,
            "gRPC failures are HTTP 200 with a status in the trailers: {mapped}"
        );

        // The HTTP half on the same failure: still a `413`, which is what a plain client can read.
        let http = map_backend_failure(body_too_large(), false);
        assert_eq!(http.status(), 413, "{http}");
    }

    /// A body the transport already read is passed on, and counted against the same limit.
    ///
    /// The buffered arm exists for HTTP/3, which cannot hand over a stream. The risk it carries is
    /// that the limit is skipped because "the transport already capped it" — so this asserts the
    /// cap is applied here, by this function, whatever the caller did.
    #[tokio::test]
    async fn a_buffered_body_is_returned_whole_and_refused_over_the_limit() {
        let body = read_body(Payload::Buffered(Bytes::from_static(b"name=value")), 32)
            .await
            .expect("a body under the limit");
        assert_eq!(body, b"name=value");

        let err = read_body(Payload::Buffered(Bytes::from_static(b"0123456789")), 9)
            .await
            .expect_err("one byte over the limit");
        assert_eq!(err.status(), 413);
    }

    /// The boundary is inclusive, and it is asserted rather than assumed: a limit that refused a
    /// body of exactly `max_body_bytes` would break every upload sized to the documented maximum.
    #[tokio::test]
    async fn a_buffered_body_of_exactly_the_limit_is_accepted() {
        let body = read_body(Payload::Buffered(Bytes::from_static(b"0123456789")), 10)
            .await
            .expect("a body of exactly the limit");
        assert_eq!(body.len(), 10);
    }

    /// The streamed arm's counting loop, driven with a body a test can build.
    ///
    /// `read_body` cannot be reached with a real `Incoming` outside a connection, so the loop is
    /// exercised through `drain` — the same code, given a body that yields frames on demand. Two
    /// frames rather than one, because the bug this guards against is a limit checked per-frame
    /// instead of cumulatively, which a single frame cannot tell apart from a correct check.
    #[tokio::test]
    async fn a_streamed_body_is_refused_when_the_frames_exceed_the_limit_together() {
        let body = Full::new(Bytes::from_static(b"12345"));
        assert_eq!(drain(body, 5).await.expect("exactly the limit"), b"12345");

        let body = Frames(vec![b"123".as_slice().into(), b"456".as_slice().into()]);
        let err = drain(body, 5)
            .await
            .expect_err("six bytes over a limit of five");
        assert_eq!(err.status(), 413);
    }

    /// A body made of the frames it was given, for the tests above.
    ///
    /// Written here rather than taken from `http-body-util` because the only thing needed is "yield
    /// these data frames in order", and a dependency added for three lines of test scaffolding is a
    /// dependency in every future audit.
    struct Frames(Vec<Bytes>);

    impl Body for Frames {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, Self::Error>>>
        {
            let this = &mut *self;
            std::task::Poll::Ready(if this.0.is_empty() {
                None
            } else {
                let data = this.0.remove(0);
                Some(Ok(hyper::body::Frame::data(data)))
            })
        }
    }
}

#[test]
fn the_two_front_ends_default_to_the_same_body_limit() {
    // The property the config key exists for: one answer, whichever protocol a request arrived on.
    // These are two independent `Default` impls in two crates, so nothing but this assertion stops
    // them drifting — and a drift would be invisible, because it would only show as one protocol
    // accepting an upload the other refuses.
    assert_eq!(
        HttpLimits::default().max_body_bytes,
        volucer_core::config::DEFAULT_MAX_BODY_BYTES
    );
    assert_eq!(
        volucer_core::config::DEFAULT_MAX_BODY_BYTES,
        32 * 1024 * 1024
    );
}

/// The registry a drain depends on, tested without a socket.
///
/// These are the three properties the drain's correctness rests on: a token registered *after* the
/// stop is asked has already been cancelled (so the race at the accept boundary cannot lose a
/// connection), forgetting one connection leaves its siblings, and `cancel_all` reaches every one.
#[test]
fn a_connection_registered_after_the_stop_is_already_cancelled() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let (first, first_token) = registry.register(&stopping);
    assert!(!first_token.is_cancelled());

    // The stop lands between accepting this connection and spawning its task.
    stopping.store(true, Ordering::SeqCst);
    let (second, second_token) = registry.register(&stopping);

    assert!(
        second_token.is_cancelled(),
        "a connection admitted during a stop must be told to finish immediately, or the drain \
         waits for a request it will never serve"
    );
    assert_eq!(registry.open_count(), 2, "both are tracked whoever stops");

    registry.forget(first);
    registry.forget(second);
}

#[test]
fn forgetting_one_connection_leaves_its_siblings_tracked() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let (first, _first_token) = registry.register(&stopping);
    let (_second, _second_token) = registry.register(&stopping);
    registry.forget(first);
    registry.forget(first);

    assert_eq!(
        registry.open_count(),
        1,
        "forgetting is idempotent and must not remove a sibling"
    );
}

#[test]
fn cancel_all_reaches_every_open_connection() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let tokens: Vec<_> = (0..3).map(|_| registry.register(&stopping).1).collect();
    registry.cancel_all();

    for (index, token) in tokens.iter().enumerate() {
        assert!(token.is_cancelled(), "connection {index} was not cancelled");
    }
}

/// The drain budget is a documented default, not an accident of a derived `Default`.
///
/// `ListenerSettings` lost its `#[derive(Default)]` for exactly this: a derived default would give
/// the drain a zero budget, so every connection would be abandoned the instant a stop arrived —
/// which is the bug the field exists to fix, reintroduced in the tests that should catch it.
#[test]
fn a_default_settings_drains_instead_of_abandoning() {
    assert_eq!(
        ListenerSettings::default().shutdown_timeout,
        std::time::Duration::from_millis(volucer_core::config::DEFAULT_SHUTDOWN_TIMEOUT_MS)
    );
    assert!(
        !ListenerSettings::default().shutdown_timeout.is_zero(),
        "a zero budget means a stop truncates every in-flight response"
    );
}

/// The drain waits for a connection that finishes inside its budget.
///
/// The registry is shrunk by a second thread after a delay the test controls, which is exactly the
/// shape of a live connection completing: the drain must still be waiting when it happens, and must
/// return as soon as the last one goes rather than burning the full budget.
#[test]
fn the_drain_returns_as_soon_as_the_last_connection_finishes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = Arc::new(ConnectionRegistry::new());
    let stopping = AtomicBool::new(false);
    let (id, _token) = registry.register(&stopping);

    let finisher = {
        let registry = Arc::clone(&registry);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            registry.forget(id);
        })
    };

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_secs(30)));
    let waited = started.elapsed();
    finisher.join().expect("the finisher thread");

    assert!(
        waited >= Duration::from_millis(120),
        "the drain returned before the connection finished: it does not actually wait"
    );
    assert!(
        waited < Duration::from_secs(5),
        "the drain burned its whole budget after the last connection finished: {waited:?}"
    );
    assert_eq!(registry.open_count(), 0, "the connection was forgotten");
}

/// A drain with nothing to wait for returns immediately, and cancels nothing it does not have.
#[test]
fn an_empty_drain_returns_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_secs(30)));

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "an idle listener must not hold a stop for its whole budget"
    );
}

/// A zero budget returns immediately even with a connection still open — the deliberate opt-out.
///
/// This is the one case where a truncated response is the chosen outcome, so the assertion is that
/// the drain does *not* wait: a deployment that asks for an instant recycle and then waits thirty
/// seconds would have a setting that does nothing.
#[test]
fn a_zero_budget_does_not_wait() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);
    let (_id, _token) = registry.register(&stopping);

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::ZERO));

    assert!(
        started.elapsed() < Duration::from_millis(200),
        "a zero budget must not wait for connections it has decided to abandon"
    );
    assert_eq!(
        registry.open_count(),
        1,
        "the test's own connection is still registered — the drain does not remove entries, the \
         connection task does"
    );
}

/// The deadline is honoured: an unresponsive connection does not hold the stop for ever.
#[test]
fn a_connection_that_never_finishes_hits_the_deadline() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);
    let (_id, token) = registry.register(&stopping);

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_millis(150)));
    let waited = started.elapsed();

    assert!(
        waited >= Duration::from_millis(150),
        "the drain gave up before its deadline: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "the drain overran its deadline badly: {waited:?}"
    );
    assert!(
        token.is_cancelled(),
        "the connection was asked to finish before the deadline was waited out"
    );
}
