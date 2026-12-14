//! The `worker` backend: a pool of application processes this server drives.

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Command line that starts the persistent worker, e.g. `php worker.php`.
    pub command: String,

    /// Number of worker processes. `0` means one per logical CPU.
    #[serde(default = "default_workers")]
    pub workers: u32,

    /// Recycle a worker once its resident set exceeds this many megabytes.
    #[serde(default)]
    pub memory_limit: Option<ByteSize>,

    /// Recycle a worker after this many requests.
    ///
    /// **`0` means "never recycle"**, matching php-fpm's `pm.max_requests = 0` and
    /// RoadRunner's `max_jobs: 0`. That is the opposite of what a bare
    /// `served >= max` comparison would do, and the difference is not academic: a
    /// php-fpm pool config carrying `pm.max_requests = 0` is the common production
    /// case, and copying it here used to destroy the worker after every request —
    /// one application boot per request, which is the deployment model this backend
    /// exists to avoid. Absent and zero therefore both mean "no limit".
    #[serde(default)]
    pub max_requests: Option<u64>,

    /// Working directory for the worker process.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// How long a single request may take before the worker is replaced, in milliseconds.
    ///
    /// **The key that was missing, and the reason is a real workload rather than tidiness.** The
    /// value was hard-coded at thirty seconds, so a request that legitimately takes sixty — a report
    /// export, a slow external call, a large upload being processed — could not be served at all: the
    /// pool killed the worker mid-request and the client saw a 502. Nothing in the file said so, and
    /// nothing in `check` reported it, so the only way to find out was to watch it happen.
    ///
    /// Thirty seconds by default, which is what the constant was. `0` is refused rather than read as
    /// "no limit": a worker with no deadline is a worker that can be lost for ever with the slot it
    /// holds, and a deployment that wants a long deadline has a number to write.
    #[serde(default)]
    pub request_timeout: Option<TimeSpan>,

    /// How often to ping an idle worker, in milliseconds. **`0` means never, and never is the
    /// default.**
    ///
    /// # What this is for, and why it is opt-in
    ///
    /// A worker's read on its channel can carry a deadline — PHP's `default_socket_timeout` is
    /// **60 seconds** and is captured when the stream is created, and any SDK may set its own. A
    /// deadline that lands on an *idle* read cannot be told from the server closing the channel:
    /// both return end-of-file. Measured, a PHP worker's `stream_get_contents` returns `''` for both
    /// and only `stream_get_meta_data()['timed_out']` separates them, so an SDK that does not ask
    /// ends the worker. A pool left quiet past that deadline therefore loses **every slot at once**,
    /// on the first request after the gap: 96 children gone in 200 ms, 96 replacements, a handful of
    /// 502s. A `PING` inside the window is what stops the read from ever being idle.
    ///
    /// # Why it is not on by default
    ///
    /// Because it is only correct for a worker that answers one. A worker that does not understand
    /// `PING` does not ignore the frame — it treats an unknown type as a protocol error and exits,
    /// because skipping a frame would misalign its reader. So the pool pings only a worker that
    /// advertised [`HelloAck::answers_ping`], and turns the keepalive off **pool-wide** the first
    /// time one fails. A default of "on" would therefore be a default that pings a third-party
    /// worker into a respawn loop until it discovered the capability by destroying it.
    ///
    /// The PHP SDK advertises the capability, so a PHP deployment can turn this on and get the
    /// protection. The SDK-side fix is the real fix — a worker should tell a deadline from a close —
    /// and this is the defence for a worker that has not taken it.
    ///
    /// [`HelloAck::answers_ping`]: volucer_worker::HelloAck::answers_ping
    #[serde(default)]
    pub idle_ping: Option<TimeSpan>,

    /// Extra environment variables for the worker process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Which control namespaces this backend's workers may call.
    ///
    /// **Absent means none, and that is the whole point of the key.** A worker's channel is a
    /// remote-execution surface, and the only thing protecting it
    /// is which methods the server agreed to answer. So a backend that faces the public gets a
    /// registry without `workers`, and therefore cannot restart its siblings, while an operator's
    /// worker gets one that can. A process-wide registry would give every worker every
    /// capability, which is the shape the design refuses.
    ///
    /// Named rather than spelled as method names: the unit of capability here is the namespace,
    /// because that is the unit a handler is written and reviewed as, and because `["kv"]` is a
    /// one-line diff where a list of verbs is a diff per verb that no reviewer reads.
    ///
    /// Only a `worker` backend has this key at all: the other three have no channel to install a
    /// handler on, and their configuration tables refuse it rather than accept a key that
    /// advertises a surface which does not exist.
    #[serde(default)]
    pub services: Vec<String>,

    /// Which gRPC services this backend's workers may be asked to handle.
    ///
    /// **The opposite direction from `services`, and that is why it is a second key.** `services`
    /// decides what the application may *call*; this decides what may be *delivered* to it. A
    /// gRPC call arriving at `/greeter.Greeter/SayHello` is matched against this list by service
    /// name, and a request naming a service that is not here never reaches a worker: it is answered
    /// `UNIMPLEMENTED` by the server itself, which is what a gRPC client expects from a server that
    /// does not implement a method.
    ///
    /// **Absent means none**, exactly as for `services`, and for the same reason: the list is the
    /// whole of what a route may reach, so the safe default has to be the empty one. A backend that
    /// names no gRPC service answers `UNIMPLEMENTED` to every gRPC call, which is also the right
    /// answer for a worker that was never meant to speak gRPC at all — including a plain PHP
    /// application that a misconfigured client happens to send `content-type: application/grpc` to.
    ///
    /// Only a `worker` or an `attach` backend has the key. Both have a channel the server agreed to
    /// install a handler on and a process that outlives a request; `external` and `spawn_cgi` reset
    /// per request and have no such contract, and an `upstream` speaks gRPC itself and needs no
    /// permission from here — the gRPC tiers are: the `upstream` backend relays to an origin that
    /// already speaks gRPC, and the `worker` backend is the application serving the service itself.
    ///
    /// **Service names, not paths and not methods.** `"greeter.Greeter"` is a service; a method
    /// underneath it (`SayHello`) is the application's business, because a method the application
    /// does not implement is a method it can answer `UNIMPLEMENTED` to itself. Listing methods here
    /// would mean editing the server's configuration on every application deploy, which is the
    /// coupling the whole design exists to avoid.
    #[serde(default)]
    pub grpc_services: Vec<String>,

    /// Serve **any** gRPC service this backend's workers are sent, without naming them.
    ///
    /// The opt-out from [`WorkerConfig::grpc_services`], and it is a *deliberate* one rather than
    /// the lack of a list: absent `grpc_services` grants nothing, which is the safe default, so
    /// "serve whatever arrives" has to be something an operator wrote down.
    ///
    /// **This gives up the boundary the list exists for.** `grpc_services` is checked before the
    /// request body is read, so a caller cannot spend a body copy or a worker slot on a service the
    /// deployment does not serve; with this set, every well-formed `/pkg.Service/Method` is delivered
    /// and the application answers `UNIMPLEMENTED` itself after decoding. It is right for a backend
    /// whose service set is genuinely dynamic — one that is discovered at runtime rather than
    /// written down — and [`Self::grpc_proto`] is the answer for the much more common case of a set
    /// that is large or churning but *declared* somewhere.
    ///
    /// It is legal **only on a `worker` or `attach` backend**, and only when [`Self::grpc_services`]
    /// and [`Self::grpc_proto`] are both empty: two statements about one thing that can disagree is
    /// refused everywhere else in this file. A startup warning names the backend, so a
    /// public-facing worker granted everything says so in the log rather than only in the file.
    #[serde(default)]
    pub grpc_serve_any: bool,

    /// Read the gRPC services from `.proto` files instead of naming them.
    ///
    /// **The same grant as [`Self::grpc_services`], from the source that cannot go stale.** A
    /// deployment whose application already has `.proto` files has exactly one reliable statement of
    /// which services exist, and a hand-maintained copy of it in this file is a second one that will
    /// eventually disagree — in the silent direction, because a service that was added and not
    /// listed is answered `UNIMPLEMENTED` with no log line saying why.
    ///
    /// Each entry is a `.proto` file or a directory that is searched recursively, resolved against
    /// the directory holding this configuration file (the rule `[server.tls] certificate` and
    /// [`Config::kv`]'s paths already follow). Only the `package` and the top-level `service`
    /// declarations are read: an `import` is not followed, because a service's name depends on
    /// nothing an import resolves.
    ///
    /// **Read when the configuration is loaded**, which is what makes it reloadable: the resolved
    /// names become [`Self::grpc_services`] before anything is served, so a `SIGHUP` re-reads the
    /// files and a changed set takes effect on the next request with no restart. A file that cannot
    /// be read, or a set that resolves to no service at all, refuses the load — the same
    /// whole-or-nothing rule the rest of the file follows, because a backend silently granted
    /// nothing is the failure this key exists to remove.
    ///
    /// It is **mutually exclusive** with [`Self::grpc_services`] and with
    /// [`Self::grpc_serve_any`]: they are three statements about one set, and every way of resolving
    /// them silently ignores one. `volucer check` prints the files and the names they produced, so a
    /// directory that brings in more services than intended is visible rather than inferred.
    #[serde(default)]
    pub grpc_proto: Vec<PathBuf>,

    /// The names [`Self::grpc_proto`] resolved, or empty.
    ///
    /// **Not a statement in the file, and deliberately not deserializable**: `skip` means a file that
    /// names this key is refused as an unknown field, so the three ways to say which services this
    /// backend serves stay three. This is the *result* of one of them.
    ///
    /// It is a separate field rather than writing the resolved names back into
    /// [`Self::grpc_services`] because those two keys are mutually exclusive: an expansion that
    /// filled the list would produce a configuration its own validator refuses, which is a trap
    /// whose only symptom would be a `check` on an already-loaded file.
    #[serde(skip)]
    pub grpc_proto_services: Vec<String>,

    /// Whether the per-frame `crc32c` is verified.
    ///
    /// Defaults to [`ChecksumMode::Required`], which is what every volucer release
    /// before this option did, so a configuration that does not mention it is unchanged on
    /// the wire. Setting `optional` lets a worker that also agrees omit the checksum; the
    /// negotiation is in the handshake, so a worker that does not understand the offer
    /// simply keeps checksumming — see [`ChecksumMode`].
    #[serde(default)]
    pub checksum: ChecksumMode,

    /// Measure how long each request waited for a slot, and report it at shutdown.
    ///
    /// **Off by default, because the figures were always produced and almost never read.** The
    /// pool charged every request two clock reads — one on acquisition, one on completion — to
    /// fill counters whose only consumer is the exit summary. That is not a cheap pair on every
    /// host: where the clocksource is not TSC (`xen` on a virtualised host, which is the common
    /// case) `clock_gettime` is a **syscall at ~245 ns**, so the pair was a syscall and a
    /// conditional subtraction on the hot path of every request for a number nobody looked at.
    ///
    /// Turning it on is the right thing for a deployment tuning `workers`, where the mean and
    /// the p50/p99 spread are exactly the evidence that says whether a slow tail is the pool's
    /// queueing or something else. Turning it on *costs* that measurement, which is why it is a
    /// decision and not a default.
    ///
    /// When off, the shutdown report says nothing rather than reporting zero: "not measured" and
    /// "measured, and it was zero" are different facts, and the second one is the interesting
    /// answer.
    #[serde(default)]
    pub measure_wait: bool,
    // `services` is declared above, before the transport docs, because it is the key an
    // operator reads first: it is the one that decides what the application may ask for.
    /// How the server and a worker are connected.

    /// How the server and a worker are connected.
    ///
    /// Defaults to the platform's better transport: [`WorkerTransport::Socket`] on Windows
    /// and [`WorkerTransport::Pipe`] everywhere else. The split is measured rather than
    /// assumed. PHP's stream layer takes **~8 ms median (15 ms p95)** to return from a
    /// blocking read on a Windows pipe, against **~0.09 ms** for the same read on a socket;
    /// on a request path that was **21× on the whole `/items` route** (15.24 ms vs 0.72 ms
    /// median, 9 runs of 1000 requests each). A Rust process reading the identical pipe
    /// returns in 0.010 ms, and RoadRunner — a different server with a different protocol —
    /// measured the same 15 ms, so the cost is PHP's pipe read on Windows rather than
    /// anything volucer does. On Linux the ordering is the other way round and much
    /// smaller, so the pipe stays the default there.
    #[serde(default)]
    pub transport: WorkerTransport,

    /// Where the server listens for the [`WorkerTransport::Socket`] transport: a unix
    /// socket path **prefix**, not a finished path.
    ///
    /// **`transport` decides the kind of transport; this decides the address.** Omitting it
    /// keeps the loopback ephemeral port this backend has always used, so no existing
    /// configuration changes meaning — which is why this is a second key rather than a third
    /// [`WorkerTransport`] variant. A variant would have had to describe an address too, and
    /// `socket = "unix:/run/x"` already reads the same way here as it does for `external`,
    /// `attach` and `spawn_cgi`.
    ///
    /// The value is a prefix because the pool appends `.<slot>.sock`, for the reason
    /// [`SpawnCgiConfig::socket`] gives at length: one socket per worker is what lets an
    /// individual worker be reached, recycled and reasoned about on its own. A single shared
    /// socket would be one queue, and `workers` would stop meaning anything.
    ///
    /// `unix:` is required and a bare path is refused. A bare path is a *relative* path, so
    /// the same string copied from an `external` backend's `socket` would bind a file
    /// literally named `unix:/run/php/php8.3-fpm.sock` in the working directory rather than
    /// failing — the one mistake this key exists to make impossible.
    ///
    /// Refused beside [`WorkerTransport::Pipe`] rather than ignored: a key that is read by
    /// nothing looks supported and is not, which is why `spawn_fpm` was removed.
    #[serde(default)]
    pub socket: Option<String>,

    /// Request headers this worker must never receive from a client. See
    /// [`UpstreamConfig::strip_headers`](super::UpstreamConfig::strip_headers) for what naming one
    /// means; the list applies to every backend kind and reaches a worker as `HTTP_<NAME>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strip_headers: Vec<String>,
}

