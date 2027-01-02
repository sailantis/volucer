//! The runtime around `serve`: observability, the status listener, and the controls.
//
//! `serve` binds listeners; this module is everything that decides whether the process
//! keeps running and what it says while it does — the tracing pipeline and the metrics
//! registry, the status listener and its worker grant, the shutdown flag, and the
//! controls that `SIGHUP` and `SIGUSR2` dispatch into.
//
//! `Reloader`, `Roller`, `Controls` and `Verb` stay in `main.rs` for now: they borrow the
//! live `Dispatcher` and are driven from `signals`, so they move last.

use crate::*;

/// Build the process's observability handle **and** its trace exporter.
///
/// One function rather than two, because the two halves have to agree on one thing: the exporter's
/// recorder must be installed in the same `Observability` the front-ends are handed. Building them
/// separately would make "spans are configured but nothing records them" a state that compiles.
pub(crate) fn build_observability_with_exporter(
    config: &Config,
    config_dir: &Path,
    refresh: Box<dyn Fn() + Send + Sync>,
) -> std::result::Result<(volucer_observe::Observability, Telemetry), String> {
    let (default_log, id_header) = match &config.server.access_log {
        Some(log) => open_access_log(log, config_dir, "server.access_log")?,
        None => (volucer_observe::access_log::AccessLog::disabled(), None),
    };
    // A site's table replaces the server log as a whole; `false` is a disabled log in the map so
    // `access_log_for` tells "turned off here" apart from "inherits the server log".
    let mut site_logs = std::collections::BTreeMap::new();
    let mut site_id_headers = std::collections::BTreeMap::new();
    for (name, site) in &config.sites {
        match &site.access_log {
            Some(volucer_core::config::TableOrOff::Off) => {
                site_logs.insert(
                    name.clone(),
                    std::sync::Arc::new(volucer_observe::access_log::AccessLog::disabled()),
                );
            }
            Some(volucer_core::config::TableOrOff::Table(log)) => {
                let where_ = format!("sites.{name}.access_log");
                let (log, header) = open_access_log(log, config_dir, &where_)?;
                site_logs.insert(name.clone(), std::sync::Arc::new(log));
                site_id_headers.insert(name.clone(), header);
            }
            None => {}
        }
    }
    // Sites that excluded themselves from `[telemetry.logs]` with `otlp_logs = false`. Collected
    // whether or not the export is configured: the key stays valid while the table is removed, so
    // temporarily disabling the export does not break the configuration.
    let log_opt_outs: std::collections::BTreeSet<String> = config
        .sites
        .iter()
        .filter(|(_, site)| site.otlp_logs == Some(false))
        .map(|(name, _)| name.clone())
        .collect();
    let mut observe = volucer_observe::Observability::new(default_log, id_header)
        .with_site_logs(site_logs, site_id_headers)
        .with_log_opt_outs(log_opt_outs);
    // Set before the exporter is attached, because they are independent and the *earlier* one is
    // the one a deployment without `[telemetry]` still needs: `propagate` writes the header a
    // backend's spans hang from, and that is a request-path fact whether or not this process
    // exports anything.
    observe = observe.with_propagation(propagation_of(config.server.trace_context));
    // And the sampler, for the same reason and with the same "earlier one matters" argument: under
    // `propagate` the `sampled` flag on the header a backend receives *is* this decision, so a
    // deployment that exports nothing here but asks for `always` still has to write `-01`.
    observe = observe.with_sampling(
        config
            .telemetry
            .as_ref()
            .map_or_else(volucer_observe::Sampler::default, sampler_of),
    );

    let Some(telemetry) = &config.telemetry else {
        return Ok((
            observe,
            Telemetry {
                exporter: None,
                metrics: None,
                logs: None,
            },
        ));
    };

    let exporter = match volucer_otlp::Exporter::start(telemetry) {
        Ok(exporter) => {
            let exporter = std::sync::Arc::new(exporter);
            // Attached *before* the exporter so the sampler is in place even if the exporter
            // fails, which is the same argument as above: the flag on the outbound header is a
            // request-path fact and does not depend on whether an export can be delivered.
            tracing::info!(
                endpoint = exporter.endpoint(),
                service = %telemetry.service_name,
                batch_size = telemetry.batch_size,
                interval = telemetry.interval.as_millis(),
                sample = telemetry.sample.as_str(),
                "trace export enabled"
            );
            observe = observe.with_spans(exporter.recorder());
            Some(exporter)
        }
        // **A bad endpoint is reported, not fatal.** The alternative is a server that refuses to
        // start because its telemetry collector is misconfigured — which inverts the priority the
        // access log already states: a deployment whose log directory is missing logs that fact and
        // serves anyway. Traces are the least important thing this process does.
        Err(err) => {
            tracing::error!(
                endpoint = %telemetry.endpoint,
                %err,
                "trace export could not start, so no spans will be exported; the server is \
                 unaffected"
            );
            None
        }
    };

    let metrics = match &telemetry.metrics {
        Some(metrics_config) => {
            let source = metrics_source(refresh);
            match volucer_otlp::MetricsExporter::start(telemetry, source) {
                Ok(metrics) => {
                    tracing::info!(
                        endpoint = metrics.endpoint(),
                        service = %telemetry.service_name,
                        interval = metrics_config.interval.as_millis(),
                        "metrics export enabled"
                    );
                    Some(std::sync::Arc::new(metrics))
                }
                Err(err) => {
                    tracing::error!(
                        endpoint = %telemetry.endpoint,
                        %err,
                        "metrics export could not start, so no metrics will be exported; the \
                         server is unaffected"
                    );
                    None
                }
            }
        }
        None => None,
    };

    let logs = match &telemetry.logs {
        Some(logs_config) => match volucer_otlp::LogsExporter::start(telemetry) {
            Ok(logs) => {
                let logs = std::sync::Arc::new(logs);
                tracing::info!(
                    endpoint = logs.endpoint(),
                    service = %telemetry.service_name,
                    sample_ratio = ?logs_config.sample_ratio,
                    status_min = ?logs_config.status_min,
                    "log export enabled"
                );
                observe = observe.with_logs(logs.recorder());
                Some(logs)
            }
            Err(err) => {
                tracing::error!(
                    endpoint = %telemetry.endpoint,
                    %err,
                    "log export could not start, so no request records will be exported; the \
                     server is unaffected"
                );
                None
            }
        },
        None => None,
    };

    Ok((
        observe,
        Telemetry {
            // Kept as an `Arc` rather than unwrapped: the recorder the front-ends hold is a
            // second reference to this same allocation, so `try_unwrap` would always fail.
            // The `Arc` is also what lets `Telemetry::stop(&self)` reach the thread.
            exporter,
            metrics,
            logs,
        },
    ))
}

