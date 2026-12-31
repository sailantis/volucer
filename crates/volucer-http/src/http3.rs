//! HTTP/3 over QUIC: its own UDP listener, its own transport, the *same* request path.
//!
//! # Why this module exists at all
//!
//! `hyper` has no HTTP/3 and is not getting one — HTTP/3 is QUIC, and QUIC is a different
//! transport rather than a different framing layer. So this is the one place in volucer where a
//! second protocol implementation runs, and it is deliberately the *only* one: everything below the
//! listener — site resolution, the rate limit, the static layer, the CGI translation, the
//! dispatcher, the access log, the metrics — is [`crate::listener`]'s and is not duplicated here.
//! A request that arrives over QUIC becomes a [`Request<Payload>`] and reaches the same `prepare`,
//! the same `upstream`, the same `to_cgi`.
//!
//! # What differs, and what does not
//!
//! | | TCP (`h1`/`h2`) | QUIC (`h3`) |
//! |---|---|---|
//! | TLS | optional (`[server.tls]`) | mandatory, TLS 1.3 only |
//! | ALPN | `[server.tls].alpn` | `h3`, fixed |
//! | Request body | streamed; unbounded for an origin | buffered, capped at `max_body_bytes` |
//! | Response body | streamed | streamed |
//! | `Date` | added by `hyper` | added here |
//! | Reuse | keep-alive, sequential | multiplexed, concurrent streams |
//!
//! The buffered request body is the one difference an application can see, and it is documented
//! rather than left to be discovered: a QUIC request stream is read by the application, and holding
//! one across the `spawn_blocking` the CGI path needs is not possible. The send direction still
//! streams, so SSE and large downloads are unaffected.
//!
//! # The two ways this can be made to crash, and what stops each
//!
//! 1. **A TLS-1.2-capable QUIC config.** `quinn-proto` unwraps the version check in
//!    `rustls::quic::ServerConnection::new`, so such a config panics a runtime worker on the first
//!    handshake. [`server_config`] builds TLS 1.3 only, and [`Http3Listener::bind`] proves it by
//!    making that same call eagerly — a regression becomes a startup refusal with a sentence.
//! 2. **`h3`'s unbounded header section.** Upstream defaults `max_field_section_size` to
//!    `VarInt::MAX`, which is hyperium/h3#379. [`connection_builder`] sets it from configuration,
//!    with the advisory named at the line so a future reader cannot "simplify" it back.

#![cfg(feature = "http3")]

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::{Buf, Bytes};
use http_body_util::BodyExt;
use hyper::Response;
use std::future::Future;
use volucer_core::config::{Http3Config, TlsConfig};
use volucer_server::Dispatcher;

use crate::error::{HttpError, Result};
use crate::listener::{
    handle_http3, pre_body_checks, serve_websocket, FrontEnd, HttpLimits, HttpShutdown, HttpStats,
    ListenerSettings, Payload, PreChecked, ReloadHandles, ResponseBody, Tunnel3,
};

/// The ALPN identifier HTTP/3 is negotiated with.
///
/// A constant rather than configuration: RFC 9114 §3.1 defines it, and a deployment that could
/// rename it could not talk to any browser. `[server.tls].alpn` describes the TCP socket, and
/// `validate_http3` refuses `h3` there by name.
const ALPN_H3: &[u8] = b"h3";

/// How long the accept loop waits before the shutdown flag is checked again. The same 200 ms the
/// TCP listener uses, for the same reason: a signal stream would be the only reason to pull one in.
const ACCEPT_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// How long teardown waits for in-flight requests, so a browser mid-page-load is not reset.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The rustls server configuration for QUIC.
///
/// **This is the function the feature's safety rests on, and it deliberately does not call
/// `crate::tls::server_config`.** That function honours `[server.tls].min_version`, which defaults
/// to `"1.2"` — and a QUIC config that permits TLS 1.2 is not a downgrade, it is a panic:
/// `quinn-proto`'s `QuicServerConfig::start_session` calls
/// `rustls::quic::ServerConnection::new(..).unwrap()`, and the version check lives there.
/// `QuicServerConfig::try_from` does **not** check it — a TLS-1.2-only config converts
/// successfully — so the obvious implementation would bind the socket and then crash a worker per
/// handshake.
///
/// The versions are therefore stated as TLS 1.3 and nothing else. The resolver is the same
/// [`crate::tls::SniResolver`] the TCP listener holds, so per-site certificates, ACME issuance and
/// the reload path all reach this listener unchanged.
pub fn server_config(
    resolver: Arc<crate::tls::SniResolver>,
    tls: &TlsConfig,
    config_dir: &std::path::Path,
) -> Result<Arc<quinn::rustls::ServerConfig>> {
    // `builder_with_protocol_versions` panics without an installed provider. A missing one is a
    // programming error rather than a configuration one, and defaulting here would silently pick a
    // provider the rest of the process is not using — the two-provider bug `one_rustls.rs` exists
    // to refuse.
    if quinn::rustls::crypto::CryptoProvider::get_default().is_none() {
        return Err(HttpError::Tls {
            reason: "no rustls crypto provider is installed; HTTP/3 must use the same one the TCP \
                     listener uses, so call `tls::install_crypto_provider` at startup"
                .to_string(),
        });
    }

    // The same client-certificate verifier the TCP listener uses: an mTLS mode on one front end
    // and not the other would be a deployment that is authenticated over TCP and anonymous over
    // QUIC.
    let builder = quinn::rustls::ServerConfig::builder_with_protocol_versions(&[
        &quinn::rustls::version::TLS13,
    ]);
    let builder =
        match crate::tls::client_cert_verifier(tls, config_dir, "server.tls").map_err(|source| {
            HttpError::Tls {
                reason: source.to_string(),
            }
        })? {
            Some(verifier) => builder.with_client_cert_verifier(verifier),
            None => builder.with_no_client_auth(),
        };
    let mut server = builder.with_cert_resolver(resolver);

    server.alpn_protocols = vec![ALPN_H3.to_vec()];
    // 0-RTT is deliberately **off**. `quinn` supports it, but replay becomes a property of the
    // application, and a PHP or Rack application is not written for that. Left as a later decision
    // with its own plan rather than enabled by an upgrade.
    server.max_early_data_size = 0;

    Ok(Arc::new(server))
}

