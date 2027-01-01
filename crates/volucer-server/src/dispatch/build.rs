use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Weak};

use volucer_core::config::{BackendConfig, Config};
use volucer_fcgi::cgi;

use crate::backend::Backend;
use crate::calls::MethodRegistry;
use crate::error::{Result, ServerError};
use crate::rpc::RpcGrants;

use super::jobs::build_queues;
use super::pools::{ManagedPool, PoolDirectory};
use super::registry::worker_registry;
use super::storage::{build_locks, build_stores};
use super::Dispatcher;

/// Which process of a prefork deployment is building this dispatcher.
///
/// The single-process server has one role and the default path is untouched; the two prefork
/// roles exist because the services and the engine live in different processes there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreforkRole {
    /// Not a prefork deployment.
    Single,
    /// A forked worker: adopts the inherited `embedded_prefork` engine and owns no stateful
    /// service of its own (the sidecar serves those over `[rpc]`).
    Worker,
    /// The sidecar: owns `[status]`, `[rpc]`/`[kv]`/`[lock]` and `[jobs]` consumers, and has no
    /// interpreter backend of its own.
    Sidecar,
}
impl Dispatcher {
    /// Build every configured backend and prepare dispatch.
    ///
    /// Backends are started here rather than lazily, so a misconfiguration is
    /// reported at startup instead of on the first request that happens to hit
    /// the broken one.
    pub fn from_config(config: &Config, routing: cgi::Routing) -> Result<Self> {
        Self::from_config_in(config, routing, Path::new(""))
    }

    /// [`Dispatcher::from_config`], with the directory a relative `[kv.*]` path resolves against.
    ///
    /// A second entry point rather than an added parameter, because the parameter has exactly one
    /// production caller and would otherwise be a `Path::new("")` written into sixty tests —
    /// which is how a test ends up asserting that a cache lives in the process's working directory.
    pub fn from_config_in(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
    ) -> Result<Self> {
        Self::from_config_with_connections(config, routing, config_dir, None)
    }

    /// [`Dispatcher::from_config_in`], with the WebSocket registry the front-end will fill.
    ///
    /// A separate entry point rather than a fourth parameter on `from_config_in`, for the reason that
    /// function's own documentation gives for existing: the argument has two production callers and
    /// would otherwise be a `None` written into sixty tests, which is how a test ends up asserting
    /// that a deployment has no WebSockets.
    ///
    /// The registry is the *same* `Arc` the listener holds, and that sharing is the whole mechanism:
    /// the listener accepts the socket, the namespace delivers into it, and neither can see the other.
    pub fn from_config_with_connections(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
    ) -> Result<Self> {
        Self::build(
            config,
            routing,
            config_dir,
            connections,
            None,
            PreforkRole::Single,
            None,
        )
    }

    /// [`Dispatcher::from_config_with_connections`], for a forked prefork worker whose engine was
    /// started by the manager. The embedded backend is adopted rather than started fresh.
    ///
    /// `rpc_token` is the token the sidecar minted for this backend, when one has a call plane —
    /// the worker only injects it into its request environment, so its own dispatcher carries the
    /// address and token a PHP application reads but no stores or listeners of its own.
    pub fn from_config_prefork(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
    ) -> Result<Self> {
        Self::from_config_prefork_with_secret(config, routing, config_dir, connections, None)
    }

    /// [`Dispatcher::from_config_prefork`] with the call-plane secret the sidecar minted.
    ///
    /// The sidecar derives each backend's token from this secret, and the worker needs the same
    /// secret to hand its application the matching token in its CGI environment. A worker given
    /// `None` when the deployment has a call plane cannot be handed a token and its application
    /// would be refused by the sidecar — so the caller passes the value it minted once.
    pub fn from_config_prefork_with_secret(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
        rpc_secret: Option<&str>,
    ) -> Result<Self> {
        Self::build(
            config,
            routing,
            config_dir,
            connections,
            None,
            PreforkRole::Worker,
            rpc_secret,
        )
    }

