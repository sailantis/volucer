//! The status listener: where it listens, and the three sets of routes it may carry.
//!
//! **One table, one listener.** The readiness probe, the Prometheus exposition and the
//! worker-control routes are paths on one address, and each of them exists because its sub-table
//! does. That is the whole model, and it replaced a `[metrics]` table and a `[status]` table that
//! each named an address for the same socket — two settings for one fact, which the server could
//! only reconcile by refusing a file where they disagreed.
//!
//! The listener is its own rather than a route on `[server]`, and that is not a style choice. The
//! HTTP listener may be TLS-only, may be behind a redirect to HTTPS, and faces the public; a scrape
//! endpoint that inherited any of those would be one misconfiguration away from being either
//! unreachable or public. A separate address on loopback is the shape every other server in this
//! space uses, and it is the one an operator can firewall as a single line.

use super::*;

/// The Prometheus exposition, served on the [`StatusConfig`] listener.
///
/// `PartialEq` only, because [`CollectedMetric::buckets`] is `f64` and an `f64` cannot be `Eq`:
/// `NaN != NaN`, so the reflexivity `Eq` promises does not hold. A bucket bound may not be `NaN`
/// (validation refuses it) but the *type* cannot know that, and a derive that claimed otherwise
/// would be the one lie a future refactor could build on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusMetrics {
    /// A prefix prepended to every metric this server provides, e.g. `myapp_`.
    ///
    /// Applied at render time, so the metric names in the code stay the ones RoadRunner's
    /// documentation and other people's dashboards use. `prefix = "myapp_"` therefore yields
    /// `myapp_rr_http_request_total`, which is what RoadRunner's own `prefix` does.
    #[serde(default)]
    pub prefix: Option<String>,

    /// The path the exposition is served at. Defaults to `/metrics`.
    ///
    /// Configurable because a deployment may already reverse-proxy `/metrics` for something else,
    /// and a fixed path would make that a routing conflict rather than a naming choice. Anything
    /// other than this path answers 404, so the endpoint does not become a second way to ask
    /// whether the server is up.
    #[serde(default = "default_metrics_path")]
    pub path: String,

    /// Application metrics this deployment accepts from its workers, by name.
    ///
    /// **This table is what makes `emitMetric` reach the exposition at all.** A registry refuses a
    /// name nobody described — it has no `# TYPE` and no `# HELP` to write — so without an entry
    /// here a worker's sample is decoded, counted as refused, and dropped. That is deliberate: the
    /// set of metric names a process publishes is a decision about the deployment, and letting an
    /// application widen it at runtime is how a `/metrics` page becomes unbounded.
    ///
    /// A table keyed by name rather than a list of objects, for the same reason `[backends]` and
    /// `[kv]` are: the name *is* the identity, and a table makes two declarations of one name
    /// unexpressible rather than something `validate` has to detect.
    ///
    /// RoadRunner's key of the same name, and its field names too — an operator arriving from it
    /// writes the same block.
    #[serde(default)]
    pub collect: BTreeMap<String, CollectedMetric>,
}

fn default_metrics_path() -> String {
    "/metrics".to_string()
}

/// One application metric a deployment accepts from its workers.
///
/// The three kinds are Prometheus's, and the choice is not cosmetic: it decides what a sample
/// *means*. A counter's sample is an increment, a gauge's is the value now, and a histogram's is one
/// observation placed into buckets — and the registry applies exactly that, so a name declared as a
/// gauge and written by a counter is a refusal with a reason rather than a graph that is subtly
/// wrong.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectedMetric {
    /// What a sample for this name means.
    ///
    /// Spelled `type` in TOML, which is RoadRunner's spelling and the word Prometheus itself uses in
    /// `# TYPE`. It is a `kind` in Rust only because `type` is a keyword here.
    #[serde(rename = "type")]
    pub kind: CollectedKind,

    /// The `# HELP` text. Required, for the reason [`StatusMetrics::collect`] gives: a registry
    /// whose names carried no explanation would render a page of bare names, and the text has to be
    /// the *operator's* rather than the worker's, because the operator is the one who declared it.
    pub help: String,

    /// Upper bounds for a histogram, in whatever unit the application reports.
    ///
    /// Sorted here rather than required to be sorted, because order carries no meaning — the
    /// registry sorts too, and refusing an unsorted list would reject a block an operator wrote
    /// correctly. Absent is legal and means a sum and a count with no buckets, which is what an
    /// application that only wants an average should ask for.
    ///
    /// Refused on a counter or a gauge: a bucket list on a kind that has no buckets is a declaration
    /// that will be ignored, and a setting read by nothing is worse than one that does not exist.
    #[serde(default)]
    pub buckets: Vec<f64>,
}

