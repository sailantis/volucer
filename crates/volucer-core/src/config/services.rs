//! The named side-services: trace export, key-value storages, locks and queues.
//!
//! Grouped together because they answer one question for a worker — which call namespaces the
//! deployment provides. A table here is what makes `["kv.sessions"]`, `["lock"]` or `["jobs"]` a
//! name a backend may put in its `services` list.

use super::*;

/// `[telemetry]`: where spans go, and what this process calls itself.
///
/// # Why this is not `[status.metrics]` with more keys
///
/// They are two protocols with different transports and different failure modes. Prometheus
/// *pulls* on a scrape, so a scrape endpoint that is unreachable costs nothing; OTLP *pushes*, so an
/// exporter that cannot reach its collector is a thread doing failed requests for as long as the
/// deployment serves traffic. Merging them into one table would make "I want metrics but not
/// traces" expressible only by leaving keys unset, which is the two-statements-one-thing this
/// project's `[server.tls]` documentation already refuses.
///
/// # The `traceparent` this exports names the span a backend was told about
///
/// Worth stating because it is the reason the export is driven directly rather than through a
/// `tracing` subscriber layer: `volucer-observe` mints a trace id and a span id per request, and
/// when `[server].trace_context` is `propagate` or `inject` it puts *that* header on the request it
/// hands a backend — so PHP's spans, and any origin's, name this server's span as their parent. An
/// exporter that minted its own span id would export a parent no child points at, and the waterfall
/// would break at exactly the seam it exists to show.
///
/// Under the default, `extract`, the backend keeps the client's header, so its spans are siblings
/// of this server's rather than children — which is the behaviour that predates the key, and the
/// reason `propagate` names an *additional* behaviour rather than a correction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// The collector's OTLP/HTTP endpoint: where `/v1/traces` is appended.
    ///
    /// `http://host:port` — **with no path**, because the path is the protocol's and not the
    /// operator's: the specification fixes it at `/v1/traces`, and a deployment that wrote a
    /// complete URL including it would end up posting to `/v1/traces/v1/traces`. A value that
    /// already ends in `/v1/traces` is therefore *accepted and normalised* rather than refused,
    /// since that is what most collector documentation quotes verbatim.
    ///
    /// `https:` is supported — the exporter reuses the `upstream` client, which already speaks TLS
    /// against a named CA or the public roots.
    pub endpoint: String,

    /// The `service.name` resource attribute. Defaults to `volucer`.
    ///
    /// A resource attribute rather than a label, and it is the one every backend groups by. It
    /// defaults rather than being required because a single-service deployment should not have to
    /// invent a name for the only thing it runs.
    #[serde(default = "default_service_name")]
    pub service_name: String,

    /// Headers sent with every export, e.g. an API key for a hosted collector.
    ///
    /// A table, because a collector's authentication is a header and different vendors spell it
    /// differently. **Every value here is a credential to `config.describe`**, which elides the whole
    /// map's values by name and keeps the header names — the same rule `[server.env]` follows, and the
    /// one that makes `${...}` in this table safe.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,

    /// How long one export request may take before it is abandoned. Defaults to 10s.
    ///
    /// A request deadline rather than a total budget: a collector that accepts a connection and
    /// never answers must not hold the exporter's thread for ever, and abandoned spans are dropped
    /// rather than queued without bound — the same rule the access log follows for a full disk.
    #[serde(default = "default_telemetry_timeout")]
    pub timeout: TimeSpan,

    /// How many spans are held before a batch is sent. Defaults to 512.
    ///
    /// A batch is a compromise and both ends of it are real: one export per span is a request per
    /// request, which is the load this feature exists to avoid adding, and an unbounded buffer is a
    /// memory leak with a slow collector as its trigger. At the default, a batch of finished spans
    /// is around 100 KB — measured from the encoder's own output — which is a request a collector
    /// handles without noticing.
    #[serde(default = "default_telemetry_batch_size")]
    pub batch_size: usize,

    /// How long a partly-filled batch waits before it is sent anyway. Defaults to 5s.
    ///
    /// Without this, a deployment serving one request a minute would export nothing until the
    /// batch filled, which on a quiet service is the difference between a trace and no trace. The
    /// timeout is what makes the feature usable below the batch size.
    #[serde(default = "default_telemetry_interval")]
    pub interval: TimeSpan,

    /// Which traces are exported. Defaults to `"parent_based"`.
    ///
    /// # Why this is here rather than beside `[server].trace_context`
    ///
    /// Because it is a different question. `trace_context` decides **what a backend is handed** — a
    /// fact about the request path that exists whether or not this process exports anything — while
    /// this decides **what leaves the process**, which is a fact about cost. Folding them together
    /// would make "propagate, but let the caller decide whether to record" inexpressible, and that is
    /// the ordinary shape of a proxy behind a tracing front-end.
    ///
    /// # The three values
    ///
    /// | Value | Exports |
    /// | --- | --- |
    /// | `"parent_based"` — the default | The traces an upstream service already decided to record, **and** a request that arrived with no `traceparent` at all. OTel's `ParentBased(root=AlwaysOn)`. |
    /// | `"always"` | Every trace, whatever the inbound flag said. |
    /// | `"ratio"` | The fraction given by [`Self::sample_ratio`], chosen deterministically from the trace id. |
    ///
    /// **`parent_based` is the default because it is what makes a trace one trace.** Under
    /// `[server] trace_context = "propagate"` a backend is handed this server's context; if this hop
    /// exported a trace the caller had marked `-00` while the backend honoured the flag, a trace view
    /// would show Volucer's span as an orphan with no children — which looks like a broken backend.
    /// nginx spells the same policy `otel_trace $otel_parent_sampled`.
    ///
    /// A request with **no** inbound `traceparent` is the other half and is not the same thing: it
    /// has no parent to defer to, so it is recorded. Without that, a single-service deployment with
    /// nothing in front of it would export nothing while believing tracing was on.
    ///
    /// This is *not* a per-request switch. Sampling never removes a request from the access log, and
    /// never changes the trace id: a dropped trace is still logged with the id to search for, so a
    /// missing span is diagnosable from the log rather than invisible.
    ///
    /// There is deliberately no `"never"`: a deployment that wants no traces leaves the table out,
    /// and a second way to say it would be a way for the two to disagree.
    #[serde(default)]
    pub sample: SampleMode,

    /// The fraction of traces exported when `sample = "ratio"`, between `2^-56` and `1`.
    ///
    /// Required for `"ratio"` and **refused for the other two**, on the same rule `[telemetry.headers]`
    /// follows for a malformed name: a setting that will be ignored is worse than one that is absent,
    /// because an operator who wrote it believes it does something.
    ///
    /// The decision is a function of the trace id alone — the seven rightmost bytes, per the W3C
    /// consistent-probability rule — so every hop applying the same fraction agrees, and lowering the
    /// fraction only ever removes traces. `1.0` is exact ("all") rather than approximate, and `0.0` is
    /// accepted and means "none", which is how a deployment turns tracing off without deleting a
    /// table that carries its endpoint and headers.
    ///
    /// Out-of-range values are refused rather than clamped: `1.5` is an arithmetic error, and reading
    /// it as "all traces" is how a tracing bill gets decided by a typo.
    #[serde(default)]
    pub sample_ratio: Option<f64>,

    /// Push metrics to this collector as well, when present.
    ///
    /// Enabled by writing `[telemetry.metrics]`, so a deployment that wants traces only leaves the
    /// table out and one that wants metrics only writes `[telemetry.metrics]` beside the endpoint.
    /// Same endpoint, headers and timeout as the trace exporter; posts to `/v1/metrics`.
    #[serde(default)]
    pub metrics: Option<TelemetryMetricsConfig>,

    /// Export each request record as an OTLP log record, when present.
    ///
    /// Enabled by writing `[telemetry.logs]`, so a deployment that wants traces or metrics only
    /// leaves the table out. An **independent sink**: the request record is exported whether or not
    /// `[server.access_log]` is configured, and a site set to `access_log = false` still exports
    /// unless it also sets `otlp_logs = false`. Same endpoint, headers and timeout as the trace
    /// exporter; posts to `/v1/logs`.
    #[serde(default)]
    pub logs: Option<TelemetryLogsConfig>,
}