    /// The dispatcher for the prefork sidecar: the process-wide services and call plane, with no
    /// PHP backend of its own.
    ///
    /// The sidecar owns `[status]`, `[rpc]`/`[kv]`/`[lock]`, `[jobs]` consumers and the call-plane
    /// registries, and it runs the same `Dispatcher` the single-process server would for those. The
    /// `embedded_prefork` backend is skipped rather than built: the engine lives in the manager and
    /// its workers, not here.
    pub fn from_config_prefork_sidecar(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        rpc_secret: Option<&str>,
    ) -> Result<Self> {
        Self::build(
            config,
            routing,
            config_dir,
            None,
            None,
            PreforkRole::Sidecar,
            rpc_secret,
        )
    }

    /// [`Dispatcher::from_config_prefork_sidecar`], with the live-connection proxy the sidecar's
    /// `websocket` namespace fans its calls out through.
    pub fn from_config_prefork_sidecar_with_live_connections(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        rpc_secret: Option<&str>,
        live_connections: Option<Arc<dyn crate::calls::LiveConnections>>,
    ) -> Result<Self> {
        Self::build(
            config,
            routing,
            config_dir,
            None,
            live_connections,
            PreforkRole::Sidecar,
            rpc_secret,
        )
    }

    fn build(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
        live_connections: Option<Arc<dyn crate::calls::LiveConnections>>,
        role: PreforkRole,
        rpc_secret: Option<&str>,
    ) -> Result<Self> {
        let live_connections: Option<Arc<dyn crate::calls::LiveConnections>> = live_connections
            .or_else(|| {
                connections
                    .as_ref()
                    .map(|registry| Arc::clone(registry) as Arc<dyn crate::calls::LiveConnections>)
            });
        // The directory is built first and installed on every worker channel as its pool boots, because
        // a channel needs its handler before the handshake and the handshake is inside
        // `WorkerPool::start`. It reaches the pools through a `Weak` filled in at the end of this
        // function, which is what keeps the reference out of both directions at once.
        //
        // A registry is built **per worker backend**, from that backend's own `services` list, so a
        // worker facing the public gets one that cannot restart its siblings. That is
        // the per-backend capability boundary, and building it once for the whole process would be the
        // shape it refuses.
        // The stores are built before any backend, because a backend's registry needs them: a worker
        // granted `kv.sessions` has to find the store already there. Built once and shared, so two
        // backends granted the same storage share one map rather than getting a private copy that
        // silently diverges — which would be the worst possible bug in a cache, since both would work.
        let stores = if role == PreforkRole::Worker {
            BTreeMap::new()
        } else {
            build_stores(config, config_dir)?
        };
        // And the lock backend, for the same reason: a worker granted `lock` has to find it already
        // there, and the registry is built per backend while the backend itself is built once.
        let locks = if role == PreforkRole::Worker {
            None
        } else {
            build_locks(config)?
        };
        // And the queues, for the same reason again: the registry is built per backend and the pipelines
        // are built once, so a worker granted `jobs` finds the drivers already there.
        //
        // A prefork **worker** builds none of the three: they live in the sidecar process, and a
        // worker that built its own would diverge from it (a memory map would never see another
        // worker's write) or open a second connection to the same Redis. The worker only needs the
        // call plane's address and token, which the shared secret derives.
        let jobs = if role == PreforkRole::Worker {
            None
        } else {
            build_queues(config)?
        };
        // Call-plane counters, sized from the configured KV storages. One instance per process so
        // two backends granted the same storage report one total.
        let call_stats = Arc::new(crate::call_stats::CallStats::new(stores.keys().cloned()));

        // One engine per `[modules.<name>]` (or per inline embedded_language backend): several
        // backends referencing the same module share the started engine while each keeps its own
        // lane pool, mode and entrypoint. Started before any backend so a module/version error is
        // reported before a listener binds.
        let mut engines: BTreeMap<String, Arc<crate::embedded::Engine>> = BTreeMap::new();
        let mut backend_engines: BTreeMap<String, Arc<crate::embedded::Engine>> = BTreeMap::new();
        if role == PreforkRole::Single {
            for (name, backend_config) in &config.backends {
                let BackendConfig::EmbeddedLanguage(embedded) = backend_config else {
                    continue;
                };
                let settings = config
                    .engine_settings_for_language(name, embedded)
                    .map_err(|reason| ServerError::Misconfigured {
                        backend: name.clone(),
                        reason,
                    })?;
                let key = settings
                    .reference
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("backends.{name}"));
                let engine = match engines.get(&key) {
                    Some(engine) => Arc::clone(engine),
                    None => {
                        let engine = Arc::new(crate::embedded::Engine::start(
                            settings.reference.unwrap_or(name),
                            settings,
                            config_dir,
                        )?);
                        engines.insert(key.clone(), Arc::clone(&engine));
                        engine
                    }
                };
                backend_engines.insert(name.clone(), engine);
            }
        }

