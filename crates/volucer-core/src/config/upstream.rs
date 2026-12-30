//! The `upstream` backend: an HTTP origin reached over the network or a unix socket.

use super::rules::is_dns_name;
use super::*;

/// An HTTP origin, reached over the network or a unix socket.
///
/// Parsed by [`OriginSpec::parse`], which lives here so that the *configuration model* can
/// describe and check an origin without the client crate's parser — the same reason
/// [`ChecksumMode`] mirrors the worker protocol's policy instead of importing it. `volucer-core`
/// is the leaf every other crate depends on, so it cannot depend on `volucer-upstream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamConfig {
    /// Where the origin is: `http://host:port`, `https://host:port`, or `unix:/path/to.sock`.
    ///
    /// **Empty exactly when this backend names a [`blue`](Self::blue)/[`green`](Self::green) pair
    /// instead**, which `Config::validate` enforces in both directions. `#[serde(default)]` rather
    /// than a required key, because a file describing a pair has no single address to name — and a
    /// required empty string is a worse way to say the same thing than an absent one.
    #[serde(default)]
    pub origin: String,

    /// Which side of a pair starts active. Absent means [`PairSide::Blue`].
    ///
    /// **Read at startup only, and deliberately not reloadable.** This is not an oversight to be
    /// fixed later: `active` states which side the *file* starts on, while the live answer belongs
    /// to the running process and moves when a switch is asked for. A reloadable `active` would make
    /// every unrelated `SIGHUP` — a certificate renewal, a `logrotate` — silently re-assert the file
    /// and flip traffic back mid-deploy, which is exactly the failure a blue/green pair exists to
    /// avoid. Refused beside no pair, because it would name a side that does not exist.
    #[serde(default)]
    pub active: Option<PairSide>,

    /// The first side of a blue/green pair.
    ///
    /// **Exactly one of [`origin`](Self::origin) and this pair.** A pair is how one backend owns two
    /// addresses so a deploy can move traffic between them without a restart, the way `spawn_cgi`
    /// already hands a slot's traffic to a successor on a second address.
    ///
    /// What a side may *not* state is the reason the split is drawn where it is: a side carries the
    /// address and the process, and the **hop stays on the backend** (`tls`, `protocol`,
    /// `preserve_host`, the deadlines, `services`, `strip_headers`). Two sides wanting different TLS
    /// are two backends, because a deployment whose successor verifies certificates differently is a
    /// deployment whose cut-over can fail for a reason that has nothing to do with the deploy.
    #[serde(default)]
    pub blue: Option<UpstreamSideConfig>,

    /// The second side of a blue/green pair. See [`blue`](Self::blue).
    #[serde(default)]
    pub green: Option<UpstreamSideConfig>,

    /// Two or more origins behind one backend, load-balanced per request.
    ///
    /// **The pool spelling of "where the origin is"**, mutually exclusive with [`origin`](Self::origin),
    /// [`blue`](Self::blue)/[`green`](Self::green), [`active`](Self::active),
    /// [`command`](Self::command) and [`reload`](Self::reload): a pool has no single process to
    /// supervise or switch between, it spreads requests across every origin. Each entry is parsed by
    /// [`OriginSpec`] exactly like a single `origin`, and the backend's hop keys (`tls`, `protocol`,
    /// `preserve_host`, `strip_headers`, the deadlines) apply to every member.
    ///
    /// Members are selected per request by [`strategy`](Self::strategy) and checked passively by
    /// [`health`](Self::health). A pool of fewer than two addresses is refused: one address is
    /// `origin`, not a pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origins: Option<Vec<String>>,

    /// How a pool selects an origin: `"round_robin"` (the default) or `"least_connections"`.
    ///
    /// **Only meaningful with [`origins`](Self::origins)**; writing it without a pool is refused at
    /// `check` rather than silently ignored. Round-robin rotates through the healthy members;
    /// least-connections picks the healthy member with the fewest requests currently waiting for a
    /// response head.
    #[serde(default)]
    pub strategy: Option<UpstreamStrategy>,

    /// Passive health checking for a pool's origins.
    ///
    /// **Off unless the pool exists**; writing the table without [`origins`](Self::origins) is
    /// refused. An origin is ejected after `failure_threshold` consecutive failures (a 5xx response
    /// head, or a connect error or timeout) and retried with a single half-open trial request once
    /// `cooldown` has elapsed; the trial's success re-admits it, its failure ejects it again. Absent,
    /// the defaults are [`DEFAULT_UPSTREAM_FAILURE_THRESHOLD`] failures and [`DEFAULT_UPSTREAM_COOLDOWN_MS`]
    /// milliseconds.
    #[serde(default)]
    pub health: Option<UpstreamHealthConfig>,

    /// How to trust an `https:` origin. An error beside any other scheme, since there is no
    /// handshake for it to describe.
    #[serde(default)]
    pub tls: Option<UpstreamTlsConfig>,

    /// That a plaintext or `unix:` origin speaks HTTP/2 with **prior knowledge** (h2c).
    ///
    /// Absent — the default — means HTTP/1.1, which is what every ordinary HTTP origin speaks and
    /// what this client spoke before the key existed. `true` makes the connector answer
    /// `negotiated_h2()` for this origin and nothing else, which is the whole mechanism: measured in
    /// `crates/volucer-upstream/tests/h2c.rs`, making that one claim is what makes hyper open with
    /// the HTTP/2 connection preface instead of an HTTP/1.1 request line.
    ///
    /// # Why this is a key rather than something inferred
    ///
    /// gRPC's transport *is* HTTP/2, so a plaintext or unix-socket gRPC backend needs h2c — there is
    /// no ALPN to negotiate it on a transport without a handshake. The alternative considered and
    /// refused was inferring it from the route that selected the backend:
    /// that needs no key, but it makes an origin's *protocol* depend
    /// on where a request came from, which is the kind of implicit coupling this project refuses
    /// elsewhere. Stated here, it is one fact about one origin that an operator can read.
    ///
    /// # What it refuses
    ///
    /// Beside `https://`, by `validate`: TLS negotiates HTTP/2 through ALPN (RFC 7301), and a claim
    /// of prior knowledge there would be a second answer to a question the handshake already
    /// answered — and the wrong one when the origin offers `http/1.1` only. `http://` and `unix:`
    /// are not two settings for one thing either; they are one setting for two transports, since
    /// there is no handshake on either.
    ///
    /// # The failure if the origin does not actually speak h2
    ///
    /// A connection error or a reset rather than a silent downgrade, because a client's first bytes
    /// are the HTTP/2 preface and an HTTP/1.1 peer answers them with a 400. That is a loud failure
    /// and the right one: an origin that does not speak h2 is a deployment mistake, and guessing
    /// HTTP/1.1 for a gRPC route would surface as a protocol error somewhere far less obvious.
    #[serde(default)]
    pub protocol: Option<UpstreamProtocol>,

    /// That this origin selects a virtual host by the name the **client** asked for, even on an
    /// HTTP/2 hop.
    ///
    /// Off by default, and the default is not an oversight. An origin reached over HTTP/1.1 already
    /// receives the client's `Host` verbatim, so this key changes nothing there. On an **HTTP/2** hop
    /// the same identity travels in the `:authority` pseudo-header, and that is built from the
    /// origin's own address — so an origin that routes on `:authority` (nginx's `server_name`, any
    /// multi-tenant application) is told the name *this server dialled*. Measured in
    /// `crates/volucer-upstream/tests/host_on_the_wire.rs`, both hops, and the divergence is not
    /// visible to a header-level unit test because the forwarded `Host` header is correct at the same
    /// time.
    ///
    /// # Why this is opt-in
    ///
    /// Because the two configurations want opposite things and there is no way to tell them apart
    /// from the request. A **vhost target** expects the client's name and will misroute without it. A
    /// **fixed origin** — an application server behind a proxy, a service that validates `Host`
    /// against its own name — expects its own authority, and sending it a foreign name is a request
    /// it is entitled to reject. Guessing would break the second to fix the first, so the deployment
    /// states which it is.
    ///
    /// # What it refuses
    ///
    /// Nothing, deliberately. `true` on an ordinary HTTP/1.1 origin is a no-op rather than a
    /// misconfiguration: the header is already forwarded, and a name `:authority` would carry is not
    /// sent on that hop at all.
    #[serde(default)]
    pub preserve_host: bool,

    /// Command line that starts the origin, e.g.
    /// `gunicorn myapp.wsgi --bind unix:/run/app.sock`.
    ///
    /// **Absent means the origin is somebody else's process**, which is what an upstream was
    /// before this key existed and remains the common case: nginx, php-fpm, a Node service under
    /// systemd. When it is present volucer starts the process, waits for the origin to answer,
    /// restarts it if it dies, and makes sure it does not outlive the server.
    ///
    /// This is the whole of what a runtime like Django or Rails needs to run behind volucer: a
    /// process volucer starts, waits for, restarts and cleans up after. It is deliberately **not** a
    /// `kind = "python"` backend: HTTP
    /// framing is a real cost and it is the cost every Rails and Django deployment already pays,
    /// so there is nothing for a new backend kind to do that this key does not.
    ///
    /// Split and resolved by the same tokenizer a worker's `command` uses
    /// ([`crate::program::split_command`]), which is deliberately not a shell: no variables, no
    /// globs, no operators. A deployment that needs shell syntax writes a script and names it.
    #[serde(default)]
    pub command: Option<String>,

    /// Working directory for the started process.
    ///
    /// Defaults to the process's own, the same rule [`WorkerConfig::working_dir`] follows. A
    /// Django or Rails app almost always needs this set — `manage.py` and `config.ru` are found
    /// relative to it — so a supervisor that guessed would start the process somewhere the
    /// application cannot boot, with an error the operator would read as a volucer bug.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// Extra environment variables for the started process.
    ///
    /// The same key a worker has, and it is how a Django `DJANGO_SETTINGS_MODULE` or a Rails
    /// `RAILS_ENV` is passed without a wrapper script. An `origin` naming a unix socket is
    /// **not** overridden here: the socket path is the configuration's, and letting the
    /// environment move it would point the supervisor at one address and the client at another.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// A command that makes the origin hand over in place, for a roll.
    ///
    /// **The single-origin spelling of the pair's per-side key**, and the reason it is a backend-wide
    /// key here rather than a per-side one: a backend with one `origin` has one process, so there is
    /// nothing for a side table to distinguish. A pair states it per side instead — see
    /// [`UpstreamSideConfig::reload`] — because its two processes may be different programs.
    ///
    /// This makes "a roll does not lose a request" available without paying for a second address and
    /// a second process, which is the reason it exists: blue/green is what you move to when you need
    /// the deploy to be reversible, not the price of admission for a reload.
    ///
    /// [`UPSTREAM_PID_PLACEHOLDER`] is substituted with the pid volucer started, which is how
    /// `gunicorn`'s and Puma's own `SIGHUP`/`USR2` hand-overs are named — and it is refused when there
    /// is no `command`, because volucer cannot know the pid of a process it did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload: Option<String>,

    /// How long a `reload` command may take before it is killed and reported as failed.
    ///
    /// Refused without a `reload` to bound, the rule every dependent key in this file follows.
    #[serde(default)]
    pub reload_timeout: Option<TimeSpan>,

    /// When to restart the started process after it exits.
    ///
    /// **An `Option` rather than a defaulted enum, and this is the one place in this struct where
    /// that is deliberate.** A default of [`UpstreamRestart::OnFailure`] would make an origin with
    /// *no* command — the common case, somebody else's process — indistinguishable from one that
    /// asked to be restarted, so `validate` could not tell "this key does nothing" from "this key is
    /// set". Absent means `on_failure` for a supervised origin and is refused outright for an
    /// unsupervised one; [`UpstreamConfig::restart_policy`] is the resolution, in one place.
    #[serde(default)]
    pub restart: Option<UpstreamRestart>,

    /// How many consecutive restarts to attempt before giving up, per start attempt.
    ///
    /// **A limit rather than a loop, because a command that cannot start must not become a busy
    /// loop.** An origin whose command exits instantly — a typo in an import, a missing
    /// virtualenv — fails in milliseconds, and an unbounded restarter would spin a core and fill
    /// the log while the backend answers nothing. `0` means never restart, which is
    /// [`UpstreamRestart::Never`] said with a number.
    #[serde(default = "default_upstream_restart_limit")]
    pub restart_limit: u32,

    /// How long to wait before each restart, and it is a *base* rather than a fixed delay.
    ///
    /// It doubles per consecutive failure, up to [`UPSTREAM_RESTART_BACKOFF_CAP`]. A fixed
    /// delay is either short enough to hammer a service that is genuinely broken or long enough
    /// to turn a one-second blip into ten seconds of 502s; doubling is the shape that is neither.
    #[serde(default = "default_upstream_restart_backoff")]
    pub restart_backoff: TimeSpan,

    /// How long the origin has to answer before startup gives up.
    ///
    /// The readiness gate, and the reason this matters more for a supervised origin than for any
    /// other backend: a Django app under `gunicorn` is not listening the instant it is spawned —
    /// it imports, it connects to its database, it may migrate. Without this the first requests
    /// after a deploy get 502s from an origin that is merely still booting, which is the failure
    /// the plan calls out by name.
    ///
    /// Longer than the CGI pool's ten seconds because the reason it exists is a boot that takes
    /// seconds rather than milliseconds: Django and Rails both do real work before they listen.
    #[serde(default = "default_upstream_ready_timeout")]
    pub ready_timeout: TimeSpan,

    /// Which control namespaces this origin's application may call over `[rpc]`.
    ///
    /// The same allow-list, the same key and the same meaning as
    /// [`ExternalConfig::services`], reached differently: a PHP application has no headers of its
    /// own to spare, so its token travels as a CGI parameter, while an origin that already speaks
    /// HTTP receives the same token as a request header. The grant is one declaration either way.
    ///
    /// **A grant here does nothing until `[rpc]` exists**, which [`Config::validate`] refuses rather
    /// than leaving an operator with a key that has no effect.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,

    /// How long an idle connection to this origin is kept for reuse.
    ///
    /// Connections are pooled by default, which is what an HTTP origin expects: `keep-alive` is
    /// part of the protocol and reconnecting per request throws away a handshake the origin has
    /// already paid for. Measured on a hello-world page, 12 Fastify origins behind this server:
    /// **73,476 rps pooled against 18,073 rps with pooling off** (4.1x), and the front-end's own
    /// CPU fell from 7.81 cores to 4.25 — the difference was TCP setup and teardown, not the work.
    ///
    /// # Why `0` is a supported value rather than a mistake
    ///
    /// An origin that closes connections itself, or one where a parked connection is harmful, needs
    /// every request to dial. That is what `0` means, and it is stated rather than inferred because
    /// the alternative is an operator discovering by experiment.
    #[serde(default = "default_upstream_idle_timeout")]
    pub idle_timeout: TimeSpan,

    /// How long this origin has to start answering, in milliseconds.
    ///
    /// The key every other backend kind already has, and its absence here was an inconsistency
    /// rather than a decision: a `worker`, `attach`, `external` and `spawn_cgi` backend all bound a
    /// request, while an origin that accepted a connection and then never produced a response head
    /// held that connection for as long as it liked. `0` is refused for the same reason it is
    /// refused on the other four — see [`BackendConfig::request_timeout`].
    ///
    /// # What it bounds, and what it deliberately does not
    ///
    /// **It bounds the wait for the response head, not the whole exchange.** That is the line
    /// between "this origin is wedged" and "this response is long", and only the first is a
    /// deadline's business. A whole-exchange deadline would kill server-sent events and a
    /// multi-gigabyte download halfway through, both of which
    /// [the upstream backend exists to support](https://github.com/sailantis/volucer/blob/main/docs/02-BACKENDS.md).
    ///
    /// [`Self::stream_idle_timeout_ms`] is the other half, for an origin that answers and then goes
    /// quiet mid-body.
    #[serde(default)]
    pub request_timeout: Option<TimeSpan>,

    /// How long a response body may stall before the request is abandoned, in milliseconds.
    ///
    /// Absent, and that is the default, means a body is never abandoned for silence — which keeps
    /// server-sent events working, since an idle SSE stream is *supposed* to be quiet for minutes.
    /// Naming a number is a deployment saying "my origin streams, but a stall this long means it has
    /// gone away rather than that it has nothing to say".
    ///
    /// Named for the gap between chunks rather than for the body as a whole, for the reason
    /// [`crate::config::ExternalConfig`] gives about relayed responses: a large body legitimately
    /// takes longer than any fixed deadline, so what a timeout can honestly mean is "the origin
    /// stopped producing". `0` is refused, like `request_timeout_ms`.
    #[serde(default)]
    pub stream_idle_timeout: Option<TimeSpan>,

    /// Request headers this origin must never receive from a client.
    ///
    /// The one decision Volucer cannot make on the operator's behalf. A name such as
    /// `CF-Connecting-IP` is the truth behind Cloudflare and a fabrication anywhere else, and this
    /// server cannot tell which deployment it is in — only the operator knows what sits in front.
    /// Naming a header here says the origin must never believe it from a client.
    ///
    /// **Applied before this server writes its own `X-Forwarded-*`**, so naming `X-Forwarded-For`
    /// yields exactly the resolved address rather than nothing. Names are matched
    /// case-insensitively; a name that is blank is refused, because a typo in a removal list fails
    /// silently in the dangerous direction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strip_headers: Vec<String>,
}