/// `[telemetry.logs]`: OTLP export of the per-request access-log record.
///
/// Both keys bound volume at the source, which is the difference between an exporter a high-rate
/// deployment can turn on and one it cannot: every request record at full rate is a firehose, and
/// filtering at the collector cannot undo the encode-and-post cost this process already paid.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryLogsConfig {
    /// The fraction of request records exported. Absent (or `1.0`) exports all.
    ///
    /// The same bounds as [`TelemetryConfig::sample_ratio`] and the same arithmetic: a deterministic
    /// decision from the trace id's 56 bits of randomness when the request has a trace, and from a
    /// hash of the request id otherwise — so an adopted request id gets the same decision at every
    /// hop, and lowering the fraction only ever removes records.
    #[serde(default)]
    pub sample_ratio: Option<f64>,

    /// Export only records whose response status is at least this value. Absent exports all.
    ///
    /// The cheap "keep the errors" filter: `status_min = 500` turns the log export into an error
    /// feed. Must be a valid HTTP status code (100–599); refused otherwise, so a typo cannot
    /// silently export everything or nothing.
    #[serde(default)]
    pub status_min: Option<u16>,
}

/// `[telemetry.metrics]`: periodic OTLP push of the process's metric registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryMetricsConfig {
    /// How often the registry is snapshotted and posted. Defaults to 15s.
    ///
    /// `0` is refused: an export on every tick would be a busy loop, and "off" is the absence of the
    /// table rather than a zero interval.
    #[serde(default = "default_metrics_interval")]
    pub interval: TimeSpan,
}

/// What `[server].trace_context` says, in the configuration model.
///
/// A mirror of `volucer_observe::TracePropagation`, and duplicated for the same reason
/// [`ChecksumMode`] is: `volucer-core` is the leaf crate every other one depends on, so it cannot
/// take a dependency on the crate that owns the behaviour. The two are converted in one place —
/// where the process builds its `Observability` — and a test asserts the mappings agree, so a
/// variant added to one and not the other is a compile error rather than a silently ignored key.
///
/// # Why this is a `[server]` key and not a `[telemetry]` one
///
/// It decides **what a backend receives**, which is a property of the request path; `[telemetry]`
/// is about where finished spans go, and it requires an `endpoint` because an exporter with nowhere
/// to send is not a feature. A deployment with an nginx in front and a collector behind the
/// application still wants its backend's spans joined to the caller's trace, and it exports nothing
/// from here — so a key that only existed inside `[telemetry]` could not express it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropagationMode {
    /// Neither read the client's context nor write ours.
    Ignore,
    /// Read and continue the client's context. The client's header still reaches the backend.
    #[default]
    Extract,
    /// Start a fresh trace here and hand it to the backend.
    Inject,
    /// Read and continue the client's context, and hand *ours* to the backend.
    Propagate,
}

impl PropagationMode {
    /// The value as written in configuration.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Extract => "extract",
            Self::Inject => "inject",
            Self::Propagate => "propagate",
        }
    }

    /// Whether an inbound `traceparent` is read.
    #[must_use]
    pub fn extracts(self) -> bool {
        matches!(self, Self::Extract | Self::Propagate)
    }

    /// Whether a backend receives this server's context instead of the client's.
    #[must_use]
    pub fn injects(self) -> bool {
        matches!(self, Self::Inject | Self::Propagate)
    }
}

/// What `[telemetry].sample` says, in the configuration model.
///
/// A mirror of the *policy* half of `volucer_observe::Sampler`, and the split is worth stating: the
/// ratio's value lives beside it in [`TelemetryConfig::sample_ratio`] because a value the behaviour
/// type holds cannot be validated at parse time by the crate that owns the configuration. So the two
/// crates share the three names and the validation, and neither duplicates the arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleMode {
    /// Export the traces an upstream service already decided to record. The default.
    #[default]
    ParentBased,
    /// Export every trace, whatever the inbound flag said.
    Always,
    /// Export the fraction given by [`TelemetryConfig::sample_ratio`].
    Ratio,
}