        let directory = Arc::new(PoolDirectory::default());
        let mut backends = BTreeMap::new();
        let mut registries: BTreeMap<String, Arc<MethodRegistry>> = BTreeMap::new();
        for (name, backend_config) in &config.backends {
            // The server's shared `env` baseline is merged in *here*, before a pool is built: a
            // `Spec` captures its environment at construction, and a replacement worker is started
            // from that captured copy — so a merge applied anywhere later would be a baseline that
            // held for the first worker and not for the one that replaced it.
            let backend_config = backend_config.with_server_env(&config.server);
            let backend_config = &backend_config;
            // Everything that has a `services` list gets a registry, and there is exactly **one**
            // builder for it. What differs is where the list lives and how the registry is used:
            // a `worker` and an `attach` have a channel to install the handler on, while the three
            // kinds that answer FastCGI or HTTP have no channel at all and reach it through `[rpc]`
            // instead — the listener looks the registry up by token.
            //
            // One builder is the point rather than tidiness: a registry built twice would mean two
            // `KvNamespace` values over one store, correct and pointless, and a *second* place to
            // change when a namespace gains a constructor argument. It also means a deployment
            // cannot grant a cache to its workers and forget the same cache for the same
            // application's other half, because there is one list per backend either way.
            let services = match backend_config {
                BackendConfig::Worker(worker) => worker.services.as_slice(),
                BackendConfig::Attach(attach) => attach.services.as_slice(),
                BackendConfig::External(external) => external.services.as_slice(),
                BackendConfig::SpawnCgi(cgi) => cgi.services.as_slice(),
                BackendConfig::Upstream(upstream) => upstream.services.as_slice(),
                // Both embedded kinds reach the call plane over `[rpc]`: the request's environment
                // carries the address and this backend's token.
                BackendConfig::EmbeddedPrefork(embedded) => embedded.services.as_slice(),
                BackendConfig::EmbeddedLanguage(embedded) => embedded.services.as_slice(),
            };
            let registry = (!services.is_empty()).then(|| {
                // A prefork worker builds no namespaces of its own: the stores and the listener
                // live in the sidecar, and a worker's own map would never see a sibling's write.
                // It still needs an entry under its name so `RpcGrants` derives the token it
                // hands its application in the request environment.
                let registry = if role == PreforkRole::Worker {
                    Arc::new(MethodRegistry::new())
                } else {
                    Arc::new(worker_registry(
                        name,
                        &call_stats,
                        services,
                        config,
                        &directory,
                        &stores,
                        &locks,
                        &jobs,
                        &live_connections,
                    ))
                };
                registries.insert(name.clone(), Arc::clone(&registry));
                registry
            });
            // A registry is *offered* to a kind that has no channel to install it on; `Backend`
            // ignores it for those, which is the same contract `from_config_with` already had.
            let backend = match role {
                PreforkRole::Worker => match backend_config {
                    BackendConfig::EmbeddedPrefork(embedded) => {
                        let settings = config.engine_settings_for_prefork(name, embedded).map_err(
                            |reason| ServerError::Misconfigured {
                                backend: name.clone(),
                                reason,
                            },
                        )?;
                        Backend::from_prefork_in(name, embedded, settings, config_dir)?
                    }
                    other => {
                        return Err(ServerError::Misconfigured {
                            backend: name.clone(),
                            reason: format!(
                                "embedded_prefork deployments cannot combine a {} backend in the \
                                 same configuration yet",
                                other.kind()
                            ),
                        })
                    }
                },
                PreforkRole::Sidecar => match backend_config {
                    // The sidecar owns the services and call plane; the interpreter stays in the
                    // manager and its workers, so this backend is not built here.
                    BackendConfig::EmbeddedPrefork(_) => continue,
                    other => {
                        return Err(ServerError::Misconfigured {
                            backend: name.clone(),
                            reason: format!(
                                "embedded_prefork deployments cannot combine a {} backend in the \
                                 same configuration yet",
                                other.kind()
                            ),
                        })
                    }
                },
                PreforkRole::Single => {
                    if matches!(backend_config, BackendConfig::EmbeddedPrefork(_)) {
                        return Err(ServerError::Misconfigured {
                            backend: name.clone(),
                            reason: "embedded_prefork requires the forked prefork serve path"
                                .to_string(),
                        });
                    }
                    Backend::from_config_with_engine(
                        name,
                        backend_config,
                        registry,
                        config_dir,
                        backend_engines.get(name).cloned(),
                    )?
                }
            };
            backends.insert(name.clone(), backend);
        }