/// How long a pooled origin connection is kept when the configuration says nothing.
///
/// The same ninety seconds `volucer_upstream::DEFAULT_IDLE_TIMEOUT` uses. Long enough that a
/// backend serving steady traffic never dials twice, short enough that a backend which quietly
/// dropped its side does not hand the next request a dead socket — the pool discards a connection
/// that has been idle longer than this, and a server-side timeout is normally sixty.
pub fn default_upstream_idle_timeout() -> TimeSpan {
    TimeSpan::from_secs(90)
}

/// Which HTTP version a plaintext or unix-socket origin is spoken to in.
///
/// One variant, deliberately. HTTP/1.1 is the absence of this key rather than a value of it — the
/// same reason [`UpstreamConfig::restart`] is an `Option` — so there is no `Http1` to write and no
/// way to state a setting that changes nothing. Adding a second variant later is a one-line change
/// here and a match arm in the connector, which is the shape that keeps "absent" and "explicitly
/// HTTP/1.1" from becoming two different things to test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamProtocol {
    /// HTTP/2 over cleartext, with prior knowledge — no ALPN, no upgrade, no `h2c` header dance.
    ///
    /// That is what a gRPC client does: it opens a connection and sends the HTTP/2 preface. The name
    /// `h2c` is the IETF's for the cleartext form (`RFC 9113` §3.2 covers the prior-knowledge form
    /// too); there is deliberately no `"h2c-upgrade"`, because an upgrade is a mechanism for a client
    /// that must assume HTTP/1.1 first and gRPC clients do not.
    H2c,
}