/// How a worker process is connected to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerTransport {
    /// The worker's own `stdin`/`stdout`. Portable, needs nothing from the worker, and
    /// the fastest option on Linux and macOS.
    Pipe,
    /// A loopback TCP socket, for Windows, where PHP's pipe reads are slow. The server
    /// listens on an ephemeral loopback port and passes it to the worker as
    /// `VOLUCER_WORKER_SOCKET`; the worker connects back. The transport is
    /// indistinguishable to the protocol, which is why nothing above this setting changes.
    Socket,
}

impl Default for WorkerTransport {
    /// Windows gets a socket, everything else gets a pipe.
    ///
    /// A hand-written `Default` rather than `#[default]` on a variant, because the better
    /// transport is a property of the platform and not of the enum. Getting this wrong is
    /// expensive in the quiet way: a Windows deployment that leaves the setting out used to
    /// pay 15 ms of scheduler latency per request and look healthy doing it — every request
    /// answered, every status 200, no log line anywhere.
    fn default() -> Self {
        if cfg!(windows) {
            WorkerTransport::Socket
        } else {
            WorkerTransport::Pipe
        }
    }
}

impl WorkerTransport {
    /// True when the transport is the worker's own stdio.
    pub fn is_pipe(self) -> bool {
        matches!(self, WorkerTransport::Pipe)
    }

