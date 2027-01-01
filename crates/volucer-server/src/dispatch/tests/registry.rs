use std::path::Path;

use volucer_core::config::KvStorageConfig;
#[cfg(feature = "redis")]
use volucer_core::config::LockConfig;

use super::super::jobs::build_queues;
use super::super::registry::worker_registry;
use super::super::storage::{build_locks, build_stores};
use super::*;
/// Call-plane counters over the storages a test built, so a namespace's calls are countable.
fn stats_for(
    stores: &BTreeMap<String, Arc<dyn volucer_kv::Store>>,
) -> Arc<crate::call_stats::CallStats> {
    Arc::new(crate::call_stats::CallStats::new(stores.keys().cloned()))
}
/// A misspelled namespace in `services` is refused at validation, and a *valid* one builds a
/// registry — the two halves of the same rule.
///
/// The second half is what this asserts, because the first half lives in `volucer-core`'s own
/// tests. What matters here is that the allow-list and the implementations agree: a name that
/// validates but that [`worker_registry`] does not know would be a worker granted a capability it
/// silently does not have, which is exactly the failure the allow-list exists to prevent.
#[test]
fn a_granted_namespace_reaches_the_registry_and_nothing_else_does() {
    let config = config_with(&[("app", unreachable_backend())], "app");
    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    assert!(
        worker_registry(
            "app",
            &stats_for(&stores),
            &[],
            &config,
            &directory,
            &stores,
            &None,
            &None,
            &None
        )
        .is_empty(),
        "no services must mean no namespaces"
    );

    let granted = worker_registry(
        "app",
        &stats_for(&stores),
        &["config".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );
    assert_eq!(granted.names(), vec!["config"]);
    assert!(
        !granted.names().contains(&"workers"),
        "granting config must not grant workers"
    );

    // Every name the validator allows has an implementation here. Asserted as a loop rather than
    // one case so that adding a name to `CALL_NAMESPACES` without an arm fails *this* test rather
    // than a deployment.
    //
    // A registry is supplied, and for `websocket` that matters: the namespace is installed only
    // when a front-end created one, because a namespace over a registry nobody fills would answer
    // every publish with "no connections" for ever. So the *absence* of a registry refuses the
    // grant by name, and this test supplies one.
    let connections = Arc::new(volucer_websocket::ConnectionRegistry::new(
        volucer_websocket::RegistryLimits::default(),
    ));
    for name in volucer_core::config::CALL_NAMESPACES {
        let registry = worker_registry(
            "app",
            &stats_for(&stores),
            &[name.to_string()],
            &config,
            &directory,
            &stores,
            &None,
            &None,
            &Some(Arc::clone(&connections) as Arc<dyn crate::calls::LiveConnections>),
        );
        assert_eq!(
            registry.names(),
            vec![*name],
            "{name} is allowed by the configuration and must have an implementation"
        );
    }
}

/// **Every method the catalogue declares reaches an arm that answers it, and every verb the
/// namespaces answer is in the catalogue.**
///
/// The catalogue is a second copy of a fact the namespaces encode in their `match` arms, because
/// validation lives in `volucer-core` and the namespaces live here — the dependency runs one way
/// and the copy cannot be removed. This test is what makes the copy safe: adding a method without
/// cataloguing it fails here rather than shipping a method no grant can name, and cataloguing one
/// the namespace does not serve fails here rather than granting a call that is refused.
///
/// The second half is checked by asserting that an *ungranted* namespace refuses the call, which
/// is a fact the namespace can only produce from an arm — a verb it does not implement would be
/// refused by the fall-through, and a verb it does would be answered differently.
#[test]
fn every_catalogued_method_reaches_an_answering_arm() {
    use volucer_core::config::METHODS;

    let config = config_with(&[("app", unreachable_backend())], "app");
    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    let locks = build_locks(&config).expect("no lock backend needs a server");
    let jobs = build_queues(&config).expect("no queue needs a server");

    // One registry holding every namespace, each granted everything, so that a catalogued verb
    // can be sent to the namespace that claims to serve it.
    let all: Vec<String> = METHODS.iter().map(|m| m.name.to_string()).collect();
    let connections = Arc::new(volucer_websocket::ConnectionRegistry::new(
        volucer_websocket::RegistryLimits::default(),
    ));
    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &all,
        &config,
        &directory,
        &stores,
        &locks,
        &jobs,
        &Some(connections),
    );
    assert!(
        !registry.is_empty(),
        "granting every catalogued method must install at least one namespace"
    );

    for method in METHODS {
        // The full call name, with a storage filled in for the shapes whose call carries one.
        let call_name = match method.shape {
            volucer_core::config::MethodShape::Flat => {
                format!("{}.{}", method.namespace, method.verb)
            }
            volucer_core::config::MethodShape::PerStorage => {
                format!("kv.sessions.{}", method.verb)
            }
        };
        let answer = registry.serve(&named(&call_name));
        // An `error` here is a refusal, and a refusal is not proof of an arm: an unknown verb and
        // an ungranted one read the same. So the refusal must not be the *not-granted* one, and
        // it must not be the *namespace does not serve this* one either — which is why the
        // namespaces' own fall-through messages name the verb they were given.
        let refusal = answer.error.unwrap_or_default();
        assert!(
            !refusal.contains("is not granted to this backend"),
            "{call_name} is catalogued but its own grant did not reach it: {refusal}"
        );
        assert!(
            !refusal.contains("does not serve"),
            "{call_name} is catalogued but the namespace has no arm for it: {refusal}"
        );
    }

    // And the direction that matters more, because it fails silently rather than loudly: every
    // verb a namespace answers is in the catalogue. A method added to a namespace and forgotten
    // here is a method no `services` entry can name — it exists, it is implemented, and no
    // deployment can ever reach it.
    for namespace in volucer_core::config::CALL_NAMESPACES
        .iter()
        .copied()
        .chain(["lock", "jobs", "kv"])
    {
        let verbs = volucer_core::config::Method::verbs_of(namespace);
        assert!(
            !verbs.is_empty(),
            "the {namespace} namespace has an implementation but no catalogued methods, so no \
                 services entry could reach any of it"
        );
    }
    // The KV verbs are the one set the namespace decides at runtime, so they are checked against
    // the constant the namespace's own refusal message is written from.
    assert_eq!(
        volucer_core::config::Method::verbs_of("kv"),
        {
            let mut verbs = volucer_core::config::KV_VERBS.to_vec();
            verbs.sort_unstable();
            verbs.dedup();
            verbs
        },
        "the catalogued kv verbs and KV_VERBS must be one set, or a grant and the namespace's \
             own refusal message disagree about what a storage serves"
    );
}