        // The pools are recorded now that they are all up, and recorded *weakly*: see
        // `PoolDirectory` for why a strong handle here would leak every worker process.
        directory.install(
            backends
                .iter()
                .filter_map(|(name, backend)| match backend {
                    // **Both pool kinds**, so `spawn_cgi` slots appear in `workers.list` and can be
                    // addressed by `workers.reset`. Only the kinds with no slots of their own —
                    // `external`, whose children belong to php-fpm, and `upstream`, which has no
                    // slots at all — are left out; a sweep still reaches them through the dispatcher.
                    Backend::Worker { pool, .. } => {
                        Some((name.clone(), Arc::downgrade(pool) as Weak<dyn ManagedPool>))
                    }
                    Backend::SpawnCgi { pool, .. } => {
                        Some((name.clone(), Arc::downgrade(pool) as Weak<dyn ManagedPool>))
                    }
                    _ => None,
                })
                .collect(),
        );

        // No backends at all is a legitimate deployment rather than a mistake: a
        // listener with nothing to dispatch to is how static files are served
        // without any backend at all, and with no backends there is also no route that could
        // select one, because `Config::validate` requires every route to name a
        // configured backend. It is allowed here so that `check` and `serve`
        // agree about the file — `check` reports it as a warning, because a server
        // that can answer nothing but static files is usually a configuration
        // still being written rather than a finished one.
        let default = match config.implied_backend(config.server.default_backend.as_deref()) {
            Some(name) => name.to_string(),
            None if backends.is_empty() => String::new(),
            None => {
                return Err(ServerError::Misconfigured {
                    backend: "<default>".to_string(),
                    reason: "no default_backend is configured".to_string(),
                })
            }
        };

        if !backends.contains_key(&default) && !backends.is_empty() {
            return Err(ServerError::Misconfigured {
                backend: default,
                reason: "default_backend does not match any configured backend".to_string(),
            });
        }

        Ok(Dispatcher {
            backends,
            default,
            routing,
            routes: config.server.routes.clone(),
            grpc_grants: Arc::new(config.grpc_grants_all()),
            forwarded_for: volucer_upstream::ForwardedFor::from_config(
                config.server.forwarded_for(),
            ),
            stripped_headers: config
                .backends
                .iter()
                .map(|(name, backend)| (name.clone(), config.server.stripped_headers(backend)))
                .collect(),
            directory,
            queues: jobs,
            // Minted here if and only if the deployment asked for the call plane *and* has something
            // to serve on it. `None` for a deployment with `[rpc]` in a file that failed to grant —
            // `Config::validate` refuses that combination, so this is the test-and-`check` path — and
            // `None` also means no application is handed a token, which is the honest answer rather
            // than a socket that refuses everything.
            //
            // In a prefork deployment the secret is minted once by the supervisor and passed to both
            // the sidecar (which derives the tokens it accepts) and each worker (which hands its
            // application the token it was given) so the two agree.
            rpc: match (&config.rpc, registries.is_empty()) {
                (Some(_), false) => match rpc_secret
                    .map(str::to_string)
                    .or_else(crate::rpc::new_secret)
                {
                    Some(secret) => Some(Arc::new(RpcGrants::new(registries.clone(), &secret))),
                    None => {
                        // No entropy, so no token: the listener is not started either, and the
                        // failure is a logged error rather than a grant any local process could
                        // claim. See `rpc::new_secret`.
                        tracing::error!(
                            "[rpc] is configured but no random source is available, so tokens \
                             cannot be minted; the call plane will not be served"
                        );
                        None
                    }
                },
                _ => None,
            },
            rpc_address: config
                .rpc
                .as_ref()
                .map(|rpc| rpc.listen.clone())
                .unwrap_or_default(),
            registries,
            connections,
            request_metrics: crate::request_stats::RequestMetrics::default(),
            call_stats,
        })
    }
}