/// The `quinn` transport settings for one deployment.
///
/// `TransportConfig::default()` is QUIC's recommended set (RFC 9308), so only what a deployment can
/// state is replaced. `max_concurrent_bidi_streams` is deliberately left at `quinn`'s 100: it
/// bounds how many requests one browser may have in flight on one connection, and lowering it would
/// serialise a page's asset loads — the exact cost HTTP/3 exists to recover on a lossy link.
fn transport_config(http3: &Http3Config) -> Result<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    let idle = quinn::IdleTimeout::try_from(http3.idle_timeout()).map_err(|_| HttpError::Tls {
        reason: format!(
            "server.http3.idle_timeout is {}, which is beyond what a QUIC varint can express",
            http3.idle_timeout
        ),
    })?;
    transport.max_idle_timeout(Some(idle));
    Ok(transport)
}

/// The `h3` settings for one deployment.
///
/// **`max_field_section_size` is set from configuration and must never be left at the crate's
/// default.** `h3` 0.0.8 defaults it to `VarInt::MAX`, which is hyperium/h3#379: a `HEADERS` frame
/// of one-byte static-table references decodes into a `HeaderMap` with thousands of entries, so a
/// small request allocates a large one. RFC 9114 §4.2.2 charges each decoded field at least 32
/// bytes against this budget, and `qpack::decode_stateless` rejects a section that exceeds it
/// *before* the fields are materialised — so this number is what makes the mitigation real rather
/// than advisory.
fn connection_builder(http3: &Http3Config) -> h3::server::Builder {
    let mut builder = h3::server::builder();
    builder.max_field_section_size(u64::from(http3.max_field_section_size));
    // **RFC 8441 over HTTP/3.** `h3` advertises `SETTINGS_ENABLE_CONNECT_PROTOCOL` when this is set,
    // which is what tells a client the extended `CONNECT` is on offer. The handshake itself needs
    // nothing else: `h3` hands the application the request stream for *every* request, so a `CONNECT`
    // that Volucer grants is served by the same frame loop an HTTP/1.1 upgrade is ? see
    // `handle_http3`'s switch branch.
    builder.enable_extended_connect(true);
    // Grease is left at the crate's default (`true`): it is the mechanism that keeps a future
    // extension from being assumed absent because nobody ever sent one, and turning it off is a
    // debugging aid rather than a deployment option.
    builder
}

/// Prove a QUIC TLS config is usable by making the call `quinn` would make later.
///
/// `rustls::ServerConfig` keeps its version list private, so it cannot be read back. What can be
/// done is exactly what the first handshake does — build a `rustls::quic::ServerConnection` — which
/// is where a TLS-1.2-only config fails. Doing it here turns a per-connection panic inside `quinn`
/// into one startup error naming the cause.
fn assert_tls13_usable(server: &Arc<quinn::rustls::ServerConfig>) -> Result<()> {
    // The parameter block is empty on purpose: this probe is only after the version check, and
    // `quinn` builds the real block per session.
    quinn::rustls::quic::ServerConnection::new(
        Arc::clone(server),
        quinn::rustls::quic::Version::V1,
        Vec::new(),
    )
    .map_err(|err| HttpError::Tls {
        reason: format!(
            "the HTTP/3 TLS configuration is unusable: {err}. QUIC requires TLS 1.3, and a config \
             built from `[server.tls].min_version = \"1.2\"` fails here — which is why this \
             listener builds its own config instead of reusing the TCP one"
        ),
    })?;
    Ok(())
}

/// A bound QUIC listener, ready to be run.
pub struct Http3Listener {
    endpoint: quinn::Endpoint,
    /// The shared request path. The same type the TCP listener uses, so nothing below this module
    /// knows which transport a request arrived on.
    front_end: Arc<FrontEnd>,
    h3: Arc<h3::server::Builder>,
    max_body_bytes: usize,
    max_connections: usize,
    shutdown: HttpShutdown,
}

impl Http3Listener {
    /// Bind the UDP socket and build everything a connection needs.
    ///
    /// Everything that can be refused is refused **before the socket is bound**: a missing TLS
    /// table, a config that would panic `quinn`, an idle timeout QUIC cannot express. A listener
    /// that binds first and fails afterwards reports a port as up that never answers — and a
    /// service manager restarting on failure then takes and releases the port in a loop.
    pub fn bind(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        let socket =
            std::net::UdpSocket::bind(parse_udp(address)?).map_err(|source| HttpError::Bind {
                address: address.to_string(),
                source,
            })?;
        Self::bind_socket(socket, address, dispatcher, handles, limits, settings)
    }