impl SampleMode {
    /// The value as written in configuration and printed by `volucer check`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ParentBased => "parent_based",
            Self::Always => "always",
            Self::Ratio => "ratio",
        }
    }
}

fn default_service_name() -> String {
    "volucer".to_string()
}

fn default_telemetry_timeout() -> TimeSpan {
    TimeSpan::from_secs(10)
}

fn default_telemetry_batch_size() -> usize {
    512
}

fn default_telemetry_interval() -> TimeSpan {
    TimeSpan::from_secs(5)
}

fn default_metrics_interval() -> TimeSpan {
    TimeSpan::from_secs(15)
}

/// The path the OTLP/HTTP trace service is fixed at by the specification.
///
/// A constant rather than a configuration key, because it is the protocol's rather than the
/// deployment's: a collector that served traces elsewhere would not be an OTLP collector, and an
/// operator who needs a path prefix has a reverse proxy for exactly that.
pub const OTLP_TRACES_PATH: &str = "/v1/traces";

/// The path the OTLP/HTTP metrics service is fixed at by the specification.
pub const OTLP_METRICS_PATH: &str = "/v1/metrics";

/// The path the OTLP/HTTP logs service is fixed at by the specification.
pub const OTLP_LOGS_PATH: &str = "/v1/logs";

/// The smallest `[telemetry].sample_ratio` that is not zero: `2^-56`.
///
/// Not an arbitrary floor but the arithmetic of the scheme. The sampling decision reads 56 bits of
/// the trace id, so no smaller probability can be expressed — a request to keep one trace in
/// 2^57 is a request this cannot honour, and accepting it would be claiming a precision that does
/// not exist. Declared here, in the configuration model, because it is a *validation* bound; the
/// behaviour crate's `Sampler::MIN_RATIO` is the same number and a test asserts they agree.
pub const MIN_SAMPLE_RATIO: f64 = 1.0 / (1u64 << 56) as f64;

impl TelemetryConfig {
    /// The endpoint as an *origin* — scheme and authority, no path.
    ///
    /// # Why this exists rather than the exporter trimming it
    ///
    /// **One normaliser, because two would diverge and the divergence is invisible.** The first
    /// version had the exporter strip a trailing `/v1/traces` while `validate` checked the raw string
    /// with `OriginSpec::parse` — which refuses any path. That combination rejected a value the
    /// documentation said was accepted, and a *user* pasting the complete URL their collector's
    /// documentation quotes would have hit a configuration error naming a rule that reads as
    /// arbitrary.
    ///
    /// Accepting the complete URL is the right side to fix on: it is what collector documentation
    /// quotes verbatim, it is unambiguous, and refusing it teaches nothing. The path is the
    /// protocol's, so it is removed here and appended by the exporter — which is what stops
    /// `/v1/traces/v1/traces`, the failure this normalisation exists to prevent.
    #[must_use]
    pub fn base_endpoint(&self) -> &str {
        let trimmed = self.endpoint.trim().trim_end_matches('/');
        // Any service path is accepted and stripped: a deployment that pasted the collector's
        // traces, metrics or logs URL should not get `/v1/traces/v1/metrics` from another exporter.
        let base = trimmed
            .strip_suffix(OTLP_TRACES_PATH)
            .or_else(|| trimmed.strip_suffix(OTLP_METRICS_PATH))
            .or_else(|| trimmed.strip_suffix(OTLP_LOGS_PATH))
            .unwrap_or(trimmed);
        // Trailing slashes again, because `http://host:4318/v1/traces/` is a shape somebody writes.
        base.trim_end_matches('/')
    }
}

/// One `[kv.<name>]` storage: which driver, and that driver's own settings.
///
/// # Why a tagged enum and not `driver` plus an untyped table
///
/// This is the one place the document says outright that it diverges from RoadRunner's shape,
/// and the reason is the same one [`BackendConfig`] gives: RR's
/// `driver = "redis"` plus a free-form `config` table means `adress` is a key that parses, is
/// ignored, and leaves an operator with a Redis client pointed at the default port and no message
/// saying why. A tag and a typed arm make every one of those a parse error naming the key.
///
/// It is *flatter* for the same reason it is typed — `max_bytes` sits beside `driver` rather than
/// inside a `config` table — because a nested table for one key would be a level of indirection
/// that exists only to look like somebody else's file format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case", deny_unknown_fields)]
pub enum KvStorageConfig {
    /// In this process's memory. Sharded, bounded by bytes, with per-item expiry.
    ///
    /// The default for a single-node deployment, and the one that needs nothing installed. See
    /// `volucer-kv` for what the bound means and why it is bytes rather than entries.
    Memory(MemoryKvConfig),

    /// In Redis. Shared between processes and survives a restart of this one.
    ///
    /// Behind the `redis` cargo feature, so a build without it refuses this driver at *parse* time rather
    /// than accepting a table whose store cannot be built. See `RedisKvConfig` for why that is a feature
    /// and not a plugin.
    #[cfg(feature = "redis")]
    Redis(RedisKvConfig),

    /// A directory of files, one per key. Survives a restart, needs no server.
    ///
    /// The driver for a single node that has a disk and no Redis, which is the deployment whose session
    /// store would otherwise be emptied by every deploy. See `volucer-kv`'s `file` module for what a
    /// directory costs and what it deliberately does not do — no fsync, no compaction, no cross-process
    /// coordination.
    File(FileKvConfig),
}