/// The source a periodic OTLP metric push reads: take a fresh reading first, then snapshot the
/// process registry.
///
/// Without the reading the push would repeat whatever a previous scrape left behind — or nothing
/// at all in a process nothing scrapes, which is every prefork worker and the sidecar. The push
/// and the `/metrics` scrape therefore report the same numbers.
pub(crate) fn metrics_source(
    refresh: Box<dyn Fn() + Send + Sync>,
) -> Box<dyn Fn() -> Vec<volucer_metrics::MetricFamily> + Send + Sync> {
    Box::new(move || {
        refresh();
        crate::METRICS.snapshot()
    })
}

/// Open one access log from its configuration: path, format/template and adoption header.
fn open_access_log(
    log: &volucer_core::config::AccessLogConfig,
    config_dir: &Path,
    where_: &str,
) -> std::result::Result<(volucer_observe::access_log::AccessLog, Option<String>), String> {
    let path = resolve_access_log_path(&log.path, config_dir);
    let name = match log.format {
        AccessLogFormat::Combined => "combined",
        AccessLogFormat::Json => "json",
        AccessLogFormat::Custom => "custom",
    };
    let format =
        volucer_observe::access_log::Format::parse_with_template(name, log.template.as_deref())
            .map_err(|reason| format!("{where_}.template {reason}"))?;
    // An empty header means "never adopt", which is nginx's `$request_id` behaviour and is
    // reachable by emptying one string rather than by a second boolean that could disagree with
    // this one.
    // Lowercased once here: HTTP header lookup and the echoed response header are both
    // case-insensitive in the end, and FastCGI's param name is built from this spelling.
    let header = match log.request_id_header.trim() {
        "" => None,
        name => Some(name.to_ascii_lowercase()),
    };
    // **`-` is the process's stdout**, which is what a container expects and what nginx spells the
    // same way. The decision is made here rather than in `AccessLog::open` because opening a file
    // named `-` would succeed on every platform and produce a log nobody reads — a failure that
    // looks like logging being off.
    let logging = if volucer_core::config::is_stdout_log(&path) {
        tracing::info!(
            where_,
            format = ?log.format,
            adopt = header.as_deref().unwrap_or("(never)"),
            queue_capacity = ?log.queue_capacity,
            "access logging enabled to stdout"
        );
        volucer_observe::access_log::AccessLog::to_stdout(format)
    } else {
        tracing::info!(
            where_,
            path = %path.display(),
            format = ?log.format,
            adopt = header.as_deref().unwrap_or("(never)"),
            queue_capacity = ?log.queue_capacity,
            "access logging enabled"
        );
        volucer_observe::access_log::AccessLog::open(&path, format)
    };
    let logging = match log.queue_capacity {
        Some(capacity) => logging.with_queue(capacity),
        None => logging,
    };
    Ok((logging, header))
}

/// The configuration enum as the behaviour enum.
///
/// **The one conversion**, called from the one place the process builds its `Observability`. A
/// second conversion would be a second answer to "what does `propagate` mean", which is exactly the
/// drift the mirror type exists to make impossible: `volucer-core` is a leaf and cannot depend on
/// `volucer-observe`, so the two enums are separate and this is the seam between them.
pub(crate) fn propagation_of(
    mode: volucer_core::config::PropagationMode,
) -> volucer_observe::TracePropagation {
    use volucer_core::config::PropagationMode as From;
    use volucer_observe::TracePropagation as To;
    match mode {
        From::Ignore => To::Ignore,
        From::Extract => To::Extract,
        From::Inject => To::Inject,
        From::Propagate => To::Propagate,
    }
}

/// The configuration's sampling policy as the behaviour type.
///
/// The second seam between `volucer-core` and `volucer-observe`, and the second reason the config
/// model carries a mirror enum. The ratio is taken from the table rather than the enum because it
/// is a value the configuration validates on its own — `sample_ratio` beside `sample = "ratio"` — so
/// the conversion can never see a `Ratio` without one. The `unwrap_or_default` is therefore not a
/// fallback for a missing key: validation has already refused that shape, and a reload cannot reach
/// here with one. It is `parent_based` if it ever did, which is the safe direction — exporting less
/// rather than more.
pub(crate) fn sampler_of(
    telemetry: &volucer_core::config::TelemetryConfig,
) -> volucer_observe::Sampler {
    use volucer_core::config::SampleMode;
    match telemetry.sample {
        SampleMode::ParentBased => volucer_observe::Sampler::ParentBased,
        SampleMode::Always => volucer_observe::Sampler::Always,
        SampleMode::Ratio => telemetry
            .sample_ratio
            .and_then(volucer_observe::Sampler::ratio)
            .unwrap_or_default(),
    }
}