/// When a supervised upstream origin is started again after it exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamRestart {
    /// Never. The process is started once, and if it exits the backend answers 502 from then on.
    Never,
    /// Restart only after a failure, which is any exit status other than a clean zero.
    ///
    /// The default for a supervised origin, and deliberately *not* "always": a `gunicorn` that
    /// received `SIGTERM` and exited 0 has been shut down by somebody, and starting it again would
    /// fight the operator. A process that died on an uncaught exception exited non-zero and is
    /// exactly the case this is for.
    OnFailure,
    /// Restart whatever the exit status.
    Always,
}

impl UpstreamRestart {
    /// The name this is written as in configuration.
    ///
    /// So a message about it reads as the key the operator typed rather than as Rust's `Debug`:
    /// `restart = "on_failure"` and `OnFailure` are the same value and only one of them is
    /// searchable in the file that set it.
    pub fn as_str(self) -> &'static str {
        match self {
            UpstreamRestart::Never => "never",
            UpstreamRestart::OnFailure => "on_failure",
            UpstreamRestart::Always => "always",
        }
    }
}

impl std::fmt::Display for UpstreamRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How an origin pool chooses which member serves a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamStrategy {
    /// Rotate through the healthy members, one request each in turn. The default.
    #[default]
    RoundRobin,
    /// Send to the healthy member with the fewest requests currently in flight (waiting for a
    /// response head). Ties go to the lowest-numbered member.
    LeastConnections,
}

impl UpstreamStrategy {
    /// The name this is written as in configuration, for `check` and messages.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UpstreamStrategy::RoundRobin => "round_robin",
            UpstreamStrategy::LeastConnections => "least_connections",
        }
    }
}

/// A pool's passive health-check settings, as **written**.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamHealthConfig {
    /// How many consecutive failures eject an origin from the pool.
    ///
    /// A failure is a 5xx response head, a connect error or a timeout waiting for the head. A
    /// success resets the streak. `0` is refused: an origin ejected on its first failure with no
    /// successes possible is simply disabled.
    #[serde(default = "default_upstream_failure_threshold")]
    pub failure_threshold: u32,

    /// How long an ejected origin stays out of rotation before one half-open trial request is
    /// allowed. `0` is refused: it would make every request a trial and defeat the ejection.
    #[serde(default = "default_upstream_cooldown")]
    pub cooldown: TimeSpan,
}

/// A pool's health settings with defaults resolved, for the server and `check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedUpstreamHealth {
    /// Consecutive failures that eject an origin.
    pub failure_threshold: u32,
    /// How long an origin stays ejected before a half-open trial.
    pub cooldown: std::time::Duration,
}

/// How many consecutive failures eject an origin when `health` is absent or silent.
pub const DEFAULT_UPSTREAM_FAILURE_THRESHOLD: u32 = 3;

/// How long an ejected origin stays out of rotation when `health` is absent or silent, in
/// milliseconds.
pub const DEFAULT_UPSTREAM_COOLDOWN_MS: u64 = 10_000;

pub(super) fn default_upstream_failure_threshold() -> u32 {
    DEFAULT_UPSTREAM_FAILURE_THRESHOLD
}

pub(super) fn default_upstream_cooldown() -> TimeSpan {
    TimeSpan::from_millis(DEFAULT_UPSTREAM_COOLDOWN_MS)
}

/// One side of a blue/green pair, as **written**.
///
/// The keys here are the ones that differ between a predecessor and its successor: where it listens,
/// what starts it, and how it is told to hand over. Everything that describes the *hop* — TLS, the
/// protocol, `preserve_host`, the deadlines, the grants — stays on [`UpstreamConfig`], because those
/// are a statement about this backend rather than about which of two processes is answering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamSideConfig {
    /// Where this side's origin is. Same grammar as [`UpstreamConfig::origin`].
    pub origin: String,

    /// Command line that starts this side's origin. Absent means somebody else runs it.
    ///
    /// [`UPSTREAM_PORT_PLACEHOLDER`] is substituted with the port from this side's `origin`, so the
    /// address is stated once: `command = 'node server.js --port {port}'`. A command that also
    /// carried the port literally would be a second statement of one fact, and the two can only
    /// disagree.
    #[serde(default)]
    pub command: Option<String>,

    /// Working directory for this side's process. Defaults to volucer's own.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// Extra environment variables for this side's process, merged over `[server.env]`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// A command that makes this side hand over in place, for a roll.
    ///
    /// The [`ExternalConfig::reload`] key, on the kind that can now honour it. [`UPSTREAM_PID_PLACEHOLDER`]
    /// is substituted with the pid volucer started, which is how `gunicorn`'s and Puma's own
    /// `SIGHUP`/`USR2` hand-overs are named — and it is refused when there is no `command`, because
    /// volucer cannot know the pid of a process it did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload: Option<String>,

    /// How long this side's `reload` command may take before it is killed and reported as failed.
    #[serde(default)]
    pub reload_timeout: Option<TimeSpan>,
}