/// `[kv.<name>] driver = "redis"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisKvConfig {
    /// The server, as a URL: `redis://127.0.0.1:6379`, optionally with a username, password and database.
    ///
    /// **May carry a credential, and `config.describe` removes the userinfo from it** — the host and the
    /// database survive, because the address is the part an operator is checking. See the redaction's own
    /// documentation in `volucer-server`'s `calls` module for the three rules. A URL rather than separate
    /// `host`/`port`/`password` keys because that is
    /// what every other Redis client takes and what an operator has in their environment already.
    ///
    /// A `unix:` URL — `redis:///path/to/socket` or `unix:/run/redis.sock` — is not accepted here even where
    /// the client supports it, because a socket path in a URL is spelled differently by every client and an
    /// operator copying one would get a connection error rather than a message about the spelling.
    pub url: String,

    /// How many connections to keep.
    ///
    /// One per worker is the natural size, since a call blocks the worker that asked. Defaults to
    /// [`volucer_kv::DEFAULT_POOL_SIZE`]'s value, written out here because this crate cannot depend on a
    /// driver to name a default.
    #[serde(default = "default_redis_pool_size")]
    pub pool_size: usize,
}

/// `[kv.<name>] driver = "memory"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryKvConfig {
    /// How many bytes of stored values to hold before refusing to store more.
    ///
    /// Defaults to 64 MiB. **Deliberately not an entry count**, and deliberately not the process's
    /// heap either: this is the sum of the values' own lengths, and the map holding them costs
    /// roughly two to three times as much again. The module documentation in `volucer-kv` states
    /// the multiplier rather than letting the setting imply something it does not mean.
    #[serde(default = "default_kv_max_bytes")]
    pub max_bytes: usize,
}

/// `[kv.<name>] driver = "file"`.
///
/// Unlike [`RedisKvConfig`], the path is **not** a credential, so `config.describe` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileKvConfig {
    /// The directory the store owns.
    ///
    /// **Required, rather than defaulting to somewhere under `/tmp`.** A cache that writes to a
    /// temporary location by default is one that silently loses its contents on the reboot an
    /// operator least expected, and a default is exactly the kind of value nobody reads. A relative
    /// path resolves against the configuration file's directory, like `[server.access_log]`'s does
    /// and for the same reason: what it is relative to should be a property of the deployment, not
    /// of wherever somebody happened to run the binary.
    pub path: std::path::PathBuf,

    /// How many bytes of stored values the directory may hold, before an insert is refused.
    ///
    /// Defaults to 64 MiB, the same number and the same meaning as [`MemoryKvConfig::max_bytes`] —
    /// one setting an operator learns once. Counted from what is already on disk when the store
    /// opens, so a restart does not double the space a cache uses.
    #[serde(default = "default_kv_max_bytes")]
    pub max_bytes: usize,
}

/// The environment variable carrying the volucer version, set for **every** process this server
/// starts.
///
/// The same fact `volucer version` prints and the same one `HelloAck` carries, made available to a
/// process that has no channel to ask on: a `php-cgi` per-request process, a supervised origin, a
/// job consumer. The SDK does not read it — a worker's channel already reports its version — so
/// this is for the application and for a bug report that has to say which server it ran on.
///
/// **Set after the configured `env`, so it always wins**, exactly as `VOLUCER_WORKER_SOCKET` does:
/// a value an operator could shadow would be a variable that sometimes names the wrong server.
pub const VERSION_ENV: &str = "VOLUCER_VERSION";

pub(super) fn default_kv_max_bytes() -> usize {
    // Written out rather than referring to `volucer-kv`'s constant, because this crate is the leaf
    // that everything depends on and taking a dependency on a *driver* to name a default would
    // invert that. The two are asserted equal by a test in `volucer-kv`, so they cannot drift
    // silently — the alternative, a second value here, is what that test exists to prevent.
    64 * 1024 * 1024
}

impl KvStorageConfig {
    /// The driver's name, as it is written in configuration.
    ///
    /// For logs and for `config.describe`. Matches the serde tag, which a test asserts.
    pub fn driver(&self) -> &'static str {
        match self {
            KvStorageConfig::Memory(_) => "memory",
            #[cfg(feature = "redis")]
            KvStorageConfig::Redis(_) => "redis",
            KvStorageConfig::File(_) => "file",
        }
    }
}

/// `[lock]`: which driver coordinates resource locks, and that driver's own settings.
///
/// # Why this is one table and not a `[lock.<name>]` map
///
/// The shape KV has, and the reason it does not apply here: see [`Config::lock`]. A lock is named by its
/// resource, so two tables would be two namespaces that do not see each other.
///
/// # Why a tagged enum, as `KvStorageConfig` is
///
/// Same argument as that one's own documentation: RR's `driver = "redis"` plus a free-form `config` table
/// means a misspelled key parses, is ignored, and leaves an operator with a client pointed at a default
/// and nothing in the log. Here every unknown key is a parse error naming the key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case", deny_unknown_fields)]
pub enum LockConfig {
    /// Locks held in this process. The default, and the one that needs nothing installed.
    Memory(MemoryLockConfig),

    /// Locks held in Redis, and therefore shared between processes and across a restart of this one.
    ///
    /// Behind the `redis` cargo feature, so a build without it refuses this driver at *parse* time rather
    /// than accepting a table whose backend cannot be built.
    #[cfg(feature = "redis")]
    Redis(RedisLockConfig),
}

/// `[lock] driver = "memory"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryLockConfig {}

/// `[lock] driver = "redis"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisLockConfig {
    /// The server, as a URL: `redis://127.0.0.1:6379`, optionally with a username, password and database.
    ///
    /// The same key, the same shape and the same validation as `[kv.<name>]`'s `url`, deliberately: an
    /// operator pointing two features at one server should be able to copy a line, and a second URL
    /// spelling for one client is a second thing to get wrong. `config.describe` redacts it for the
    /// same reason it redacts the KV one — it may carry a credential.
    pub url: String,

    /// How many connections to keep.
    ///
    /// One per worker is the natural size, since a call blocks the worker that asked.
    #[serde(default = "default_redis_pool_size")]
    pub pool_size: usize,

    /// How long one command may take before it is considered failed.
    ///
    /// **The deadline that turns a hung Redis into an `Unknown` rather than a stuck worker**, and the
    /// reason it is configuration rather than a constant: a deployment with a replicating Redis over a
    /// slow link needs a longer one, and the failure mode of too short a value is a lock whose state is
    /// permanently unknown to its holder.
    ///
    /// The client's own default when absent. Millisecond-resolution because the value ends up as a socket
    /// option, and a whole-second granularity would make sub-second deadlines unexpressible.
    #[serde(default = "default_lock_read_timeout")]
    pub read_timeout: TimeSpan,
}

