use super::*;

/// How long `accept` waits before the shutdown flag is checked again.
///
/// `hyper` and `tokio` between them need no runtime configuration, and adding a
/// signal stream just to interrupt an `accept` would be the only reason to pull
/// one in. Polling matches the FastCGI listener, and 200 ms is far below the time
/// an operator notices.
pub(super) const ACCEPT_POLL: Duration = Duration::from_millis(200);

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
    /// Maximum concurrent connections from one client IP address. `0` disables the check.
    ///
    /// Held by the listener across every runtime it runs on, because the same `Arc<FrontEnd>` is
    /// shared by the `SO_REUSEPORT` accept loops — a counter per thread would let a client take one
    /// connection per thread and exceed the configured ceiling.
    pub max_connections_per_ip: usize,
    /// How long a client may take to send a request head, including between keep-alive requests.
    pub header_read_timeout: Duration,
    /// How long an idle HTTP/2 connection waits before the server pings it. `None` disables the
    /// keep-alive pings.
    pub http2_keepalive_interval: Option<Duration>,
    /// How long an unanswered HTTP/2 keep-alive ping is waited for.
    pub http2_keepalive_timeout: Duration,
    /// The longest gap allowed between two chunks of a request body.
    pub body_read_timeout: Duration,
    /// How long a write to a client may make no progress before the connection is closed.
    pub send_timeout: Duration,
    /// Whether every TCP connection must begin with a PROXY protocol v1/v2 header.
    ///
    /// No meaning on the HTTP/3 listener: QUIC carries its own transport peer and never sees a
    /// PROXY header.
    pub proxy_protocol: bool,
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
            max_connections_per_ip: 0,
            header_read_timeout: Duration::from_millis(
                volucer_core::config::DEFAULT_HEADER_READ_TIMEOUT_MS,
            ),
            http2_keepalive_interval: Some(Duration::from_millis(
                volucer_core::config::DEFAULT_HTTP2_KEEPALIVE_INTERVAL_MS,
            )),
            http2_keepalive_timeout: Duration::from_millis(
                volucer_core::config::DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_MS,
            ),
            body_read_timeout: Duration::from_millis(
                volucer_core::config::DEFAULT_BODY_READ_TIMEOUT_MS,
            ),
            send_timeout: Duration::from_millis(volucer_core::config::DEFAULT_SEND_TIMEOUT_MS),
            proxy_protocol: false,
        }
    }
}

impl HttpLimits {
    /// The limits a `[server]` table describes.
    ///
    /// One mapping for every caller — `volucer serve`, prefork, and the test harness — so a new
    /// listener limit added here cannot be wired into one start path and forgotten in another. The
    /// `0` spellings the configuration documents are translated here:
    /// `http2_keepalive_interval = "0s"` becomes `None` (no pings), while zero timeouts are refused
    /// before a listener is built.
    #[must_use]
    pub fn from_server(server: &volucer_core::config::ServerConfig) -> Self {
        let keepalive = server.http2_keepalive_interval();
        HttpLimits {
            max_connections: server.max_connections(),
            max_body_bytes: server.max_body_bytes(),
            max_stream_bytes: server.stream_threshold_bytes(),
            max_connections_per_ip: server.max_connections_per_ip(),
            header_read_timeout: server.header_read_timeout(),
            http2_keepalive_interval: (!keepalive.is_zero()).then_some(keepalive),
            http2_keepalive_timeout: server.http2_keepalive_timeout(),
            body_read_timeout: server.body_read_timeout(),
            send_timeout: server.send_timeout(),
            proxy_protocol: server.proxy_protocol,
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
    /// HTTP/3 counter is this project's decision, not RoadRunner's. They are published on a scrape
    /// by `volucer_metrics::listener::publish_http3`.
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
    /// Connections closed because a configured PROXY protocol header was missing, timed out or
    /// malformed. Zero unless `[server] proxy_protocol = true`.
    ///
    /// Counted rather than only logged because a misrouted proxy is invisible from the client's
    /// side: the client sees a connection close and the server's log line is at `debug`.
    pub proxy_protocol_failures: AtomicUsize,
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
    pub(super) flag: Arc<AtomicBool>,
}

impl HttpShutdown {
    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}