impl UpstreamSideConfig {
    /// A side that points at an address somebody else serves.
    pub fn new(origin: impl Into<String>) -> Self {
        UpstreamSideConfig {
            origin: origin.into(),
            command: None,
            working_dir: None,
            env: BTreeMap::new(),
            reload: None,
            reload_timeout: None,
        }
    }

    /// How long a `reload` command may take when the side names no bound.
    ///
    /// Thirty seconds, the same order as [`ExternalConfig::reload_timeout`] and for the same reason: a
    /// hand-over boots a process, and an application that takes longer to boot than a request may take
    /// to run is still a legitimate application.
    ///
    /// [`ExternalConfig::reload_timeout`]: crate::config::ExternalConfig
    pub fn default_reload_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }
}

/// A side with every default resolved, so the server, `check` and the docs read one answer.
///
/// Built by [`UpstreamConfig::sides`] rather than stored, for the reason every other resolved value in
/// this file is: the configuration model deserialises straight from TOML and a derived field would
/// have to be filled in after every load, including on a reload.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedUpstreamSide {
    /// Which side this is. `Blue` for a single-origin backend, which has no pair to be a half of.
    pub side: PairSide,
    /// The address, exactly as written.
    pub origin: String,
    /// What starts it, when volucer owns the process.
    pub command: Option<String>,
    /// Where it is started.
    pub working_dir: Option<PathBuf>,
    /// What it is started with.
    pub env: BTreeMap<String, String>,
    /// How it is told to hand over in place.
    pub reload: Option<String>,
    /// How long that may take.
    pub reload_timeout: std::time::Duration,
}

impl ResolvedUpstreamSide {
    /// Whether volucer starts and supervises this side's process.
    pub fn is_supervised(&self) -> bool {
        self.command.is_some()
    }

    /// This side's command line with the placeholders substituted, for a process volucer starts.
    ///
    /// `None` when there is no command. The substitution rules are [`UPSTREAM_PORT_PLACEHOLDER`] and
    /// [`UPSTREAM_ADDRESS_PLACEHOLDER`], applied by [`UpstreamConfig::substitute`] so the supervisor
    /// and `check` cannot build two different command lines from one file — the argument
    /// [`crate::program`] makes about the program itself.
    pub fn command_with(&self, origin: &OriginSpec) -> std::result::Result<Option<String>, String> {
        let Some(command) = &self.command else {
            return Ok(None);
        };
        UpstreamConfig::substitute(command, origin, None).map(Some)
    }

    /// This side's reload command with `{pid}` substituted, when the file names one.
    ///
    /// Refused without a `command` by [`Config::validate`](crate::config::Config::validate), so the
    /// `pid` here is always the one the supervisor started.
    pub fn reload_with(
        &self,
        origin: &OriginSpec,
        pid: u32,
    ) -> std::result::Result<Option<String>, String> {
        let Some(reload) = &self.reload else {
            return Ok(None);
        };
        UpstreamConfig::substitute(reload, origin, Some(pid)).map(Some)
    }

    /// Whether this side named a `reload` command, so a roll prefers it to a cut-over.
    pub fn reloads(&self) -> bool {
        self.reload.is_some()
    }
}

impl UpstreamConfig {
    /// An origin that is somebody else's process, with no supervisor keys set.
    ///
    /// The shape a programmatic configuration wants and the shape every fixture in this tree builds:
    /// an origin, and nothing that describes a process nobody starts. `Config::from_toml` reaches it
    /// too — every supervisor key is absent, which is what `validate` requires without a `command` —
    /// so there is one answer to "what does an unsupervised origin look like" rather than one per
    /// call site.
    pub fn new(origin: impl Into<String>) -> Self {
        UpstreamConfig {
            origin: origin.into(),
            active: None,
            blue: None,
            green: None,
            origins: None,
            strategy: None,
            health: None,
            tls: None,
            protocol: None,
            preserve_host: false,
            command: None,
            working_dir: None,
            env: BTreeMap::new(),
            reload: None,
            reload_timeout: None,
            restart: None,
            restart_limit: default_upstream_restart_limit(),
            restart_backoff: default_upstream_restart_backoff(),
            ready_timeout: default_upstream_ready_timeout(),
            services: Vec::new(),
            idle_timeout: default_upstream_idle_timeout(),
            request_timeout: None,
            stream_idle_timeout: None,
            strip_headers: Vec::new(),
        }
    }

    /// When this origin's process is restarted.
    ///
    /// The one resolution of [`UpstreamConfig::restart`]'s `None`, so the supervisor and `check`
    /// cannot disagree about what an absent key means. Only meaningful when `command` is set, which
    /// `Config::validate` enforces.
    pub fn restart_policy(&self) -> UpstreamRestart {
        self.restart.unwrap_or(UpstreamRestart::OnFailure)
    }

    /// How long this origin has to produce a response head, or `None` for no deadline.
    ///
    /// The one resolution of [`Self::request_timeout_ms`]'s `None`, so the client, `check` and the
    /// documentation cannot disagree about what an absent key means. `None` is the honest default
    /// here rather than a number: this key is new, and inventing a thirty-second deadline for every
    /// deployment that upgrades would turn a slow origin into a 504 after a `cargo install`.
    ///
    /// A `Some(0)` is refused by [`Config::validate`] and by
    /// [`crate::config::BackendConfig::request_timeout`], so it never reaches a caller that resolved
    /// the value — the two paths are the same rule, checked where the file is read and where the
    /// client is built.
    pub fn request_timeout(&self) -> Option<std::time::Duration> {
        self.request_timeout
            .filter(|span| !span.is_zero())
            .map(TimeSpan::as_duration)
    }

    /// How long a body may stall before the request is abandoned, or `None` for never.
    ///
    /// Resolved the same way [`Self::request_timeout`] is, and absent is the default that keeps an
    /// idle server-sent-events stream alive.
    pub fn stream_idle_timeout(&self) -> Option<std::time::Duration> {
        self.stream_idle_timeout
            .filter(|span| !span.is_zero())
            .map(TimeSpan::as_duration)
    }

    /// Whether this backend names a blue/green pair rather than a single origin.
    ///
    /// One predicate rather than a `blue.is_some() || green.is_some()` at each of a dozen call sites,
    /// so "how many addresses does this backend own" has one answer.
    pub fn is_pair(&self) -> bool {
        self.blue.is_some() || self.green.is_some()
    }

    /// Whether this backend declares an origin pool rather than a single origin or a pair.
    pub fn is_pool(&self) -> bool {
        self.origins
            .as_ref()
            .is_some_and(|origins| !origins.is_empty())
    }

    /// The pool's origins as written, or an empty slice for a single origin or a pair.
    pub fn pool_origins(&self) -> &[String] {
        self.origins.as_deref().unwrap_or(&[])
    }

    /// How this backend selects among its origins, with the default resolved.
    ///
    /// Only meaningful for a pool; a single origin or a pair has one target at a time, so its
    /// strategy is the default and never consulted.
    pub fn strategy(&self) -> UpstreamStrategy {
        self.strategy.unwrap_or_default()
    }