/// What a sample means, which is what decides how it is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectedKind {
    /// A sample is an increment, and must be a non-negative integer.
    Counter,
    /// A sample is the value now.
    Gauge,
    /// A sample is one observation, placed into the declared buckets.
    Histogram,
}

/// The status listener, and the routes it carries.
///
/// **`listen` is required; everything else is a sub-table whose presence turns an endpoint on.**
/// That convention is `[server.tls]`'s and `[server.access_log]`'s, and it is what removes the
/// `enabled`-flag-versus-address disagreement: there is one address, and a route exists because the
/// block that describes it is written.
///
/// `[status]` alone is the ordinary deployment — a liveness and readiness probe for an orchestrator,
/// which is why [`StatusHealth`] is not a sub-table an operator has to remember to write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusConfig {
    /// Where to listen, e.g. `127.0.0.1:2114`.
    ///
    /// Required. There is no default, because a default of `0.0.0.0:2114` would expose the
    /// worker-control routes to whoever can reach the host, and a default of `127.0.0.1:2114` would
    /// silently collide with something already listening there.
    ///
    /// TCP only. `parse_listener` accepts `unix:` and this listener does not bind one, which
    /// validation refuses rather than leaving as a bind failure after the pools are up.
    ///
    /// `#[serde(default)]` and checked in `validate` rather than as a non-`Option` field, so that a
    /// file still carrying the pre-0.4 `address` key gets the refusal that names the new spelling
    /// instead of `toml`'s `missing field 'listen'` — which is true and explains nothing.
    #[serde(default)]
    pub listen: String,

    /// `/health` and `/ready`. The defaults are the whole of what most deployments need.
    #[serde(default = "default_health")]
    pub health: StatusHealth,

    /// TLS for this listener. Presence turns HTTPS on for the status socket.
    ///
    /// Separate from `[server.tls]`, because the status listener is its own socket and may be bound
    /// to a loopback or private address where the public certificate does not apply. Both files are
    /// required and resolve relative to the configuration file's directory, like `[server.tls]`.
    #[serde(default)]
    pub tls: Option<StatusTls>,

    /// A password in front of the status routes: `[status.basic_auth]`.
    ///
    /// Uses the same table as `[server.basic_auth]` — bcrypt or argon2id hashes, inline or in a
    /// `users_file`, with `paths` and `except` — so `except = ["/health", "/ready"]` is how an
    /// orchestrator's probe stays open while `/metrics` and the worker routes ask for a password.
    #[serde(default)]
    pub basic_auth: Option<BasicAuthConfig>,

    /// The Prometheus exposition at `path`. Absent means this listener serves no metrics.
    ///
    /// Absent is a deployment somebody chose: a process may want a readiness probe without
    /// publishing every counter in it, and a second port is a second thing to firewall.
    #[serde(default)]
    pub metrics: Option<StatusMetrics>,

    /// The methods the worker-control routes may serve. Absent means none of them exists.
    ///
    /// **A key here rather than a `[status.workers]` table**, and that is the shape the other three
    /// settings on this listener already had: `[status.metrics]` is a table because it *has*
    /// settings, and the worker routes have exactly one — the method list. A table whose whole
    /// content is its own `allow` is a level that says nothing, and it also made `workers` the one
    /// `[status.*]` table whose presence was not the switch (a table with no `allow` did not parse,
    /// and an empty list was refused), so the presence-is-enablement rule the rest of this listener
    /// follows was only nominally true there.
    ///
    /// **Absent, and absent is not "not yet documented" — it is the whole safety of the feature.**
    /// A `GET` is safe to hand to whoever can reach a port; a `POST` that recycles a worker is not.
    /// A deployment that configured `[status]` for an orchestrator and then upgraded gains no
    /// mutation surface: while the routes do not exist `/workers` is a 404 and a `POST` anywhere is
    /// a 405, not a 403 — an endpoint that exists and refuses is an endpoint an attacker can
    /// enumerate.
    ///
    /// The alternative protection — a token — was considered and not built: the listener is
    /// configured by whoever runs the process, and the same one-line misconfiguration that exposes
    /// it to the world would expose the token's own configuration too.
    ///
    /// One consequence of it being a plain key: it has to be written **above** the first
    /// `[status.*]` header, or TOML puts it inside that table. Sibling tables have no such ordering
    /// rule, which is the trade this shape makes — see `volucer.example.toml`.
    #[serde(default)]
    pub allow: Option<Vec<String>>,

    /// The live metrics page at `path`. Absent means no page; requires `[status.metrics]`.
    #[serde(default)]
    pub dashboard: Option<StatusDashboard>,

    /// The pre-0.8 spelling of [`StatusConfig::allow`].
    #[serde(default, skip_serializing)]
    pub workers: Option<StatusWorkers>,

    /// The pre-0.4 spelling of [`StatusConfig::listen`].
    #[serde(default, skip_serializing)]
    pub address: Option<String>,

    /// The pre-0.4 spelling of [`StatusHealth::unavailable_status`].
    #[serde(default, skip_serializing)]
    pub unavailable_status_code: Option<u16>,

    /// The pre-0.4 spelling of [`StatusConfig::allow`].
    #[serde(default, skip_serializing)]
    pub allow_worker_reset: Option<bool>,
}