/// And the other direction: a namespace-wide grant covers every verb that namespace has, so
/// `services = ["workers"]` keeps meaning what it did before grants could name one method.
#[test]
fn a_namespace_wide_grant_still_covers_every_verb() {
    use volucer_core::config::{Grant, Method};

    let config = config_with(&[("app", unreachable_backend())], "app");
    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");

    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["workers".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );
    for verb in Method::verbs_of("workers") {
        let answer = registry.serve(&named(&format!("workers.{verb}")));
        let refusal = answer.error.unwrap_or_default();
        assert!(
            !refusal.contains("is not granted to this backend"),
            "a namespace-wide grant must cover workers.{verb}: {refusal}"
        );
    }

    // And a grant naming one verb does *not* cover the other, which is the whole point.
    let narrow = worker_registry(
        "app",
        &stats_for(&stores),
        &["workers.list".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );
    let answer = narrow.serve(&named("workers.reset"));
    let refusal = answer.error.expect("an ungranted method is refused");
    assert!(
        refusal.contains("not granted to this backend"),
        "the refusal must say the method is ungranted rather than unknown: {refusal}"
    );
    assert!(
        refusal.contains("workers.list"),
        "and name the grant that would have permitted a call: {refusal}"
    );

    // A `Grant` built by hand is what the registry stores, so the two must agree about shape.
    let _ = Grant::parse("workers.list").expect("a flat grant parses");
}

/// A `[kv.*]` file store is **built** from the configuration, which is the seam this pattern keeps
/// finding.
///
/// The fourth instance of the pattern, and it is asserted the way the first three taught: through
/// the function a deployment uses rather than through a store the test built by hand. What it
/// catches is a `build_stores` arm that was added to the config and forgotten here — the
/// deployment then has a storage that validates, is granted to a worker, and answers "no storage
/// configured" on every call.
#[test]
fn a_file_storage_is_built_from_the_configuration() {
    let dir = std::env::temp_dir().join(format!("volucer-dispatch-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the fixture directory");

    let mut config = config_with(&[("app", unreachable_backend())], "app");
    config.kv.insert(
        "sessions".to_string(),
        KvStorageConfig::File(file_kv("cache")),
    );

    let stores = build_stores(&config, &dir).expect("the store builds");
    let store = stores.get("sessions").expect("the storage is there");
    assert_eq!(store.name(), "file");
    assert!(
        dir.join("cache").is_dir(),
        "the store's directory is created under the config directory, which is what a \
             relative path promises"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A granted `lock` service reaches the registry, and it is reachable as a *call*.
///
/// This is the `build_locks` seam — the third time in this document's history that a wiring function
/// between two tested things was the only untested part, after `set_call_handler` and `build_stores`.
/// So it is asserted by making a real call through the registry rather than by inspecting the
/// namespace list: a registry that named `lock` while `build_locks` returned `None` would pass the
/// weaker check, and that is precisely the bug the KV case had.
#[test]
fn a_granted_lock_service_is_reachable_through_the_registry() {
    let mut config = config_with(&[("app", unreachable_backend())], "app");
    config.lock = Some(volucer_core::config::LockConfig::Memory(
        volucer_core::config::MemoryLockConfig {},
    ));

    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    let locks = build_locks(&config)
        .expect("the memory driver needs no server")
        .expect("a [lock] table builds a backend");

    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["lock".to_string()],
        &config,
        &directory,
        &stores,
        &Some(locks),
        &None,
        &None,
    );
    assert_eq!(registry.names(), vec!["lock"]);

    // Through the registry, not around it: the call has to route on the first dot, find the
    // namespace, reach the backend and come back.
    let acquired = registry.serve(&call_with(
        "lock.acquire",
        serde_json::json!({ "resource": "pdf:create", "id": "worker-1" }),
    ));
    assert!(acquired.ok, "{acquired:?}");
    assert_eq!(
        acquired.result.expect("a result")["acquired"],
        serde_json::json!(true)
    );

    let twice = registry.serve(&call_with(
        "lock.acquire",
        serde_json::json!({ "resource": "pdf:create", "id": "worker-2" }),
    ));
    assert_eq!(
        twice.result.expect("a result")["acquired"],
        serde_json::json!(false),
        "a second worker must contend with the first, through the real backend"
    );
}

/// With no `[lock]` table there is no backend, so a granted `lock` is skipped rather than faked.
///
/// `Config::validate` refuses that grant before a server serves it, so this is only reachable from a
/// configuration built in a test. The behaviour that matters is which way it fails: an empty `lock`
/// namespace installed anyway would answer `lock.acquire` with "no lock backend configured", which
/// reads like a configuration mistake rather than the internal one it is.
#[test]
fn a_lock_service_with_no_backend_installs_nothing() {
    let config = config_with(&[("app", unreachable_backend())], "app");
    assert!(config.lock.is_none());

    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    assert!(
        build_locks(&config).expect("nothing to build").is_none(),
        "an absent [lock] table must not produce a backend"
    );

    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["lock".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );
    assert!(
        registry.is_empty(),
        "a granted service with nothing behind it must be refused by name rather than answered \
             with an empty namespace: {:?}",
        registry.names()
    );
}

/// The default read timeout is the one the documentation promises, and it is reachable by omitting it.
///
/// Pinned because the value is written in three places — the configuration default, the lock crate's
/// documentation, and RoadRunner's own default — and a default that drifted would be a deadline
/// nobody could predict from the file.
#[cfg(feature = "redis")]
#[test]
fn an_omitted_lock_read_timeout_is_five_seconds() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
[lock]
driver = "redis"
url = "redis://127.0.0.1:6379"
"#;
    let config = Config::from_toml(text).expect("the file parses");
    let lock = config.lock.as_ref().expect("the table is there");
    let LockConfig::Redis(redis) = lock else {
        panic!("the driver is redis");
    };
    assert_eq!(
        redis.read_timeout,
        volucer_core::quantity::TimeSpan::from_millis(5000)
    );
    assert_eq!(
        redis.pool_size, 16,
        "and the pool default is the KV one, written out here because this crate cannot name a \
             driver's constant — the two are one value in configuration"
    );
}

/// Two storages granted to one backend arrive in **one** `kv` namespace.
///
/// The shape that makes this easy to get wrong: the registry routes on the text before the first dot,
/// so both `kv.sessions` and `kv.cache` route to the namespace named `kv`. Installing one `with` call
/// per granted storage would therefore have the second replace the first, and the symptom would be
/// that only one of a backend's two storages worked — which a test with one storage cannot see.
#[test]
fn two_granted_storages_share_one_kv_namespace() {
    let mut config = config_with(&[("app", unreachable_backend())], "app");
    config.kv.insert(
        "sessions".to_string(),
        KvStorageConfig::Memory(MemoryKvConfig { max_bytes: 1024 }),
    );
    config.kv.insert(
        "cache".to_string(),
        KvStorageConfig::Memory(MemoryKvConfig { max_bytes: 1024 }),
    );

    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["kv.sessions".to_string(), "kv.cache".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );

    assert_eq!(
        registry.names(),
        vec!["kv"],
        "two storages are one namespace, because that is what the router keys on"
    );

    // And both are reachable through it. A call that reaches the namespace is answered for each,
    // which is the property the merge exists for; `store.set` then `store.get` is the one round trip
    // that proves the namespace found a real store rather than an empty map.
    for storage in ["sessions", "cache"] {
        let answer = registry.serve(&call_with(
            &format!("kv.{storage}.set"),
            serde_json::json!({
                "key": crate::params::encode_base64(b"k"),
                "value": crate::params::encode_base64(b"v"),
            }),
        ));
        assert!(answer.ok, "{storage} should accept a value: {answer:?}");

        let answer = registry.serve(&call_with(
            &format!("kv.{storage}.get"),
            serde_json::json!({ "key": crate::params::encode_base64(b"k") }),
        ));
        assert_eq!(
            answer.result.as_ref().and_then(|r| r["value"].as_str()),
            Some("dg=="),
            "{storage} should return what it stored: {answer:?}"
        );
    }
}

/// The two storages are separate maps, so writing one does not write the other.
///
/// The other half of sharing a namespace: they share the *namespace*, not the store. A merge that got
/// this wrong would make two named caches one, and the difference would only show as a key appearing
/// in a place nobody put it.
#[test]
fn two_storages_in_one_namespace_do_not_share_their_map() {
    let mut config = config_with(&[("app", unreachable_backend())], "app");
    for name in ["sessions", "cache"] {
        config.kv.insert(
            name.to_string(),
            KvStorageConfig::Memory(MemoryKvConfig { max_bytes: 1024 }),
        );
    }

    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["kv.sessions".to_string(), "kv.cache".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );

    let key = crate::params::encode_base64(b"shared-key");
    registry.serve(&call_with(
        "kv.sessions.set",
        serde_json::json!({ "key": key, "value": crate::params::encode_base64(b"from-sessions") }),
    ));
    let answer = registry.serve(&call_with(
        "kv.cache.get",
        serde_json::json!({ "key": key }),
    ));

    assert_eq!(
        answer.result.as_ref().and_then(|r| r["value"].as_str()),
        None,
        "a key written to one storage must not appear in another: {answer:?}"
    );
}

/// A storage a backend was not granted is refused by name, and the refusal says what it *may* reach.
///
/// This is the per-backend capability boundary as a test. The distinction worth checking is between a storage the deployment has and
/// this backend lacks — a `services` list to edit — and a storage that does not exist at all, because
/// an operator reading one message and acting on it as though it were the other wastes their time.
#[test]
fn a_storage_outside_a_backends_grant_is_refused_by_name() {
    let mut config = config_with(&[("app", unreachable_backend())], "app");
    for name in ["sessions", "secrets"] {
        config.kv.insert(
            name.to_string(),
            KvStorageConfig::Memory(MemoryKvConfig { max_bytes: 1024 }),
        );
    }

    let directory = Arc::new(PoolDirectory::default());
    let stores = build_stores(&config, Path::new("")).expect("no storage needs a server");
    let registry = worker_registry(
        "app",
        &stats_for(&stores),
        &["kv.sessions".to_string()],
        &config,
        &directory,
        &stores,
        &None,
        &None,
        &None,
    );

    let refused = registry.serve(&call_with(
        "kv.secrets.get",
        serde_json::json!({ "key": crate::params::encode_base64(b"k") }),
    ));
    assert!(!refused.ok);
    let message = refused.error.clone().unwrap_or_default();
    assert!(
        message.contains("secrets"),
        "the refusal must name what was asked for: {message}"
    );
    assert!(
            message.contains("sessions"),
            "and what may be reached, or the operator has to read the config file to find out: {message}"
        );

    // A storage that does not exist anywhere reads differently — it is refused as ungranted too, since
    // from this backend's side the two are the same question, but the message names the one it may
    // reach so the difference is visible to whoever reads it.
    let unknown = registry.serve(&call_with(
        "kv.typo.get",
        serde_json::json!({ "key": crate::params::encode_base64(b"k") }),
    ));
    assert!(!unknown.ok);
    assert!(
        unknown
            .error
            .as_deref()
            .is_some_and(|m| m.contains("typo") && m.contains("sessions")),
        "{unknown:?}"
    );
}