    /// Bind an already-constructed UDP socket, for a worker that inherits or reserves one.
    ///
    /// The same listener as [`Http3Listener::bind`] except that it does not create the socket:
    /// a prefork worker binds its own `SO_REUSEPORT` socket (or adopts an inherited one) on an
    /// address the supervisor reserved, so the port is owned once and the kernel spreads
    /// connections across the workers.
    pub fn bind_socket(
        socket: std::net::UdpSocket,
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        let Some(http3) = settings.tls.and_then(|tls| tls.config.server.http3.clone()) else {
            return Err(HttpError::Tls {
                reason: "no [server.http3] table was supplied, so there is nothing to bind"
                    .to_string(),
            });
        };
        let Some(tls_settings) = settings.tls else {
            return Err(HttpError::Tls {
                reason: "[server.http3] needs [server.tls]: QUIC is TLS 1.3 with no cleartext \
                         mode, so the listener has no certificate to present"
                    .to_string(),
            });
        };
        let Some(resolver) = handles.tls.clone() else {
            return Err(HttpError::Tls {
                reason: "[server.http3] needs [server.tls]: QUIC is TLS 1.3 with no cleartext \
                         mode, so the listener has no certificate to present"
                    .to_string(),
            });
        };
        let Some(server_tls) = tls_settings.config.server.tls.as_ref() else {
            return Err(HttpError::Tls {
                reason: "[server.http3] needs [server.tls]: QUIC is TLS 1.3 with no cleartext \
                         mode, so the listener has no certificate to present"
                    .to_string(),
            });
        };

        // **The eager TLS 1.3 assertion.** `server_config` builds a 1.3-only config, so this cannot
        // fail for the reason the trap describes — which is exactly why it is asserted: it is what
        // turns "somebody edited the version list" into a startup refusal rather than a panic
        // inside `quinn` on the first handshake.
        let rustls_config =
            server_config(Arc::clone(&resolver), server_tls, tls_settings.config_dir)?;
        assert_tls13_usable(&rustls_config)?;

        let transport = Arc::new(transport_config(&http3)?);
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::clone(&rustls_config))
            .map_err(|_| HttpError::Tls {
                reason: "this rustls provider has no AES-128-GCM suite, so it cannot encrypt a \
                         QUIC Initial packet — the suite QUIC requires by specification"
                    .to_string(),
            })?;
        let mut quic_config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        quic_config.transport_config(transport);

        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(quic_config),
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })?;
        let bound = endpoint.local_addr().map_err(|source| HttpError::Bind {
            address: address.to_string(),
            source,
        })?;

        // The snapshot-holder, **registered** so a reload reaches this listener as well as every
        // other one. Without `register`, a `SIGHUP` would move the TCP front-ends and leave this
        // one serving the configuration it started with — the one-protocol-only reload bug the
        // shared registry exists to prevent.
        let grpc_grants = if handles.grpc_grants.is_empty() {
            dispatcher.grpc_grants()
        } else {
            Arc::clone(&handles.grpc_grants)
        };
        let mut generation = volucer_watch::Reloaded::from_sites_with_sendfile(
            handles.shared.sites(),
            Some(bound.port()),
            grpc_grants,
            handles.error_pages.clone(),
            handles.sendfile.clone(),
        );
        // **The cache, when this deployment configured one.** Both halves move together, so this listener either has a
        // policy and the stores it names or has neither — the same rule the TCP listener follows, and the reason both
        // are taken from `handles` rather than built per listener.
        if let Some((cache, pools)) = &handles.cache {
            generation = generation.with_cache(
                cache.clone(),
                std::sync::Arc::clone(pools),
                handles.registry.generation(),
            );
        }
        let state = Arc::new(volucer_watch::Swappable::new(generation));
        handles
            .registry
            .register(volucer_watch::RegisteredFrontEnd::new(
                Arc::clone(&state),
                Some(bound.port()),
            ));

        let front_end = Arc::new(FrontEnd::new(
            dispatcher,
            Arc::clone(&handles.registry),
            state,
            Some(resolver),
            limits,
            // QUIC always has a port: it is a UDP socket, so `LocalAddress` is fully populated and
            // the two absences that a unix socket has cannot occur here.
            crate::listener::LocalAddress {
                port: Some(bound.port()),
                // `None`: a redirect is a cleartext answer and QUIC has no cleartext. The value is
                // never read on this path, and passing the TCP listener's would be a number with no
                // meaning here.
                https_port: None,
            },
            Arc::clone(&handles.observe),
            Arc::clone(&handles.client_ip),
            Arc::clone(&handles.rate_limit),
            Arc::clone(&handles.access),
            // `None`: this listener's own responses must not advertise the endpoint they arrived
            // on. A client already speaking HTTP/3 has nothing to learn from `Alt-Svc`.
            None,
            // The same budget the TCP listener drains with: a stop is one signal and has one
            // deadline, whichever transport a given connection arrived on.
            settings.shutdown_timeout,
        ));

        let shutdown = front_end.shutdown_handle();
        Ok(Http3Listener {
            endpoint,
            front_end,
            h3: Arc::new(connection_builder(&http3)),
            max_body_bytes: limits.max_body_bytes,
            max_connections: http3.max_connections,
            shutdown,
        })
    }

    /// The address actually bound, which matters when port 0 was requested.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.endpoint
            .local_addr()
            .map_err(|source| HttpError::Bind {
                address: "<http3>".to_string(),
                source,
            })
    }

    /// The `Alt-Svc` value this endpoint should be advertised as.
    ///
    /// Built from the **bound** port rather than the configured string, so a deployment that asked
    /// for port 0 advertises the endpoint that exists.
    pub fn alt_svc(&self) -> String {
        let port = self.endpoint.local_addr().map(|a| a.port()).unwrap_or(0);
        format!("h3=\":{port}\"; ma=86400")
    }

    /// Statistics, for logging.
    pub fn stats(&self) -> Arc<HttpStats> {
        self.front_end.stats()
    }

    /// A handle that stops the listener from another thread.
    pub fn shutdown_handle(&self) -> HttpShutdown {
        self.shutdown.clone()
    }

    /// Accept QUIC connections until the shutdown flag is set.
    pub async fn run(self) -> Result<()> {
        let Http3Listener {
            endpoint,
            front_end,
            h3,
            max_body_bytes,
            max_connections,
            shutdown,
        } = self;

        while !shutdown.is_shutting_down() {
            // The poll boundary is also where the shutdown flag is observed: `accept()` itself has
            // no way to be interrupted, and adding a signal stream just for that would be the only
            // reason to pull one in.
            let Some(incoming) = tokio::time::timeout(ACCEPT_POLL, endpoint.accept())
                .await
                .ok()
                .flatten()
            else {
                // No connection in this window, which is the normal idle state. The loop re-reads
                // the flag, which is the whole purpose of the poll.
                continue;
            };

            let remote = incoming.remote_address();
            let active = front_end.connections().fetch_add(1, Ordering::Relaxed) + 1;
            if active > max_connections {
                front_end.rejected().fetch_add(1, Ordering::Relaxed);
                front_end.connections().fetch_sub(1, Ordering::Relaxed);
                tracing::warn!(
                    %remote,
                    active,
                    max_connections,
                    "refusing an HTTP/3 connection: at the limit"
                );
                // `refuse` sends a CONNECTION_CLOSE, so the client learns to stop. Dropping an
                // `Incoming` silently leaves it retrying the handshake.
                incoming.refuse();
                continue;
            }

            // The per-IP ceiling applies to QUIC as well as TCP: the peer address is available
            // before the handshake, and a client that can open hundreds of QUIC connections is
            // the same capacity problem as one that can open hundreds of TCP ones. Refused
            // connections get the same rate-limited log as the TCP accept loop.
            let per_ip_limit = front_end.limits().max_connections_per_ip;
            let peer_guard = if per_ip_limit != 0 {
                match front_end
                    .peer_connections()
                    .acquire(remote.ip(), per_ip_limit)
                {
                    Some(guard) => Some(guard),
                    None => {
                        front_end.rejected().fetch_add(1, Ordering::Relaxed);
                        front_end.connections().fetch_sub(1, Ordering::Relaxed);
                        if front_end.stats().should_report_rejection() {
                            let refused = front_end.rejected().load(Ordering::Relaxed);
                            tracing::warn!(
                                %remote,
                                refused,
                                limit = per_ip_limit,
                                "refusing an HTTP/3 connection: per-IP limit reached"
                            );
                        }
                        incoming.refuse();
                        continue;
                    }
                }
            } else {
                None
            };

            let front_end = Arc::clone(&front_end);
            let h3 = Arc::clone(&h3);
            tokio::spawn(async move {
                serve_connection(incoming, h3, Arc::clone(&front_end), max_body_bytes).await;
                front_end.connections().fetch_sub(1, Ordering::Relaxed);
                // Released beside the global count, exactly as the TCP accept loop does.
                drop(peer_guard);
            });
        }

        // A polite close: `wait_idle` lets in-flight requests finish rather than resetting them.
        endpoint.close(quinn::VarInt::from_u32(0), b"");
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, endpoint.wait_idle()).await;

        let (connections, requests, rejected, failed) = front_end.stats().snapshot();
        let h3_snapshot = front_end.stats().h3_snapshot();
        tracing::info!(
            connections,
            requests,
            rejected,
            failed,
            h3_connections = h3_snapshot.connections,
            h3_requests = h3_snapshot.requests,
            h3_handshake_failures = h3_snapshot.handshake_failures,
            h3_oversized_headers = h3_snapshot.oversized_headers,
            "http3 listener stopped"
        );
        Ok(())
    }
}