/// How many connections a Redis client holds unless configured otherwise.
///
/// One per worker is the natural size for every Redis driver here — the KV store's, the lock backend's and
/// a queue's — and the reason is the same in all three: each operation blocks the caller that issued it,
/// so a pool smaller than the number of concurrent callers is a pool that queues behind itself.
pub(super) fn default_redis_pool_size() -> usize {
    16
}

/// Whether a freshly declared queue is durable. Defaults to true, which is the safe answer.
///
/// A transient queue is emptied when the broker restarts, and the failure that produces is a queue that
/// was working becoming a queue that loses work — the kind of thing an operator discovers during an
/// incident rather than from a configuration file. So the default is the durable one and the escape is
/// written explicitly.
#[cfg(feature = "amqp")]
fn default_amqp_durable() -> bool {
    true
}

fn default_lock_read_timeout() -> TimeSpan {
    // Five seconds, which is what RoadRunner's own Redis lock configuration defaults to and what the
    // worker protocol's request timeout already is — so a lock command cannot outlive the request that
    // issued it by much, and a worker killed for exceeding its deadline is not killed while a lock
    // command it cannot see the end of is still running.
    TimeSpan::from_secs(5)
}

impl LockConfig {
    /// The driver's name, as it is written in configuration.
    pub fn driver(&self) -> &'static str {
        match self {
            LockConfig::Memory(_) => "memory",
            #[cfg(feature = "redis")]
            LockConfig::Redis(_) => "redis",
        }
    }
}

/// `[jobs]`: the queues, and which of them are consumed here.
///
/// # Why a table of pipelines where `[kv.*]` had to be named and `[lock]` had to be one
///
/// All three shapes are in this file and the difference is what the *thing* is. A KV storage is named
/// because a worker has to say which cache it means. A lock is not, because a lock is named by its
/// resource and two lock backends would not see each other. A queue **is** named, and for a reason
/// neither of the others has: a job's pipeline is part of what the job *is* — it is the choice of which
/// consumer runs it — so a producer selects one by name on every push.
///
/// # The `consume` list, and why it is not "consume everything"
///
/// A pipeline absent from `consume` is **producer-only**: it is configured, can be pushed to, and is not
/// polled by this server. That is RoadRunner's rule and the reason is a deployment one — a web node that
/// pushes mail jobs and a worker node that consumes them run the same configuration file, and the only
/// difference between them is one line here. Consuming by default would make every web node also a
/// consumer, which is how a job gets handled twice by two servers that both meant to be producers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsConfig {
    /// Pipelines this server **polls**. Empty means it consumes nothing and only produces.
    ///
    /// Checked against `pipelines` at validation: a name here that is not a pipeline is a typo, and the
    /// symptom without that check is a consumer that starts, finds nothing, and reports no error — the
    /// same silent failure the `services` allow-list exists to prevent, one layer up.
    #[serde(default)]
    pub consume: Vec<String>,

    /// The pipelines, by name, each with its own driver.
    #[serde(default)]
    pub pipelines: BTreeMap<String, PipelineConfig>,

    /// The consumers' worker pool: command, worker count, recycling — every knob a backend has.
    ///
    /// **Required when `consume` is non-empty**, and refused rather than defaulted when it is: there is no
    /// sensible command to default to, and a consumer configured without one would be a server that
    /// started, could not start a worker, and reported a pool of zero.
    ///
    /// It is a [`JobsPoolConfig`] rather than a [`WorkerConfig`] because two of that type's fields mean
    /// something different here — see that type's own documentation — and one is absent entirely.
    #[serde(default)]
    pub pool: Option<JobsPoolConfig>,
}

/// One `[jobs.pipelines.<name>]`: which driver, and that driver's own settings.
///
/// A tagged enum, like [`KvStorageConfig`] and [`LockConfig`], so that a misspelled key is a parse error
/// naming it rather than a key that parses, is ignored, and leaves an operator with a queue on the wrong
/// driver and nothing in the log.
///
/// **Not `Eq`**, because [`AmqpArgument::Float`] cannot be: two `f64`s that parse from the same TOML text
/// are equal for every purpose this file has, but the trait genuinely does not hold for `NaN`, and claiming
/// it would be a lie a future comparison could act on. `PartialEq` is what the tests need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case", deny_unknown_fields)]
pub enum PipelineConfig {
    /// Jobs in this process's memory. Lost on restart — see the driver's documentation.
    Memory(MemoryPipelineConfig),

    /// Jobs in Redis, shared between processes and surviving a restart of this one.
    ///
    /// The honest multi-node default, and the same client the KV store and the lock backend use. Its
    /// `pool_size` and `read_timeout` are the lock backend's settings under the same names, because
    /// the constraint is the same one: a command that blocks a poller.
    #[cfg(feature = "redis")]
    Redis(RedisPipelineConfig),

    /// Jobs in a RabbitMQ broker, shared between processes **and between deployments**.
    ///
    /// A third option rather than a replacement for either of the others, and the difference that matters
    /// is where the queue lives: a Redis pipeline's queue is a set of keys this server made, while an AMQP
    /// queue is an object the broker owns — one that a non-volucer producer can push to and that outlives
    /// every server configured here. That is what makes it the right choice when the queue is shared with
    /// something else.
    #[cfg(feature = "amqp")]
    Amqp(AmqpPipelineConfig),
}

/// `[jobs.pipelines.<name>] driver = "memory"`.
///
/// Every memory pipeline is its own queue — the driver is built per pipeline — so there is nothing to
/// configure here. `driver` is the whole table, and the type exists so that a second key is a parse error
/// naming it rather than a key that is accepted and ignored.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryPipelineConfig {}

