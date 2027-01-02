//! `Config::validate`: the rules that no single table can answer on its own.
//!
//! The per-family halves are the `validate_*` modules beside this one, so a rule and the keys it reads
//! are always in the same place. What is left here is the order they run in.

use super::rules::{is_header_name_byte, is_metric_name, is_metric_name_prefix, validate_route};
use super::services::default_kv_max_bytes;
#[cfg(feature = "amqp")]
use super::services::validate_amqp;
#[cfg(feature = "redis")]
use super::services::validate_redis;
use super::*;
use crate::access::Satisfy;

/// Refuse a `unix:` listener on a platform that has no unix sockets.
///
/// The same rule `validate_cgi_socket` and `validate_worker_socket` already apply to a pool's socket,
/// and it belongs here for the same reason it belongs there: **a settings file that validates and
/// cannot start is the failure `volucer check` exists to prevent.** Without this, `check` printed the
/// socket path and exited 0 on Windows while `serve` refused it with a bind error — the two halves of
/// one question disagreeing.
///
/// It is not `#[cfg]`-split into two functions, because the *message* is what differs and one message
/// naming the alternative is what an operator needs on either platform: on Windows it says what to
/// write instead, and on a unix host it can never fire.
fn check_listener_platform(key: &str, spec: &str) -> Result<()> {
    if !cfg!(unix) && spec.trim().starts_with("unix:") {
        return Err(Error::Config(format!(
            "{key} is {spec}, and unix sockets are not available on this platform; use a loopback \
             address such as 127.0.0.1:8080"
        )));
    }
    Ok(())
}