/// A running HTTP/3 listener on a dedicated runtime thread.
///
/// The counterpart of [`crate::listener::RunningHttp`], and it exists for the same reason: a
/// blocking caller — `volucer serve`, whose FastCGI listener owns the main thread — runs an async
/// front-end on a thread that exists only for it. The alternative would be an async `main`, which
/// drags the whole program into the runtime instead of leaving it at this boundary.
///
/// The runtime is deliberately *not* stored: it is moved onto the listener's thread and dropped
/// there, which is what `tokio` requires. What is kept is the shutdown flag, the thread handle and
/// the bound address.
pub struct RunningHttp3 {
    shutdown: HttpShutdown,
    thread: Option<std::thread::JoinHandle<()>>,
    address: SocketAddr,
    stats: Arc<HttpStats>,
    alt_svc: String,
}

impl RunningHttp3 {
    /// Bind and start on a dedicated runtime thread.
    ///
    /// Returns once the socket is bound and the thread is accepting, so an address that is already
    /// taken is reported to the caller rather than to a thread — the same rule [`crate::listener::
    /// RunningHttp::start_with_tls`] follows, and for the same reason: `serve` prints its listener
    /// block from these results, and a port that failed afterwards would be printed as up.
    pub fn start(
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(HttpError::Runtime)?;

        let listener = Http3Listener::bind(address, dispatcher, handles, limits, settings)?;
        Self::from_listener(runtime, listener)
    }

