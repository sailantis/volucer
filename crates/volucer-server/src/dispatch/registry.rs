use std::collections::BTreeMap;
use std::sync::Arc;

use volucer_core::config::Config;

use crate::calls::{
    ConfigNamespace, JobsNamespace, KvNamespace, LockNamespace, MethodRegistry, PoolLookup,
    WebSocketNamespace, WorkersNamespace,
};

use super::jobs::JobsPlane;
use super::pools::PoolDirectory;
/// Build one worker backend's method registry from its `services` list.
///
/// # Why the `config.describe` document is assembled here
///
/// The value a worker is told about its deployment can only be decided in one place if it is decided
/// *once*, at startup, rather than assembled per call from live state. Assembling it here also means the
/// redaction in [`ConfigNamespace::new`] runs once, and that the answer cannot drift as the server changes
/// underneath it — a worker that asks twice gets the same document, which is what makes it safe to
/// cache the answer at all.
///
/// # Why an unknown name cannot reach this function
///
/// It is checked by [`Config::validate`](volucer_core::config::Config::validate) against
/// [`CALL_NAMESPACES`](volucer_core::config::CALL_NAMESPACES) before a configuration is ever served, so
/// the fall-through arm here is unreachable in a running server. It exists because this function is also
/// reachable from a `Config` built in a test and never validated, and a silently ignored name would make
/// that test lie.
#[allow(clippy::too_many_arguments)]
pub(super) fn worker_registry(
    backend: &str,
    stats: &Arc<crate::call_stats::CallStats>,
    services: &[String],
    config: &Config,
    directory: &Arc<PoolDirectory>,
    stores: &BTreeMap<String, Arc<dyn volucer_kv::Store>>,
    locks: &Option<Arc<dyn volucer_lock::Locks>>,
    jobs: &Option<Arc<JobsPlane>>,
    connections: &Option<Arc<dyn crate::calls::LiveConnections>>,
) -> MethodRegistry {
    use volucer_core::config::Grant;

    let mut registry = MethodRegistry::new();
    // Parsed once, and grouped by namespace, because the registry is keyed by namespace and a grant
    // can now name one method. A backend granted `workers.list` and `lock.acquire` gets two entries,
    // each carrying the grants that reach it — which is what makes a namespace installable
    // *narrowed* rather than merely chosen.
    let mut by_namespace: BTreeMap<String, Vec<Grant>> = BTreeMap::new();
    for service in services {
        match Grant::parse(service) {
            Some(grant) => by_namespace
                .entry(grant.namespace().to_string())
                .or_default()
                .push(grant),
            // Unreachable from a validated configuration: `validate_services` refuses a name that
            // does not parse. Reachable from a `Config` built in a test, where silently ignoring it
            // would make that test lie.
            None => tracing::warn!(
                service = %service,
                "a configured service is not a call name and is ignored; this should have been \
                 refused when the configuration was validated"
            ),
        }
    }

    // The KV storages this backend may reach, and the verbs it may use on each. Built first because
    // there is **one** `kv` namespace per registry: a second install would replace the first, so a
    // backend granted two storages has to find both in one map.
    let mut reachable: BTreeMap<String, Arc<dyn volucer_kv::Store>> = BTreeMap::new();
    if let Some(grants) = by_namespace.get("kv") {
        for grant in grants {
            // A verb-only grant (`kv.get`) names no storage, so it reaches every storage the
            // backend was granted — and if it named none, there is nothing to reach.
            let storage = grant.storage();
            match storage {
                Some(storage) => match stores.get(storage) {
                    Some(store) => {
                        reachable.insert(storage.to_string(), Arc::clone(store));
                    }
                    // Checked against the `[kv.*]` tables when the configuration was validated, so a
                    // miss here is a store that was not built rather than a name never checked.
                    // Skipping is right: installing the namespace without it would make the grant
                    // look honoured while every call was refused.
                    None => tracing::error!(
                        storage = %storage,
                        "a configured kv service has no store built for it; a worker asking for it \
                         will be refused, which should have been impossible"
                    ),
                },
                None => {
                    for (name, store) in stores {
                        reachable.insert(name.clone(), Arc::clone(store));
                    }
                }
            }
        }
        if !reachable.is_empty() {
            registry = registry.with_grants(
                KvNamespace::new(reachable).with_stats(Arc::clone(stats)),
                grants.clone(),
            );
        }
    }

    for (namespace, grants) in &by_namespace {
        match namespace.as_str() {
            // Already installed above, with its storages resolved.
            "kv" => {}
            "config" => registry = registry.with_grants(ConfigNamespace::new(config), grants.clone()),
            "workers" => {
                registry = registry.with_grants(
                    WorkersNamespace::new(Arc::clone(directory) as Arc<dyn PoolLookup>),
                    grants.clone(),
                )
            }
            // Installed from the built backend rather than from the configuration, for the reason the KV
            // arm skips a storage it cannot find: a worker granted a lock plane that could not be built
            // must be refused by name, not handed a namespace that answers every call with "no lock
            // backend configured" — which reads like a configuration mistake rather than the internal one
            // it would be. `Config::validate` refuses the grant in the first place, so this arm is only
            // reachable from a `Config` built in a test and never validated.
            "lock" => match locks {
                Some(locks) => {
                    registry = registry.with_grants(
                        LockNamespace::new(Arc::clone(locks)).with_stats(Arc::clone(stats)),
                        grants.clone(),
                    )
                }
                None => tracing::error!(
                    "a worker is granted the `lock` service but no lock backend was built; its calls \
                     will be refused, which should have been impossible"
                ),
            },
            "jobs" => match jobs {
                Some(jobs) => {
                    registry = registry
                        .with_grants(JobsNamespace::new(jobs.pipelines()), grants.clone())
                }
                None => tracing::error!(
                    "a worker is granted the `jobs` service but no queue was built; its calls will be \
                     refused, which should have been impossible"
                ),
            },
            // A registry built by a caller that has no sockets ? a test, or a deployment with no
            // WebSocket route ? refuses by name rather than installing a namespace over a registry
            // nobody fills. That is the same shape the lock and jobs arms take, and for the same
            // reason: "the server refused the call" is a worse message than "no registry was given".
            "websocket" => match connections {
                Some(connections) => {
                    // A worker backend may only reach connections of the sites whose endpoint names
                    // it; a process-wide registry would let one tenant drive another's clients.
                    let sites: Vec<String> = config
                        .sites
                        .iter()
                        .filter(|(_, site)| {
                            site.websockets
                                .as_ref()
                                .is_some_and(|websocket| websocket.backend == backend)
                        })
                        .map(|(name, _)| name.clone())
                        .collect();
                    registry = registry.with_grants(
                        WebSocketNamespace::for_sites(Arc::clone(connections), sites),
                        grants.clone(),
                    )
                }
                None => tracing::error!(
                    "a worker is granted the `websocket` service but no registry was installed; its \
                     calls will be refused, which means the front-end built no WebSocket route"
                ),
            },
            other => {
                tracing::warn!(
                    service = %other,
                    "a configured service has no implementation and is ignored; this should \
                     have been refused when the configuration was validated"
                );
            }
        }
    }

    if !registry.is_empty() {
        tracing::debug!(
            namespaces = ?registry.names(),
            "installing a call handler on this backend's workers"
        );
    }
    registry
}
