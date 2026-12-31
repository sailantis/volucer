use super::*;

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
    /// The user `[basic_auth]` admitted at the handshake, reported with every event.
    pub remote_user: Option<String>,
    /// The client certificate the TLS handshake verified, when one was presented.
    pub client_cert: Option<volucer_worker::message::ClientCert>,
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
    /// Whether the request arrived without TLS, for the same-origin `Origin` check.
    pub cleartext: bool,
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
pub(super) async fn splice(
    tunnel: Tunnel,
    stop: tokio_util::sync::CancellationToken,
    stats: Arc<HttpStats>,
) {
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

    // A message is dispatched on its own task so the loop keeps writing registry frames and
    // liveness pings while a worker answers. At most one is in flight, which keeps replies in the
    // order the client sent the messages; more client frames wait in the socket until it returns.
    let (reply_tx, mut reply_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<volucer_websocket::Frame>>();
    let mut in_flight = 0usize;
    // When the client last sent any frame, and when the outstanding ping was written. A pong
    // resets `last_received`; a ping that goes unanswered for one interval closes the connection,
    // which is what detects a NAT that silently dropped the flow.
    let mut last_received = tokio::time::Instant::now();
    let mut ping_sent: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            // The drain first, so a shutting-down deployment closes deliberately rather than
            // discovering a dead socket. `1001` is a code a client is expected to reconnect after.
            () = stop.cancelled() => {
                let _ = writer.close(volucer_websocket::CloseCode::GoingAway).await;
                return Ok(volucer_websocket::conn::Closed::server(volucer_websocket::CloseCode::GoingAway.as_u16()));
            }
            // The answer to the client message being dispatched.
            reply = reply_rx.recv() => {
                in_flight = in_flight.saturating_sub(1);
                if let Some(Some(frame)) = reply {
                    writer.write(&frame).await.map_err(to_io)?;
                }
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
                let interval = ping.unwrap_or_default();
                if in_flight > 0 {
                    // The client's frames (including a pong) are not read while a message is
                    // being dispatched, so a ping timeout here would blame the client for the
                    // server's own handler. Treat the connection as active and skip the probe.
                    last_received = tokio::time::Instant::now();
                    ping_sent = None;
                } else if ping_sent.is_some_and(|sent| sent.elapsed() >= interval) {
                    // The previous ping went unanswered for a whole interval: the peer is gone.
                    let _ = writer
                        .close(volucer_websocket::CloseCode::GoingAway)
                        .await;
                    return Ok(volucer_websocket::conn::Closed::server(
                        volucer_websocket::CloseCode::GoingAway.as_u16(),
                    ));
                } else if ping_sent.is_none() && last_received.elapsed() >= interval {
                    writer.ping(b"volucer").await.map_err(to_io)?;
                    ping_sent = Some(tokio::time::Instant::now());
                }
            }
            // A frame from the client. Not read while a message is still being dispatched: the
            // socket buffers it, and reading a second one would let two replies reorder.
            frame = reader.read(), if in_flight == 0 => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        // RFC 6455 §7.1.7: the failing side sends a Close naming the reason
                        // before dropping the socket, when the socket can still be written.
                        if err.is_writable() {
                            let _ = writer.close(err.close_code()).await;
                            return Ok(volucer_websocket::conn::Closed::server(
                                err.close_code().as_u16(),
                            ));
                        }
                        return Err(to_io(err));
                    }
                };
                last_received = tokio::time::Instant::now();
                ping_sent = None;
                match frame {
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
                    // A pong is the answer to a probe this server wrote; `last_received` above
                    // already records that it arrived and clears the outstanding ping.
                    Some(volucer_websocket::Frame::Pong(_)) => {}
                    Some(volucer_websocket::Frame::Text(payload)) => {
                        in_flight += 1;
                        let route = Arc::clone(route);
                        let tx = reply_tx.clone();
                        tokio::spawn(async move {
                            let reply = dispatch_websocket_event(
                                &route,
                                volucer_worker::message::WsKind::Message,
                                false,
                                Some(payload),
                            )
                            .await;
                            let _ = tx.send(reply);
                        });
                    }
                    Some(volucer_websocket::Frame::Binary(payload)) => {
                        in_flight += 1;
                        let route = Arc::clone(route);
                        let tx = reply_tx.clone();
                        tokio::spawn(async move {
                            let reply = dispatch_websocket_event(
                                &route,
                                volucer_worker::message::WsKind::Message,
                                true,
                                Some(payload),
                            )
                            .await;
                            let _ = tx.send(reply);
                        });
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
            route.remote_user.as_deref(),
            route.client_cert.as_ref(),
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
        1002 => Some(CloseCode::Protocol),
        1007 => Some(CloseCode::InvalidPayload),
        1008 => Some(CloseCode::Policy),
        1009 => Some(CloseCode::TooBig),
        1011 => Some(CloseCode::Internal),
        1003 | 1010 | 1012..=1014 => Some(CloseCode::Normal),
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
/// - **The version is HTTP/2 or HTTP/3.** Both carry `:protocol`; HTTP/3's extended `CONNECT` is
///   the same RFC 8441 shape. Over HTTP/1.1 a `CONNECT` means the same tunnel request, and the
///   `:protocol` extension cannot have come from a header ? so accepting one would be inventing a
///   protocol that no client speaks.
pub(super) fn is_websocket_connect(parts: &hyper::http::request::Parts) -> bool {
    parts.method == hyper::Method::CONNECT
        && matches!(
            parts.version,
            hyper::Version::HTTP_2 | hyper::Version::HTTP_3
        )
        && parts
            .extensions
            .get::<hyper::ext::Protocol>()
            .is_some_and(|protocol| protocol.as_str().eq_ignore_ascii_case("websocket"))
}

/// Whether two origins are the same scheme, host and effective port. Schemes and hosts compare
/// case-insensitively and a missing port takes the scheme's default.
fn same_origin(allowed: &str, actual: &str) -> bool {
    fn default_port(scheme: Option<&str>) -> Option<u16> {
        match scheme {
            Some("http") => Some(80),
            Some("https") => Some(443),
            _ => None,
        }
    }
    let Ok(allowed) = allowed.parse::<hyper::Uri>() else {
        return false;
    };
    let Ok(actual) = actual.parse::<hyper::Uri>() else {
        return false;
    };
    let (Some(allowed_auth), Some(actual_auth)) = (allowed.authority(), actual.authority()) else {
        return false;
    };
    if allowed.scheme_str().is_none() || actual.scheme_str().is_none() {
        return false;
    }
    allowed
        .scheme_str()
        .unwrap()
        .eq_ignore_ascii_case(actual.scheme_str().unwrap())
        && allowed_auth.host().eq_ignore_ascii_case(actual_auth.host())
        && allowed_auth
            .port_u16()
            .or_else(|| default_port(allowed.scheme_str()))
            == actual_auth
                .port_u16()
                .or_else(|| default_port(actual.scheme_str()))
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
pub(super) async fn websocket_upgrade(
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

    // 1b. Cross-site WebSocket hijacking: a browser attaches the victim's cookies to the handshake,
    // so a page on another origin must not be allowed to open this endpoint. Non-browser clients
    // send no Origin and are not affected; when an Origin is present it must be allowed.
    if let Some(origin) = parts.headers.get(hyper::header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        let allowed = if config.origins.is_empty() {
            request_host(&parts.headers, &parts.uri).is_some_and(|host| {
                let scheme = if transport.cleartext { "http" } else { "https" };
                same_origin(&format!("{scheme}://{host}"), origin)
            })
        } else {
            config
                .origins
                .iter()
                .any(|allowed| same_origin(allowed, origin))
        };
        if !allowed {
            return Err(HttpError::WebSocket(Box::new(
                volucer_websocket::HandshakeError::ForbiddenOrigin {
                    origin: origin.to_string(),
                },
            )));
        }
    }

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
    // **An RFC 8441 switch is a `200`, not a `101`.** `Connection:` and `Upgrade:` are required on
    // an HTTP/1.1 `101` and forbidden on HTTP/2/3; `hyper` strips them for h2 itself, `h3` sends
    // the map verbatim, so the extended-CONNECT answer removes them here.
    if transport.extended_connect {
        headers.remove(hyper::header::CONNECTION);
        headers.remove(hyper::header::UPGRADE);
    }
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
        remote_user: parts
            .extensions
            .get::<RemoteUser>()
            .map(|remote| remote.user.clone()),
        client_cert: parts
            .extensions
            .get::<volucer_worker::message::ClientCert>()
            .cloned(),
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

#[cfg(test)]
mod tests {
    use super::is_websocket_connect;

    fn connect(version: hyper::Version) -> hyper::http::request::Parts {
        let mut request = hyper::Request::builder()
            .method(hyper::Method::CONNECT)
            .version(version)
            .uri("https://example.test/ws")
            .body(())
            .expect("a CONNECT request");
        request
            .extensions_mut()
            .insert(hyper::ext::Protocol::from_static("websocket"));
        request.into_parts().0
    }

    #[test]
    fn an_extended_connect_is_recognised_on_http_2_and_http_3_and_not_on_http_1() {
        assert!(is_websocket_connect(&connect(hyper::Version::HTTP_2)));
        assert!(
            is_websocket_connect(&connect(hyper::Version::HTTP_3)),
            "HTTP/3 carries the same RFC 8441 extended CONNECT"
        );
        assert!(!is_websocket_connect(&connect(hyper::Version::HTTP_11)));
    }
}