    /// This backend's passive health settings, with the defaults resolved.
    ///
    /// One resolution for the pool builder and `check`, so a table that leaves a key out and one
    /// written with the defaults cannot describe different behaviour.
    pub fn health_policy(&self) -> ResolvedUpstreamHealth {
        let defaults = ResolvedUpstreamHealth {
            failure_threshold: DEFAULT_UPSTREAM_FAILURE_THRESHOLD,
            cooldown: std::time::Duration::from_millis(DEFAULT_UPSTREAM_COOLDOWN_MS),
        };
        match &self.health {
            Some(health) => ResolvedUpstreamHealth {
                failure_threshold: health.failure_threshold,
                cooldown: health.cooldown.as_duration(),
            },
            None => defaults,
        }
    }

    /// Every side this backend owns, with defaults resolved: one for a single origin, two for a pair.
    ///
    /// **The one place a `blue`/`green` pair becomes a list**, so the server does not resolve the
    /// defaults, `check` does not resolve them a second way, and a doc that says "`green` is the
    /// successor" cannot describe an ordering the code does not have. Ordered blue-then-green, which
    /// is the order the sides are logged and reported in.
    ///
    /// A backend that names neither state is *not* an error here — `Config::validate` refuses it, and
    /// this answers an empty list rather than inventing an address, for the reason every resolved
    /// accessor in this file does not panic: a `Config` built by hand in a test reaches here without
    /// having been validated.
    pub fn sides(&self) -> Vec<ResolvedUpstreamSide> {
        let reload_timeout = UpstreamSideConfig::default_reload_timeout();
        if !self.is_pair() {
            return if self.origin.is_empty() {
                Vec::new()
            } else {
                vec![ResolvedUpstreamSide {
                    side: PairSide::Blue,
                    origin: self.origin.clone(),
                    command: self.command.clone(),
                    working_dir: self.working_dir.clone(),
                    env: self.env.clone(),
                    // **The backend-level keys, used as this one side's.** A single-origin backend
                    // has no side table to put them in, so the backend's own fields are the side's —
                    // the same relationship `command`, `working_dir` and `env` already have here.
                    // Without this a reload would be a pair-only feature, which it is not: the
                    // mechanism needs a pid and a command, and one process has both.
                    reload: self.reload.clone(),
                    reload_timeout: self
                        .reload_timeout
                        .filter(|span| !span.is_zero())
                        .map(TimeSpan::as_duration)
                        .unwrap_or(reload_timeout),
                }]
            };
        }

        let mut sides = Vec::with_capacity(2);
        for (side, written) in [
            (PairSide::Blue, self.blue.as_ref()),
            (PairSide::Green, self.green.as_ref()),
        ] {
            let Some(written) = written else { continue };
            sides.push(ResolvedUpstreamSide {
                side,
                origin: written.origin.clone(),
                command: written.command.clone(),
                working_dir: written.working_dir.clone(),
                // **The side's own `env` over `self.env`**, which is where
                // [`BackendConfig::with_server_env`] puts `[server.env]`. A pair states its
                // environment per side, so reading only `written.env` here would silently drop the
                // server-wide baseline for both origins — the single most likely way this feature
                // breaks in production, since the credentials live there and the side boots without
                // them. Merged here rather than in `with_server_env` because a pair has no single
                // `env` field for that method to write.
                //
                // [`BackendConfig::with_server_env`]: crate::config::BackendConfig::with_server_env
                env: merge_env(&self.env, &written.env),
                reload: written.reload.clone(),
                reload_timeout: written
                    .reload_timeout
                    .filter(|span| !span.is_zero())
                    .map(TimeSpan::as_duration)
                    .unwrap_or(reload_timeout),
            });
        }
        sides
    }

    /// Which side starts active. [Blue](PairSide::Blue) when the file says nothing.
    ///
    /// The one resolution of [`Self::active`]'s `None`, so a log line, the status route and the
    /// switch's own default cannot disagree about which side a process started on.
    pub fn active(&self) -> PairSide {
        self.active.unwrap_or(PairSide::Blue)
    }

    /// One side, by name, when it exists.
    pub fn side(&self, side: PairSide) -> Option<ResolvedUpstreamSide> {
        self.sides()
            .into_iter()
            .find(|resolved| resolved.side == side)
    }

    /// The address of one side, parsed. `None` when that side does not exist.
    ///
    /// Parsed per call rather than stored, for the reason [`BackendConfig::origin`] gives: the model
    /// deserialises straight from TOML, and every call site of this one is a startup or diagnostic
    /// path rather than a request.
    ///
    /// [`BackendConfig::origin`]: crate::config::BackendConfig::origin
    pub fn origin_of(&self, side: PairSide) -> Option<std::result::Result<OriginSpec, String>> {
        let resolved = self.side(side)?;
        Some(
            OriginSpec::parse_with(&resolved.origin, self.tls.clone(), self.protocol)
                .map(|spec| spec.with_preserve_host(self.preserve_host)),
        )
    }

    /// Substitute the placeholders a side's commands may carry.
    ///
    /// Three substitutions and no shell: [`UPSTREAM_PORT_PLACEHOLDER`], [`UPSTREAM_ADDRESS_PLACEHOLDER`]
    /// and — only where a pid is known — [`UPSTREAM_PID_PLACEHOLDER`]. A command that needs anything
    /// else writes a script and names it, the same rule
    /// [`crate::program::split_command`] follows for a worker.
    ///
    /// **A `{port}` on a `unix:` origin is an error rather than an empty string**, because the
    /// alternative is a command line that reaches a program as `--port ` with a blank argument, which
    /// fails somewhere far less obvious than here.
    ///
    /// `{workers}`-style unknown braces are left exactly as written, for the reason
    /// [`SpawnCgiConfig::command`] gives: a command may legitimately carry one (`--json {"a":1}`), and
    /// a placeholder checker invented here would refuse a working deployment.
    ///
    /// [`SpawnCgiConfig::command`]: crate::config::SpawnCgiConfig
    pub fn substitute(
        command: &str,
        origin: &OriginSpec,
        pid: Option<u32>,
    ) -> std::result::Result<String, String> {
        let mut out = command.to_string();
        if out.contains(UPSTREAM_PORT_PLACEHOLDER) {
            match origin.port() {
                Some(port) => out = out.replace(UPSTREAM_PORT_PLACEHOLDER, &port.to_string()),
                None => {
                    return Err(format!(
                    "{UPSTREAM_PORT_PLACEHOLDER} is used in {command:?}, but this side's origin \
                         has no port to substitute — a unix socket has a path instead. Use \
                         {UPSTREAM_ADDRESS_PLACEHOLDER}, or remove the placeholder"
                ))
                }
            }
        }
        if out.contains(UPSTREAM_ADDRESS_PLACEHOLDER) {
            out = out.replace(UPSTREAM_ADDRESS_PLACEHOLDER, &side_address(origin));
        }
        if let Some(pid) = pid {
            out = out.replace(UPSTREAM_PID_PLACEHOLDER, &pid.to_string());
        }
        Ok(out)
    }
}

/// Merge a side's own environment over the backend's, the side winning.
///
/// The order [`ServerConfig::env_for`] states for a single-origin backend, applied to a pair whose
/// baseline lands in the same field it does. Written here so the two shapes cannot resolve
/// differently — a blue/green migration whose new side booted without the server's `DATABASE_URL` is
/// the failure this prevents.
///
/// [`ServerConfig::env_for`]: crate::config::ServerConfig::env_for
fn merge_env(
    baseline: &std::collections::BTreeMap<String, String>,
    own: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let mut merged = baseline.clone();
    merged.extend(own.clone());
    merged
}

