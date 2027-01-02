//! `volucer serve`: load the configuration, bind, and run until a signal.
//
//! This is the only path that owns live state — listeners, pools, the reload and roll
//! controls — so it is the one module here that is mostly orchestration rather than
//! output. Everything it prints at startup is a resolved value (`serve` is what `check`
//! would have said, acted on), which is why the two share `resolve_document_root`,
//! `resolved_server_tls` and `resolve_error_pages`.

use crate::runtime::{
    build_observability_with_exporter, cache_settings, dispatch_controls, install_shutdown_handler,
    start_consumers, start_reloaders, start_status, wait_for_shutdown, worker_grant,
};

use crate::resolution::{
    absolute_document_root, acme_scopes, build_acme_engine, contention_line, endpoint, report_tls,
    report_websockets, resolve_document_root, resolve_error_pages, resolve_reloads,
    resolve_sendfile, AcmeEngine, AcmeScope,
};
use crate::*;

pub(crate) fn serve(
    source: &Source,
    document_root_flag: Option<&Path>,
    front_controller_flag: Option<&str>,
    max_connections: Option<usize>,
) -> Result<(), ServerError> {
    let config = source.load()?;
    // A prefork deployment has its own process layout — PHP-free supervisor, warm NTS manager,
    // forked workers — so it is dispatched before any of the single-process wiring below creates
    // threads or starts an interpreter.
    #[cfg(unix)]
    if commands::prefork::is_prefork(&config) {
        return commands::prefork::serve(
            source,
            config,
            document_root_flag,
            front_controller_flag,
            max_connections,
        );
    }
    // **The flag wins, then the file, then the default.** The flag used to carry the default itself,
    // which made `[server] max_connections` unreachable — a flag with a `default_value` is
    // indistinguishable from one the operator typed, so the config could never win.
    let max_connections = max_connections.unwrap_or_else(|| config.server.max_connections());
    // **Before the first thread exists.** Linux grows a multi-threaded process's descriptor table
    // with `synchronize_rcu()`, so an `accept4` that crosses the 64-descriptor boundary waits out a
    // full grace period — measured as a 100–300 ms p99 stall on a freshly started server at high
    // concurrency. Growing the table now, while this process is still single-threaded, costs
    // microseconds. See `volucer_server::fdtable`.
    volucer_server::fdtable::widen(max_connections);
    let document_root = absolute_document_root(&resolve_document_root(document_root_flag, &config));
    let front_controller = config
        .server
        .resolve_front_controller(front_controller_flag);

    // The command line describes the *default* site. A site states its own root, so a
    // flag that named one would silently mean "the default site only" — the kind of
    // setting this file already refuses to give two meanings (see the empty-string rule
    // on `front_controller`).
    if !config.sites.is_empty() {
        if document_root_flag.is_some() {
            return Err(ServerError::Misconfigured {
                backend: "<cli>".to_string(),
                reason: "--document-root cannot be combined with [sites]: each site states its \
                         own document_root"
                    .to_string(),
            });
        }
        if front_controller_flag.is_some() {
            return Err(ServerError::Misconfigured {
                backend: "<cli>".to_string(),
                reason: "--front-controller cannot be combined with [sites]: each site states its \
                         own front_controller"
                    .to_string(),
            });
        }
    }

    // One routing, derived once, from the same table the sites are. The command line's
    // controller is folded in here rather than afterwards so the default site is
    // described in one place.
    let sites = Arc::new(Sites::from_config_with(
        &config,
        &document_root,
        front_controller_flag,
    ));
    let http_address = config.server.http.clone();
    let fastcgi_address = config.server.fastcgi.clone();
    // `https` counts: it is an independently bound TLS listener, so a configuration that
    // states only `https` has a listener. Checking `http` and `fastcgi` alone refused a
    // deployment whose whole point was to answer on :443 only — and `validate` accepts it,
    // so the refusal arrived here, after `check` had already said OK.
    if http_address.is_none() && fastcgi_address.is_none() && config.server.https.is_none() {
        return Err(ServerError::NoListener);
    }

    // Backends start before a listener binds: a misconfigured backend should be
    // reported before a port is occupied. One dispatcher serves both front-ends,
    // shared without a lock because each backend slot synchronises internally —
    // so two requests to two workers run at the same time.
    // **The connection registry is created here, before the dispatcher, because both need it.**
    // The front-end accepts the sockets and fills it; the `websocket` call namespace publishes into it.
    // `None` when no site configured an endpoint, which is what keeps the feature free for a
    // deployment that does not use it ? no registry, no namespace, no branch taken.
    //
    // The bounds are taken from the **first** endpoint that configured one. A deployment with several
    // endpoints on several sites gets one registry, so one set of bounds: the registry's cap is a
    // process-wide socket budget rather than a per-endpoint one, which is the honest shape for the
    // thing being bounded. Per-endpoint caps are enforced at the handshake, against each site's own
    // `max_connections`, which is where they belong.
    let connections = config
        .sites
        .values()
        .find_map(|site| site.websockets.as_ref())
        .map(|websocket| {
            Arc::new(volucer_websocket::ConnectionRegistry::new(
                websocket.registry_limits(),
            ))
        });
    let websocket_configured = connections.is_some();

    let dispatcher = Dispatcher::from_config_with_connections(
        &config,
        // The default site's routing, taken from the table rather than rebuilt: a widened
        // `[server]` list has to reach the dispatch path, and rebuilding the value here is how
        // one of the two would quietly get the default list instead.
        routing_of(sites.default_site()),
        &source.dir(),
        connections.clone(),
    )?;
    for name in dispatcher.backend_names() {
        tracing::info!(backend = %name, "backend ready");
    }
    // Request statistics are only allocated when something consumes metrics: a scrape on the status
    // listener or the periodic OTLP push. Every other deployment pays one relaxed flag check.
    if config
        .status
        .as_ref()
        .is_some_and(|status| status.metrics.is_some())
        || config
            .telemetry
            .as_ref()
            .is_some_and(|telemetry| telemetry.metrics.is_some())
    {
        dispatcher.enable_request_metrics();
    }

    // **The cache, resolved and allocated once — before any listener binds.**
    //
    // `Pools::from_config` compiles every rule of every site, so a bad selector is a startup failure naming the line
    // rather than a request that silently caches under a rule nobody could read. It is the same call `volucer check`
    // makes and the same one a test harness makes, so what a report said and what this process does cannot disagree.
    //
    // The stores are allocated here and **never replaced by a reload**: they own bytes, and an emptied cache after
    // every `SIGHUP` would be a stampede nobody asked for. The *policy* travels with each generation through
    // `Reloaded::with_cache`, which is why `[server.cache.pools]` is restart-only and `check` says so.
    let config_dir_early = source.dir();
    let (site_cache, cache_pools) =
        volucer_cache::Pools::from_config_in(&config, &config_dir_early).map_err(|reason| {
            ServerError::Misconfigured {
                backend: "<server.cache>".to_string(),
                reason,
            }
        })?;
    // **A shared epoch is dialled before any listener binds**, for the same reason the stores are: a deployment
    // that asked for a fleet-wide epoch and cannot reach its server must learn that at startup rather than from a
    // purge that only reached one instance. `check` deliberately does not do this — it must not require a
    // reachable server — so this is the one place the two answer differently, and it is the place that serves.
    //
    // **A runtime of its own, and not `futures::executor::block_on`.** An `EpochReader` owns a
    // `redis::aio::ConnectionManager`, which maintains its socket with `tokio::spawn` — and that panics with
    // *"there is no reactor running"* under a bare `block_on`, taking the process down before the first listener
    // binds. `dial_epochs` owns that runtime, and the thread it runs on, for the life of the process.
    #[cfg(feature = "redis")]
    let cache_pools = match dial_epochs(cache_pools, site_cache.pools()) {
        Ok(pools) => pools,
        Err(reason) => {
            return Err(ServerError::Misconfigured {
                backend: "<server.cache.purge.epoch>".to_string(),
                reason,
            })
        }
    };
    if !cache_pools.is_empty() {
        volucer_cache::metrics::describe(crate::metrics_registry());
        println!(
            "  cache:            {} pool(s), {} shard(s), {} bytes bound",
            site_cache.pools().len(),
            site_cache.pools().total_shards(),
            site_cache
                .pools()
                .iter()
                .map(|pool| pool.max_bytes.as_u64())
                .sum::<u64>(),
        );
    }
    let site_cache = Arc::new(site_cache);
    // The same rule `check` prints, enforced where it matters. `serve` builds the backend — so a
    // bad origin or an unreadable CA is already a startup failure — but until the HTTP front-end
    // gains its branch for an upstream there is no request path for one, and a server that started
    // and then 500'd every request for that backend would be a configuration error wearing an
    // application bug's clothes.
    // A static-only deployment answers a path that names no file with a 500 and
    // nothing else in the log, so the reason is stated once here rather than left
    // to be inferred from a request that failed for no visible cause.
    if !dispatcher.has_backends() {
        tracing::warn!(
            "no backends are configured: only paths naming a real file will be answered, and \
             every other path will be a 500"
        );
    }
    let dispatcher = Arc::new(dispatcher);

    // **A backend that serves any gRPC service says so at warning level.** The default grants
    // nothing, so this can only be a decision somebody wrote down — but it is a decision that gives
    // up the pre-body refusal, and a worker facing the public that opted out should be visible in
    // the log rather than only in the file. Reported here, once, rather than per reload: the flag
    // itself is restart-only, and a warning repeated on every `SIGHUP` is a warning people filter.
    for (name, grants) in config.grpc_grants_all() {
        if grants.is_any() {
            tracing::warn!(
                backend = %name,
                "grpc_serve_any is set, so every well-formed gRPC method path is delivered to this \
                 backend's workers; the application answers UNIMPLEMENTED for services it does not \
                 implement, and an unknown service therefore costs a worker slot"
            );
        }
    }

    println!("volucer");
    println!("  document root:    {}", document_root.display());
    println!(
        "  front controller: {}",
        front_controller
            .as_deref()
            .unwrap_or("(none: only real .php files are served)")
    );
    println!("  backends:         {}", config.backends.len());
    if !config.server.routes.is_empty() {
        println!("  routes:           {}", config.server.routes.len());
    }
    if !config.sites.is_empty() {
        println!("  sites:            {}", config.sites.len());
        for (name, site) in &config.sites {
            println!("    {name}: {}", site.hosts.join(", "));
        }
    }
    // The table is built just above, so this reports what will actually serve rather than what
    // the file says. That matters for exactly one setting: a static layer turned off because the
    // document root has no asset to serve. Printing "serving from the document root" there would
    // be the silent version of the change.
    let suppressed = sites.suppressed_static_layer();
    let suppressed_default = suppressed.iter().any(|site| site.name == "<default>");
    if suppressed_default {
        println!(
            "  static files:     off (the document root holds no asset a file could be served \
             from)"
        );
    } else if config.server.statics().enabled {
        println!("  static files:     serving from the document root");
    }
    for site in suppressed.iter().filter(|site| site.name != "<default>") {
        println!(
            "    {}: off (no asset in {} a file could be served from)",
            site.name,
            site.document_root.display()
        );
    }

    // Reported before the listeners start, not after: a document root that is
    // not there is the mistake that produces a 404 for every static file and a
    // front controller PHP will not run, and noticing it in the log is worth
    // more than the process refusing to start. Only in the log, so a deployment
    // that creates the root during startup still works.
    for warning in volucer_core::preflight::inspect_with_front_controller(
        &config,
        &document_root,
        source.path.as_deref(),
        front_controller_flag,
    ) {
        tracing::warn!("{}", warning.message);
        if let Some(hint) = &warning.hint {
            tracing::warn!("  {hint}");
        }
    }

    // A report on shutdown needs numbers that only exist at shutdown, so the
    // dispatcher stays reachable instead of being dropped with `Arc`'s last
    // strong count below.
    let reporting = Arc::clone(&dispatcher);

    // One handle, cloned into every listener, so a reload moves all of them or none. It must be
    // built here rather than per listener: a listener that built its own would keep serving the
    // old configuration after a reload, which takes effect on one protocol and reads as the
    // other front-end being right.
    //
    // The registry is what a *trigger* holds: it knows the one shared site table and every
    // front-end's snapshot-holder, so `apply` cannot half-succeed. Building it here rather than
    // inside a listener is what makes the process's own `SIGHUP` path able to reach a FastCGI
    // listener at all.
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        (*sites).clone(),
    )));

    // **One observability handle for the whole process**, built before any listener binds.
    //
    // One, not one per listener, and for the reason the site table is one: a deployment behind nginx
    // runs both front-ends, so two access logs would put one application's requests in two files
    // depending on which protocol received them, and two id sources would make the same request
    // carry different ids on the two hops. Building it here is also what makes "off by default"
    // true — `Observability::disabled` is what a config with neither table produces, and every path
    // below then costs one `is_active` check per request.
    //
    // The exporter comes back with it and is held for the rest of the run: dropping it stops the
    // thread, and its last flush is what puts the final seconds of a deployment's traffic into its
    // traces. `telemetry` is therefore deliberately *not* a local of a helper.
    // The listeners register their counters here as they start: the status listener is up before
    // them so readiness answers during boot, and a scrape reads whatever has registered so far.
    // Built before the observability handle so the periodic OTLP metric push can publish the same
    // live readings a scrape does.
    let process = Arc::new(crate::ProcessMetrics::default());
    let refresh_dispatcher = Arc::clone(&dispatcher);
    let refresh_pools = Arc::clone(&cache_pools);
    let refresh_process = Arc::clone(&process);
    let (observe, telemetry) = build_observability_with_exporter(
        &config,
        &source.dir(),
        Box::new(move || {
            crate::publish_process_metrics(&refresh_dispatcher, &refresh_pools, &refresh_process);
        }),
    )
    .map_err(|reason| ServerError::Listener { reason })?;
    let observe = Arc::new(observe);
    if let Some(endpoint) = telemetry.endpoint() {
        println!("  telemetry:        {endpoint}");
    }
    if telemetry.metrics_enabled() {
        println!("  telemetry:        metrics pushed to the same collector");
    }
    if telemetry.logs_enabled() {
        println!("  telemetry:        logs pushed to the same collector");
    }

    // The rate limit, when the deployment asked for one. Built here — before either front-end —
    // because one instance has to reach **both**. Two would give a client twice the configured
    // allowance depending on which protocol received its request, which no single-front-end test can
    // see.
    //
    // **Reloadable**, as of the `RateLimitCell` work: the cell is built once and cloned into both
    // front-ends and into the reloader, so a `SIGHUP` replaces the policy both of them consult. The
    // buckets survive a change of rate (`RateLimitPolicy::adopt_buckets`) and are replaced only when
    // the *identity* changes — which is the honest answer, because there is no way to map one
    // caller's bucket onto another's.
    let rate_limit = Arc::new(volucer_http::RateLimitCell::new(
        config
            .server
            .rate_limiter()
            .map_err(|reason| ServerError::Listener { reason })?,
    ));

    // Which addresses may reach this server at all. Built beside the rate limit and for the same
    // reason — one cell, cloned into both front-ends and into the reloader, so a `SIGHUP` moves the
    // list both of them consult. Two cells would be two lists, and a client refused over HTTP would
    // be served over FastCGI.
    //
    // `None` for an unconfigured deployment, which is what keeps its request path free: the load is
    // one pointer read that answers `None`, and no range is ever scanned.
    let access = Arc::new(volucer_http::AccessCell::new(
        config
            .server
            .access_policy()
            .map_err(|reason| ServerError::Listener { reason })?,
    ));

    // The directories a backend may serve a file from, resolved against the configuration file's
    // own directory. Built here so a root that does not resolve is a startup failure with the name
    // in it, rather than a feature that silently never works and a 403 that blames the application.
    let sendfile = Arc::new(volucer_http::Swappable::new(
        resolve_sendfile(&config, &source.dir())
            .map_err(|reason| ServerError::Listener { reason })?,
    ));

    let client_ip = Arc::new(
        config
            .server
            .client_ip()
            .map_err(|reason| ServerError::Listener { reason })?,
    );
    // The per-backend removal lists, resolved **once** and shared by both front-ends. Building them
    // per listener would be two answers to one question, and the request path must not have to
    // combine `forwarded_for` with a backend's own list on every request.
    let stripped_headers = Arc::new(
        config
            .backends
            .iter()
            .map(|(name, backend)| (name.clone(), config.server.stripped_headers(backend)))
            .collect::<std::collections::BTreeMap<_, _>>(),
    );

    // The FastCGI listener binds first, because binding is synchronous here while
    // the HTTP listener needs a runtime — and an occupied port should be reported
    // before the runtime is built.
    let fastcgi = match &fastcgi_address {
        Some(address) => {
            let listener = FastCgiListener::bind_registered(
                address,
                Arc::clone(&dispatcher),
                Arc::clone(&registry),
                Limits {
                    max_connections,
                    max_body_bytes: config.server.max_body_bytes(),
                    max_stream_bytes: config.server.stream_threshold_bytes(),
                },
            )?
            .with_observability(Arc::clone(&observe))
            .with_rate_limit(Arc::clone(&rate_limit))
            .with_access(Arc::clone(&access))
            // The client-address policy, the **same** `Arc` the HTTP listeners get: one
            // `[server.proxy]` table then covers both front-ends, so a `worker` behind nginx and an
            // `upstream` behind the same nginx cannot disagree about who the client was.
            .with_client_ip(Arc::clone(&client_ip))
            .with_stripped_headers(Arc::clone(&stripped_headers))
            // The same tables the HTTP listeners get, from the same resolution — a deployment that
            // runs both front-ends must not answer one protocol with a page and the other with the
            // plain-text line, and a `404` behind nginx was exactly that before this.
            .with_error_pages(resolve_error_pages(&sites, &source.dir()));
            // The bound address when there is one, and the configured path for a unix socket — which
            // has no address to report and whose path is what an operator matches against their file.
            match listener.local_addr() {
                Some(bound) => println!("  fastcgi:          {bound}"),
                None => println!("  fastcgi:          {}", listener.configured_address()),
            }
            Some(listener)
        }
        None => {
            println!("  fastcgi:          (disabled)");
            None
        }
    };

    // TLS applies to `http` unless a dedicated `https` listener was configured, in which case
    // `http` stays plaintext and `https` carries it. Validation has already refused every
    // combination outside that matrix, so this only picks between the two shapes.
    let config_dir = &source.dir();
    let tls_active = config.server.tls.is_some();
    let https_address = config.server.https.clone();
    let tls_on_http = tls_active && https_address.is_none();

    // Which sites redirect is the site table's answer — a site's own key, or `[server]`'s for the
    // sites that inherit. What this function supplies is only the *target*: the port that actually
    // speaks TLS, which no site can know.
    //
    // Only a TCP listener has a port. A unix socket cannot be reached over a redirect at all,
    // so it yields `None` and the redirect falls back to the listener's own port.
    let https_port = match &https_address {
        Some(address) => match volucer_core::config::parse_listener(address) {
            Ok(volucer_core::config::Listener::Tcp(addr)) => Some(addr.port()),
            _ => None,
        },
        None => None,
    };

    // `tls` and the redirect are separate settings on purpose: the plaintext listener in a
    // split deployment names the `https` port with *no* acceptor, and giving it one would turn it
    // into a TLS port that no cleartext client could reach. Which sites actually redirect comes
    // from the site table, so this key is only the target's port.
    //
    // Built **after** the HTTP/3 listener binds, because `alt_svc_port` names the UDP socket's own
    // port and only a bound socket knows it. See the `http3` block below.

    // The certificate table is built **once for the process**, before any port is bound, and
    // handed to every TLS-speaking listener.
    //
    // One resolver rather than one per listener, because a renewal has to reach all of them: an
    // `:80`/`:443` deployment has two TLS-speaking listeners, so two resolvers would mean a
    // renewed certificate appeared on one port and not the other — the same one-protocol-only
    // failure the shared site table exists to prevent, one layer down. A plaintext deployment
    // builds none at all, which is the whole of "TLS costs nothing when it is off".
    //
    // Loading it here rather than inside the listener is also the ordering that matters:
    // a certificate that cannot be read must fail *before* a port is taken, not after `serve` has
    // printed that the port came up.
    let tls_state = match tls_active {
        true => Some(Arc::new(
            volucer_http::SniResolver::from_config(&config, config_dir).map_err(|err| {
                ServerError::Listener {
                    reason: err.to_string(),
                }
            })?,
        )),
        false => None,
    };

    // The ACME engines, when configured: one for the deployment's table and one per site that has
    // its own. All built *before* the listeners bind, because a challenge handshake can arrive as
    // soon as a port is open, so every challenge source has to be composed into the resolver already.
    //
    // One engine per table rather than one with several domain sets, because each has its **own
    // order and its own account** — and because `rustls-acme` keeps one challenge at a time per
    // state, so one state for two orders would have the second challenge overwrite the first.
    //
    // Each engine needs somewhere to install what it issues, and every one of those places has to be
    // the **one** table the listeners serve from — otherwise a certificate reaches one port and not
    // another. So all the cells are collected first and filled once the composed resolver exists;
    // and the composition happens once, at the end, because building it per site would drop the
    // earlier sites' challenge sources.
    let scopes: Vec<AcmeScope> = acme_scopes(&config, config_dir);

    let mut cells: Vec<Arc<std::sync::OnceLock<Arc<volucer_http::SniResolver>>>> = Vec::new();
    let mut acme: Vec<AcmeEngine> = Vec::new();
    for scope in &scopes {
        let cell = Arc::new(std::sync::OnceLock::new());
        let engine = build_acme_engine(
            scope,
            config_dir,
            Arc::new(ResolverSink {
                resolver: Arc::clone(&cell),
                takes_default: scope.site.is_none(),
            }),
        )
        .map_err(|reason| ServerError::Listener { reason })?;
        cells.push(cell);
        acme.push(engine);
    }

    // The challenge sources are composed in **before** any port is bound, and each only answers a
    // challenge handshake — `SniResolver::resolve` consults them behind an exact `acme-tls/1` ALPN
    // match, so a normal handshake is answered by the site table exactly as it was.
    //
    // The resolver object is rebuilt rather than mutated, because the ACME field is set at
    // construction. The *table* is shared into the new resolver, so an installation through a cell
    // and a reload through the old handle both reach the same place — which is why one cell per
    // engine still means one table.
    let tls_state = match tls_state {
        Some(resolver) if !acme.is_empty() => {
            let mut composed =
                volucer_http::SniResolver::from_shared(resolver.table(), resolver.config_dir());
            for (scope, engine) in scopes.iter().zip(&acme) {
                // Only TLS-ALPN-01 is answered on the TLS port; a DNS-01 order is validated
                // through the operator's hook and has no challenge source to compose.
                if let AcmeEngine::Tls(engine) = engine {
                    composed = match &scope.site {
                        None => composed.with_acme(Arc::new(engine.challenge_source())),
                        Some(site) => composed.with_site_acme(
                            site.clone(),
                            Arc::new(engine.site_challenge_source(site)),
                        ),
                    };
                }
                println!(
                    "  acme:             ({}) {}",
                    scope.label,
                    scope.domains.join(", ")
                );
                println!("    authority:      {}", scope.authority.as_str());
                println!("    challenge:      {}", scope.challenge.as_str());
            }
            let composed = Arc::new(composed);
            for cell in &cells {
                if cell.set(Arc::clone(&composed)).is_err() {
                    return Err(ServerError::Listener {
                        reason: "the ACME sink could not be wired to the serving resolver"
                            .to_string(),
                    });
                }
            }
            for scope in &scopes {
                if scope.site.is_none() && scope.contact_missing {
                    tracing::warn!(
                        "no server.acme.contact is set, so the CA has no way to warn this \
                         deployment that renewals are failing; `volucer check` reports the days \
                         left instead"
                    );
                }
            }
            Some(composed)
        }
        // ACME configured and no TLS: validation refuses this, so reaching it means the two rules
        // have come apart.
        other if !acme.is_empty() => {
            let _ = other;
            return Err(ServerError::Listener {
                reason: "[server.acme] needs [server.tls]: the issued certificate is served by \
                         the TLS listener"
                    .to_string(),
            });
        }
        other => other,
    };

    // The cached certificate is installed before anything is bound, so a restart serves it from the
    // first handshake rather than from whenever the state's own first poll completes. Blocking here
    // is deliberate: it is one file read, and a listener that accepted a handshake before it
    // finished would be presenting the placeholder to a client that should have had the issued one.
    //
    // `run` installs it too, and the two are not redundant: a renewal has to reach the table months
    // after startup, and that is the event path. This one is what makes the *window before the first
    // poll* serve the issued certificate — the engine's own `load_cert` step is asynchronous, and
    // `serve` does not wait for it.
    //
    // Every engine is drained in turn, and the order does not matter: each installs for **its own**
    // names, and `install_issued` is a partial update that leaves every other entry alone. So a
    // deployment with a table per site ends up serving all of them, whatever the order.
    for engine in &acme {
        if futures::executor::block_on(engine.install_cached()) {
            tracing::info!(
                domains = ?engine.domains(),
                "the cached certificate is serving before any port was bound"
            );
        }
    }

    // The handles one listener needs: the shared table, the one registry, and TLS when it speaks
    // it. Built per listener because the resolver is `Some` for a TLS listener and `None` for a
    // plaintext one, which is what keeps a plaintext listener from carrying TLS state at all.
    //
    // The client-address policy rides here rather than being a second argument to each binder, so a
    // deployment behind nginx and one that is not differ in the configuration alone. It is built
    // once, before the closure, because `[server.proxy]` is restart-only and so cannot move on a
    // reload — `restart_only` is the list an operator is shown, and it names this table.
    let handles_for = |speaks_tls: bool| {
        let handles = volucer_http::ReloadHandles::new(Arc::clone(&registry))
            .with_observability(Arc::clone(&observe))
            .with_client_ip(Arc::clone(&client_ip))
            .with_error_pages(resolve_error_pages(&sites, &source.dir()))
            .with_rate_limit(Arc::clone(&rate_limit))
            .with_access(Arc::clone(&access))
            // The cache's policy and its stores. Both are the *process's* one instance: the stores are allocated once
            // above and never replaced, and the policy is what a reload moves through the registry.
            .with_cache((*Arc::clone(&site_cache)).clone(), Arc::clone(&cache_pools))
            // The policy resolved above, not a second resolution: a relative root must mean the same
            // directory for every front-end, and resolving per closure call would be two answers to
            // one question.
            .with_resolved_sendfile(sendfile.load().as_ref().clone());
        match (speaks_tls, &tls_state) {
            (true, Some(resolver)) => handles.with_tls(Arc::clone(resolver)),
            _ => handles,
        }
    };

    // The metrics and status listener, when the configuration asks for one. Built here — after the
    // dispatcher exists, because readiness reads it, and **before** the request listeners bind, so a
    // bad address on a metrics table is reported before a serving port is taken.
    //
    // It is not one of the `http`/`https` listeners and deliberately shares none of their settings:
    // those face the public and may be TLS-only, while this one is meant to be reachable by a
    // scraper and an orchestrator and by nothing else.
    // **One gate for the process**, built before the status listener so the listener and the reloader
    // hold the same cell. Replacing it on a reload is what makes `[status] allow` changeable
    // without restarting: a method that is not granted does not exist, which is the same answer a
    // deployment that never asked for it gives.
    let reset_gate = Arc::new(match &config.status {
        Some(status) => volucer_http::WorkerResetGate::open(worker_grant(status)),
        None => volucer_http::WorkerResetGate::closed(),
    });

    // **And one cache gate, built the same way and for the same reason.** The grant and the default purge mode are
    // read through it per request, so a reload can open or close a route and change what a purge does without
    // rebuilding the listener. Built here rather than inside `start_status` so the reloader and the listener hold the
    // same cell — two gates would be two answers to one question.
    let cache_gate = Arc::new(volucer_http::CacheControlGate::open(cache_settings(
        &config,
    )));

    // **And one pair gate per kind**, on the same rule as the two above: the listener and the reloader hold one cell,
    // so `[status] allow` can open or close a cut-over without restarting. Built here rather than in `start_status`
    // for the reason `reset_gate` is documented with — two gates would be two answers to one question.
    let pair_gates = crate::runtime::PairGates::new(config.status.as_ref());

    // The cache stores are handed over as well, because a scrape is the one place they are read: the front-ends
    // write the counters and nothing else publishes them, so a process that did not pass them here would describe
    // a family of meters that never appears on the page.
    if let Some(listener) = &fastcgi {
        process.add_fastcgi_listener(listener.stats());
    }
    let status = start_status(
        &config,
        &dispatcher,
        &reset_gate,
        &cache_gate,
        &pair_gates,
        &cache_pools,
        &process,
        config_dir,
    )?;

    // The consumer side of the queues, when the deployment consumes anything. **Started before the
    // listeners**, so a consumer pool that cannot boot its processes is a startup failure rather than a
    // queue that fills up while the server serves 200s: the pool's own constructor boots every worker and
    // completes its handshake, which is the same guarantee a backend gets and for the same reason.
    //
    // `None` in three cases, and they are three different answers: no `[jobs]` table at all, a `[jobs]`
    // table with nothing in `consume` (a producer-only node, which is a documented deployment), and a
    // `[jobs]` table whose `pool` is absent. The last is refused by `Config::validate` when `consume` is
    // non-empty, so it cannot arrive here as a silent no-consumer — that is the failure that would look
    // like a working server.
    let consumers = start_consumers(&config, &dispatcher)?;
    if let Some(consumers) = &consumers {
        process.add_consumers(Arc::clone(consumers));
        println!(
            "  consumers:        {} consumer(s) on {:?}",
            consumers.len(),
            consumers.pipelines()
        );
    }

    // **HTTP/3 binds first**, before the TCP listeners, and that order is a consequence rather than
    // a preference: the `Alt-Svc` header the TCP listeners write names the UDP port, and a
    // deployment that asked for port 0 has a port only the bound socket knows. Binding afterwards
    // would mean either advertising nothing or guessing.
    //
    // It is also the listener whose failure matters most to report early: `[server.http3]` requires
    // a working TLS 1.3 configuration, and a mistake there is otherwise a panic inside `quinn` on
    // the first handshake rather than a message at startup.
    #[cfg(feature = "http3")]
    let http3 = match &config.server.http3 {
        Some(http3_config) => {
            let running = volucer_http::RunningHttp3::start(
                &http3_config.listen,
                Arc::clone(&dispatcher),
                handles_for(true),
                HttpLimits {
                    max_connections: http3_config.max_connections,
                    ..HttpLimits::from_server(&config.server)
                },
                volucer_http::ListenerSettings {
                    tls: Some(volucer_http::TlsSettings {
                        config: &config,
                        config_dir,
                    }),
                    https_port: None,
                    alt_svc_port: None,
                    shutdown_timeout: config.server.shutdown_timeout(),
                    threads: config.server.threads_for(),
                },
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            println!(
                "  http3:            {} (udp, alt-svc {})",
                running.local_addr(),
                running.alt_svc()
            );
            process.add_http3_listener("http3", running.stats());
            Some(running)
        }
        None => None,
    };

    // The port the TCP listeners advertise in `Alt-Svc`, taken from the socket that just bound.
    #[cfg(feature = "http3")]
    let alt_svc_port = http3.as_ref().map(volucer_http::RunningHttp3::port);
    // Without the feature the table is refused by `Config::validate`, so this is unreachable — and
    // it is written as `None` rather than `unreachable!()` so that removing the refusal could never
    // become a panic in the startup path.
    #[cfg(not(feature = "http3"))]
    let alt_svc_port: Option<u16> = None;

    let http_settings = volucer_http::ListenerSettings {
        tls: if tls_on_http {
            Some(volucer_http::TlsSettings {
                config: &config,
                config_dir,
            })
        } else {
            None
        },
        https_port,
        alt_svc_port,
        shutdown_timeout: config.server.shutdown_timeout(),
        threads: config.server.threads_for(),
    };

    let http = match &http_address {
        Some(address) => {
            let running = RunningHttp::start_with_tls(
                address,
                Arc::clone(&dispatcher),
                handles_for(tls_on_http),
                HttpLimits {
                    max_connections,
                    ..HttpLimits::from_server(&config.server)
                },
                http_settings,
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            if tls_on_http {
                println!("  http:             {} (https)", endpoint(&running));
            } else {
                println!("  http:             {}", endpoint(&running));
            }
            process.add_http_listener(
                "http",
                running.stats(),
                tls_on_http,
                websocket_configured,
                config.server.proxy_protocol,
            );
            Some(running)
        }
        None => {
            println!("  http:             (disabled)");
            None
        }
    };

    let https = match &https_address {
        Some(address) => {
            let running = RunningHttp::start_with_tls(
                address,
                Arc::clone(&dispatcher),
                handles_for(true),
                HttpLimits {
                    max_connections,
                    ..HttpLimits::from_server(&config.server)
                },
                // TLS only: this listener is already the https endpoint, so a redirect here
                // would send a client to where it came from.
                volucer_http::ListenerSettings {
                    tls: Some(volucer_http::TlsSettings {
                        config: &config,
                        config_dir,
                    }),
                    https_port,
                    alt_svc_port,
                    shutdown_timeout: config.server.shutdown_timeout(),
                    threads: config.server.threads_for(),
                },
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            println!("  https:            {} (https)", endpoint(&running));
            process.add_http_listener(
                "https",
                running.stats(),
                true,
                websocket_configured,
                config.server.proxy_protocol,
            );
            Some(running)
        }
        None => {
            if tls_active {
                println!("  https:            (disabled)");
            }
            None
        }
    };

    // The call plane, when the deployment asked for one. Bound **after** the request listeners, so
    // a request that arrives during startup reaches a backend that is already up, and **before**
    // the startup line below, so an occupied address is a message rather than a socket that
    // silently is not there.
    //
    // Refused rather than skipped when `[rpc]` is configured and the dispatcher has no call plane —
    // which is the no-entropy case in `rpc::new_secret`. A deployment that asked for a call plane
    // and did not get one must not be told the server started.
    let rpc_listener = match (&config.rpc, dispatcher.rpc()) {
        (Some(rpc_config), Some(grants)) => {
            let listener = RpcListener::bind(rpc_config, Arc::clone(grants)).map_err(|err| {
                ServerError::Listener {
                    reason: err.to_string(),
                }
            })?;
            println!(
                "  rpc:              {} (call plane)",
                listener.configured_address()
            );
            Some(listener)
        }
        (Some(_), None) => {
            return Err(ServerError::Listener {
                reason:
                    "[rpc] is configured but the call plane could not be built; see the errors \
                         above, which name the reason"
                        .to_string(),
            })
        }
        (None, _) => None,
    };

    // **`[reload]`, resolved before the banner** so an operator sees it alongside every other
    // resolved value rather than after "press Ctrl-C", and validated here so an unknown backend in
    // `backends` is a startup failure rather than a watcher that silently rolls nothing.
    let reload_plans = match resolve_reloads(&sites, &source.dir(), &dispatcher.backend_names()) {
        Ok(plans) => plans,
        Err(reason) => return Err(ServerError::Listener { reason }),
    };
    for plan in &reload_plans {
        println!(
            "  reload:           {} ({} dir(s), {}ms, {}, backends: {})",
            plan.site,
            plan.plan.dirs.len(),
            plan.interval.as_millis(),
            plan.on_change.as_str(),
            plan.backends.join(", ")
        );
    }

    println!("press Ctrl-C to stop");

    // **The service reports `RUNNING` here, and nowhere earlier.** Everything above can fail: the
    // ports, the pools, the call plane. Reporting `RUNNING` during the boot would tell the SCM the
    // service is healthy while a backend it needs is still starting, and a `sc start` that returned
    // success for a server about to fail is worse than one that waited. This is the first line at
    // which the server is actually serving.
    SERVICE_READY.call_once(|| {
        let hook = SERVICE_READY_HOOK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(hook) = hook {
            hook();
        }
    });

    // Each engine is moved **into** a thread of its own, which is what keeps `Arc<Engine>` — and
    // therefore `AcmeState`'s lack of `Sync` — out of the signal handler entirely. The reloader needs
    // no handle to any of them: what it asks is the *resolver*, which is `Sync` because it has to be.
    for engine in acme {
        std::thread::Builder::new()
            .name("acme".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        tracing::error!(
                            %err,
                            "no runtime for ACME issuance; certificates will not be renewed"
                        );
                        return;
                    }
                };
                runtime.block_on(engine.run());
            })
            .map_err(|err| ServerError::Listener {
                reason: format!("the ACME task could not be started: {err}"),
            })?;
    }

    // On a thread of its own, so the call plane is available from the first request rather than only
    // after the request listeners stop — and because the FastCGI listener owns this thread. The
    // handle is kept for the shutdown sequence, which stops it *first*: a call that arrives while
    // the stores are being torn down should be refused by a closed socket rather than served against
    // half-live state.
    let rpc_thread = match rpc_listener {
        Some(listener) => {
            let listener = Arc::new(listener);
            let stop = listener.stop_handle();
            let running = Arc::clone(&listener);
            let handle = std::thread::Builder::new()
                .name("rpc".to_string())
                .spawn(move || {
                    if let Err(err) = running.run() {
                        tracing::error!(%err, "the [rpc] listener stopped with an error");
                    }
                })
                .map_err(|err| ServerError::Listener {
                    reason: format!("the [rpc] listener could not be started: {err}"),
                })?;
            Some((stop, handle, listener))
        }
        None => None,
    };

    // The three verbs, built once and shared by whichever delivery mechanism this platform has: a
    // Unix signal, a Windows console control, or an SCM control code. The stop closure is built
    // inside, because it owns the FastCGI handle and the forced-exit rule.
    //
    // **The roll cache is built first**, because `Reloader` takes ownership of `cache_gate` and the roll needs
    // a handle to the same gate — one gate, so `on_roll` and `soft_purge` cannot be read from two copies that
    // a reload updates separately.
    let roll_cache = (!cache_pools.is_empty()).then(|| {
        Arc::new(RollCache {
            pools: Arc::clone(&cache_pools),
            gate: Arc::clone(&cache_gate),
        })
    });
    let controls = install_shutdown_handler(
        fastcgi.as_ref().map(|l| l.shutdown_handle()),
        Reloader {
            source: source.clone(),
            document_root_flag: document_root_flag.map(Path::to_path_buf),
            front_controller_flag: front_controller_flag.map(str::to_string),
            registry,
            tls: tls_state.clone(),
            // A second handle so the shutdown path below can drain batched access logs after
            // the reloader has been handed the same logs.
            observe: Arc::clone(&observe),
            rate_limit,
            access,
            sendfile: Arc::clone(&sendfile),
            reset_gate,
            cache_gate,
            pair_gates: Arc::new(pair_gates),
            pools: Arc::clone(&cache_pools),
            reload_lock: Mutex::new(()),
        },
        Roller {
            dispatcher: Arc::clone(&dispatcher),
            cache: roll_cache,
        },
    );
    // Only when this process is not being run by the SCM. A service has no console, so control
    // events are never delivered to it — installing `ctrlc` there would be a second stop path racing
    // the SCM's for the same flag, and on Windows the two paths are mutually exclusive by design.
    if !crate::service::is_service_process() {
        dispatch_controls(controls.clone());
    }

    // **`[reload]` watchers, one thread per site that configured a table.** Started from the verbs
    // above rather than from a mechanism of their own: `"roll"` reaches the same `Roller` that
    // `SIGUSR2` does and `"reload"` the same `Reloader` that `SIGHUP` does, so there is one
    // implementation of each and the watcher cannot disagree with a signal about what an idle slot
    // is. Joined below, never detached — a thread holding a `Controls` clone must not outlive the
    // teardown it observes, the same rule the ACME and jobs threads follow.
    // Resolved above, before the banner; started here so the watchers outlive the listeners being
    // bound and are joined below.
    let reloaders =
        start_reloaders(controls, reload_plans).map_err(|err| ServerError::Listener {
            reason: format!("a [reload] watcher could not be started: {err}"),
        })?;

    // The poller, on its own thread: the pool is synchronous by construction, and the shutdown flag this
    // checks between jobs is the same flag the signal handler sets, so Ctrl-C stops the reserving before
    // the listeners go and a job already handed to a consumer is waited for rather than abandoned.
    //
    // Joined below and never detached, because the thread holds the pool: leaving it running past `serve`
    // would leave it holding a slot and reading a pipe while the process tried to reap the consumers.
    let poller = match &consumers {
        Some(consumers) => {
            let running = Arc::clone(consumers);
            let stop = running.stopper();
            Some((
                stop,
                std::thread::spawn(move || running.run()),
                Arc::clone(consumers),
            ))
        }
        None => None,
    };

    // The FastCGI listener owns this thread while the HTTP listener runs on its
    // own, so both are served concurrently. With no FastCGI listener there is
    // nothing to drive, so the process waits on the shared shutdown flag instead.
    match fastcgi {
        Some(listener) => listener.run()?,
        None => wait_for_shutdown(),
    }

    // Stopped **first**, before the request listeners and before anything is reaped: a call that
    // arrives while the stores are being torn down should meet a closed socket rather than be served
    // against half-live state. The summary follows, and it is printed even at zero because the
    // interesting case is the deployment whose application never learned to call.
    if let Some((stop, handle, listener)) = rpc_thread {
        stop.stop();
        let _ = handle.join();
        let stats = listener.stats();
        println!(
            "rpc: {} call(s), {} refused, {} connection(s)",
            stats.calls, stats.refused, stats.connections
        );
    }

    // The `[reload]` watchers, joined before the listeners stop: each holds a `Controls` clone, and
    // a watcher that outlived the teardown could fire a roll against a dispatcher already being
    // shut down. They exit on the same shutdown flag the signal handler sets, so this is a join
    // rather than a stop — within one sleep slice, which is why the poller slices its sleep.
    for handle in reloaders {
        let _ = handle.join();
    }

    // Stopping the HTTP listener joins its thread, which drops the dispatcher on
    // the other side when both shared handles are gone — and with it the worker
    // pool, which reaps every PHP process.
    if let Some(http) = http {
        let stats = Arc::clone(&http.stats());
        http.stop();
        let (_, requests, _, failed) = stats.snapshot();
        println!("http: {requests} request(s), {failed} failed");
        report_tls(&stats);
        report_websockets(&stats);
    }
    if let Some(https) = https {
        let stats = Arc::clone(&https.stats());
        https.stop();
        let (_, requests, _, failed) = stats.snapshot();
        println!("https: {requests} request(s), {failed} failed");
        report_tls(&stats);
        report_websockets(&stats);
    }

    // The HTTP/3 listener, stopped after the TCP ones: a client that learned the UDP endpoint from
    // an `Alt-Svc` header on a TCP response should still find it open while its in-flight requests
    // finish. Its counters are printed even at zero, because "configured and never used" is the
    // state an operator most needs to see — it means the `Alt-Svc` header is not reaching anyone.
    #[cfg(feature = "http3")]
    if let Some(http3) = http3 {
        let stats = Arc::clone(&http3.stats());
        http3.stop();
        let h3 = stats.h3_snapshot();
        println!(
            "http3: {} request(s) on {} connection(s), {} handshake failure(s), \
             {} oversized header section(s)",
            h3.requests, h3.connections, h3.handshake_failures, h3.oversized_headers
        );
    }

    // Stopped last, after the request listeners have gone: a scraper that reads a pool count while
    // the pools are being reaped would see it fall to zero for a reason that has nothing to do with
    // the deployment's health, and the last scrape of a shutdown is exactly the one an operator
    // looks at.
    if let Some(status) = status {
        status.stop();
    }

    // And the trace exporter last of all, **before** the summary is printed below. That order is the
    // point: stopping it joins the thread and flushes the final batch, so the numbers a reader is
    // about to see are final. A summary that reported the counts before the flush would understate
    // every run by up to one batch — and understate exactly the runs that ended cleanly.
    //
    // Access logs are drained here too: a batched log holds records in memory until its writer
    // thread flushes, and shutdown is the last chance to write them.
    let dropped_logs = observe.flush_access_logs();
    if dropped_logs > 0 {
        println!("access log: {dropped_logs} record(s) dropped because the queue was full");
    }
    telemetry.stop();
    if let Some(counts) = telemetry.counts() {
        println!(
            "telemetry: {} span(s) exported, {} lost to the collector, {} dropped at the queue",
            counts.exported, counts.failed, counts.dropped
        );
    }
    if let Some(counts) = telemetry.metrics_counts() {
        println!(
            "telemetry: {} metric export(s) accepted, {} lost to the collector",
            counts.exported, counts.failed
        );
    }
    if let Some(counts) = telemetry.logs_counts() {
        println!(
            "telemetry: {} log record(s) exported, {} lost to the collector, {} dropped at the queue",
            counts.exported, counts.failed, counts.dropped
        );
    }

    // Printed rather than traced: a load test wants this line in the same log as
    // the run it describes, and a filter that could silence it is the last thing a
    // diagnostic should depend on.
    for contention in reporting.contention() {
        println!("{}", contention_line(&contention));
        // **Printed only when something was lost**, and separately from the line above because it is a
        // different kind of fact: the contention figures are diagnostics that are always interesting,
        // while a drop count of zero is noise. A deployment with no `[status.metrics]` table has no other way
        // to learn that its worker-emitted samples were refused, which is why this is here rather than
        // only in the registry.
        if contention.dropped_metrics > 0 {
            println!(
                "metrics: {} worker-emitted sample(s) dropped for the backend {:?} — its queue was \
                 full, and a scrape is what drains it",
                contention.dropped_metrics, contention.backend
            );
        }
    }

    // The consumers go last, after the listeners and after the last scrape. Stopping them earlier would
    // make the final metrics scrape — the one an operator reads to find out what the run did — report a
    // pool of zero consumers for a reason that has nothing to do with the deployment.
    //
    // The stop is requested, then the thread is joined, and the join is the graceful part: the flag is
    // checked *between* jobs, so a consumer already working finishes and its answer is settled before the
    // pool below drops. Killing the thread instead would leave a reserved job to wait out its lease, which
    // is the exact cost the lease exists to bound.
    if let Some((stop, poller, consumers)) = poller {
        stop.store(true, Ordering::Relaxed);
        if poller.join().is_err() {
            // The poller thread panicked. Nothing to do about it here — the process is stopping, and the
            // panic has already been reported by the default hook — but it is *reported* rather than
            // silently joined, because a poller that died mid-job is the difference between "the queue
            // drained" and "the queue stopped being read".
            tracing::error!("the job poller panicked");
        }
        let (acked, requeued, rejected) = consumers.counts();
        println!("jobs: {acked} acknowledged, {requeued} requeued, {rejected} rejected");
        // Dropped explicitly so the consumer processes are reaped *here*, in the shutdown report, rather
        // than by `Arc`'s last strong count somewhere below — the same reason the dispatcher is kept in a
        // `reporting` handle above.
        drop(consumers);
    }

    println!("stopped");
    Ok(())
}