/// `[jobs.pipelines.<name>] driver = "redis"`.
#[cfg(feature = "redis")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisPipelineConfig {
    /// The Redis URL, e.g. `redis://127.0.0.1:6379`.
    pub url: String,

    /// How many connections to hold. One per worker is the natural size, and the driver takes them
    /// round-robin.
    #[serde(default = "default_redis_pool_size")]
    pub pool_size: usize,

    /// How long one command may take before it is treated as failed, in milliseconds.
    ///
    /// Defaults to the same five seconds the lock backend uses, and for the same reason: a driver command
    /// is on a *poll* path, where this bounds how long a stalled poller stalls rather than how long a
    /// request may take.
    #[serde(default = "default_lock_read_timeout")]
    pub read_timeout: TimeSpan,
}

/// `[jobs.pipelines.<name>] driver = "amqp"`.
///
/// # Why this table has queue *arguments* and no priority or delay keys
///
/// RabbitMQ gives an application priority, per-message TTL, delay and dead-lettering — all of them through
/// **queue arguments** the application declares. So this table passes arguments through rather than
/// inventing a key per feature: a key called `priority` would be this server's opinion about how priority
/// works, and a second application sharing the queue would disagree with it. The argument name is the
/// broker's, documented by the broker, and an operator who knows RabbitMQ already knows it.
///
/// That is also why there is no `dead_letter` or `delay` key: those are the broker's features reached
/// through the same table, and re-exporting each one as a typed key would make this file a subset of
/// RabbitMQ's documentation that is always one release behind.
#[cfg(feature = "amqp")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmqpPipelineConfig {
    /// The broker URL, e.g. `amqp://guest:guest@127.0.0.1:5672`.
    ///
    /// `amqps://` for TLS. The default virtual host is written `/` — that is, `%2f` in a URL, which is
    /// what RabbitMQ's own documentation shows — and this server rewrites both spellings to the form its
    /// client parses, because that client would otherwise read the name literally and refuse the
    /// connection.
    pub url: String,

    /// The queue's name. Defaults to the pipeline's own name, which is what makes a push name one thing.
    #[serde(default)]
    pub queue: Option<String>,

    /// The exchange to publish to. Absent means the default exchange, which routes by queue name.
    ///
    /// A consumer always reads from `queue`; this only affects where a **push** goes. That asymmetry is
    /// AMQP's rather than this server's: a message reaches a queue by being routed to it, and how it was
    /// routed is the producer's business.
    #[serde(default)]
    pub exchange: Option<String>,

    /// The routing key. Defaults to the queue's name, which is what the default exchange needs.
    #[serde(default)]
    pub routing_key: Option<String>,

    /// Whether the queue is declared durable. Defaults to true.
    #[serde(default = "default_amqp_durable")]
    pub durable: bool,

    /// The queue arguments, passed to the broker unchanged.
    ///
    /// This is where `x-queue-type = "quorum"` goes — and it matters more than it looks: on a **classic**
    /// queue a consumer can only tell that a message was redelivered, so `attempts` is `1` then `2`, `2`,
    /// `2`. On a **quorum** queue RabbitMQ reports how many times the message has been acquired, so
    /// `attempts` is the real count. An application whose retry policy needs the count needs this table
    /// entry.
    #[serde(default)]
    pub arguments: BTreeMap<String, AmqpArgument>,

    /// How long one broker round trip may take before it is treated as failed.
    ///
    /// A `TimeSpan`, like every other deadline here, so it is written `"5s"` rather than `5000`. The same
    /// five-second default the Redis pipeline has, and for the same reason: this is a poll-path
    /// deadline, not a request timeout.
    #[serde(default = "default_lock_read_timeout")]
    pub read_timeout: TimeSpan,
}

/// One queue argument's value, as TOML can write it.
///
/// # Why this is an enum rather than a `toml::Value`
///
/// AMQP's field table has a fixed set of types — strings, signed and unsigned integers up to 64 bits,
/// booleans, floats and nested tables — and a `toml::Value` can express things that are not among them
/// (datetimes, arrays of mixed types). Refusing those at parse time gives an operator a message naming the
/// key rather than a broker closing the channel with a type error that this server then has to relay.
///
/// The integers are *signed* because that is what RabbitMQ's field table actually uses: measured, a
/// quorum queue's `x-acquired-count` arrives as `LongLongInt`. A `x-max-priority` written as `10` lands
/// in [`AmqpArgument::Integer`] and is stored as the 64-bit signed form, which every AMQP integer field
/// accepts.
#[cfg(feature = "amqp")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AmqpArgument {
    /// A string, e.g. `x-queue-type = "quorum"`.
    Text(String),
    /// A signed integer, e.g. `x-max-priority = 10` or `x-message-ttl = 60000`.
    Integer(i64),
    /// A float.
    Float(f64),
    /// A boolean, e.g. `x-single-active-consumer = true`.
    Flag(bool),
    /// A nested table, for the arguments that take one.
    Table(BTreeMap<String, AmqpArgument>),
}

impl PipelineConfig {
    /// The driver's name, as it is written in configuration.
    ///
    /// An associated function rather than a field, because the tag *is* the driver: a value that could
    /// disagree with the tag it parsed from would be a `config.describe` that lied about what is running.
    pub fn driver(&self) -> &'static str {
        match self {
            PipelineConfig::Memory(_) => "memory",
            #[cfg(feature = "redis")]
            PipelineConfig::Redis(_) => "redis",
            #[cfg(feature = "amqp")]
            PipelineConfig::Amqp(_) => "amqp",
        }
    }
}