pub(crate) fn init_tracing(verbosity: u8) {
    use tracing_subscriber::EnvFilter;

    let fallback = match verbosity {
        0 => "volucer=info",
        1 => "volucer=debug",
        _ => "volucer=trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(fallback));
    // **Diagnostics go to STDERR, and that split is deliberate.** `fmt`'s default writer is
    // `io::stdout` (verified in `tracing-subscriber-0.3.23/src/fmt/fmt_layer.rs:749`), which would
    // put log lines on the same stream as the banner and `check`'s report — so an operator
    // grepping stdout would be reading logs, and a machine parsing `check` output would be reading
    // both at once. `stderr` is the stream for diagnostics; stdout stays the program's own output.
    //
    // It also makes the three sinks this server will have *separately* silenceable: stdout for
    // program output, stderr for diagnostics, and the access log's own file — which is why a
    // single `RUST_LOG` filter must not be able to quiet the access log as well.
    //
    // Colour follows whether stderr is a terminal. `fmt`'s default is to emit ANSI escapes
    // unconditionally, and every line ends up somewhere that keeps them: a container's log, a
    // `docker inspect` health entry, a systemd journal, a file. `\u{1b}[31mERROR\u{1b}[0m` is the
    // same information as `ERROR` with seven bytes of noise in front of it, and a health check that
    // fails on a misconfiguration writes the operator's only explanation there.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .try_init();
}

/// Declare a deployment's `[status.metrics.collect]` names in the process registry.
///
/// A one-line forwarder, and the commentary lives on [`volucer_server::describe_collected`] — which
/// is where the function can be tested rather than copied. What this adds is the process's own
/// registry, which a test cannot reach.
pub(crate) fn describe_collected(metrics: &volucer_core::config::StatusMetrics) {
    volucer_server::describe_collected(&METRICS, metrics);
}

/// Build the metrics and status listener, when the configuration asks for one.
///
/// **One listener for one table**, because a deployment that wants a scraper and an orchestrator
/// wants two paths on one port, and two ports would be two things to firewall. Which endpoints exist
/// is decided by which sub-tables are present: `[status.metrics]` absent serves no exposition,
/// `[status] allow` absent serves no worker-control route, and the probes are always there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_status(
    config: &Config,
    dispatcher: &Arc<Dispatcher>,
    reset_gate: &Arc<volucer_http::WorkerResetGate>,
    cache_gate: &Arc<volucer_http::CacheControlGate>,
    pair_gates: &PairGates,
    pools: &Arc<volucer_cache::Pools>,
    process: &Arc<crate::ProcessMetrics>,
    config_dir: &Path,
) -> Result<Option<RunningStatus>, ServerError> {
    build_status_with_cache(
        config,
        dispatcher,
        reset_gate,
        cache_gate,
        pair_gates,
        pools,
        cache_control(pools),
        process,
        None,
        config_dir,
    )
}

/// [`build_status`] with the cache-control surface supplied by the caller.
///
/// The prefork sidecar's control is a fan-out over the workers (plus any shared pools), not the
/// sidecar's own `Pools` — so the listener is built with the control the caller assembled, while
/// `pools` still feeds the metric scrape. `workers` is the exposition fan-out for the same
/// reason; a single-process deployment passes `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_status_with_cache(
    config: &Config,
    dispatcher: &Arc<Dispatcher>,
    reset_gate: &Arc<volucer_http::WorkerResetGate>,
    cache_gate: &Arc<volucer_http::CacheControlGate>,
    pair_gates: &PairGates,
    pools: &Arc<volucer_cache::Pools>,
    control: Option<Arc<dyn volucer_http::CacheControl>>,
    process: &Arc<crate::ProcessMetrics>,
    workers: Option<Arc<dyn RemoteMetrics>>,
    config_dir: &Path,
) -> Result<Option<RunningStatus>, ServerError> {
    let Some(status) = &config.status else {
        return Ok(None);
    };

    // The status listener's own password table. `expand_basic_auth` has already read any
    // `users_file`, so `policy` is the whole check; a table validation accepted must build.
    let auth = match &status.basic_auth {
        Some(table) => Some(Arc::new(
            table
                .policy("status.basic_auth")
                .map_err(|reason| ServerError::Listener { reason })?,
        )),
        None => None,
    };
    // Certificate and key resolve against the configuration file's directory, as `[server.tls]`
    // does, so a certificate beside `volucer.toml` is found wherever the process started.
    let tls = status
        .tls
        .as_ref()
        .map(|tls| volucer_core::config::StatusTls {
            certificate: crate::resolution::resolve_tls_path(&tls.certificate, config_dir),
            key: crate::resolution::resolve_tls_path(&tls.key, config_dir),
        });

    let readiness = || -> Arc<dyn volucer_http::Readiness> {
        Arc::new(DispatcherReadiness {
            dispatcher: Arc::clone(dispatcher),
        })
    };

    let metrics = status.metrics.as_ref().map(|metrics| {
        // Registered before the listener exists, so the first scrape already knows the application's
        // names. Doing it on scrape would mean the first few scrapes of a fresh process answered
        // "undeclared" for a name the deployment had declared — a race whose symptom is an empty
        // graph that fills in by itself.
        describe_collected(metrics);

        let source: Arc<dyn volucer_http::MetricsSource> = Arc::new(DispatcherMetrics {
            dispatcher: Arc::clone(dispatcher),
            // The caches ride with the dispatcher because both are live process state a scrape reads.
            // A cache that is not in the scrape is a cache an operator cannot see: the meters are
            // described, the family renders with no series, and the page looks like a deployment with
            // caching off.
            pools: Arc::clone(pools),
            process: Arc::clone(process),
            workers: workers.map(RemoteExposition::new),
            registry: &METRICS,
            path: metrics.path.clone(),
            prefix: metrics.prefix.clone(),
        });
        source
    });

    let services = volucer_http::StatusServices {
        metrics,
        dashboard: status.dashboard.clone(),
        // Always present: `[status]` without probes would be an address that answers nothing, and
        // the operator who wrote one is configuring a probe rather than an empty socket.
        readiness: Some(readiness()),
        unavailable_status: status.health.unavailable_status,
        // The worker routes exist only when the deployment asked, and the implementation is the
        // dispatcher's own pool directory — the same one `workers.list` reads, so a `GET /workers`
        // and a worker's own `workers.list` cannot disagree about what a worker is.
        //
        // The gate is a second question and deliberately separate: `workers` says whether there is a
        // pool to control, the gate says whether a caller may reach it *now*. Splitting them is what
        // lets `[status] allow` be changed by a reload without dropping the pool handle — and
        // an ungranted route is a 404 rather than a 403, which is the property that stops an attacker
        // enumerating them.
        workers: workers_control(dispatcher),
        reset_gate: Some(Arc::clone(reset_gate)),
        // **The cache routes exist only when a cache does.** `pools` is empty for a deployment that configured none,
        // so `CacheControl::for_pools` returns `None` and the surface does not exist — the same answer `/workers`
        // gives a deployment with no pool, and a different answer from "not granted".
        //
        // The gate is the second question, as it is for the workers: the handler says whether there is a cache to
        // reach, the gate says whether a caller may reach it now.
        cache_control: control,
        cache_gate: Some(Arc::clone(cache_gate)),
        // **A pair route exists only when a backend of that kind does**, for the reason the cache ones
        // do: a deployment with no `upstream` backend has no side to report and none to switch, which
        // is a different answer from "not granted".
        pairs: pair_routes(dispatcher, pair_gates),
        auth,
        tls,
    };

    RunningStatus::start(&status.listen, services)
        .map(Some)
        .map_err(|err| ServerError::Listener {
            reason: err.to_string(),
        })
}