    /// Start on a UDP socket the caller already holds, for a prefork worker whose `SO_REUSEPORT`
    /// socket (or inherited reservation) the supervisor arranged.
    pub fn start_with_socket(
        socket: std::net::UdpSocket,
        address: &str,
        dispatcher: Arc<Dispatcher>,
        handles: ReloadHandles,
        limits: HttpLimits,
        settings: ListenerSettings<'_>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(HttpError::Runtime)?;

        let listener =
            Http3Listener::bind_socket(socket, address, dispatcher, handles, limits, settings)?;
        Self::from_listener(runtime, listener)
    }

    fn from_listener(runtime: tokio::runtime::Runtime, listener: Http3Listener) -> Result<Self> {
        let bound = listener.local_addr()?;
        let shutdown = listener.shutdown_handle();
        let stats = listener.stats();
        let alt_svc = listener.alt_svc();

        let thread = std::thread::Builder::new()
            .name("http3".to_string())
            .spawn(move || {
                // The runtime is owned by this thread and dropped when the listener stops, which is
                // the order `tokio` requires.
                if let Err(err) = runtime.block_on(listener.run()) {
                    tracing::warn!(%err, "http3 listener stopped with an error");
                }
            })
            .map_err(HttpError::Runtime)?;

        Ok(RunningHttp3 {
            shutdown,
            thread: Some(thread),
            address: bound,
            stats,
            alt_svc,
        })
    }

    /// The address actually bound, which matters when port 0 was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// The `Alt-Svc` value that names this endpoint, for the TCP listeners to advertise.
    pub fn alt_svc(&self) -> &str {
        &self.alt_svc
    }

    /// The port this endpoint is bound on, for `[server.http3]`'s `Alt-Svc` construction.
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// Statistics, for logging at shutdown.
    pub fn stats(&self) -> Arc<HttpStats> {
        Arc::clone(&self.stats)
    }

    /// Stop the listener and wait for its thread to finish.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for RunningHttp3 {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Serve every request on one QUIC connection until it closes.
async fn serve_connection(
    incoming: quinn::Incoming,
    h3: Arc<h3::server::Builder>,
    front_end: Arc<FrontEnd>,
    max_body_bytes: usize,
) {
    let remote = incoming.remote_address();
    // The address the client reached, from the socket this connection arrived on. The same fact
    // `getsockname` gives the TCP listener, and the half of site selection a `Host` header cannot
    // supply.
    let local = incoming.local_ip();
    let connection = match incoming.await {
        Ok(connection) => connection,
        Err(err) => {
            // A failed handshake is counted rather than propagated: it is a client that could not
            // negotiate, and a port nothing can connect to must be visible rather than silent.
            front_end
                .stats()
                .h3_handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(%remote, %err, "http3 handshake failed");
            return;
        }
    };
    front_end
        .stats()
        .h3_connections
        .fetch_add(1, Ordering::Relaxed);

    // The certificate the QUIC handshake verified (mTLS), read before the connection moves into
    // `h3`: the peer's identity belongs to the connection, every request stream shares it.
    let client_cert = connection
        .peer_identity()
        .and_then(|identity| {
            identity
                .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
                .ok()
        })
        .and_then(|certificates| {
            certificates
                .first()
                .and_then(|der| crate::tls::parse_client_cert(der.as_ref()))
        });

    let mut h3_connection = match h3
        .build::<_, Bytes>(h3_quinn::Connection::new(connection))
        .await
    {
        Ok(connection) => connection,
        Err(err) => {
            tracing::debug!(%remote, %err, "http3 connection setup failed");
            return;
        }
    };

    // One task per request stream. `quinn` already bounds concurrency by the negotiated stream
    // limit, so no semaphore is needed; the `JoinSet` is reaped so a long-lived connection does not
    // accumulate finished tasks.
    let mut requests = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = h3_connection.accept() => match accepted {
                Ok(Some(resolver)) => {
                    let front_end = Arc::clone(&front_end);
                    let client_cert = client_cert.clone();
                    requests.spawn(async move {
                        serve_request(
                            resolver,
                            front_end,
                            max_body_bytes,
                            remote,
                            local,
                            client_cert,
                        )
                        .await;
                    });
                }
                // No more streams will be opened: the connection is closing.
                        Ok(None) => break,
                Err(err) => {
                    tracing::debug!(%remote, %err, "http3 accept failed");
                    break;
                }
            },
            // Reap finished requests, so the set stays the size of the in-flight work.
            Some(_finished) = requests.join_next(), if !requests.is_empty() => {}
        }
    }
    // Let in-flight responses finish rather than cancelling them when the connection sends GOAWAY.
    while requests.join_next().await.is_some() {}
}