/// Whether `path` is one of the status listener's own routes, or inside their prefixes.
///
/// Shared by `[status.metrics]` and `[status.dashboard]`: either table claiming one of these would
/// shadow the route it names.
fn status_owns_path(path: &str) -> bool {
    const EXACT: [&str; 6] = [
        "/health",
        "/ready",
        "/workers",
        "/cache",
        "/upstream",
        "/external",
    ];
    const PREFIXES: [&str; 4] = ["/workers/", "/cache/", "/upstream/", "/external/"];
    EXACT.contains(&path) || PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

impl Config {
    /// Reject configurations that cannot work, with actionable messages.
    pub fn validate(&self) -> Result<()> {
        if self.server.http.is_none()
            && self.server.fastcgi.is_none()
            && self.server.https.is_none()
        {
            return Err(Error::Config(
                "no listener configured: set server.http, server.https and/or server.fastcgi"
                    .to_string(),
            ));
        }

        if let Some(http) = &self.server.http {
            check_listener_platform("server.http", http)?;
            parse_listener(http).map_err(|e| Error::Config(format!("server.http: {e}")))?;
        }
        if let Some(fastcgi) = &self.server.fastcgi {
            check_listener_platform("server.fastcgi", fastcgi)?;
            parse_listener(fastcgi).map_err(|e| Error::Config(format!("server.fastcgi: {e}")))?;
        }
        if let Some(https) = &self.server.https {
            match parse_listener(https).map_err(|e| Error::Config(format!("server.https: {e}")))? {
                Listener::Tcp(_) => {}
                // TLS over a unix socket is possible in principle — rustls reads a byte stream like
                // any other — but nothing in this tree binds one, and the redirect target this
                // listener exists to provide is a port a client reaches over TCP. Refused by name
                // rather than accepted by `parse_listener` and failed at bind, because a settings
                // file that passes `check` and cannot start is the failure `volucer check` exists
                // to prevent.
                Listener::Unix(_) => {
                    return Err(Error::Config(format!(
                        "server.https is {https}, and a TLS listener is TCP only — it names the port \
                         a client reaches over TCP, which is also what an HTTPS redirect points at; \
                         write a host:port"
                    )));
                }
            }
        }

        // The proxy trust list is *validated*, not merely deserialized, and this is the reason it is
        // a method call: `trusted_subnets` is a security boundary where a typo has a direction —
        // a range that fails to parse must stop the server rather than quietly not be trusted or,
        // worse, be trusted in a wider form than written.
        self.server.client_ip().map_err(Error::Config)?;

        // The server's shared env baseline is checked here rather than when a process is spawned:
        // `Command::env` accepts anything and only fails at spawn, with an `InvalidInput` error that
        // names no key — a startup failure an operator cannot trace back to a line in their file.
        crate::env::check_env_table("server.env", &self.server.env).map_err(Error::Config)?;

        // The status listener is validated here even though it is not `server.*`, because a *typo*
        // in an address is a configuration mistake and belongs in the same message as every other
        // one — `volucer check` reports it before anything tries to bind, rather than the server
        // failing to start with a bind error after the worker pools are already up.
        //
        // Note that it does not count towards the "no listener configured" refusal above: a
        // deployment with only `[status]` would be a process that serves nothing and reports on it.
        if let Some(status) = &self.status {
            if status.address.is_some() {
                return Err(Error::Config(
                    "[status] address was replaced by [status] listen in 0.4.0, because the \
                     readiness probe, the metrics exposition and the worker-control routes are \
                     paths on one listener: write `[status]` + `listen = \"...\"` (address is no \
                     longer read)"
                        .to_string(),
                ));
            }
            if status.unavailable_status_code.is_some() {
                return Err(Error::Config(
                    "[status] unavailable_status_code moved to [status.health] \
                     unavailable_status in 0.4.0, where the probes it applies to are named"
                        .to_string(),
                ));
            }
            if status.workers.is_some() {
                return Err(Error::Config(
                    "[status.workers] allow moved onto the listener in 0.8.0, because the grant is \
                     the only setting that table had: write `[status]` + `allow = \
                     [\"workers.list\"]`, beside `listen` (and above the first [status.*] header, \
                     or TOML puts it inside that table)"
                        .to_string(),
                ));
            }
            if status.allow_worker_reset.is_some() {
                return Err(Error::Config(
                    "[status] allow_worker_reset was replaced by a worker grant on the listener in \
                     0.4.0, which names the methods the routes may serve: `allow = \
                     [\"workers.list\"]` publishes the list and `allow = [\"workers.list\", \
                     \"workers.reset\"]` adds the recycle (allow_worker_reset is no longer read)"
                        .to_string(),
                ));
            }
            if status.listen.is_empty() {
                return Err(Error::Config(
                    "[status] has no `listen`, so the listener has no address; write e.g. \
                     listen = \"127.0.0.1:2114\""
                        .to_string(),
                ));
            }
            // TCP only, and refused by name rather than left to fail at bind. The listener is a
            // `TcpListener` and always has been, so the `unix:` form `parse_listener` accepts for
            // the other listeners is one this table cannot honour — and a settings file that passes
            // `check` and cannot start is the failure mode `volucer check` exists to prevent.
            match parse_listener(&status.listen)
                .map_err(|e| Error::Config(format!("status.listen: {e}")))?
            {
                Listener::Tcp(_) => {}
                Listener::Unix(_) => {
                    return Err(Error::Config(format!(
                        "status.listen is {}, and the status listener is TCP only — it serves a \
                         readiness probe, a scrape and the worker-control routes over HTTP, and an \
                         orchestrator reaches it by address; write a host:port",
                        status.listen
                    )));
                }
            }
            if !(100..=599).contains(&status.health.unavailable_status) {
                return Err(Error::Config(format!(
                    "status.health.unavailable_status {} is not an HTTP status code",
                    status.health.unavailable_status
                )));
            }
            if let Some(tls) = &status.tls {
                if tls.certificate.as_os_str().is_empty() {
                    return Err(Error::Config(
                        "status.tls.certificate is empty; name the PEM file".to_string(),
                    ));
                }
                if tls.key.as_os_str().is_empty() {
                    return Err(Error::Config(
                        "status.tls.key is empty; name the PEM file".to_string(),
                    ));
                }
            }
            if let Some(auth) = &status.basic_auth {
                auth.check("status.basic_auth").map_err(Error::Config)?;
            }
            if let Some(metrics) = &status.metrics {
                if !metrics.path.starts_with('/') {
                    return Err(Error::Config(format!(
                        "status.metrics.path {:?} must start with '/', e.g. \"/metrics\"",
                        metrics.path
                    )));
                }
                if let Some(prefix) = &metrics.prefix {
                    if !is_metric_name_prefix(prefix) {
                        return Err(Error::Config(format!(
                            "status.metrics.prefix {prefix:?} is not a valid metric name prefix; \
                             letters, digits and underscores only, e.g. \"myapp_\""
                        )));
                    }
                }
                // The exposition path may not collide with a probe: two endpoints on one listener
                // that answer one path would make one of them unreachable, and which one won would
                // be decided by the order of the arms in `answer` rather than by the file.
                if status_owns_path(&metrics.path) {
                    return Err(Error::Config(format!(
                        "status.metrics.path is {:?}, which is one of this listener's own routes; \
                         the exposition needs a path of its own",
                        metrics.path
                    )));
                }
                // A collected name is validated as a *whole* metric name rather than as a prefix, and the
                // two rules are not the same: a prefix may be empty and may not begin with a digit, while
                // a name may do neither. A name that broke the rule would still be registered and still
                // render — as a line Prometheus cannot parse, which drops the whole family and every
                // family after it. That is silent, so it is refused here instead.
                for (name, metric) in &metrics.collect {
                    if !is_metric_name(name) {
                        return Err(Error::Config(format!(
                            "status.metrics.collect.{name}: {name:?} is not a valid metric name; it \
                             must match [a-zA-Z_][a-zA-Z0-9_]*, e.g. \"app_orders_total\""
                        )));
                    }
                    // The `rr_` namespace is this server's own. An application metric landing there
                    // would collide with a metric an operator's dashboard already has, or silently
                    // replace it, and the failure would be a graph that means two different things over
                    // time. Refused rather than prefixed, because a prefix would make the name in the
                    // application's `emitMetric` and the name in the graph differ, which is a worse
                    // surprise than an error at startup.
                    if name.starts_with("rr_") {
                        return Err(Error::Config(format!(
                            "status.metrics.collect.{name}: names beginning with \"rr_\" are this \
                             server's own metrics, so an application metric may not claim one; pick \
                             another name"
                        )));
                    }
                    if metric.help.trim().is_empty() {
                        return Err(Error::Config(format!(
                            "status.metrics.collect.{name}: `help` must not be empty; it is the line \
                             a reader sees six months from now, and a metric without one is a bare \
                             name"
                        )));
                    }
                    // Buckets on a kind that has no buckets is a setting read by nothing, which is the
                    // failure mode `spawn_fpm` was removed for: it looks supported and cannot work.
                    if !metric.buckets.is_empty() && metric.kind != CollectedKind::Histogram {
                        return Err(Error::Config(format!(
                            "status.metrics.collect.{name}: `buckets` is only meaningful for a \
                             histogram, and this one is declared as a {:?}; remove the key or change \
                             the type",
                            metric.kind
                        )));
                    }
                    // A bucket that is not a number, or a negative one, is a histogram whose `le` label
                    // would be unparseable. Non-finite is checked as well because TOML lets `inf` and
                    // `nan` be written and neither is a bound.
                    if let Some(bad) = metric.buckets.iter().find(|b| !b.is_finite() || **b < 0.0) {
                        return Err(Error::Config(format!(
                            "status.metrics.collect.{name}: the bucket bound {bad} is not a finite, \
                             non-negative number"
                        )));
                    }
                }
            }
            if let Some(dashboard) = &status.dashboard {
                if !dashboard.path.starts_with('/') {
                    return Err(Error::Config(format!(
                        "status.dashboard.path {:?} must start with '/', e.g. \"/\"",
                        dashboard.path
                    )));
                }
                let Some(metrics) = &status.metrics else {
                    return Err(Error::Config(
                        "status.dashboard is configured, but [status.metrics] is absent; the \
                         dashboard reads the exposition, so add [status.metrics] or remove the \
                         dashboard table"
                            .to_string(),
                    ));
                };
                if status_owns_path(&dashboard.path) {
                    return Err(Error::Config(format!(
                        "status.dashboard.path is {:?}, which is one of this listener's own routes; \
                         the dashboard needs a path of its own",
                        dashboard.path
                    )));
                }
                if dashboard.path == metrics.path {
                    return Err(Error::Config(format!(
                        "status.dashboard.path is {:?}, the same as status.metrics.path; the page \
                         and the exposition need different paths",
                        dashboard.path
                    )));
                }
            }
            if let Some(allow) = &status.allow {
                // The verbs of the `cache` namespace this listener actually serves. Named here rather than read from
                // the catalogue's `verbs_of("cache")` because that would accept a verb no route answers — the same
                // drift the `workers` arm is written to avoid.
                const CACHE_STATUS_VERBS: &[&str] = &["read", "purge", "ban"];
                // And the pair namespaces', for the same reason: a verb the catalogue lists and this
                // listener has no route for would be a grant of an answer nobody wrote. Both kinds get
                // their own arm below, so a name is checked against the namespace it belongs to.
                const UPSTREAM_STATUS_VERBS: &[&str] = &["read", "switch"];
                const EXTERNAL_STATUS_VERBS: &[&str] = &["read", "switch"];
                // An empty list is a line an operator wrote expecting an endpoint. Answering 404 to
                // the route it configured would be the "looks supported and cannot work" failure,
                // and the fix is either a name or no key at all.
                if allow.is_empty() {
                    return Err(Error::Config(
                        "[status] has an empty `allow`, so it turns on nothing; name the methods \
                         the routes may serve — allow = [\"workers.list\"] for the list alone, or \
                         add \"workers.reset\" — or remove the key"
                            .to_string(),
                    ));
                }
                let mut mutating: Option<&str> = None;
                for method in allow {
                    // Checked against the same catalogue a backend's `services` is, so the two
                    // surfaces cannot drift about what a method is called — and so a method the call
                    // plane gained without a route here is refused rather than silently published as
                    // a name this listener does not serve.
                    //
                    // **Two namespaces, because this listener serves two surfaces.** `workers` is the pool's; `cache`
                    // is the HTTP cache's invalidation plane. Both are named in the catalogue so the spelling an
                    // operator learns is the same one a `services` entry would use, but only the verbs that have a
                    // route are accepted: a `cache.get` would be a grant of an answer nobody wrote.
                    match Grant::parse(method) {
                        Some(Grant::Method { namespace, verb })
                            if (namespace == "workers"
                                && Method::verbs_of("workers").contains(&verb.as_str()))
                                || (namespace == "cache"
                                    && CACHE_STATUS_VERBS.contains(&verb.as_str()))
                                || (namespace == "upstream"
                                    && UPSTREAM_STATUS_VERBS.contains(&verb.as_str()))
                                || (namespace == "external"
                                    && EXTERNAL_STATUS_VERBS.contains(&verb.as_str())) =>
                        {
                            // The name is kept, not just a flag, because the refusal below has to
                            // say *which* route it is about. It used to say `workers.reset`
                            // unconditionally, which was true while that was the only mutation and
                            // became a misleading message the moment a second one existed.
                            if verb != "list" && verb != "read" && mutating.is_none() {
                                mutating = Some(method.as_str());
                            }
                        }
                        _ => {
                            return Err(Error::Config(format!(
                                "status.allow contains {method:?}, which is not a route this \
                                 listener serves; they are \"workers.list\" (GET /workers), \
                                 \"workers.reset\" (POST /workers/{{index}}/reset), \
                                 \"workers.restart\" (POST /workers/restart), \
                                 \"cache.read\" (GET /cache), \"cache.purge\" (POST /cache/purge), \
                                 \"cache.ban\" (POST /cache/ban, POST /cache/clear), \
                                 \"upstream.read\" (GET /upstream), \
                                 \"upstream.switch\" (POST /upstream/switch), \
                                 \"external.read\" (GET /external) and \
                                 \"external.switch\" (POST /external/switch)"
                            )));
                        }
                    }
                }
                // The mutation routes replace worker processes, so they are worth a refusal rather
                // than a warning on the one address that makes them reachable from anywhere. A
                // loopback address is not proof of safety — a container's loopback is the
                // container's — but a wildcard bind is proof of the opposite, and an operator who
                // wrote one while granting a mutation has almost certainly not meant to. The hint
                // names the fix rather than restating the rule.
                //
                // The *list* route alone is legal anywhere: what it publishes is a fact about this
                // process, and it is already reachable by whoever can reach a status port.
                if let Some(granted) = mutating {
                    let broad = match parse_listener(&status.listen)
                        .map_err(|e| Error::Config(format!("status.listen: {e}")))?
                    {
                        // **`to_ipv4_mapped` first, because the mapped form is the IPv4 wildcard.**
                        // `[::ffff:0.0.0.0]:2114` parses to an `IpAddr::V6` whose `is_unspecified` is
                        // false, and on Linux — with the default `bindv6only=0` — a bind to it accepts
                        // IPv4 connections on every interface. That is exactly the exposure this
                        // refusal exists to prevent, reached by writing an address the check did not
                        // recognise.
                        Listener::Tcp(address) => match address.ip() {
                            std::net::IpAddr::V4(v4) => v4.is_unspecified(),
                            std::net::IpAddr::V6(v6) => {
                                v6.is_unspecified()
                                    || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
                            }
                        },
                        Listener::Unix(_) => false,
                    };
                    if broad {
                        return Err(Error::Config(format!(
                            "status.allow names {granted:?} and status.listen is {}, which \
                             binds every interface; the control routes replace processes or move \
                             traffic between them and have no authentication, so give [status] a \
                             loopback or private address and reach it through the orchestrator's \
                             own network",
                            status.listen
                        )));
                    }
                }
            }
        }

        // The trace exporter, checked here for the same reason the listeners above are: a bad
        // endpoint or a zero batch size is a configuration mistake, and `volucer check` should name
        // it rather than a background thread discovering it on the first export — where the failure
        // is a dropped batch rather than a message an operator ever reads.
        if let Some(telemetry) = &self.telemetry {
            // Parsed as an origin, not as a listener, because this is a *client* address: the
            // exporter dials it. `parse_listener` accepts a bare `host:port` and a `unix:` path,
            // both of which would be a configuration that parses and cannot be dialled as HTTP.
            //
            // Parsed through `base_endpoint`, which is the *same* normalisation the exporter uses —
            // so a value this accepts is exactly a value the exporter can dial. Checking the raw
            // string here while the exporter trimmed it is what made the first version reject a
            // complete `/v1/traces` URL that the documentation promised to accept.
            let base = telemetry.base_endpoint();
            let spec = OriginSpec::parse(base, None).map_err(|reason| {
                Error::Config(format!(
                    "telemetry.endpoint {:?} is not a usable OTLP/HTTP endpoint: {reason}",
                    telemetry.endpoint
                ))
            })?;
            // A unix socket *is* dialable by the client, but the exporter is not given a path
            // through this configuration — and accepting one that then dialled TCP would be the
            // silent substitution this project's `bind_host` documentation already refuses.
            if !matches!(spec, OriginSpec::Network { .. }) {
                return Err(Error::Config(format!(
                    "telemetry.endpoint {:?} is a unix socket; the trace exporter takes an \
                     http:// or https:// address, e.g. \"http://127.0.0.1:4318\"",
                    telemetry.endpoint
                )));
            }
            // Zero is refused rather than read as "no deadline". A request with no deadline against
            // a collector that accepts and never answers holds the exporter's thread for ever, and
            // an operator who wrote `0` meant "no limit" — which is the one thing this must not do.
            if telemetry.timeout.is_zero() {
                return Err(Error::Config(
                    format!(
                        "telemetry.timeout is {}; every export would be abandoned the moment it \
                     was sent. Write a span such as \"10s\"",
                        telemetry.timeout
                    )
                    .to_string(),
                ));
            }
            if telemetry.batch_size == 0 {
                return Err(Error::Config(
                    "telemetry.batch_size is 0, so a batch could never be filled and no span would \
                     ever be sent. Use at least 1"
                        .to_string(),
                ));
            }
            if let Some(metrics) = &telemetry.metrics {
                if metrics.interval.is_zero() {
                    return Err(Error::Config(
                        "telemetry.metrics.interval is 0, which would export on every tick; write \
                         a span such as \"15s\", or remove [telemetry.metrics] to disable metric \
                         export"
                            .to_string(),
                    ));
                }
            }
            if telemetry.service_name.is_empty() {
                return Err(Error::Config(
                    "telemetry.service_name is empty; it becomes the `service.name` resource \
                     attribute, which is what every backend groups spans by"
                        .to_string(),
                ));
            }
            for name in telemetry.headers.keys() {
                if name.is_empty() || name.bytes().any(|byte| !is_header_name_byte(byte)) {
                    return Err(Error::Config(format!(
                        "telemetry.headers has {name:?}, which is not a valid HTTP header name"
                    )));
                }
            }
            // The two sampling keys are one statement, so a disagreement between them is a mistake
            // rather than a preference. `sample_ratio` beside a mode that does not read it is the
            // "setting read by nothing" this file already refuses for `[metrics.collect].buckets`,
            // and for the same reason: the operator who wrote it believes it does something.
            match (telemetry.sample, telemetry.sample_ratio) {
                (SampleMode::Ratio, None) => {
                    return Err(Error::Config(
                        "telemetry.sample is \"ratio\", which needs telemetry.sample_ratio — the \
                         fraction of traces to export, e.g. 0.1 for one in ten"
                            .to_string(),
                    ));
                }
                (SampleMode::Ratio, Some(ratio)) => {
                    // The bounds are the W3C consistent-probability range, which is 56 bits of
                    // randomness and therefore cannot express a smaller probability. Refused
                    // rather than clamped: a value outside it is an arithmetic error, and quietly
                    // reading `1.5` as "everything" is how a tracing bill gets decided by a typo.
                    if !ratio.is_finite() || ratio < 0.0 || ratio > 1.0 {
                        return Err(Error::Config(format!(
                            "telemetry.sample_ratio is {ratio}, which is not a proportion. Give a \
                             number from 0 to 1, where 0.1 is one trace in ten"
                        )));
                    }
                    if ratio > 0.0 && ratio < MIN_SAMPLE_RATIO {
                        return Err(Error::Config(format!(
                            "telemetry.sample_ratio is {ratio}, which is below the smallest \
                             probability a trace id can express (2^-56, about \
                             1.39e-17). Use 0.0 for no traces, or a larger fraction"
                        )));
                    }
                }
                (mode, Some(_)) => {
                    return Err(Error::Config(format!(
                        "telemetry.sample_ratio is set but telemetry.sample is \"{}\", which does \
                         not read it. Remove the ratio, or set sample = \"ratio\"",
                        mode.as_str()
                    )));
                }
                (_, None) => {}
            }
            // `[telemetry.logs]` bounds, the same rule as the trace sampler: a ratio outside the
            // representable range is arithmetic error, and a status outside 100–599 is a typo that
            // would otherwise export everything (`0`) or nothing (`600`) without saying so.
            if let Some(logs) = &telemetry.logs {
                if let Some(ratio) = logs.sample_ratio {
                    if !ratio.is_finite() || ratio < 0.0 || ratio > 1.0 {
                        return Err(Error::Config(format!(
                            "telemetry.logs.sample_ratio is {ratio}, which is not a proportion. \
                             Give a number from 0 to 1, where 0.1 is one record in ten"
                        )));
                    }
                    if ratio > 0.0 && ratio < MIN_SAMPLE_RATIO {
                        return Err(Error::Config(format!(
                            "telemetry.logs.sample_ratio is {ratio}, which is below the smallest \
                             probability a trace id can express (2^-56, about 1.39e-17). Use 0.0 \
                             for no records, or a larger fraction"
                        )));
                    }
                }
                if let Some(status) = logs.status_min {
                    if !(100..=599).contains(&status) {
                        return Err(Error::Config(format!(
                            "telemetry.logs.status_min is {status}, which is not an HTTP status \
                             code. Give a value from 100 to 599, e.g. 500 for server errors only"
                        )));
                    }
                }
            }
        }

        // The KV storages, checked here for the same reason the listeners above are: an empty name or
        // a typo in one is a configuration mistake, and `volucer check` should say so rather than the
        // first `kv.get` from a worker.
        for (name, storage) in &self.kv {
            if name.is_empty() {
                return Err(Error::Config(
                    "a [kv.<name>] table has an empty name, so there is no way for a call to name it"
                        .to_string(),
                ));
            }
            // The name is a segment of the Redis key prefix (`volucer:kv:<name>:`) and part of the
            // `SCAN MATCH` pattern `clear()` uses. A `:` lets two stores collide (`a` + key `b:x`
            // vs `a:b` + key `x`), and a glob character lets `clear()` delete another store's keys.
            if name.starts_with('.')
                || name.ends_with('.')
                || name.contains("..")
                || name.chars().any(|character| {
                    character.is_control()
                        || character.is_whitespace()
                        || matches!(character, ':' | '*' | '?' | '[' | ']' | '\\' | '/')
                })
            {
                return Err(Error::Config(format!(
                    "the [kv.{name}] table name is used in the Redis key prefix, so it may not \
                     contain ':', a glob character ('*', '?', '[', ']'), a slash, a backslash, \
                     whitespace or '..'; choose a plain name such as \"cache\""
                )));
            }
            match storage {
                KvStorageConfig::Memory(memory) => {
                    // Zero is refused rather than accepted as "unbounded". An unbounded cache is the
                    // thing the bound exists to prevent, and an operator who wrote `max_bytes = 0`
                    // meant something — most likely "no limit" — that this will not do. Saying so is
                    // the only way they find out before the OOM killer does.
                    if memory.max_bytes == 0 {
                        return Err(Error::Config(format!(
                            "kv.{name}.max_bytes is 0, which would refuse every value; set a limit \
                             or remove the key for the {default} byte default",
                            default = default_kv_max_bytes()
                        )));
                    }
                }
                #[cfg(feature = "redis")]
                KvStorageConfig::Redis(redis) => {
                    // The label is the same spelling the keys use, so an operator reading the refusal can
                    // find the line by grep.
                    validate_redis(&format!("kv.{name}"), &redis.url, redis.pool_size)?;
                }
                KvStorageConfig::File(file) => {
                    // An empty path is refused rather than resolved to "", which would make the store's
                    // directory the process's working directory — a cache that scatters hashed files
                    // beside the application's own files is the worst of both worlds, and it is what
                    // `Path::new("")` would build.
                    if file.path.as_os_str().is_empty() {
                        return Err(Error::Config(format!(
                            "kv.{name}.path is empty; give the store a directory of its own"
                        )));
                    }
                    // The same argument as `max_bytes` on the memory driver: zero is refused rather than
                    // read as "unbounded", because an unbounded cache is what the bound exists to
                    // prevent and an operator who wrote it meant something this will not do.
                    if file.max_bytes == 0 {
                        return Err(Error::Config(format!(
                            "kv.{name}.max_bytes is 0, which would refuse every value; set a limit \
                             or remove the key for the {default} byte default",
                            default = default_kv_max_bytes()
                        )));
                    }
                }
            }
        }

        #[cfg(feature = "redis")]
        if let Some(LockConfig::Redis(redis)) = &self.lock {
            validate_redis("lock", &redis.url, redis.pool_size)?;
            if redis.read_timeout.is_zero() {
                return Err(Error::Config(
                    "lock.read_timeout is 0, so a lock command would have no deadline and a worker \
                     blocked on it could not be told the outcome; remove the key for the five-second \
                     default"
                        .to_string(),
                ));
            }
        }

        self.validate_tls()?;

        // The queues, checked here for the reason the KV storages are: a typo in a pipeline name or a
        // `consume` entry with no pipeline behind it is a configuration mistake, and `volucer check`
        // should say so rather than a consumer that starts, finds nothing, and reports no error.
        if let Some(jobs) = &self.jobs {
            for (name, pipeline) in &jobs.pipelines {
                if name.is_empty() {
                    return Err(Error::Config(
                        "a [jobs.pipelines.<name>] table has an empty name, so no producer could name it"
                            .to_string(),
                    ));
                }
                // Checked for the same reason a KV storage's Redis URL is: `volucer check` must not
                // require the server to be up, so a URL that parses is all the configuration can vouch
                // for — but a URL that *does not* parse is a mistake that would otherwise surface as a
                // queue that could not be built at startup, with the message buried in a connect error.
                #[cfg(feature = "redis")]
                if let PipelineConfig::Redis(redis) = pipeline {
                    validate_redis(
                        &format!("jobs.pipelines.{name}"),
                        &redis.url,
                        redis.pool_size,
                    )?;
                    if redis.read_timeout.is_zero() {
                        return Err(Error::Config(format!(
                            "[jobs.pipelines.{name}] sets read_timeout = \"0s\", which would make every \
                             command time out the instant it was sent; leave it out for the default"
                        )));
                    }
                }
                #[cfg(feature = "amqp")]
                if let PipelineConfig::Amqp(amqp) = pipeline {
                    validate_amqp(&format!("jobs.pipelines.{name}"), amqp)?;
                }
                let _ = pipeline.driver();
            }

            let mut seen = std::collections::BTreeSet::new();
            for name in &jobs.consume {
                if !jobs.pipelines.contains_key(name) {
                    return Err(Error::Config(format!(
                        "jobs.consume names {name:?}, which is not a configured pipeline; {}",
                        if jobs.pipelines.is_empty() {
                            "this deployment configures no pipelines at all".to_string()
                        } else {
                            format!(
                                "this deployment has {}",
                                jobs.pipelines
                                    .keys()
                                    .map(|name| format!("{name:?}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        }
                    )));
                }
                if !seen.insert(name) {
                    return Err(Error::Config(format!(
                        "jobs.consume names {name:?} twice, which means two lines disagree and only one \
                         of them is read"
                    )));
                }
            }

            // A consumer needs a command, and the check is here rather than at startup because there is
            // nothing to default to: a jobs pool without one is a server that consumes a queue with
            // nobody to hand jobs to, which reports as a pool of zero rather than as a missing key.
            match (&jobs.pool, jobs.consume.is_empty()) {
                (None, false) => {
                    return Err(Error::Config(
                        "jobs.consume names pipelines to consume but there is no [jobs.pool] table, so \
                         there is no command to start a consumer with"
                            .to_string(),
                    ))
                }
                (Some(pool), _) => {
                    if pool.command.trim().is_empty() {
                        return Err(Error::Config(
                            "jobs.pool.command must not be empty".to_string(),
                        ));
                    }
                    crate::env::check_env_table("jobs.pool.env", &pool.env)
                        .map_err(Error::Config)?;
                    if pool.job_lease.is_zero() {
                        // Zero would expire every reservation the instant it was handed out, which means
                        // every job is handed to every consumer at once. An operator who wrote it meant
                        // "no limit", and that is not a thing a lease can be.
                        return Err(Error::Config(format!(
                            "jobs.pool.job_lease is {}s, which would expire every reservation \
                             immediately and hand the same job to every consumer; write a span \
                             longer than the slowest job, such as \"5m\"",
                            pool.job_lease.as_secs()
                        )));
                    }
                    if pool.prefetch == 0 {
                        return Err(Error::Config(
                            "jobs.pool.prefetch is 0, so no consumer would ever reserve a job; remove the \
                             key for the one-at-a-time default"
                                .to_string(),
                        ));
                    }
                    // The same key and the same rules as a backend's, because a consumer's transport
                    // default is the backend's and the address has to be expressible wherever the
                    // transport can be. A jobs pool that could choose the socket transport but not
                    // say where to listen would be forced onto loopback TCP and a fresh ephemeral
                    // port per consumer.
                    if let Some(socket) = &pool.socket {
                        validate_worker_socket(socket, pool.transport)
                            .map_err(|err| Error::Config(format!("jobs.pool.socket: {err}")))?;
                    }
                }
                (None, true) => {}
            }
        }

        // The access log's header must be a usable header name, and the check is here rather than
        // in the front-end because a bad name is a configuration mistake: `hyper`'s `HeaderName`
        // rejects a space or a colon, and a header that cannot be read or written would make the
        // adoption silently never happen — which looks like "tracing does not work" rather than
        // like a typo.
        //
        // The *path* is deliberately not checked here. A missing directory is reported once at
        // startup by `AccessLog::open`, which is the only place that knows whether the file could
        // actually be created — `Path::is_dir` here would be a second, weaker answer to the same
        // question, and a warning that fires on a directory that exists but is not writable would
        // teach an operator to ignore it.
        if let Some(log) = &self.server.access_log {
            log.validate("server.access_log").map_err(Error::Config)?;
        }

        // **`threads = 0` is refused, not read as "no threads".** A runtime whose worker count is
        // zero cannot make progress on a future, so accepting it would produce a listener that
        // binds, accepts, and answers nothing — the failure mode that looks like a hung backend
        // rather than a bad key. Absence is the way to say "size it from the machine", and it
        // already means that.
        if self.server.threads == Some(0) {
            return Err(Error::Config(
                "server.threads = 0 would give the HTTP runtime no worker threads, so no request \
                 could ever be answered; omit the key to size it from the machine's CPU count, or \
                 write the number of threads you mean"
                    .to_string(),
            ));
        }

        // The error pages, per key. Checked here rather than only at render time because a page that
        // cannot be read is a deployment that answers a bare status where it had written a page, and
        // discovering that during an incident is the wrong moment.
        if let Err(reason) = self.server.error_pages.validate("server.error_pages") {
            return Err(Error::Config(reason));
        }

        for (name, backend) in &self.backends {
            self.validate_backend(name, backend)?;
        }

        self.validate_modules()?;

        // `[rpc]` is checked after the backends, because the two rules that matter are about the
        // *pair*: a listener with nothing granted would be a socket that refuses every call, and a
        // grant with no listener is a key that does nothing — both look supported in a file and
        // neither can work, which is the failure `spawn_fpm` was removed for.
        if let Some(rpc) = &self.rpc {
            rpc.validate().map_err(Error::Config)?;
            if !self.serves_rpc() {
                return Err(Error::Config(
                    "[rpc] is configured but no backend grants anything, so the listener would \
                     refuse every call it received. Add `services` to the backend whose \
                     application is meant to reach the cache, a lock or a queue — e.g. \
                     services = [\"kv.cache\"] — or remove [rpc]"
                        .to_string(),
                ));
            }
        } else if self.serves_rpc() {
            // The other direction, and the more likely mistake: the grant is written and looks
            // active, and the application is handed no address because there is no listener for it
            // to dial. Named by backend rather than as a general statement, because "somewhere in
            // your file" is not a search an operator wants to start.
            let granted = self
                .rpc_grants()
                .keys()
                .map(|name| format!("backends.{name}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Error::Config(format!(
                "{granted} grant services the call plane, but no [rpc] listener is configured, so \
                 there is no address for the application to dial and no token for it to carry. Add \
                 an [rpc] table — listen = \"unix:/run/volucer/rpc.sock\" is the usual one — or \
                 remove the grant"
            )));
        }

        // An upstream is only reachable over HTTP: there is no CGI environment to build for it and
        // the FastCGI front-end has no way to hand it a request. A deployment that configures one
        // and no HTTP listener has configured something that cannot receive a request at all, and
        // the failure is otherwise silent — the backend starts, the sockets bind, and nothing ever
        // reaches the origin. An error rather than a warning, unlike the static-layer check below,
        // because there is no *second* thing the upstream could be for.
        if self.server.http.is_none() {
            if let Some((name, _)) = self
                .backends
                .iter()
                .find(|(_, backend)| matches!(backend, BackendConfig::Upstream(_)))
            {
                return Err(Error::Config(format!(
                    "backends.{name} is an upstream, which is only reached over HTTP, but no \
                     server.http listener is configured; set server.http, or use a FastCGI \
                     backend for this application"
                )));
            }
        }

        // Static content is served over HTTP, and a FastCGI client does its own — so asking
        // for it with no HTTP listener is a mistake worth reporting. But *asking* is the
        // operative word: the layer is on unless a deployment says otherwise, and a
        // FastCGI-only config that never mentioned it is not asking for anything. Rejecting
        // that would make the default unshippable, so only an explicit request is refused —
        // which is why `StaticsSetting` has an `Unspecified` variant to tell them apart.
        let asked_for_statics = self.server.static_files.asks_for_statics()
            || self.sites.values().any(|site| {
                site.static_files
                    .as_ref()
                    .is_some_and(StaticsSetting::asks_for_statics)
            });
        if asked_for_statics && self.server.http.is_none() {
            return Err(Error::Config(
                "static_files is enabled but no server.http listener is configured; \
                 static content is served over HTTP, and a FastCGI client does its own"
                    .to_string(),
            ));
        }
        if self
            .server
            .document_root
            .as_ref()
            .is_some_and(|root| root.as_os_str().is_empty())
        {
            return Err(Error::Config(
                "server.document_root is empty; set a directory or remove the key".to_string(),
            ));
        }
        if self
            .server
            .front_controller
            .as_ref()
            .is_some_and(|front| front.trim().is_empty())
        {
            return Err(Error::Config(
                "server.front_controller is empty, which is not how \"serve only real files\" is \
                 written here — TOML has no way to tell an empty string from an absent key, so \
                 the meaning is reserved. Remove the key to get the default, or use \
                 `volucer serve --front-controller ''` to mean \"only real files\"."
                    .to_string(),
            ));
        }
        // Parsed rather than only checked, because the same list decides three things — what the
        // router hands a backend, what the static layer refuses to serve from disk, and whether a
        // route may skip the router's `stat`. A list that is refused here can therefore never be
        // half-applied: there is one parse and one value.
        if let Some(extensions) = &self.server.script_extensions {
            crate::script::ScriptExtensions::from_config(extensions, "server.script_extensions")?;
        }
        if self.server.front_controller.as_ref().is_some_and(|front| {
            let front = front.trim_start();
            front.starts_with('/')
                || front.contains('\\')
                || Path::new(front).components().any(|part| {
                    !matches!(
                        part,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
        }) {
            return Err(Error::Config(
                "server.front_controller must be a relative path below the document root, e.g. \
                 \"index.php\" or \"public/index.php\" — an absolute path, a `..` component or a \
                 backslash would escape it"
                    .to_string(),
            ));
        }
        if self.server.statics().cache_control.trim().is_empty() {
            return Err(Error::Config(
                "server.static_files.cache_control is empty; set a value or remove the key"
                    .to_string(),
            ));
        }
        if self.server.statics().max_multirange.is_zero() {
            return Err(Error::Config(
                "server.static_files.max_multirange is zero, which refuses every \
                 multi-range request; set a value or remove the key"
                    .to_string(),
            ));
        }
        if let StaticsSetting::Table(overrides) = &self.server.static_files {
            overrides.validate_legacy_keys("server.static_files")?;
            overrides.validate_mime_types("server.static_files")?;
        }
        // The extension lists are checked through the same function a site's are, so the two
        // spellings and the one refused overlap cannot be enforced at one level and not the other.
        let server_statics = self.server.statics();
        server_statics.validate_extensions("server.static_files")?;
        if server_statics.enabled && server_statics.directory_index {
            crate::config::static_files::validate_index_files(
                &server_statics.index_files,
                &self.server.script_extensions(),
                "server.static_files",
            )?;
        }
        // A `[reload]` table is checked where it was written, so a typo is a startup failure rather
        // than a watcher that starts and does nothing. The resolved form is validated, because that
        // is what the watcher runs with — but resolution is per site, so it happens here for the
        // server's table and again in the per-site loop.
        if !self.server.reload.is_empty() {
            self.server
                .reload
                .apply(&ReloadConfig::default())
                .validate("server.reload")?;
        }
        if self.server.max_body.is_some_and(ByteSize::is_zero) {
            return Err(Error::Config(
                "server.max_body is zero, which refuses every request with a body; set a \
                 value or remove the key — an unset key means the 32 MiB default"
                    .to_string(),
            ));
        }
        // **The client-facing timeouts refuse zero**, for the same reason `max_body` and `threads`
        // do: a zero here is not "off" — it would close every connection at the first moment the
        // timeout is armed. `http2_keepalive_interval` is the exception, where zero is the
        // documented way to disable the keep-alive pings.
        for (key, value, why) in [
            (
                "header_read_timeout",
                self.server.header_read_timeout,
                "a zero timeout would close every connection before its first request could be \
                 read; remove the key for the 15 second default",
            ),
            (
                "http2_keepalive_timeout",
                self.server.http2_keepalive_timeout,
                "a zero timeout would close every HTTP/2 connection on the first ping it sent; \
                 remove the key for the 20 second default",
            ),
            (
                "body_read_timeout",
                self.server.body_read_timeout,
                "a zero timeout would refuse every request body whose bytes did not arrive in a \
                 single read; remove the key for the 30 second default",
            ),
            (
                "send_timeout",
                self.server.send_timeout,
                "a zero timeout would close a connection the moment a write could not complete \
                 synchronously; remove the key for the 30 second default",
            ),
        ] {
            if value.is_some_and(TimeSpan::is_zero) {
                return Err(Error::Config(format!("server.{key} is zero, and {why}")));
            }
        }
        // **PROXY protocol needs a TCP HTTP listener to apply to.** A unix socket has no address
        // to replace and the FastCGI listener is out of scope, so a deployment with only those
        // would enable a key that silently does nothing — the shape the project refuses at
        // `check` rather than discovering at runtime.
        if self.server.proxy_protocol {
            let is_tcp_http = |listener: &Option<String>| {
                matches!(
                    listener.as_deref().map(crate::config::parse_listener),
                    Some(Ok(crate::config::Listener::Tcp(_)))
                )
            };
            if !is_tcp_http(&self.server.http) && !is_tcp_http(&self.server.https) {
                return Err(Error::Config(
                    "server.proxy_protocol requires a TCP `http` or `https` listener: the header \
                     replaces the connection's client peer, which a unix socket does not have and \
                     the FastCGI listener does not use"
                        .to_string(),
                ));
            }
        }
        // Checked through the same constructor the server uses, so a file the CLI accepts is a file
        // a listener can apply. The alternative is a validation that repeats the arithmetic and a
        // server that disagrees with it.
        if let Err(reason) = self.server.rate_limiter() {
            return Err(Error::Config(reason));
        }
        // `[server.sendfile]` is checked structurally here and **resolved** by the caller that knows
        // where the file is: a relative root means "beside this file", and only the loader has that
        // directory. A table stating no root is refused here because it is a statement that cannot
        // mean anything — see `resolve_sendfile` for the resolution.
        if let Some(sendfile) = &self.server.sendfile {
            if sendfile.roots.is_empty() {
                return Err(Error::Config(
                    "server.sendfile.roots is empty: list the directories a backend may serve files \
                     from, or remove the table to turn the feature off"
                        .to_string(),
                ));
            }
        }
        // A `[server.access]` table is validated through the same constructor a listener uses, for
        // the same reason the rate limit is: a file `check` accepts is a file a listener can apply.
        if let Err(reason) = self.server.access_policy() {
            return Err(Error::Config(reason));
        }
        // Every `basic_auth` table, as far as it can be judged without its `users_file`; the file is
        // read, and the whole checked, by `expand_basic_auth`.
        let tables = std::iter::once(("server".to_string(), self.server.basic_auth.as_ref()))
            .chain(
                self.sites
                    .iter()
                    .map(|(name, site)| (format!("sites.{name}"), site.basic_auth.as_ref())),
            );
        for (where_, setting) in tables {
            if let Some(BasicAuthSetting::Table(table)) = setting {
                table
                    .check(&format!("{where_}.basic_auth"))
                    .map_err(Error::Config)?;
            }
        }
        // Every `forward_auth` table. Its check is pure — no file is read — so validation is the
        // whole answer for it.
        let tables = std::iter::once(("server".to_string(), self.server.forward_auth.as_ref()))
            .chain(
                self.sites
                    .iter()
                    .map(|(name, site)| (format!("sites.{name}"), site.forward_auth.as_ref())),
            );
        for (where_, setting) in tables {
            if let Some(ForwardAuthSetting::Table(table)) = setting {
                table
                    .check(&format!("{where_}.forward_auth"))
                    .map_err(Error::Config)?;
            }
        }
        let tables = std::iter::once(("server".to_string(), self.server.path_access.as_ref()))
            .chain(
                self.sites
                    .iter()
                    .map(|(name, site)| (format!("sites.{name}"), site.path_access.as_ref())),
            );
        for (where_, setting) in tables {
            let Some(PathAccessSetting::Table(table)) = setting else {
                continue;
            };
            let where_ = format!("{where_}.path_access");
            table.policy(&where_).map_err(Error::Config)?;
            // Unlike `server.access`, either default is wrong here: with `"allow"` the deny rules
            // would never match, and the paths would be open. Behind `server.fastcgi` the proxy
            // supplies `REMOTE_ADDR`, so a socket there is fine.
            if let Some(listener) = self.server.http.as_deref() {
                if listener.trim_start().starts_with("unix:") {
                    return Err(Error::Config(format!(
                        "{where_} cannot judge the clients of server.http = {listener:?}: a unix \
                         socket has no client address. Filter in the proxy in front, or remove the \
                         table"
                    )));
                }
            }
        }
        // `satisfy = "any"` falls back to an authenticator when the address rules refuse a
        // client, so a resolved site with none would turn the rules into a plain refusal. Refuse
        // the key where it could never admit anybody: on `[server]`'s own default site, and on
        // every site whose resolved site has no authenticator (its own table or the server's).
        let server_basic = matches!(
            self.server.basic_auth.as_ref(),
            Some(BasicAuthSetting::Table(_))
        );
        let server_forward = matches!(
            self.server.forward_auth.as_ref(),
            Some(ForwardAuthSetting::Table(_))
        );
        if let Some(PathAccessSetting::Table(table)) = self.server.path_access.as_ref() {
            if table.satisfy == Satisfy::Any && !(server_basic || server_forward) {
                return Err(Error::Config(
                    "server.path_access: satisfy = \"any\" needs an authenticator on the \
                     resolved site (basic_auth or forward_auth) to admit a client the address \
                     rules refuse; add one, or leave satisfy at \"all\""
                        .to_string(),
                ));
            }
        }
        for (name, site) in &self.sites {
            let basic = match site.basic_auth.as_ref() {
                Some(BasicAuthSetting::Table(_)) => true,
                Some(BasicAuthSetting::Off) => false,
                None => server_basic,
            };
            let forward = match site.forward_auth.as_ref() {
                Some(ForwardAuthSetting::Table(_)) => true,
                Some(ForwardAuthSetting::Off) => false,
                None => server_forward,
            };
            if basic || forward {
                continue;
            }
            match site.path_access.as_ref() {
                Some(PathAccessSetting::Table(table)) => {
                    if table.satisfy == Satisfy::Any {
                        return Err(Error::Config(format!(
                            "sites.{name}.path_access: satisfy = \"any\" needs an authenticator \
                             on the resolved site (basic_auth or forward_auth) to admit a client \
                             the address rules refuse; add one, or leave satisfy at \"all\""
                        )));
                    }
                }
                Some(PathAccessSetting::Off) => {}
                None => {
                    if let Some(PathAccessSetting::Table(table)) = self.server.path_access.as_ref()
                    {
                        if table.satisfy == Satisfy::Any {
                            return Err(Error::Config(format!(
                                "sites.{name}: inherits server.path_access with satisfy = \"any\", \
                                 but the site has no basic_auth or forward_auth to admit a client \
                                 the address rules refuse; add one, or set path_access = false"
                            )));
                        }
                    }
                }
            }
        }
        let tables = std::iter::once(("server".to_string(), self.server.headers.as_ref())).chain(
            self.sites
                .iter()
                .map(|(name, site)| (format!("sites.{name}"), site.headers.as_ref())),
        );
        for (where_, table) in tables {
            if let Some(table) = table {
                table
                    .rules(&format!("{where_}.headers"))
                    .map_err(Error::Config)?;
            }
        }
        // **A closed default beside a listener with no peer address refuses every request it
        // receives.** A unix socket has no client address, so no rule can ever match one and
        // `default = "deny"` would decide every request. That is a deployment that believes it
        // closed a door and instead stopped serving, and the symptom reads as a broken rule rather
        // than as a listener that cannot be filtered — so it is refused by name.
        if let Some(access) = &self.server.access {
            if access.default == crate::access::Action::Deny {
                let socket_listeners = [
                    ("server.http", self.server.http.as_deref()),
                    ("server.fastcgi", self.server.fastcgi.as_deref()),
                ];
                for (key, listener) in socket_listeners {
                    let Some(listener) = listener else { continue };
                    if listener.trim_start().starts_with("unix:") {
                        return Err(Error::Config(format!(
                            "server.access.default is \"deny\" but {key} is {listener:?}, a unix \
                             socket: a socket has no client address, so no rule can match and every \
                             request would be refused. Filter the socket's users in the proxy in \
                             front, or set server.access.default = \"allow\""
                        )));
                    }
                }
            }
        }
        // `serve_only = "backend"` and an enabled static layer are contradictory:
        // one says the static layer never runs, the other says it must. Which wins
        // would otherwise depend on which check read the config, so it is refused.
        if self.server.serve_only == ServeOnly::Backend && self.server.statics().enabled {
            return Err(Error::Config(
                "server.serve_only is \"backend\", which skips the static layer, but \
                 server.static_files is enabled; write one of them"
                    .to_string(),
            ));
        }

        // The two keys that moved into `[server]` in 0.3.0. Refused by name and with the new
        // location, because `deny_unknown_fields` would otherwise report them as unknown — true,
        // and useless to an operator whose file says exactly what it used to.
        if self.legacy_default_backend.is_some() {
            return Err(Error::Config(
                "default_backend moved into the [server] table in 0.3.0; write it as \
                 `[server]` + `default_backend = \"...\"` (the top-level key is no longer read)"
                    .to_string(),
            ));
        }
        if self.legacy_routes.is_some() {
            return Err(Error::Config(
                "routes moved into the [server] table in 0.3.0; write `[[server.routes]]` instead \
                 of `[[routes]]` (the top-level key is no longer read)"
                    .to_string(),
            ));
        }

        if self.legacy_metrics.is_some() {
            return Err(Error::Config(
                "[metrics] moved into [status] in 0.4.0, because it is a set of paths on the same \
                 listener the readiness probe uses: write `[status]` + `listen = \"...\"` and \
                 `[status.metrics]` with `path`, `prefix` and `collect` (the top-level table is no \
                 longer read)"
                    .to_string(),
            ));
        }
        match &self.server.default_backend {
            None => {
                // Backends without a `default_backend` is a typo *when it is ambiguous*: with one
                // backend there is nothing to choose and the inference in
                // `Config::implied_backend` supplies it. With several, nothing could select them
                // and a guess would be the alphabetical order of a map the file does not show —
                // so the requirement stays, and the message says how to satisfy it.
                //
                // No backends at all is the static-only deployment, which `Dispatcher` accepts and
                // the CLI warns about.
                if self.backends.len() > 1 {
                    let mut names: Vec<&str> = self.backends.keys().map(String::as_str).collect();
                    names.sort_unstable();
                    return Err(Error::Config(format!(
                        "backends are defined but default_backend is not set, and there is more \
                         than one to choose from ({}); name one, e.g. \
                         `default_backend = \"{}\"` — a single backend needs no such key, several \
                         always do",
                        names.join(", "),
                        names[0]
                    )));
                }
            }
            Some(stated) => self.resolve_default_backend(stated, "default_backend")?,
        }

        for (index, route) in self.server.routes.iter().enumerate() {
            validate_route(route, "server.routes", index, &self.backends)?;
        }

        self.validate_sites()?;
        self.validate_websockets()?;
        self.validate_acme()?;

        // The cache, after the site table because it resolves each site's policy over the
        // deployment's, so a site naming a pool is reported against a pool list that is complete.
        self.validate_cache()?;

        // Last, because two of its rules read the answers above: a `[server.http3]` refused for
        // having no `[server.tls]` must not be reported before a TLS table that is itself broken.
        self.validate_http3()?;

        Ok(())
    }

    /// Named embedded modules and the one-engine-per-process rule.
    ///
    /// `[modules.<name>]` is one engine: several `embedded_language` backends may reference it and
    /// each keeps its own lane pool and mode. Distinct engines are still refused, because an
    /// interpreter owns process-global state (module/allocator registries, SAPI callbacks, signal
    /// handlers, extension lookup) and two engines in one process fail by resolving one's symbols
    /// against the other's. `embedded_prefork` may reference a named module too, but still runs a
    /// single prefork backend and combines with nothing.
    pub(super) fn validate_modules(&self) -> Result<()> {
        for (name, module) in &self.modules {
            module.validate(name).map_err(Error::Config)?;
        }

        let mut referenced: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut module_kind: std::collections::BTreeMap<&str, (&'static str, &str)> =
            std::collections::BTreeMap::new();
        let mut engines: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut prefork: Vec<&str> = Vec::new();
        for (name, backend) in &self.backends {
            let (module, kind) = match backend {
                BackendConfig::EmbeddedLanguage(e) => (&e.module, "embedded_language"),
                BackendConfig::EmbeddedPrefork(e) => (&e.module, "embedded_prefork"),
                _ => continue,
            };
            if kind == "embedded_prefork" {
                prefork.push(name);
            }
            if self.modules.contains_key(module.as_str()) {
                referenced.insert(module.as_str());
                if let Some((previous_kind, previous_backend)) = module_kind.get(module.as_str()) {
                    if *previous_kind != kind {
                        return Err(Error::Config(format!(
                            "modules.{module} is referenced by backends.{previous_backend} \
                             ({previous_kind}) and backends.{name} ({kind}); one module is one build \
                             (ZTS for embedded_language, NTS for embedded_prefork) and cannot load as \
                             both — declare a module per build and keep the backends apart"
                        )));
                    }
                } else {
                    module_kind.insert(module.as_str(), (kind, name));
                }
                engines.insert(format!("modules.{module}"), format!("modules.{module}"));
            } else {
                engines.insert(format!("backends.{name}"), format!("backends.{name}"));
            }
        }

        for module in self.modules.keys() {
            if !referenced.contains(module.as_str()) {
                return Err(Error::Config(format!(
                    "modules.{module} is declared but no backend references it; write \
                     `module = \"{module}\"` on an embedded backend, or remove the table"
                )));
            }
        }

        if prefork.len() > 1 {
            return Err(Error::Config(format!(
                "{} are all embedded_prefork backends; one prefork deployment forks one worker \
                 group, so keep one embedded_prefork backend or run a second volucer instance",
                prefork
                    .iter()
                    .map(|name| format!("backends.{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        if let Some(name) = prefork.first() {
            if let Some(other) = self.backends.keys().find(|other| other.as_str() != *name) {
                return Err(Error::Config(format!(
                    "backends.{name} is an embedded_prefork backend and cannot combine with \
                     backends.{other} in the same configuration yet"
                )));
            }
        }

        if engines.len() > 1 {
            return Err(Error::Config(format!(
                "{} use more than one embedded interpreter engine, and one process can load only \
                 one interpreter: an embedded runtime owns process-global state, so a second engine would have \
                 to share it. Declare the module once in [modules.<name>] and write \
                 `module = \"<name>\"` on each backend to share it — each backend keeps its own \
                 lanes/processes, mode and entrypoint — or move a backend that needs a different \
                 module or version to `worker`, `attach` or `external`, or to a second volucer \
                 instance",
                engines.values().cloned().collect::<Vec<_>>().join(", ")
            )));
        }

        Ok(())
    }

    /// Refuse a `default_backend` that names no configured backend.
    ///
    /// One helper rather than a rule per table, because `[server]` and every `[sites.<name>]` ask the
    /// same question — and one answer, so the two cannot drift into reporting the same mistake
    /// differently. `key` is the configuration path that was written, so the message points at the
    /// line the operator has to edit rather than at a key they have to go and find.
    ///
    /// A value that happens to look like a backend kind is *not* special-cased: a kind is only
    /// accepted where a kind means something, and in `default_backend` it means a backend by that
    /// name. `default_backend = "worker"` with no backend called `worker` is a name that matches
    /// nothing, which is what the message says.
    pub(super) fn resolve_default_backend(&self, stated: &str, key: &str) -> Result<()> {
        if self.backends.contains_key(stated) {
            return Ok(());
        }
        Err(Error::Config(format!(
            "{key} {stated:?} does not match any configured backend"
        )))
    }
}