/// The methods a deployment's `[status] allow` grants, as the listener's own type.
///
/// The third seam between `volucer-core` and `volucer-http`, after the sampling policy and the
/// readiness trait, and for the same reason as those: the configuration model stays free of the
/// crate that serves, so `volucer-core` remains the leaf every other crate depends on.
///
/// **A name outside this namespace is skipped silently**, because one `allow` list names the methods
/// of three routes and each reader is given the whole list. Logging every foreign name as an error
/// made `allow = ["workers.list", "cache.read", "upstream.switch"]` produce three spurious errors at
/// startup — one per reader — while the routes worked perfectly. Within the namespace an unknown
/// name *is* an error, because `Config::validate` refuses it before a server exists; the arm is only
/// reachable from a `Config` built in a test and never validated, and the route simply not existing is
/// a better answer there than a panic in a startup path.
pub(crate) fn worker_grant(
    status: &volucer_core::config::StatusConfig,
) -> volucer_http::WorkerGrant {
    let mut grant = volucer_http::WorkerGrant::NONE;
    let Some(allow) = &status.allow else {
        return grant;
    };
    for method in allow {
        match method.as_str() {
            "workers.list" => grant.list = true,
            "workers.reset" => grant.reset = true,
            "workers.restart" => grant.restart = true,
            // Another namespace's method, which its own reader handles.
            other if !other.starts_with("workers.") => {}
            other => tracing::error!(
                method = other,
                "[status] allow names a worker method this listener does not serve; validation \
                 refuses one, so this configuration was never checked. The route is not granted"
            ),
        }
    }
    grant
}

/// The pair-control methods a deployment's `[status] allow` grants, for one backend kind.
///
/// The same seam as [`worker_grant`], and the same reason: `volucer-core` cannot know about the
/// listener's grant type. A name outside this namespace is skipped silently, and one inside it that is
/// unknown is an error, for the reasons given there — one `allow` list serves one reader per route
/// family, and validation refuses a genuinely wrong name before a running server exists.
///
/// **Both switches in one function**, because the names differ only in their prefix: a second copy of
/// this loop would be a second place to forget the namespace skip, which is the bug that made
/// `allow = ["workers.list", "cache.read", "upstream.switch"]` log three spurious errors at startup.
pub(crate) fn pair_grant(
    kind: volucer_core::config::PairKind,
    status: &volucer_core::config::StatusConfig,
) -> volucer_http::PairGrant {
    let mut grant = volucer_http::PairGrant::NONE;
    let Some(allow) = &status.allow else {
        return grant;
    };
    // Built rather than written out, so the two names cannot disagree with the namespace the routes
    // actually answer under.
    let read = format!("{}.read", kind.namespace());
    let switch = format!("{}.switch", kind.namespace());
    let prefix = format!("{}.", kind.namespace());
    for method in allow {
        if method == &read {
            grant.read = true;
        } else if method == &switch {
            grant.switch = true;
        } else if !method.starts_with(&prefix) {
            // Another namespace's method, which its own reader handles.
        } else {
            tracing::error!(
                method = %method,
                %kind,
                "[status] allow names a pair method this listener does not serve; validation \
                 refuses one, so this configuration was never checked. The route is not granted"
            );
        }
    }
    // Named so a doc link and a future kind both have something to refer to.
    grant
}