/// A side's address as a program would be told it: `host:port`, or the socket's path.
///
/// The path without the `unix:` prefix, because that is the form `php-cgi -b` and `gunicorn --bind`
/// both take — the same convention [`FCGI_ADDRESS_ENV`] follows. The prefix is volucer's own spelling
/// for the configuration file, not something an application server parses.
///
/// Public because [`UPSTREAM_ADDRESS_ENV`] needs the same string the `{address}` placeholder
/// becomes: a supervisor that computed it a second way could export one address and substitute
/// another.
///
/// [`FCGI_ADDRESS_ENV`]: crate::config::FCGI_ADDRESS_ENV
pub fn side_address(origin: &OriginSpec) -> String {
    match origin.host_port() {
        Some((host, port)) => format!("{host}:{port}"),
        None => origin
            .socket_path()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    }
}

pub(super) fn default_upstream_restart_limit() -> u32 {
    3
}

pub(super) fn default_upstream_restart_backoff() -> TimeSpan {
    TimeSpan::from_secs(1)
}

pub(super) fn default_upstream_ready_timeout() -> TimeSpan {
    TimeSpan::from_secs(30)
}

/// The placeholder in a side's `command` that becomes the port from that side's `origin`.
///
/// One placeholder rather than a second command per side, and the same shape `spawn_cgi` settled on
/// (`{address}`, [`FCGI_ADDRESS_ENV`]): the address is stated once, in `origin`, and a command that
/// repeated the port would be a second statement of one fact that the two can only disagree about.
///
/// [`FCGI_ADDRESS_ENV`]: crate::config::FCGI_ADDRESS_ENV
pub const UPSTREAM_PORT_PLACEHOLDER: &str = "{port}";

/// The placeholder in a side's `command` that becomes its whole address: `host:port`, or a socket path.
///
/// The generic form, for a program that wants the address in one argument rather than a host and a
/// port separately.
pub const UPSTREAM_ADDRESS_PLACEHOLDER: &str = "{address}";

/// The placeholder in a side's `reload` command that becomes the pid volucer started.
///
/// `reload = "kill -HUP {pid}"` is `gunicorn`'s hand-over and `reload = "kill -USR2 {pid}"` is Puma's,
/// which is the whole reason it exists: both are better than killing the process, and neither can be
/// written without naming the process. Refused when the side names no `command`, because volucer does
/// not know the pid of a process it did not start.
pub const UPSTREAM_PID_PLACEHOLDER: &str = "{pid}";

/// The environment variable a supervised side's process is told its address through.
///
/// Exported beside the command line rather than instead of a placeholder, for the reason
/// [`FCGI_ADDRESS_ENV`](crate::config::FCGI_ADDRESS_ENV) is: a program that reads its address from the
/// environment needs no substitution at all, and one that takes it as an argument uses the placeholder.
/// Written *after* a configured `env`, so a table cannot point the program at an address the client is
/// not dialling.
pub const UPSTREAM_ADDRESS_ENV: &str = "VOLUCER_UPSTREAM_ADDRESS";

/// The longest a restart backoff grows to.
///
/// A cap rather than unbounded doubling because the point of the backoff is to stop *hammering*,
/// not to stop *recovering*: a twenty-minute delay turns a transient failure into an outage
/// nobody connects to it. One minute is longer than any restart that is going to work and shorter
/// than an operator's patience.
pub const UPSTREAM_RESTART_BACKOFF_CAP: TimeSpan = TimeSpan::from_secs(60);

/// How an `https:` origin is verified.
///
/// Two knobs and no third. There is deliberately **no** `verify = false`: an unverified TLS hop is
/// strictly worse than a plaintext one, because it looks encrypted and checks nothing, and this
/// project already refuses the equivalent shape on the serving side (`[server.tls]` will not put a
/// self-signed certificate on a wire "for a certificate nothing ever trusted"). A deployment that
/// wants that shape writes `http://` on a loopback port and says so out loud.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTlsConfig {
    /// PEM file holding the roots to verify the origin against. Absent means the public roots.
    #[serde(default)]
    pub ca: Option<PathBuf>,

    /// The name to verify against, when it is not the host in `origin`. The common case is
    /// dialling an IP or a service address while the certificate names a host.
    #[serde(default)]
    pub sni: Option<String>,

    /// Whether ALPN may negotiate HTTP/2 on this hop. **On by default**, and `false` is the escape
    /// hatch for one thing: proxying a WebSocket.
    ///
    /// The handshake offers `h2`, then `http/1.1`, so an origin that can multiplex is spoken to in
    /// HTTP/2 and one that cannot downgrades. That is right for every ordinary request and wrong for
    /// a protocol switch: RFC 8441's extended `CONNECT` is the only way a WebSocket may be switched
    /// over HTTP/2, this client does not write one, and the HTTP/1.1 form sent down an h2 connection
    /// arrives with its `Upgrade` and `Connection` already stripped by hyper — so the origin answers
    /// an ordinary `200` and the client gets a page instead of a socket.
    ///
    /// Volucer refuses that combination rather than letting it fail obscurely, and this key is the
    /// fix it names. It is deliberately **not** inferred: it does not turn HTTP/2 off for one route,
    /// it describes what this hop speaks, and a deployment that proxies WebSockets should set it
    /// once and know that every request to that origin is HTTP/1.1.
    ///
    /// Inert — and therefore an error — beside anything but `https://`, where there is no ALPN to
    /// negotiate with. A plaintext origin's protocol is [`UpstreamConfig::protocol`]'s answer.
    #[serde(
        default = "default_upstream_http2",
        skip_serializing_if = "is_upstream_http2_default"
    )]
    pub http2: bool,

    /// PEM certificate chain presented to an origin that requires a client certificate.
    ///
    /// Both `certificate` and `key` or neither, and only on an `https://` origin — the table has
    /// no handshake to describe on anything else, which `OriginSpec::parse` refuses.
    #[serde(default)]
    pub certificate: Option<PathBuf>,

    /// PEM private key for `certificate`.
    #[serde(default)]
    pub key: Option<PathBuf>,
}

/// HTTP/2 over ALPN is on unless a deployment turns it off — see
/// [`UpstreamTlsConfig::http2`].
///
/// A named function rather than `bool`'s `Default`, because `upstream.http2` and this table's key
/// spell a `bool` whose default is `true` and an `#[serde(default)]` on a `bool` is `false`. The
/// alternative — an `Option<bool>` read through an accessor — would make every caller remember to
/// resolve it, which is the shape this project avoids for every other defaulted key.
fn default_upstream_http2() -> bool {
    true
}

/// Omitted from the serialized form when it says what the default already says.
fn is_upstream_http2_default(value: &bool) -> bool {
    *value
}

impl Default for UpstreamTlsConfig {
    fn default() -> Self {
        Self {
            ca: None,
            sni: None,
            http2: true,
            certificate: None,
            key: None,
        }
    }
}

impl UpstreamTlsConfig {
    /// Whether ALPN may negotiate HTTP/2 on this hop.
    ///
    /// An accessor rather than a field read so the `true` default has exactly one spelling in this
    /// tree: a caller that asks the question cannot get a different answer from the one the
    /// handshake acts on.
    pub fn http2(&self) -> bool {
        self.http2
    }