    /// The name as it is written in configuration, for logs and diagnostics.
    ///
    /// Worth logging even though it is usually the default: the transport is invisible in
    /// the protocol, so a deployment that ends up on the wrong one behaves identically
    /// except for how fast it is.
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerTransport::Pipe => "pipe",
            WorkerTransport::Socket => "socket",
        }
    }
}

impl std::fmt::Display for WorkerTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The environment variable carrying the address a socket-transport worker must connect to.
///
/// The server listens before starting the worker, so the address is known up front and the
/// worker is told rather than having to discover it.
pub const WORKER_SOCKET_ENV: &str = "VOLUCER_WORKER_SOCKET";

/// The environment variable naming the relay an `attach` backend dials, for a supervisor that
/// would rather read it than take it as an argument.
///
/// **The one address both halves of an `attach` deployment must agree on, and until this existed
/// they agreed by being written twice.** `VOLUCER_WORKER_SOCKET` cannot do this job: there is no
/// spawned child to inherit it, so a supervisor that read it would be reading whatever an
/// enclosing environment happened to leave there. This is the variable the *operator* sets, in
/// the unit file or the container's environment, and both the server and the SDK read it — so
/// `relay` may be omitted from the configuration entirely and the supervisor needs no argument.
///
/// Named `_SOCKET` to match [`WORKER_SOCKET_ENV`], and it is a naming convention rather than a
/// claim about the transport: a relay may legitimately be `host:port` for a supervisor in another
/// container, and that variable's own value is a TCP address too.
pub const RELAY_SOCKET_ENV: &str = "VOLUCER_RELAY_SOCKET";