/// Resolve, dispatch and answer one HTTP/3 request.
///
/// `local` is the address the connection reached, which is the same fact the TCP listener gets from
/// `getsockname`: a site bound to `addresses` must not be selectable over QUIC either, and the
/// refusal path below resolves a site before `handle` can.
#[allow(clippy::too_many_arguments)]
async fn serve_request(
    resolver: h3::server::RequestResolver<h3_quinn::Connection, Bytes>,
    front_end: Arc<FrontEnd>,
    max_body_bytes: usize,
    peer: SocketAddr,
    local: Option<std::net::IpAddr>,
    client_cert: Option<volucer_worker::message::ClientCert>,
) {
    let resolved = tokio::time::timeout(
        front_end.limits().header_read_timeout,
        resolver.resolve_request(),
    )
    .await;
    let (request, mut stream) = match resolved {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            // `h3` has already answered a too-large header section with a 431 and reset the stream
            // — see `ResolvedRequest::resolve`. Counting it is what makes an attack visible, and
            // answering 431 rather than dropping is what the amplification test pins.
            if matches!(err, h3::error::StreamError::HeaderTooBig { .. }) {
                front_end
                    .stats()
                    .h3_oversized_headers
                    .fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%err, "http3 request refused: header section too large");
            } else {
                tracing::debug!(%err, "http3 request failed to resolve");
            }
            return;
        }
        Err(_) => {
            tracing::debug!("http3 request head timed out");
            return;
        }
    };

    front_end
        .stats()
        .h3_requests
        .fetch_add(1, Ordering::Relaxed);

    // **The gates that do not need the body run before it is read**, as on TCP: a denied client
    // must not be able to make this server buffer `max_body_bytes` before the 403/429. HTTP/3 must
    // read the body before calling `handle_http3`, so it runs the same two checks here and marks
    // the request `PreChecked` (`prepare` skips its copy rather than counting the limit twice).
    let mut request = request;
    let resolved_peer = Some(front_end.resolve_client(peer.ip(), request.headers()));
    if let Err(err) = pre_body_checks(&front_end, request.headers(), resolved_peer) {
        let response = handle_http3(
            request.map(|()| Payload::Buffered(Bytes::new())),
            Arc::clone(&front_end),
            peer,
            local,
            client_cert,
            Some(err),
        )
        .await;
        respond(&mut stream, response, front_end.limits().send_timeout).await;
        return;
    }
    request.extensions_mut().insert(PreChecked);

    // **A protocol switch has no body to read, and reading one would hang.** RFC 8441's extended
    // `CONNECT` *is* the tunnel: the client keeps its send half open for the connection's life and
    // never finishes it, so a `read_body` that waited for the stream to end would wait for ever ?
    // which is what it did until this branch existed, and what a 30-second client timeout reported
    // as "the server did not answer".
    //
    // What a switch sends is *request headers*, which `resolve_request` has already delivered, so the
    // body is empty rather than unknown.
    let switching = request.method() == hyper::Method::CONNECT
        && request.version() == hyper::Version::HTTP_3
        && request
            .extensions()
            .get::<hyper::ext::Protocol>()
            .is_some_and(|protocol| protocol.as_str().eq_ignore_ascii_case("websocket"));

    // **The body is buffered here, not streamed.** A QUIC request stream belongs to `h3`, and
    // holding one across the `spawn_blocking` the CGI path needs is not possible. The cap is
    // applied as the bytes arrive, so an oversized upload is refused without being buffered first.
    let body = if switching {
        Payload::Buffered(Bytes::new())
    } else {
        match read_body(
            &mut stream,
            max_body_bytes,
            front_end.limits().body_read_timeout,
        )
        .await
        {
            Ok(body) => Payload::Buffered(body),
            Err(refusal @ (HttpError::BodyTooLarge { .. } | HttpError::RequestTimeout(_))) => {
                // **Answered through the ordinary path**, so HSTS, site headers, the id echo, the
                // access log, the span and `HEAD` handling all apply to the 413/408 as they do on
                // TCP. A configured error page for the status is rendered there too.
                let response = handle_http3(
                    request.map(|()| Payload::Buffered(Bytes::new())),
                    Arc::clone(&front_end),
                    peer,
                    local,
                    client_cert,
                    Some(refusal),
                )
                .await;
                respond(&mut stream, response, front_end.limits().send_timeout).await;
                return;
            }
            Err(err) => {
                tracing::debug!(%err, "http3 request body failed");
                stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
                return;
            }
        }
    };

    let response = handle_http3(
        request.map(|()| body),
        Arc::clone(&front_end),
        peer,
        local,
        client_cert,
        None,
    )
    .await;

    // **A granted switch takes the stream instead of a response.** RFC 8441 over HTTP/3 is a
    // `CONNECT` whose request stream *is* the tunnel, so `h3` has already given this function the
    // stream for every request ? there is no `OnUpgrade` to await, and the frame loop is handed the
    // bytes directly through [`H3Stream`].
    //
    // The head is still written first: the granted `200` carries the handshake headers
    // (`Sec-WebSocket-Accept`, the subprotocol), and `serve_websocket` cannot start until the head
    // has been flushed ? here, `respond` ? has happened.
    if let Some(Tunnel3 { route, owned }) = response.extensions().get::<Tunnel3>().cloned() {
        respond(&mut stream, response, front_end.limits().send_timeout).await;

        let socket = H3Stream::new(stream);
        let stop = front_end.shutdown_token();
        let stats = front_end.stats();
        serve_websocket(
            socket,
            route,
            owned,
            stop,
            stats,
            None,
            "websocket".to_string(),
        )
        .await;
        return;
    }

    respond(&mut stream, response, front_end.limits().send_timeout).await;
}