    /// Check the table's own keys. `where_` is the table's path in the configuration
    /// (`backends.app.tls`, `server.forward_auth.tls`), so a refusal names the line to fix.
    pub fn check(&self, where_: &str) -> std::result::Result<(), String> {
        if let Some(ca) = &self.ca {
            if ca.as_os_str().is_empty() {
                return Err(format!(
                    "{where_}.ca is empty; name the PEM file, or remove the key to use the public \
                     roots"
                ));
            }
        }
        if let Some(sni) = &self.sni {
            // The verification name is checked at startup, not at connect time: a typo in `sni` is
            // a configuration mistake, and a configuration mistake belongs where the file is read
            // rather than in a 502 on the first request.
            let sni = sni.trim();
            if sni.is_empty() {
                return Err(format!(
                    "{where_}.sni is empty; name the host the certificate carries, or remove the \
                     key to verify against the origin's own host"
                ));
            }
            // `host:port` and a trailing dot are both refused by this, which is right: a
            // verification name is a DNS name, and a port is not part of one.
            if sni.parse::<std::net::IpAddr>().is_err() && !is_dns_name(sni) {
                return Err(format!(
                    "{where_}.sni {sni:?} is not a host name or IP address"
                ));
            }
        }
        match (&self.certificate, &self.key) {
            (Some(certificate), Some(key)) => {
                if certificate.as_os_str().is_empty() {
                    return Err(format!(
                        "{where_}.certificate is empty; name the PEM file holding the client \
                         certificate chain"
                    ));
                }
                if key.as_os_str().is_empty() {
                    return Err(format!(
                        "{where_}.key is empty; name the PEM file holding the client private key"
                    ));
                }
            }
            (Some(_), None) => {
                return Err(format!(
                    "{where_}.certificate is set but {where_}.key is not; name both, or leave both \
                     out"
                ));
            }
            (None, Some(_)) => {
                return Err(format!(
                    "{where_}.key is set but {where_}.certificate is not; name both, or leave both \
                     out"
                ));
            }
            (None, None) => {}
        }
        Ok(())
    }
}

/// A parsed `origin`, in the configuration model's own terms.
///
/// `volucer-upstream`'s `Origin` is hyper-typed — a `Uri`, an `Authority` — and a configuration
/// model cannot carry one without depending on `hyper`, which this crate deliberately does not.
/// The reverse is fine and is the direction used: this parses, validates and describes, and the
/// client crate builds its `Uri` from it once, at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginSpec {
    /// `host:port` over the network, plaintext or TLS.
    ///
    /// Three fields rather than one string because the three have different rules and the
    /// difference is not reconstructible from the whole: `sni` is what the certificate is verified
    /// against, `host` is what the `Host` header carries, and the two are *meant* to differ when a
    /// deployment dials a service address.
    Network {
        /// `"http"` or `"https"`.
        scheme: &'static str,
        /// The host name or bracketed IPv6 literal, without the port.
        host: String,
        /// The port, defaulted from the scheme when the origin names none.
        port: u16,
        /// How to verify an `https:` origin. Always `Some` for `https`, always `None` for `http`.
        tls: Option<UpstreamTlsConfig>,
        /// That this origin speaks h2c — HTTP/2 with prior knowledge. Never set for `https:`.
        ///
        /// On the *spec* rather than passed beside it because it describes the same thing the other
        /// four fields do: how this address is reached. A caller that got an `OriginSpec` therefore
        /// has the protocol, which is what makes "`protocol` beside a handshake was refused" a
        /// property of the type rather than of `validate` having run.
        protocol: Option<UpstreamProtocol>,
        /// That this origin routes on the client's name, not the dialled address.
        ///
        /// Defaulted rather than required, so the four call sites that have no opinion get `false`
        /// and an operator writing the key gets the same value `UpstreamConfig` holds.
        preserve_host: bool,
    },
    /// A unix socket on this host.
    ///
    /// Only produced on a platform that has one. On Windows the parse refuses `unix:` by name
    /// rather than accepting a path nothing can dial — the same rule `Endpoint` uses.
    #[cfg(unix)]
    Socket {
        /// The socket to dial.
        path: PathBuf,
        /// That this socket speaks h2c. See [`OriginSpec::protocol`].
        ///
        /// A field rather than something inferred from "it is a socket", which would be wrong: the
        /// ordinary unix-socket origin is `php-fpm` or gunicorn speaking HTTP/1.1, and assuming h2
        /// for every socket would break them.
        protocol: Option<UpstreamProtocol>,
        /// That this origin routes on the client's name. See the `Network` arm.
        preserve_host: bool,
    },
}

impl OriginSpec {
    /// Parse an `origin` string, together with the `[backends.<n>.tls]` table that belongs to it.
    ///
    /// One constructor rather than two, and the TLS table is a *parameter* rather than something
    /// attached afterwards, because the two are only meaningful together: a `tls` table beside a
    /// plaintext origin describes a handshake that will never happen, so an origin parsed without
    /// it could not be checked for that at all.
    ///
    /// Strict, and every refusal is a shape that would otherwise be *silently* read as something
    /// else: a bare `host:port` would be a guess between a path and an address, a base path and
    /// credentials would look honoured when nothing consumes them, an unknown scheme would be
    /// treated as plaintext, and a `tls` table beside `http` would look like a verified hop.
    pub fn parse(spec: &str, tls: Option<UpstreamTlsConfig>) -> std::result::Result<Self, String> {
        Self::parse_with(spec, tls, None)
    }