/// `[jobs.pool]`: the consumers' worker settings.
///
/// # Why this is not a [`WorkerConfig`]
///
/// It has that type's shape and three deliberate differences, each of which would be a silent
/// misconfiguration if the field were inherited:
///
/// - **`services` is absent.** A consumer's channel carries `JOB`, `ACK` and `NACK`, not `CALL`, so there
///   is nothing for a `services` list to grant. Accepting the key would advertise a call surface a
///   consumer does not have — the shape `BackendConfig::External` refuses for the same reason.
/// - **`max_requests` is absent**, which is a *renaming* rather than an omission: RoadRunner's jobs pool
///   calls this `max_jobs`, and it means "recycle a worker after this many jobs". `max_requests` on this
///   table would be a request count on a pool that serves no requests, and copying it across would make
///   an operator's `max_requests` mean something it does not.
/// - **`command` is required**, where a backend's is too — but the failure without it is different here,
///   because a jobs pool with no command is a server that consumes a queue with nobody to hand jobs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsPoolConfig {
    /// Command line that starts a consumer, e.g. `php consumer.php`.
    pub command: String,

    /// How many consumers to keep. `0` means one per logical CPU, matching [`WorkerConfig::workers`].
    #[serde(default = "default_workers")]
    pub workers: u32,

    /// Recycle a consumer once its resident set exceeds this many megabytes.
    #[serde(default)]
    pub memory_limit: Option<ByteSize>,

    /// Whether the per-frame `crc32c` is verified.
    ///
    /// The same negotiation a backend offers, and here for the same reason it exists there: a
    /// consumer's channel is the same channel, so a deployment that accepted the trade for its
    /// request workers has already accepted it for its consumers. Defaulting to the *same*
    /// [`ChecksumMode`] is what keeps that one decision rather than two.
    #[serde(default)]
    pub checksum: ChecksumMode,

    /// How the server and a consumer are connected.
    ///
    /// Likewise inherited rather than re-decided: the socket transport exists because PHP's pipe
    /// reads are slow on Windows, and a consumer process reads its pipe exactly as a request worker
    /// does. Leaving it out would have made the default — a socket on Windows — *unavailable* to
    /// consumers, so the one platform that needs it would be the one that could not have it.
    #[serde(default)]
    pub transport: WorkerTransport,

    /// Where the server listens for the socket transport, when this consumer is not on a pipe.
    ///
    /// The same key, with the same meaning, as [`WorkerConfig::socket`]: a `unix:` path prefix
    /// with a per-consumer suffix appended. Kept in step deliberately, because the transport
    /// default is shared and a consumer that could not say where to listen would be forced onto
    /// the pipe on the platform where the pipe is the slow one.
    #[serde(default)]
    pub socket: Option<String>,

    /// Working directory for the consumer process.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// Extra environment variables for the consumer process.
    ///
    /// Worth having on a consumer and not only on a backend: a consumer is the process that talks to
    /// the application's *queue*, so a deployment that runs its consumers against a different database
    /// or broker than its web nodes is the ordinary case rather than an exotic one.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Recycle a consumer after this many **jobs**.
    ///
    /// `0` means never, the same rule [`WorkerConfig::max_requests`] documents at length. Named `max_jobs`
    /// because that is what RoadRunner's jobs pool calls it and because a request count is not a thing
    /// this pool has.
    #[serde(default)]
    pub max_jobs: Option<u64>,

    /// How long a consumer's reservation of a job lasts, in seconds.
    ///
    /// **The one setting that must be longer than a job takes**, and the reason it is configuration rather
    /// than a constant: a reservation that expires while a job is still running means a second consumer
    /// picks it up and the work happens twice. RoadRunner's equivalent is the pipeline's `timeout` plus the
    /// broker's own visibility timeout; here it is one number, and the documentation says plainly which
    /// direction is safe to be wrong in.
    ///
    /// Defaults to 300 seconds. A deployment whose jobs take longer must raise it — there is no way to
    /// auto-tune it, because the server cannot know how long an application's work takes.
    #[serde(default = "default_job_lease")]
    pub job_lease: TimeSpan,

    /// How many jobs to ask a pipeline for at once.
    ///
    /// One is the honest default for a *worker* pool, because a consumer that reserves five jobs and then
    /// handles them one at a time holds four of them idle — and their leases are running down while it
    /// does. Raising it is worth doing only for a consumer that handles them concurrently, which this pool
    /// does not: one consumer, one job at a time.
    #[serde(default = "default_job_prefetch")]
    pub prefetch: usize,
}

fn default_job_lease() -> TimeSpan {
    // Five minutes: long enough for anything an HTTP request would not have been allowed to do, short
    // enough that a consumer which died does not leave work stuck for an hour. Deliberately *not* the
    // request timeout, because the work is deliberately different work.
    TimeSpan::from_secs(300)
}

fn default_job_prefetch() -> usize {
    1
}

impl JobsConfig {
    /// Whether this server polls the named pipeline.
    pub fn consumes(&self, pipeline: &str) -> bool {
        self.consume.iter().any(|name| name == pipeline)
    }
}

/// The Redis URL and pool rules, applied identically to every table that names a Redis.
///
/// **One function, because there are now two tables and there will be three** — a jobs driver wants
/// the same client and the same rules. A second copy of these checks is a second place for the
/// credential rule to be written slightly differently — and the credential rule is the one where a
/// divergence is a password on the wire in the clear.
#[cfg(feature = "redis")]
pub(super) fn validate_redis(
    what: &str,
    url: &str,
    pool_size: usize,
) -> std::result::Result<(), Error> {
    // Checked for the shape a client will accept, not by connecting: `volucer check` must not require the
    // server to be up, and a URL that parses is all the configuration can vouch for. A server that is not
    // there is reported by `serve` when it connects.
    if !url.starts_with("redis://") && !url.starts_with("rediss://") {
        return Err(Error::Config(format!(
            "{what}.url {url:?} is not a Redis URL; it must start with \"redis://\" or \"rediss://\", \
             e.g. \"redis://127.0.0.1:6379\""
        )));
    }
    if url.contains('@') && !url.contains("rediss://") {
        // A password over a plaintext connection. An error rather than a warning: a *configuration* is
        // the one place where nobody is watching a log at the moment the decision is made, and
        // `rediss://` is the fix. The message never repeats the URL, because the URL is the credential.
        return Err(Error::Config(format!(
            "{what}.url carries a credential (it has an \"@\") over a plaintext connection; use \
             \"rediss://\" to encrypt it, or accept that the password crosses the network in the clear \
             by making the connection local"
        )));
    }
    if pool_size == 0 {
        return Err(Error::Config(format!(
            "{what}.pool_size is 0, so no call could ever be served; remove the key for the {default} \
             default",
            default = default_redis_pool_size()
        )));
    }
    Ok(())
}