/// An [`h3`] request stream as the `AsyncRead`/`AsyncWrite` pair the frame loop needs.
///
/// # Why an adapter is the whole of the HTTP/3 cost
///
/// `h3`'s stream is `send_data`/`recv_data`/`split` rather than `AsyncRead`/`AsyncWrite`, because QUIC
/// frames are discrete. Everything above it ? the RFC 6455 parser, the registry, the worker dispatch ?
/// is written against the byte-stream traits, which is what lets one frame loop serve HTTP/1.1, HTTP/2
/// and HTTP/3 with no branch of its own.
///
/// So this is the branch, in one place: a read polls `recv_data` and copies what is left of the buffer,
/// and a write hands the bytes to `send_data`. The subtlety worth stating is the **read-ahead**: `h3`
/// returns a buffer that may become ready in pieces, so a partial read has to be remembered rather than
/// dropped ? a frame parser that lost a byte would desynchronise the stream permanently.
pub(crate) struct H3Stream {
    /// The receive half of the QUIC stream.
    recv: h3::server::RequestStream<h3_quinn::RecvStream, Bytes>,
    /// Bytes received but not yet handed to the parser.
    pending: Option<Bytes>,
    /// Commands to the task that owns the send half.
    ///
    /// **`h3`'s `send_data` is not cancellation-safe**: it stores the buffer in the QUIC send stream
    /// and then awaits `poll_ready`, so a future created per `poll_write` and dropped on `Pending`
    /// leaves the stream writing, and the retry fails with `InternalError`. The task owns the send
    /// half and awaits one `send_data` to completion; `poll_write` only waits for its answer.
    writer: tokio::sync::mpsc::UnboundedSender<WriteCommand>,
    /// The acknowledgement of the send `poll_write` has started, if any.
    in_flight: Option<tokio::sync::oneshot::Receiver<std::result::Result<(), String>>>,
    /// The length of the buffer `poll_write` handed to the writer.
    in_flight_len: usize,
    /// The acknowledgement of `finish`, once `poll_shutdown` was called.
    finishing: Option<tokio::sync::oneshot::Receiver<std::result::Result<(), String>>>,
}

enum WriteCommand {
    Data(
        Bytes,
        tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    ),
    Finish(tokio::sync::oneshot::Sender<std::result::Result<(), String>>),
}

async fn writer_task(
    mut send: h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<WriteCommand>,
) {
    while let Some(command) = commands.recv().await {
        match command {
            WriteCommand::Data(bytes, ack) => {
                let result = send.send_data(bytes).await.map_err(|err| err.to_string());
                let failed = result.is_err();
                let _ = ack.send(result);
                if failed {
                    break;
                }
            }
            WriteCommand::Finish(ack) => {
                let result = send.finish().await.map_err(|err| err.to_string());
                let _ = ack.send(result);
                break;
            }
        }
    }
}

impl H3Stream {
    fn new(stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>) -> Self {
        let (send, recv) = stream.split();
        let (writer, commands) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(writer_task(send, commands));
        Self {
            recv,
            pending: None,
            writer,
            in_flight: None,
            in_flight_len: 0,
            finishing: None,
        }
    }
}

/// Turn a writer's acknowledgement into the `AsyncWrite` answer.
fn poll_ack(
    receiver: &mut Option<tokio::sync::oneshot::Receiver<std::result::Result<(), String>>>,
    cx: &mut std::task::Context<'_>,
) -> std::task::Poll<std::io::Result<()>> {
    use std::future::Future;
    use std::task::Poll;
    let Some(rx) = receiver.as_mut() else {
        return Poll::Ready(Ok(()));
    };
    match std::pin::Pin::new(rx).poll(cx) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Ok(Ok(()))) => {
            *receiver = None;
            Poll::Ready(Ok(()))
        }
        Poll::Ready(Ok(Err(reason))) => {
            *receiver = None;
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                reason,
            )))
        }
        Poll::Ready(Err(_canceled)) => {
            *receiver = None;
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the HTTP/3 writer stopped",
            )))
        }
    }
}