    /// Parse an origin that may also be declared to speak h2c.
    ///
    /// [`OriginSpec::parse`] is this with no protocol, which keeps the four call sites that have no
    /// `protocol` key — a diagnostic, a test, the exporter's endpoint — from inventing one.
    pub fn parse_with(
        spec: &str,
        tls: Option<UpstreamTlsConfig>,
        protocol: Option<UpstreamProtocol>,
    ) -> std::result::Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("it is empty".to_string());
        }

        if let Some(path) = spec.strip_prefix("unix:") {
            if path.is_empty() {
                return Err("the unix socket path is empty".to_string());
            }
            if tls.is_some() {
                return Err(
                    "a [backends.<n>.tls] table is set beside a `unix:` origin, which has no \
                     handshake for it to describe; remove it"
                        .to_string(),
                );
            }
            #[cfg(unix)]
            {
                if path.contains('\0') {
                    return Err("the unix socket path contains a NUL byte".to_string());
                }
                if path.len() > UNIX_SOCKET_PATH_MAX {
                    return Err(format!(
                        "the unix socket path is {} bytes and the platform allows \
                         {UNIX_SOCKET_PATH_MAX}",
                        path.len()
                    ));
                }
                return Ok(OriginSpec::Socket {
                    path: PathBuf::from(path),
                    protocol,
                    // Defaulted for the reason the `Network` arms give: parsing names an origin,
                    // it does not describe a deployment. `with_preserve_host` is what a caller
                    // holding the backend's table uses.
                    preserve_host: false,
                });
            }
            #[cfg(not(unix))]
            {
                return Err(
                    "unix sockets are not available on this platform, and a Windows named \
                            pipe cannot be used here: the HTTP client has no pipe transport, so an \
                            origin must be reached over TCP on Windows"
                        .to_string(),
                );
            }
        }

        let (scheme, rest) = spec.split_once("://").ok_or_else(|| {
            format!(
                "{spec:?} has no scheme; write `http://127.0.0.1:3000` (a bare `host:port` would \
                 be neither plaintext nor TLS for certain, so it is not guessed at)"
            )
        })?;
        let scheme: &'static str = match scheme {
            "http" => "http",
            "https" => "https",
            other => {
                return Err(format!(
                    "{other:?} is not a scheme an origin can be reached with; use `http`, `https` \
                     or `unix`"
                ))
            }
        };

        // Everything before the first `/` is authority. A path, a query or a fragment after it
        // would have to be joined with the request's own, and a prefix joined without saying so is
        // worse than one that is refused — a route prefix belongs in the route table, where it is.
        let (authority, tail) = match rest.find(['/', '?', '#']) {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        // Checked before the path, so `http:///api` is reported as having no host rather than as
        // carrying a path — the missing host is the mistake that makes the rest unreadable.
        if authority.is_empty() {
            return Err("it has no host; write `http://127.0.0.1:3000`".to_string());
        }
        if !tail.is_empty() && tail != "/" {
            return Err(format!(
                "it carries the path {tail:?}; an origin is only an address, and a route prefix \
                 belongs in the route table (`path_prefix = ...`)"
            ));
        }
        if authority.contains('@') {
            return Err(
                "it carries credentials, which an origin has no use for: volucer forwards \
                        the client's credentials, never an origin's own"
                    .to_string(),
            );
        }

        let (host, port) = split_authority(authority, scheme)?;
        match scheme {
            // Absent means the public roots, which is the right default for a publicly-trusted
            // origin and the wrong one for an internal service — which is exactly why it is the
            // documented default rather than something inferred.
            "https" => Ok(OriginSpec::Network {
                scheme,
                host,
                port,
                tls: Some(tls.unwrap_or_default()),
                protocol: None,
                // Defaulted here and set by the caller that has the backend's table: `parse` names
                // an origin, it does not describe a deployment.
                preserve_host: false,
            }),
            _ => {
                if tls.is_some() {
                    return Err(format!(
                        "a [backends.<n>.tls] table is set beside the `{scheme}` origin {spec:?}, \
                         which has no handshake for it to describe; remove it, or make the origin \
                         `https://`"
                    ));
                }
                Ok(OriginSpec::Network {
                    scheme,
                    host,
                    port,
                    tls: None,
                    protocol,
                    preserve_host: false,
                })
            }
        }
    }

    /// The scheme, as it is written in configuration.
    pub fn scheme(&self) -> &'static str {
        match self {
            OriginSpec::Network { scheme, .. } => scheme,
            #[cfg(unix)]
            OriginSpec::Socket { .. } => "unix",
        }
    }

    /// The `host:port` the origin is dialled at, when there is one.
    ///
    /// The port is the resolved one, so a caller reporting "nothing is listening on
    /// 127.0.0.1:80" from `http://127.0.0.1` names the port that was actually chosen rather than
    /// the empty string the file contains.
    pub fn host_port(&self) -> Option<(String, u16)> {
        match self {
            OriginSpec::Network { host, port, .. } => Some((host.clone(), *port)),
            #[cfg(unix)]
            OriginSpec::Socket { .. } => None,
        }
    }

    /// The port this origin is dialled at, when it has one.
    ///
    /// One accessor over both variants for the reason [`OriginSpec::protocol`] gives: the question is
    /// "what port would a command be told", and a socket has none. The `{port}` placeholder resolves
    /// through this, so a substitution and a dial cannot name different ports.
    pub fn port(&self) -> Option<u16> {
        match self {
            OriginSpec::Network { port, .. } => Some(*port),
            #[cfg(unix)]
            OriginSpec::Socket { .. } => None,
        }
    }

    /// The socket path, for a `unix:` origin.
    pub fn socket_path(&self) -> Option<&Path> {
        match self {
            OriginSpec::Network { .. } => None,
            #[cfg(unix)]
            OriginSpec::Socket { path, .. } => Some(path),
        }
    }

    /// How to verify this origin.
    ///
    /// `None` for plaintext and for a socket, `Some` for `https` — and the field is *not* optional
    /// in the `https` case, which is what makes "verification is not optional" a property of the
    /// type rather than a rule somebody has to remember.
    pub fn tls(&self) -> Option<&UpstreamTlsConfig> {
        match self {
            OriginSpec::Network { tls, .. } => tls.as_ref(),
            #[cfg(unix)]
            OriginSpec::Socket { .. } => None,
        }
    }

    /// Whether this origin is reached over TLS.
    pub fn is_tls(&self) -> bool {
        self.tls().is_some()
    }

    /// Whether this origin was declared to speak h2c, on either transport.
    ///
    /// Read by the client's connector to answer `negotiated_h2()` for a plaintext or socket origin.
    /// Never `true` for `https:`, and that is structural rather than checked here: the `https` arm of
    /// the parser writes `protocol: None` unconditionally, so a spec that came from an `https://`
    /// string cannot carry a claim even if one was passed in.
    ///
    /// One accessor over both variants rather than one per transport, because the *question* is one
    /// question — "does this address speak HTTP/2 with prior knowledge?" — and a unix-socket gRPC
    /// backend is the shape this key exists for. A second accessor for sockets would be an invitation
    /// to forget the case that matters.
    pub fn protocol(&self) -> Option<UpstreamProtocol> {
        match self {
            OriginSpec::Network { protocol, .. } => *protocol,
            #[cfg(unix)]
            OriginSpec::Socket { protocol, .. } => *protocol,
        }
    }

    /// That this origin routes on the name the client asked for, on an h2 hop too.
    ///
    /// One accessor over both variants for the reason [`OriginSpec::protocol`] gives, and defaulted
    /// to `false` in [`OriginSpec::parse`] because parsing names an address rather than describing a
    /// deployment. The caller holding the backend's table is what sets it, through
    /// [`OriginSpec::with_preserve_host`].
    pub fn preserve_host(&self) -> bool {
        match self {
            OriginSpec::Network { preserve_host, .. } => *preserve_host,
            #[cfg(unix)]
            OriginSpec::Socket { preserve_host, .. } => *preserve_host,
        }
    }

    /// State that this origin routes on the client's name.
    ///
    /// A builder rather than a fifth parameter on `parse`, because only the one caller that has the
    /// backend's `[backends.<n>]` table in hand knows the answer — the other four call sites parse an
    /// address and nothing else.
    pub fn with_preserve_host(mut self, preserve_host: bool) -> Self {
        match &mut self {
            OriginSpec::Network {
                preserve_host: field,
                ..
            } => *field = preserve_host,
            #[cfg(unix)]
            OriginSpec::Socket {
                preserve_host: field,
                ..
            } => *field = preserve_host,
        }
        self
    }

    /// Whether the origin is on this host rather than across a network.
    ///
    /// Used to decide whether plaintext is worth warning about: a loopback origin is this
    /// deployment talking to itself and has nothing to protect, while a plaintext hop to another
    /// host is the one place an operator may not have realised there is no encryption.
    pub fn is_local(&self) -> bool {
        match self {
            OriginSpec::Network { host, .. } => {
                let bare = host.trim_start_matches('[').trim_end_matches(']');
                bare.eq_ignore_ascii_case("localhost")
                    || bare == "::1"
                    || bare
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }
            #[cfg(unix)]
            OriginSpec::Socket { .. } => true,
        }
    }
}

/// Split `host[:port]`, refusing the shapes that cannot be dialled.
///
/// A bracketed IPv6 literal keeps its brackets: they are what distinguishes the colons in the
/// address from the one before the port, so stripping them here would make the address ambiguous
/// to everything downstream. Everything else is `SocketAddr`'s rule, taken from `parse_listener`
/// so an origin and a listener cannot disagree about what a `host:port` is.
fn split_authority(authority: &str, scheme: &str) -> std::result::Result<(String, u16), String> {
    let default_port = if scheme == "https" { 443 } else { 80 };

    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| format!("{authority:?} opens an IPv6 literal without closing it"))?;
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|source| format!("{host:?} is not an IPv6 address: {source}"))?;
        let port = match after {
            "" => default_port,
            _ => after
                .strip_prefix(':')
                .ok_or_else(|| {
                    format!(
                        "{authority:?} has something after the IPv6 literal that is \
                                        not a `:port`"
                    )
                })?
                .parse::<u16>()
                .map_err(|source| format!("{authority:?} has no usable port: {source}"))?,
        };
        return Ok((format!("[{host}]"), port));
    }

    match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.is_empty() {
                return Err(format!("{authority:?} names a port with no host"));
            }
            if host.contains(':') {
                return Err(format!(
                    "{authority:?} has a bare IPv6 address; write it in brackets, e.g. \
                     `[{host}]:{port}`"
                ));
            }
            let port = port
                .parse::<u16>()
                .map_err(|source| format!("{authority:?} has no usable port: {source}"))?;
            Ok((host.to_string(), port))
        }
        None => Ok((authority.to_string(), default_port)),
    }
}