/// The AMQP URL and queue rules.
///
/// The same shape as [`validate_redis`] and for the same reasons, plus two rules that are this driver's
/// own:
///
/// - **A credential over plaintext `amqp://` is refused.** The Redis rule exists because a password in a
///   configuration file is the one place nobody is watching a log when the decision is made; the same is
///   true here, and `amqps://` is the fix.
/// - **`read_timeout = "0s"` is refused**, for the reason the Redis pipeline refuses it: a broker command
///   with no deadline is a poller that hangs on a broker that went away, which is the failure the key
///   exists to bound.
///
/// What is deliberately **not** checked is the queue's existence or its arguments: both need a broker, and
/// `volucer check` must not require one — a URL that parses is all a configuration can vouch for. A queue
/// argument the broker rejects is reported at startup by `serve`, from the broker's own words.
#[cfg(feature = "amqp")]
pub(super) fn validate_amqp(
    what: &str,
    pipeline: &AmqpPipelineConfig,
) -> std::result::Result<(), Error> {
    // Checked for the shape a client will accept, not by connecting — the rule every remote service in
    // this file follows.
    if !pipeline.url.starts_with("amqp://") && !pipeline.url.starts_with("amqps://") {
        return Err(Error::Config(format!(
            "{what}.url is not an AMQP URL; it must start with \"amqp://\" or \"amqps://\", e.g. \
             \"amqp://guest:guest@127.0.0.1:5672\""
        )));
    }
    // A userinfo component without TLS. The message never repeats the URL, because the URL is the
    // credential — the same rule the Redis refusal states.
    if pipeline.url.contains('@') && pipeline.url.starts_with("amqp://") {
        return Err(Error::Config(format!(
            "{what}.url carries a credential (it has an \"@\") over a plaintext connection; use \
             \"amqps://\" to encrypt it, or accept that the password crosses the network in the clear by \
             making the connection local"
        )));
    }
    // **`0` is not a duration any more.** `read_timeout` became a `TimeSpan` when every unit moved
    // out of its key, so the comparison has to be against a value that states its unit rather than
    // against an integer — the same correction the `redis` feature needed in `dispatch.rs` and the
    // `validate` tests, applied here where only a non-default feature reaches it.
    if pipeline.read_timeout.is_zero() {
        return Err(Error::Config(format!(
            "{what} sets read_timeout = \"0s\", which would make every broker command time out the \
             instant it was sent; leave it out for the five-second default"
        )));
    }
    // An empty queue name would declare a **server-named** queue: RabbitMQ would accept it, hand back a
    // generated name, and every push — which routes by queue name on the default exchange — would go
    // nowhere. Refused here because the symptom is a queue that exists and never receives anything.
    if let Some(queue) = &pipeline.queue {
        if queue.trim().is_empty() {
            return Err(Error::Config(format!(
                "{what}.queue is empty, which asks the broker for a server-named queue and leaves every \
                 push with no route; remove the key to name the queue after the pipeline"
            )));
        }
    }
    Ok(())
}

impl Config {
    /// Whether a grant parsed from a backend's `services` list is one this configuration can honour.
    ///
    /// Two shapes, and the second is the one worth explaining: a fixed namespace is always
    /// available (the server's own machinery, [`CALL_NAMESPACES`]), while a KV storage is
    /// **named** — `"kv.sessions"` — because a deployment may have several and a worker has to say
    /// which. That is checked against this file's own `[kv.*]` tables rather than against a list of
    /// drivers, so `services = ["kv.sessions"]` with no `[kv.sessions]` table is refused at startup
    /// instead of becoming a worker that boots, serves traffic, and cannot reach a cache it was
    /// told it had.
    ///
    /// A bare `"kv"` is refused for that reason rather than silently resolving to "the only one":
    /// a deployment with a second storage added later would find the first worker's calls quietly
    /// going somewhere else.
    ///
    /// A lock backend is the third shape, and it is the fixed half: `[lock]` is a single table, so
    /// `"lock"` is a name that means the same thing to every worker. What it *is* checked against is the
    /// presence of the table, which is why it is not in [`CALL_NAMESPACES`] — a backend granted `"lock"`
    /// with no `[lock]` is a worker that boots, serves traffic, and cannot reach a lock it was told it
    /// had, which is exactly the silent failure the KV case is checked for.
    ///
    /// A *verb* grant asks the same question as the namespace it narrows: `"kv.sessions.get"` needs
    /// the `[kv.sessions]` table just as `"kv.sessions"` does, and `"workers.list"` needs nothing,
    /// because the pools are the process's rather than the file's.
    pub fn is_a_call_service(&self, grant: &Grant) -> bool {
        match grant {
            Grant::Namespace { namespace } | Grant::Method { namespace, .. } => {
                self.namespace_is_available(namespace)
            }
            Grant::Storage { storage } | Grant::StorageMethod { storage, .. } => {
                self.kv.contains_key(storage)
            }
        }
    }

    /// Whether the deployment has the machinery one namespace names.
    ///
    /// Separated from [`Config::is_a_call_service`] so that a grant's *shape* and the *existence* of
    /// what it reaches are two questions with two answers, which is what lets the refusal for each
    /// be different.
    fn namespace_is_available(&self, namespace: &str) -> bool {
        if CALL_NAMESPACES.contains(&namespace) {
            return true;
        }
        if namespace == "lock" {
            return self.lock.is_some();
        }
        // `jobs` is a fixed name — a producer names the *pipeline* in the call, not the service — so it is
        // checked against the table's presence for the same reason `lock` is: a worker granted a queue the
        // deployment never configured would boot, serve traffic, and be unable to push anything.
        if namespace == "jobs" {
            return self.jobs.is_some();
        }
        // `kv` on its own names no storage, which is refused rather than resolved — see the doc above.
        false
    }
}