/// The environment variable carrying the address a `spawn_cgi` slot must bind, and the
/// placeholder a slot's `command` may use in place of it.
///
/// A slot's address is decided by the pool — one per process, so that a process can be
/// recycled, counted and reasoned about on its own — which means the program cannot choose it
/// and has to be told. Two forms, because both exist in the wild: `command = "flup-fcgi
/// {address}"` for a program that takes it as an argument, and this variable for one that reads
/// its bind address from the environment.
///
/// The same value is in both, so a deployment may use either, or both. Both are written *after*
/// a configured `env` table, so a table cannot point the program at an address the pool is not
/// connecting to.
pub const FCGI_ADDRESS_ENV: &str = "VOLUCER_FCGI_ADDRESS";

/// The placeholder a `spawn_cgi` `command` uses for the address its slot must bind.
pub const FCGI_ADDRESS_PLACEHOLDER: &str = "{address}";

/// The placeholder a `spawn_cgi` `command` uses for the number of requests its slot may serve at
/// once — the resolved `concurrency`, which is the same number the pool hands that address as
/// permits.
///
/// **Here because the same number otherwise has to be written twice.** A program that forks its
/// own workers is told how many by the same `command` string that is told the address, so
/// `command = "gunicorn app.wsgi --workers 4 --bind {address}"` beside `concurrency = 4` states
/// one fact in two places with nothing checking that they agree. Raising `concurrency` to `8`
/// and leaving the `--workers 4` behind is a pool that holds eight connections against a program
/// with four workers, where the surplus waits in the socket backlog and nothing counts it. With
/// `--workers {concurrency}` there is one statement and nothing to drift.
///
/// **Substituted with the resolved value, not the configured one**, because `concurrency = 0`
/// means one: a program handed `0` where it expects a worker count is a program that starts
/// nothing, and the pool would be admitting one request to it. The substituted number is
/// [`crate::config::SpawnCgiConfig::slot_concurrency`], so it is by construction the number of
/// permits the pool holds for that address.
///
/// **`{workers}` deliberately has no counterpart.** A slot's command is started once per slot
/// with its own address, so "how many siblings do you have" is a fact about a different layer,
/// and a program told it would be invited to divide work or ports the pool has already divided.
/// It is refused by name rather than passed through as a literal, because a command line carrying
/// the text `{workers}` fails inside the program with a message that names neither volucer nor
/// the key.
pub const FCGI_CONCURRENCY_PLACEHOLDER: &str = "{concurrency}";