/// The cache-control methods a deployment's `[status] allow` grants, and its default purge mode.
///
/// The same seam as [`worker_grant`], and the same reason: `volucer-core` cannot know about the listener's settings
/// type. An unknown name is ignored rather than panicking, for the reason given there — validation refuses one before
/// a running server exists, but a hand-built `Config` in a test can still reach this.
///
/// **One value rather than two functions**, because the grant and the mode are what a reload moves together: see
/// [`volucer_http::CacheSettings`] for why a reload that moved one and not the other would be a route answering in a
/// mode the file no longer asks for.
pub(crate) fn cache_settings(config: &Config) -> volucer_http::CacheSettings {
    let mut settings = volucer_http::CacheSettings {
        grant: volucer_http::CacheGrant::NONE,
        soft_purge: config.server.cache.purge.soft_purge,
        on_roll: config.server.cache.purge.on_roll,
    };
    let Some(allow) = config
        .status
        .as_ref()
        .and_then(|status| status.allow.as_ref())
    else {
        return settings;
    };
    for method in allow {
        match method.as_str() {
            "cache.read" => settings.grant.read = true,
            "cache.purge" => settings.grant.purge = true,
            "cache.ban" => settings.grant.ban = true,
            _ => {}
        }
    }
    settings
}

/// The cache-control routes' implementation, when this deployment has a cache to invalidate.
///
/// **Not gated on the grant**, for the reason `workers_control` is not: the handle has to exist before a method can be
/// granted, because a reload must not have to rebuild a listener. Whether a caller may reach a route is
/// [`CacheControlGate`](volucer_http::CacheControlGate)'s answer, asked per request.
///
/// **Nothing per-site is needed**, because the store compares a selector against the URL components every key
/// already carries — see `volucer_cache::UrlSelector`. A purge therefore does not have to guess which site or rule a
/// URL was stored under, which is the whole difficulty a key-reconstruction approach had.
pub(crate) fn cache_control(
    pools: &Arc<volucer_cache::Pools>,
) -> Option<Arc<dyn volucer_http::CacheControl>> {
    volucer_http::PoolCacheControl::new(pools)
        .map(|control| Arc::new(control) as Arc<dyn volucer_http::CacheControl>)
}

/// The worker-control routes' implementation, when this deployment has a backend a sweep could roll.
///
/// **Not gated on the grant**, and that is what a reloadable gate forces: the handle has to be there
/// *before* a method can be granted, because a reload must not have to rebuild a listener to start
/// answering `/workers`. Whether a caller may reach a route is
/// [`WorkerResetGate`](volucer_http::WorkerResetGate)'s answer, asked per request.
///
/// `None` for a deployment with no backends at all: there is nothing to list and nothing to sweep, and
/// `/workers` would be an empty array that looks like a pool with no workers. A deployment with a
/// `spawn_cgi` pool or a supervised `upstream` origin gets a handle even though neither holds a
/// [`WorkerPool`](volucer_server::WorkerPool) — a sweep is defined for both, and gating on the pool
/// handle answered `405` to the sweep on exactly the deployments whose code it can roll.
pub(crate) fn workers_control(
    dispatcher: &Arc<Dispatcher>,
) -> Option<Arc<dyn volucer_http::WorkerControl>> {
    if !dispatcher.has_backends() {
        return None;
    }
    Some(Arc::new(PoolControl {
        dispatcher: Arc::clone(dispatcher),
    }))
}

/// The [`PairControl`](volucer_http::PairControl) handle, or `None` when this deployment has no backend
/// that can be a pair.
///
/// The same shape as [`workers_control`], and the same asymmetry documented there: the *handle* exists
/// whenever there is something to report, and the *gate* separately decides whether a caller may reach
/// it. A deployment with an upstream and no `[status] allow` entry gets a listener that answers 404.
pub(crate) fn pair_control(
    dispatcher: &Arc<Dispatcher>,
) -> Option<Arc<dyn volucer_http::PairControl>> {
    if !volucer_core::config::PairKind::ALL
        .iter()
        .any(|kind| dispatcher.has_kind(*kind))
    {
        return None;
    }
    Some(Arc::new(PoolControl {
        dispatcher: Arc::clone(dispatcher),
    }))
}

/// One reloadable [`PairSwitchGate`](volucer_http::PairSwitchGate) per backend kind.
///
/// A struct rather than a `BTreeMap<PairKind, Arc<…>>`, because the two are built once in `serve` and
/// read on every request: a map lookup per request for a set of two would be a hash for a value the
/// compiler could have put in a field. The fields are named by kind so `serve` and a reload name the
/// same one, and [`Self::get`] is what the router uses.
pub(crate) struct PairGates {
    upstream: Arc<volucer_http::PairSwitchGate>,
    external: Arc<volucer_http::PairSwitchGate>,
}

impl PairGates {
    /// Build both, from one `[status] allow` list.
    ///
    /// Both are always built, even for a deployment with neither backend: a gate exists before a
    /// method can be granted, because a reload must not have to rebuild a listener — the rule
    /// `workers_control` and `cache_control` already follow.
    pub(crate) fn new(status: Option<&volucer_core::config::StatusConfig>) -> Self {
        use volucer_core::config::PairKind;

        let gate = |kind: PairKind| {
            let routes = status.map_or(volucer_http::PairGrant::NONE, |status| {
                pair_grant(kind, status)
            });
            Arc::new(volucer_http::PairSwitchGate::open(kind, routes))
        };
        PairGates {
            upstream: gate(PairKind::Upstream),
            external: gate(PairKind::External),
        }
    }