impl tokio::io::AsyncRead for H3Stream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;

        // Serve what is already buffered before asking the transport for more, so a frame split across
        // two QUIC datagrams is delivered in order rather than reordered.
        if let Some(pending) = self.pending.take() {
            let take = pending.len().min(buf.remaining());
            buf.put_slice(&pending[..take]);
            if take < pending.len() {
                self.pending = Some(pending.slice(take..));
            }
            return Poll::Ready(Ok(()));
        }

        let this = self.get_mut();
        let mut recv = Box::pin(this.recv.recv_data());
        match recv.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                err.to_string(),
            ))),
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(())),
            Poll::Ready(Ok(Some(mut chunk))) => {
                use bytes::Buf;
                let take = chunk.remaining().min(buf.remaining());
                let mut taken = vec![0u8; take];
                chunk.copy_to_slice(&mut taken);
                buf.put_slice(&taken);
                if chunk.has_remaining() {
                    this.pending = Some(chunk.copy_to_bytes(chunk.remaining()));
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl tokio::io::AsyncWrite for H3Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::task::Poll;
        let this = self.get_mut();
        if this.finishing.is_some() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the HTTP/3 stream is already finishing",
            )));
        }
        if this.in_flight.is_none() {
            let (ack, wait) = tokio::sync::oneshot::channel();
            if this
                .writer
                .send(WriteCommand::Data(Bytes::copy_from_slice(data), ack))
                .is_err()
            {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "the HTTP/3 writer stopped",
                )));
            }
            this.in_flight = Some(wait);
            this.in_flight_len = data.len();
        }
        // A `Pending` leaves the started send in `in_flight`, so the next poll waits for the same
        // send instead of handing the same bytes to `send_data` a second time.
        match poll_ack(&mut this.in_flight, cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(this.in_flight_len)),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // A write resolves when the bytes are handed to QUIC, which is the flush point that
        // matters: there is no userspace buffer here to drain.
        let this = self.get_mut();
        poll_ack(&mut this.in_flight, cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if this.finishing.is_none() {
            let (ack, wait) = tokio::sync::oneshot::channel();
            if this.writer.send(WriteCommand::Finish(ack)).is_err() {
                return Poll::Ready(Ok(()));
            }
            this.finishing = Some(wait);
        }
        poll_ack(&mut this.finishing, cx)
    }
}

/// Read a request body into memory, refusing anything over the limit and failing when no data
/// arrives for `timeout`.
async fn read_body(
    stream: &mut h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    limit: usize,
    timeout: std::time::Duration,
) -> Result<Bytes> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::time::timeout(timeout, stream.recv_data())
            .await
            .map_err(|_elapsed| {
                HttpError::RequestTimeout(format!(
                    "the request body made no progress for {timeout:?}"
                ))
            })?
            .map_err(|err| HttpError::BadRequest(format!("reading the request body: {err}")))?;
        let Some(mut chunk) = chunk else {
            break;
        };
        if out.len().saturating_add(chunk.remaining()) > limit {
            return Err(HttpError::BodyTooLarge { limit });
        }
        while chunk.has_remaining() {
            let bytes = chunk.chunk().to_vec();
            out.extend_from_slice(&bytes);
            chunk.advance(bytes.len());
        }
    }
    Ok(Bytes::from(out))
}

/// Write one response to an HTTP/3 stream.
///
/// The head first (`send_response`), then the body as data frames, then `finish()`. Trailers go
/// through `send_trailers`, which is what makes a gRPC call work here — gRPC reports its outcome
/// there, so a proxy that dropped them would turn every call into a transport error.
///
/// **`Date` is added here, and only here.** `hyper` adds it for `h1`/`h2` and `h3` does not, so
/// without this the same response would differ by transport — a difference a cache can see.
async fn respond(
    stream: &mut h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    response: Response<ResponseBody>,
    send_timeout: std::time::Duration,
) {
    let (mut parts, body) = response.into_parts();
    if !parts.headers.contains_key(hyper::header::DATE) {
        if let Ok(value) = hyper::header::HeaderValue::from_str(&httpdate::fmt_http_date(
            std::time::SystemTime::now(),
        )) {
            parts.headers.insert(hyper::header::DATE, value);
        }
    }

    // `h3` takes the head as `Response<()>`, so the body is separated here rather than by a second
    // builder: the head must be sent before the first data frame is produced, and `send_response`
    // is what does that.
    match tokio::time::timeout(
        send_timeout,
        stream.send_response(Response::from_parts(parts, ())),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::debug!(%err, "http3 response head failed");
            stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
            return;
        }
        Err(_) => {
            tracing::debug!("http3 response head timed out");
            stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
            return;
        }
    }

    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) => {
                tracing::debug!(%err, "http3 response body errored");
                stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                return;
            }
        };
        // One `match` on the frame's own parts: `Frame`'s accessors consume it, so asking it twice
        // would move it twice.
        match frame.into_data().map_err(|frame| frame.into_trailers()) {
            Ok(data) => match tokio::time::timeout(send_timeout, stream.send_data(data)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::debug!(%err, "http3 response body failed");
                    stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                    return;
                }
                Err(_) => {
                    tracing::debug!("http3 response body timed out");
                    stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                    return;
                }
            },
            Err(Ok(trailers)) => {
                match tokio::time::timeout(send_timeout, stream.send_trailers(trailers)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::debug!(%err, "http3 response trailers failed");
                        stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                        return;
                    }
                    Err(_) => {
                        tracing::debug!("http3 response trailers timed out");
                        stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
                        return;
                    }
                }
            }
            // Neither data nor trailers, which this server never produces.
            Err(Err(_)) => {}
        }
    }

    match tokio::time::timeout(send_timeout, stream.finish()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!(%err, "http3 response finish failed"),
        Err(_) => tracing::debug!("http3 response finish timed out"),
    }
}

/// Parse a UDP `host:port`, which is what a QUIC listener binds.
///
/// Deliberately not `volucer_core::config::parse_listener`: that accepts `unix:` forms, and a QUIC
/// listener cannot use one. `validate_http3` refuses them in the file; this refuses them at a
/// library call.
fn parse_udp(address: &str) -> Result<SocketAddr> {
    address
        .parse::<SocketAddr>()
        .map_err(|err| HttpError::Bind {
            address: address.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{address:?} is not a UDP host:port ({err})"),
            ),
        })
}
