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
        Self::build(config, routing, config_dir, connections, false)
    }

    /// [`Dispatcher::from_config_with_connections`], for a forked prefork worker whose engine was
    /// started by the manager. The embedded backend is adopted rather than started fresh.
    pub fn from_config_prefork(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
    ) -> Result<Self> {
        Self::build(config, routing, config_dir, connections, true)
    }

    fn build(
        config: &Config,
        routing: cgi::Routing,
        config_dir: &Path,
        connections: Option<Arc<volucer_websocket::ConnectionRegistry>>,
        prefork: bool,
    ) -> Result<Self> {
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
        let stores = build_stores(config, config_dir)?;
        // And the lock backend, for the same reason: a worker granted `lock` has to find it already
        // there, and the registry is built per backend while the backend itself is built once.
        let locks = build_locks(config)?;
        // And the queues, for the same reason again: the registry is built per backend and the pipelines
        // are built once, so a worker granted `jobs` finds the drivers already there.
        let jobs = build_queues(config)?;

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
                // No channel, so no registry: `EmbeddedLanguageConfig::validate` refuses a non-empty
                // list by name, and this arm states the same fact for a configuration built by hand.
                BackendConfig::EmbeddedLanguage(_) | BackendConfig::EmbeddedPrefork(_) => &[],
            };
            let registry = (!services.is_empty()).then(|| {
                let registry = Arc::new(worker_registry(
                    services,
                    config,
                    &directory,
                    &stores,
                    &locks,
                    &jobs,
                    &connections,
                ));
                registries.insert(name.clone(), Arc::clone(&registry));
                registry
            });
            // A registry is *offered* to a kind that has no channel to install it on; `Backend`
            // ignores it for those, which is the same contract `from_config_with` already had.
            let backend = if prefork {
                match backend_config {
                    BackendConfig::EmbeddedPrefork(embedded) => {
                        if connections.is_some() {
                            return Err(ServerError::Misconfigured {
                                backend: name.clone(),
                                reason: "WebSocket endpoints cannot be used with embedded_prefork"
                                    .to_string(),
                            });
                        }
                        if config.status.is_some()
                            || !config.kv.is_empty()
                            || config.lock.is_some()
                            || config
                                .jobs
                                .as_ref()
                                .is_some_and(|jobs| !jobs.consume.is_empty())
                            || config.rpc.is_some()
                        {
                            return Err(ServerError::Misconfigured {
                                backend: name.clone(),
                                reason:
                                    "embedded_prefork does not support [status], [kv], [lock], \
                                         [jobs], or [rpc] in its forked workers yet"
                                        .to_string(),
                            });
                        }
                        Backend::from_prefork_in(name, embedded, config_dir)?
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
                }
            } else {
                if matches!(backend_config, BackendConfig::EmbeddedPrefork(_)) {
                    return Err(ServerError::Misconfigured {
                        backend: name.clone(),
                        reason: "embedded_prefork requires the forked prefork serve path"
                            .to_string(),
                    });
                }
                Backend::from_config_full(name, backend_config, registry, config_dir)?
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
            rpc: match (&config.rpc, registries.is_empty()) {
                (Some(_), false) => match crate::rpc::new_secret() {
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
        })
    }
}