    /// The gate for one kind.
    pub(crate) fn get(
        &self,
        kind: volucer_core::config::PairKind,
    ) -> Arc<volucer_http::PairSwitchGate> {
        match kind {
            volucer_core::config::PairKind::Upstream => Arc::clone(&self.upstream),
            volucer_core::config::PairKind::External => Arc::clone(&self.external),
        }
    }

    /// Re-read `[status] allow` after a reload, returning the kinds that changed.
    ///
    /// The same whole-or-nothing rule a configuration reload follows: both gates are replaced from one
    /// list, so a reload cannot move one kind's routes and leave the other's behind.
    pub(crate) fn set(
        &self,
        status: Option<&volucer_core::config::StatusConfig>,
    ) -> Vec<(volucer_core::config::PairKind, bool)> {
        use volucer_core::config::PairKind;

        let mut changed = Vec::new();
        for kind in PairKind::ALL {
            let routes = status.map_or(volucer_http::PairGrant::NONE, |status| {
                pair_grant(kind, status)
            });
            let previous = self.get(kind).set(routes);
            if previous != routes {
                changed.push((kind, true));
            }
        }
        changed
    }
}

/// The pair entries for the status listener, one per kind this deployment could answer for.
///
/// **A kind is listed when there is a backend of it or its routes were granted.** Listing only the
/// kinds with a *pair* would make a single-origin upstream's `GET /upstream` a 404, contradicting the
/// route's own promise that a single-address backend reports one side; listing every kind always would
/// make `/external` exist on a deployment that never mentioned it, which is the surface this listener
/// deliberately keeps small.
pub(crate) fn pair_routes(
    dispatcher: &Arc<Dispatcher>,
    gates: &PairGates,
) -> Vec<volucer_http::PairRoutes> {
    use volucer_core::config::PairKind;

    let control = pair_control(dispatcher);
    let mut routes = Vec::new();
    for kind in PairKind::ALL {
        let gate = gates.get(kind);
        if dispatcher.has_kind(kind) || gate.routes().any() {
            routes.push(volucer_http::PairRoutes {
                kind,
                control: control.as_ref().map(Arc::clone),
                gate: Some(gate),
            });
        }
    }
    routes
}

/// Start the metrics and status listener, when the configuration asks for one, and say where it
/// came up.
///
/// The address is printed rather than traced for the same reason the other listeners' are: an
/// operator looking for the port a scraper should poll wants it in the same block as `http` and
/// `fastcgi`, not behind a log filter.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_status(
    config: &Config,
    dispatcher: &Arc<Dispatcher>,
    reset_gate: &Arc<volucer_http::WorkerResetGate>,
    cache_gate: &Arc<volucer_http::CacheControlGate>,
    pair_gates: &PairGates,
    pools: &Arc<volucer_cache::Pools>,
    process: &Arc<crate::ProcessMetrics>,
    config_dir: &Path,
) -> Result<Option<RunningStatus>, ServerError> {
    let running = build_status(
        config, dispatcher, reset_gate, cache_gate, pair_gates, pools, process, config_dir,
    )?;
    if let Some(listener) = &running {
        println!("  status:           {}", listener.local_addr());
    }
    Ok(running)
}

/// Start the consumer side of the queues, when the configuration has any.
///
/// Three cases answer `None`, and they are three different things: no `[jobs]` table, a table with nothing
/// in `consume` (a producer-only node — a documented deployment, not a mistake), and a table whose `pool`
/// is absent. The last is refused by `Config::validate` whenever `consume` is non-empty, so it cannot
/// become a server that silently consumes nothing.
///
/// The pool is booted here, which is the point of doing this at startup: a consumer command that does not
/// exist, or that cannot complete its handshake, is reported before a port is bound rather than as a queue
/// that fills up while every request is answered 200.
pub(crate) fn start_consumers(
    config: &Config,
    dispatcher: &Arc<Dispatcher>,
) -> Result<Option<Arc<Consumers>>, ServerError> {
    let (Some(jobs), Some(plane)) = (&config.jobs, dispatcher.queues()) else {
        return Ok(None);
    };
    let Some(pool_config) = &jobs.pool else {
        return Ok(None);
    };
    // `consume` is checked against `pipelines` by `Config::validate`, and `pool` is required whenever
    // `consume` is non-empty — so by here a pool config means there is something to consume. The empty
    // check is what turns that into a statement rather than an assumption: without it, a configuration
    // that named a pool and consumed nothing would boot a set of consumer processes that poll nothing.
    //
    // The consumer's `env` is merged over `[server.env]` here, for the same reason the dispatcher
    // merges a backend's: `[jobs.pool]` is not a backend, so it does not pass through
    // `BackendConfig::with_server_env`, and a baseline that reached a web worker but not a consumer
    // would be a deployment whose queue talked to the wrong database.
    let mut pool_config = pool_config.clone();
    pool_config.env = config.server.env_for(&pool_config.env);
    let consumers = Consumers::new(
        &plane,
        WorkerPool::start_consumers("jobs", &pool_config)?,
        pool_config.job_lease.as_duration(),
        pool_config.prefetch,
    );
    if consumers.is_empty() {
        tracing::info!(
            workers = consumers.len(),
            "a jobs pool is configured but no pipeline is consumed, so it will not poll"
        );
    }
    Ok(Some(Arc::new(consumers)))
}