/// Dial every shared epoch on a runtime of its own, and leave that runtime parked and driven.
///
/// **A runtime rather than `futures::executor::block_on`, because the reader spawns.** An
/// [`volucer_cache::EpochReader`] owns a `redis::aio::ConnectionManager`, and that client keeps its
/// connection alive with `tokio::spawn` — so driving its `connect` under a future executor that has no
/// reactor panics with *"there is no reactor running, must be called from the context of a Tokio 1.x
/// runtime"* (`redis` 1.7.1, `aio/tokio.rs:173`). The panic happens before any listener binds, so the
/// symptom was a `serve` that died at startup on every deployment with `epoch = "shared"`.
///
/// **The thread is not a convenience, it is what makes reconnection work.** `ConnectionManager` spawns
/// a listener for the server's disconnection `PUSH`es on whichever runtime was current when it
/// connected, and a task only advances while its runtime is being driven — so a runtime that were merely
/// kept alive and never polled would leave the connection with lazy reconnection only. The thread
/// therefore parks on [`std::future::pending`] for the life of the process, which is what keeps that
/// listener polling. It holds no worker thread of its own: a current-thread runtime is idle until the
/// single parked future wakes, and the work it does is one small `GET` per `epoch_refresh`.
///
/// **The dial still blocks startup**, which is the design: a deployment that asked for a fleet-wide
/// epoch and cannot reach its server must fail here rather than serve with purges that reach one node.
/// The result travels back over a channel so the caller sees that failure as its own.
#[cfg(feature = "redis")]
fn dial_epochs(
    pools: std::sync::Arc<volucer_cache::Pools>,
    plan: &volucer_core::cache::CachePools,
) -> Result<std::sync::Arc<volucer_cache::Pools>, String> {
    // A plan with no shared epoch never reaches the client, so no runtime and no thread are built for
    // the ordinary deployment — the same "costs nothing when unused" rule the stores follow.
    if !plan.iter().any(|pool| pool.shared_epoch) {
        return Ok(pools);
    }
    let plan = plan.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("cache-epoch".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    let _ = sender.send(Err(format!(
                        "no runtime to dial the shared cache epoch: {err}"
                    )));
                    return;
                }
            };
            runtime.block_on(async move {
                match volucer_cache::Pools::dial_epochs(pools, &plan).await {
                    Ok(dialled) => {
                        // Sent before the park, so the caller proceeds as soon as the epochs are
                        // reachable rather than at the end of the process's life.
                        let _ = sender.send(Ok(dialled));
                        std::future::pending::<()>().await;
                    }
                    Err(reason) => {
                        let _ = sender.send(Err(reason));
                    }
                }
            });
        })
        .map_err(|err| format!("the shared cache epoch thread could not be started: {err}"))?;
    match receiver.recv() {
        Ok(result) => result,
        // The thread exited without answering, which can only be the `Err` arm above followed by
        // `return` — so this is the same startup failure, stated as its own case rather than panicking.
        Err(_) => {
            Err("the shared cache epoch stopped before it answered whether it connected".into())
        }
    }
}