/// The placeholder that deliberately does **not** exist, named so it can be refused with an
/// explanation instead of reaching the program.
///
/// A slot's command is started once per slot with its own address, so the number of slots is not
/// a fact about that process — it is a fact about how many of it volucer starts. A program told
/// `{workers}` would be invited to divide work, ports or a shared resource by a number the pool
/// has already divided, which is the failure this placeholder's absence prevents. Left to the
/// program, the text arrives as an argument, its argument parser rejects it (or reads it as a
/// name), and the operator sees an error that names neither volucer nor `workers`.
pub const WORKERS_PLACEHOLDER: &str = "{workers}";

/// The call namespaces a worker backend may be granted, and the fixed half of the allow-list
/// `WorkerConfig::services` is checked against.
///
/// **An allow-list rather than "anything the registry will accept", because a misspelled
/// namespace must be a startup failure rather than a silent refusal at call time.** A worker
/// granted `["workes"]` has no capability at all, and the only symptom would be an application
/// that reports "the server refused the call" — which reads as a server bug, not a typo. The
/// same argument `#[serde(deny_unknown_fields)]` makes for a misspelled *key* applies to a
/// misspelled *value* here.
///
/// The list is the namespaces `volucer-server` implements that need no configuration of their own,
/// and it lives in `volucer-core` because validation does. A service that *is* configuration — a KV
/// storage, whose name is chosen by the deployment — is not here: it is checked against the tables
/// in the same file, by [`Config::is_a_call_service`]. Adding a fixed service means adding a name
/// here, which is the one place a reviewer has to look to see the whole surface a worker can reach.
pub const CALL_NAMESPACES: &[&str] = &[
    // The deployment's own description, redacted. The pools: `workers.list` and `workers.reset`.
    "config",
    "workers",
    // The live WebSocket connections: `websocket.send`, `publish`, `close`, `connections` and
    // `channels`. Fixed rather than named — an application names the *channel* in the call, not the
    // service — so it is here rather than checked against a table. Unlike `lock` and `jobs`, it needs
    // no table of its own: the registry is created by whichever route configured one.
    "websocket",
];