/// `[status.dashboard]`: a self-contained live view of the metrics endpoint.
///
/// Present-is-enablement, like every other `[status.*]` table. Requires `[status.metrics]`: the
/// page reads the exposition, and a dashboard without one would be a blank page rather than a
/// misconfiguration message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusDashboard {
    /// The path the page is served at. Defaults to `/`.
    #[serde(default = "default_dashboard_path")]
    pub path: String,
}

fn default_dashboard_path() -> String {
    "/".to_string()
}

/// `/health` and `/ready`: two endpoints on one path pair, both always present.
///
/// They answer genuinely different questions and the difference is the one a container orchestrator
/// acts on: `/health` says the process is alive and should not be restarted, and `/ready` says it
/// can serve traffic now and should be sent some. A readiness probe that returned 200 while every
/// worker was still booting is how a rolling deploy sends traffic to a server that answers 502.
///
/// Always served rather than opted into, because a `[status]` table that carried no probes would be
/// an address that answers nothing — and the operator who wrote one is configuring a probe, not an
/// empty socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusHealth {
    /// What to answer when the server is not ready. Defaults to 503.
    ///
    /// Configurable because the convention is not universal: Kubernetes reads any non-2xx as "do
    /// not send traffic", while some load balancers are configured to expect 503 specifically and
    /// treat anything else as a failed probe of the probe itself.
    #[serde(default = "default_unavailable_status")]
    pub unavailable_status: u16,
}

/// The pre-0.8 spelling of the worker grant: `[status.workers] allow`, one table down from
/// [`StatusConfig::allow`].
///
/// Kept only so a file written that way is refused **by name** — with the line to write instead —
/// rather than by `toml`'s `unknown field`, which is true and explains nothing. That is the same
/// treatment the three pre-0.4 spelling shims on [`StatusConfig`] get.
///
/// **The flattening is not cosmetic.** `[status.workers]` was the one `[status.*]` table whose
/// presence was not the switch: `allow` had no default, so a bare table failed to parse, and an
/// empty list was refused, so a table that existed always granted something. Every other sub-table
/// on this listener — `[status.health]`, `[status.metrics]` — exists *because* it is written. With
/// the grant as a key, the rule is true again: absent grants nothing, present with an empty list is
/// refused, and each name that is not a route is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusWorkers {
    /// The methods these routes may serve: `"workers.list"`, `"workers.reset"`,
    /// `"workers.restart"`, or a subset of the three.
    pub allow: Vec<String>,
}

/// TLS for the `[status]` listener.
///
/// Both keys are required: a table present without either has nothing to present. Paths resolve
/// relative to the configuration file's directory, as `[server.tls]`'s do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusTls {
    /// PEM certificate chain, leaf first.
    pub certificate: PathBuf,

    /// PEM private key.
    pub key: PathBuf,
}

fn default_unavailable_status() -> u16 {
    503
}

/// The probes' defaults, which is what a `[status]` table without a `[status.health]` gets.
///
/// A named function rather than `#[derive(Default)]`, because those two are not the same thing
/// here: `Default` would give `unavailable_status` = `0`, which is not an HTTP status code at all,
/// and the `#[serde(default)]` on the *field* inside `StatusHealth` would not run for the table
/// that was defaulted as a whole. The value has to come from one place, and this is it.
fn default_health() -> StatusHealth {
    StatusHealth {
        unavailable_status: default_unavailable_status(),
    }
}