/// Start one watcher thread per resolved `[reload]` plan.
///
/// Returns the join handles so `serve` can wait for them: a detached thread holding a `Controls`
/// clone would outlive the teardown it is meant to observe, which is the same rule the ACME and
/// jobs threads follow.
///
/// Each thread gets its **own** plan, interval and selector, so one site's watcher cannot roll
/// another's pool. There is one thread per site that configured a table rather than one shared
/// poller, because a shared one would need a minimum interval and a per-site filter step, and the
/// common single-site deployment gets exactly one thread either way.
///
/// The action is a [`Verb`], which is what makes this add no new mechanism: `"roll"` is the same
/// `Roller` that `SIGUSR2` and `workers.restart` reach, and `"reload"` is the same `Reloader` that
/// `SIGHUP` reaches.
pub(crate) fn start_reloaders(
    controls: Controls,
    plans: Vec<crate::resolution::ReloadPlan>,
) -> std::io::Result<Vec<std::thread::JoinHandle<()>>> {
    let mut handles = Vec::with_capacity(plans.len());
    for resolved in plans {
        let site = resolved.site.clone();
        let interval = resolved.interval;
        let on_change = resolved.on_change;
        let selector = resolved.selector.clone();
        let backends = resolved.backends.clone();
        let watching = resolved.plan.dirs.len();
        let controls = controls.clone();

        // The selector is resolved once, here, rather than per change: it is a startup decision,
        // and re-parsing it on every tick would be string work on a path that must stay cheap.
        let roll: Roller = Roller {
            dispatcher: Arc::clone(&controls.roll.dispatcher),
            // The same handle the signal handler holds, so a `[reload]` watcher that rolls invalidates the cache
            // exactly as a `SIGUSR2` would — one policy, one implementation.
            cache: controls.roll.cache.as_ref().map(Arc::clone),
        };

        let handle = std::thread::Builder::new()
            .name(format!("reload.{site}"))
            .spawn(move || {
                // A clone for the banner, because the closure below takes ownership of `site` and a
                // capture cannot be borrowed twice.
                let banner_site = site.clone();
                let poller = volucer_reload::Poller::new(
                    resolved.plan,
                    interval,
                    shutdown_requested,
                    move |changes| {
                        let Some(summary) = changes.describe() else {
                            return;
                        };
                        tracing::info!(
                            site = %site,
                            on_change = on_change.as_str(),
                            "{}",
                            summary
                        );
                        // `"log"` is the whole action: it exists so a developer can see whether the
                        // patterns and directories actually fire, which is the first thing to
                        // debug and the one thing RoadRunner gives no way to ask.
                        if on_change.reloads() {
                            controls.reload.reload();
                        }
                        if on_change.rolls() {
                            match &selector {
                                Some(selector) => roll.roll_selected(selector),
                                // No backend this site can name: fall back to everything, which is
                                // exactly what `SIGUSR2` does. Reachable for a files-only site or
                                // one whose routes all redirect, where there is nothing narrower to
                                // mean.
                                None => roll.roll(),
                            }
                        }
                    },
                );
                tracing::info!(
                    site = %banner_site,
                    dirs = watching,
                    backends = %backends.join(", "),
                    interval_ms = interval.as_millis() as u64,
                    "watching for changes"
                );
                poller.run();
            })?;
        handles.push(handle);
    }
    Ok(handles)
}