/// Check one backend's `services` list, by name and for duplicates.
///
/// **One function for all five backend kinds**, because the rule is one rule and a second copy of
/// this message is how a fix reaches a `worker` and not an `external`. What differs between the
/// kinds is *where the list lives*, which kinds consult it at all — a `worker`'s workers reach the
/// same namespaces over their channel, and a FastCGI backend's application reaches them over
/// `[rpc]` — and whether the backend owns a **worker pool**, which is the one capability that is not
/// about configuration at all.
///
/// # Three refusals, and the third is why this takes a kind
///
/// A name can be wrong in three ways, and they want different sentences: it is not a spelling
/// any grant has (`"kv..get"`), it is a method this server does not serve (`"workers.restart"`), or
/// it is a real method that **this backend can never honour**. The third is `workers.reset` on a
/// backend that owns no pool: only a `worker` or an `attach` backend has one, so a `spawn_cgi`
/// application granted a reset was a grant documented as useless rather than refused. It is refused
/// now, by name, and the message says which kinds can take it — because the fix is either to drop
/// the method from the list or to change the backend's kind, and an operator should not have to
/// discover that from the source.
///
/// The message names every namespace the deployment actually has, rather than only the rule,
/// because the failure it prevents is the quiet one: `services = ["kv.session"]` against a
/// `[kv.sessions]` table is a worker that boots, serves traffic, and cannot reach a cache it was
/// told it had.
pub(super) fn validate_services(
    config: &Config,
    backend: &str,
    kind: &str,
    services: &[String],
) -> Result<()> {
    let owns_a_pool = owns_a_worker_pool(kind);
    let mut seen = std::collections::BTreeSet::new();
    for service in services {
        let Some(grant) = Grant::parse(service) else {
            return Err(Error::Config(format!(
                "backends.{backend}: services contains {service:?}, which is not a call name; \
                 write a namespace (\"workers\"), a method (\"workers.list\"), a KV storage \
                 (\"kv.sessions\") or a KV method (\"kv.sessions.get\")"
            )));
        };
        if !config.is_a_call_service(&grant) {
            return Err(Error::Config(format!(
                "backends.{backend}: services contains {service:?}, which is not a namespace the \
                 server implements; known namespaces are {known}, a KV storage is named \
                 \"kv.<name>\" — {storages} — locks are reached as \"lock\", which {lock}, and the \
                 queues are reached as \"jobs\", which {jobs}",
                known = CALL_NAMESPACES
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", "),
                storages = if config.kv.is_empty() {
                    "no [kv.*] table is configured at all".to_string()
                } else {
                    format!(
                        "this deployment has {}",
                        config
                            .kv
                            .keys()
                            .map(|name| format!("\"kv.{name}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
                lock = if config.lock.is_some() {
                    "this deployment has a [lock] table"
                } else {
                    "needs a [lock] table to be configured"
                },
                jobs = if config.jobs.is_some() {
                    "this deployment has a [jobs] table".to_string()
                } else {
                    "needs a [jobs] table to be configured".to_string()
                }
            )));
        }
        // A method a *namespace* does not serve at all, which is a spelling mistake rather than a
        // grant this backend cannot honour. Named separately so the message can list the verbs,
        // which is the thing an operator needs and cannot guess: `lock.steal` reads like a method
        // and was documented as one while no namespace implemented it.
        if let Some(verb) = grant.verb() {
            let known = Method::verbs_of(grant.namespace());
            if !known.contains(&verb) {
                return Err(Error::Config(format!(
                    "backends.{backend}: services contains {service:?}, and the {namespace} \
                     namespace does not serve {verb:?}; it serves {known}",
                    namespace = grant.namespace(),
                    known = known
                        .iter()
                        .map(|verb| format!("\"{verb}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        // And the one capability that is a property of the backend rather than of the file: a pool
        // to index. Refused rather than documented, because a grant nothing can honour is the
        // failure this whole allow-list exists to prevent.
        if !owns_a_pool && grant.covers("workers.reset") {
            return Err(Error::Config(format!(
                "backends.{backend}: services contains {service:?}, but a `{kind}` backend has no \
                 worker pool, so `workers.reset` has no index to act on; only a `worker` or an \
                 `attach` backend owns one. Drop the grant, or grant \"workers.list\" alone if the \
                 application only needs to see the pools"
            )));
        }
        if !seen.insert(service) {
            return Err(Error::Config(format!(
                "backends.{backend}: services names {service:?} twice"
            )));
        }
    }
    Ok(())
}

/// Whether a backend kind owns a worker pool that `workers.reset` can index.
///
/// **Three kinds do, and `spawn_cgi` is the one that was added.** `WorkerPool` is what `Worker` and
/// `Attach` build — the kinds that speak the framed protocol over a pipe and hold a channel — and
/// `CgiPool` is what `SpawnCgi` builds: a process per slot with an address of its own, which is
/// exactly what "reset slot N" means. It was left out while a reset had no way to reach it, so the
/// refusal here was honest; now that `CgiPool::restart` exists and the pool is published to
/// `PoolDirectory`, a grant that would succeed must not be refused.
///
/// `external` and `upstream` still are: an `external` slot is one of `php-fpm`'s children, which
/// volucer cannot signal, and an origin has no slots at all.
///
/// This is the same set the status routes and [`crate::preflight`] use to decide whether
/// `[status] allow` has something behind it, kept here so the call plane and the routes cannot
/// disagree about which backends have a pool.
pub fn owns_a_worker_pool(kind: &str) -> bool {
    matches!(kind, "worker" | "attach" | "spawn_cgi")
}

/// How strictly the worker protocol's per-frame `crc32c` is enforced.
///
/// A configuration-level mirror of the protocol's `Checksum` policy. It lives here
/// rather than importing the worker crate's enum so that the configuration model stays
/// free of the protocol crate, which is what lets `volucer-core` be the leaf that every
/// other crate depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumMode {
    /// Every frame must carry a verified checksum, and one that claims otherwise is
    /// refused. The default, and the only mode an older worker can be driven in.
    #[default]
    Required,
    /// The handshake may agree to omit the checksum. A frame that still carries one is
    /// verified; only a frame that declares it has none is read without hashing it.
    Optional,
}

impl ChecksumMode {
    /// True when the checksum is enforced, for logging and tests.
    pub fn is_required(self) -> bool {
        matches!(self, ChecksumMode::Required)
    }
}