/// Wait until the shutdown flag is set.///
/// Used when only the HTTP listener is configured: its thread owns the listener,
/// so this thread has nothing to drive and blocks on the same flag the Ctrl-C
/// handler sets.
pub(crate) fn wait_for_shutdown() {
    while !SHUTDOWN.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn install_service_ready(hook: impl FnOnce() + Send + 'static) {
    *SERVICE_READY_HOOK.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(hook));
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

#[cfg_attr(not(all(windows, test)), allow(dead_code))]
pub(crate) fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn serve_from_service_start(config: Option<&Path>) -> Result<(), ServerError> {
    let Some(config) = config else {
        return Err(ServerError::Listener {
            reason: "the service was installed with no configuration file; reinstall it with \
                     `volucer service install -c <file>` so it knows what to serve"
                .to_string(),
        });
    };
    commands::serve::serve(
        &Source::resolve_with_backends(
            Some(config.to_path_buf()),
            None,
            None,
            Vec::new(),
            Backends::None,
            Sizing::default(),
        ),
        None,
        None,
        None,
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn try_verb(verb: Verb) -> bool {
    let Ok(guard) = CONTROLS.try_lock() else {
        return false;
    };
    match guard.as_ref() {
        Some(controls) => {
            controls.run(verb);
            true
        }
        None => false,
    }
}

/// Stop the listeners on the first Ctrl-C or SIGTERM, and **reload** on SIGHUP.
///
/// A second signal forces an exit, so a stuck shutdown cannot trap the operator.
///
/// **SIGTERM is what a supervisor actually sends**, and until this handled it the
/// process died on the spot with no chance to run a destructor — so `systemctl stop`,
/// `docker stop` and a plain `kill` all left the php-cgi children of a `spawn_cgi`
/// pool running. They accumulated: a benchmark host reached 68 orphans, and each one
/// held its port, its PHP state and its share of the CPU.
///
/// **SIGHUP reloads**, which is the conventional meaning on a Unix server and the reason the
/// handler has to distinguish the signals at all. That is what the platform split below is about,
/// and it is not merely a `#[cfg]` for tidiness: `ctrlc` registers `SIGHUP` under its `termination`
/// feature and runs the *shutdown* callback for it, so before this change `kill -HUP volucer`
/// stopped the server. Reproduced against the previous binary, not inferred: the process was gone
/// and the log read "shutting down".
///
/// Forcing is safe now, and was not before: the lifecycle guard reaps the PHP
/// processes when the process dies, *provided* the death is one it can observe.
///
/// The FastCGI listener takes a [`ShutdownHandle`], which is a shared flag. The
/// HTTP listener runs on another thread and is stopped by *dropping* its handle,
/// which is what `serve` does after this — so the only thing this handler has to
/// do for it is set the static flag that `wait_for_shutdown` polls.
/// The stop closure plus the verbs, installed once for whichever mechanism this platform has.
///
/// `reloader` and `roll` are built by `serve`; `stop` is built here because it owns the FastCGI
/// handle, the forced-exit rule and the `SHUTDOWN` flag. The result is published to [`CONTROLS`] so
/// a mechanism that cannot hold a value — the SCM's C callback — can still reach it, and passed to
/// [`signals::install`] because the Unix/console path can hold it directly.
/// One of the `volucer service` verbs, mapped onto this platform's implementation.
///
/// **Every verb goes through here even on a platform with no SCM**, so the refusal comes from
/// [`service`] rather than from `clap` reporting an unknown subcommand — and the refusal can name
/// what to use instead, which is the only thing a person typing `volucer service control … reload`
/// on Linux needs.
pub(crate) fn service_command(action: ServiceAction) -> Result<(), ServerError> {
    let outcome = match action {
        ServiceAction::Run { name, config } => service::run(&name, config.as_deref()),
        ServiceAction::Install {
            name,
            config,
            auto_start,
            user,
        } => service::install(&name, config.as_deref(), auto_start, user),
        ServiceAction::Uninstall { name } => service::uninstall(&name),
        ServiceAction::Control { name, verb } => service::control(&name, Verb::from(verb)),
    };

    outcome.map_err(|reason| ServerError::Service { reason })
}

/// The stop closure plus the verbs, installed once for whichever mechanism this platform has.
///
/// `reloader` and `roll` are built by `serve`; `stop` is built here because it owns the FastCGI
/// handle, the forced-exit rule and the `SHUTDOWN` flag. The result is published to [`CONTROLS`] so
/// a mechanism that cannot hold a value — the SCM's C callback — can still reach it, and passed to
/// [`signals::install`] because the Unix/console path can hold it directly.
///
/// # `SIGUSR2`, and why a console deployment has no equivalent
///
/// The roll is triggered by `SIGUSR2` on Unix and by a **custom SCM control code** in a Windows
/// service. A Windows *console* deployment has neither — there is no console control event that
/// means "replace your code" — so it rolls with `volucer workers restart`. That asymmetry is the
/// platform's, and [`crate::service`] documents the mapping.
pub(crate) fn install_shutdown_handler(
    shutdown: Option<volucer_server::ShutdownHandle>,
    reloader: Reloader,
    roll: Roller,
) -> Controls {
    let forced = Arc::new(AtomicBool::new(false));
    let stop = {
        let forced = Arc::clone(&forced);
        move || {
            if forced.swap(true, Ordering::SeqCst) {
                // `error!`, not `warn!`: a second signal is the operator telling the process it has
                // run out of chances, and the exit code says the shutdown did not complete.
                tracing::error!("forced exit");
                std::process::exit(130);
            }
            // Through `tracing` rather than `eprintln!`, and this is not tidiness. These lines
            // used to bypass the subscriber entirely, so they could not be filtered, redirected,
            // captured or shipped — the one pair of messages an operator reads *while something is
            // wrong* was the one pair no log pipeline could see. The exit-on-second-signal and the
            // flag are unchanged.
            tracing::warn!("shutting down; signal again to force");
            SHUTDOWN.store(true, Ordering::Relaxed);
            if let Some(shutdown) = &shutdown {
                shutdown.shutdown();
            }
        }
    };

    let controls = Controls {
        stop: Arc::new(stop),
        reload: Arc::new(reloader),
        roll: Arc::new(roll),
    };
    *CONTROLS.lock().unwrap_or_else(|p| p.into_inner()) = Some(controls.clone());
    controls
}

/// Stop the listeners on the first Ctrl-C or SIGTERM, and **reload** on SIGHUP.
///
/// A second signal forces an exit, so a stuck shutdown cannot trap the operator.
///
/// **SIGTERM is what a supervisor actually sends**, and until this handled it the
/// process died on the spot with no chance to run a destructor — so `systemctl stop`,
/// `docker stop` and a plain `kill` all left the php-cgi children of a `spawn_cgi`
/// pool running. They accumulated: a benchmark host reached 68 orphans, and each one
/// held its port, its PHP state and its share of the CPU.
///
/// **SIGHUP reloads**, which is the conventional meaning on a Unix server and the reason the
/// handler has to distinguish the signals at all. That is what the platform split below is about,
/// and it is not merely a `#[cfg]` for tidiness: `ctrlc` registers `SIGHUP` under its `termination`
/// feature and runs the *shutdown* callback for it, so before this change `kill -HUP volucer`
/// stopped the server. Reproduced against the previous binary, not inferred: the process was gone
/// and the log read "shutting down".
///
/// Forcing is safe now, and was not before: the lifecycle guard reaps the PHP
/// processes when the process dies, *provided* the death is one it can observe.
///
/// The FastCGI listener takes a [`ShutdownHandle`], which is a shared flag. The
/// HTTP listener runs on another thread and is stopped by *dropping* its handle,
/// which is what `serve` does after this — so the only thing this handler has to
/// do for it is set the static flag that `wait_for_shutdown` polls.
pub(crate) fn dispatch_controls(controls: Controls) {
    if let Err(err) = signals::install(controls) {
        // Not fatal, but it means a SIGTERM will leak the pools: say so at a level
        // an operator sees, because the symptom (surviving PHP processes) appears
        // long after the cause.
        tracing::warn!(%err, "no signal handler installed; stopping this process may leave its PHP children running, and SIGHUP cannot reload it");
    }
}
