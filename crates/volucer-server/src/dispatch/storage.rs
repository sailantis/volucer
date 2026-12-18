use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use volucer_core::config::{Config, KvStorageConfig, LockConfig};

use crate::error::{Result, ServerError};
/// Build every configured storage, once.
///
/// The name in the map is the name a call uses — `kv.<name>` — and the `Arc` is what lets two backends
/// granted the same storage share one map. A per-backend copy would be a cache that is correct and
/// useless: both backends would work perfectly and see nothing of each other's writes.
///
/// **Fallible, and the one driver that can fail is why.** A Redis that cannot be reached is a startup
/// failure, exactly as an unreachable worker command is, rather than a 500 on the first request that reads
/// a cache. The worker pool follows the same rule for the same reason: a misconfiguration belongs where the
/// configuration is read.
pub(super) fn build_stores(
    config: &Config,
    config_dir: &Path,
) -> Result<BTreeMap<String, Arc<dyn volucer_kv::Store>>> {
    let mut stores: BTreeMap<String, Arc<dyn volucer_kv::Store>> = BTreeMap::new();
    for (name, storage) in &config.kv {
        let store: Arc<dyn volucer_kv::Store> = match storage {
            KvStorageConfig::Memory(memory) => {
                Arc::new(volucer_kv::MemoryStore::with_max_bytes(memory.max_bytes))
            }
            // Opened here rather than lazily on the first call, for the reason the Redis arm
            // connects here: a directory that cannot be created is a startup failure rather than a
            // cache where every `get` is a miss and nothing reports why. `open` also does the one
            // full walk this driver ever does, so the bound is right from the first insert — and it
            // removes what the previous run left expired.
            KvStorageConfig::File(file) => {
                let path = volucer_core::config::resolve_kv_path(&file.path, config_dir);
                let store = volucer_kv::FileStore::open(&path, file.max_bytes).map_err(|err| {
                    ServerError::Misconfigured {
                        backend: format!("kv.{name}"),
                        reason: err.to_string(),
                    }
                })?;
                Arc::new(store)
            }
            #[cfg(feature = "redis")]
            KvStorageConfig::Redis(redis) => {
                // Built here rather than per backend, so two backends granted the same storage share one
                // pool. A per-backend pool would be `pool_size` connections *per backend* — 160 sockets for
                // ten backends — and would still be correct, which is why nothing else would notice.
                let store = volucer_kv::RedisStore::connect(&redis.url, redis.pool_size, name)
                    .map_err(|err| ServerError::Misconfigured {
                        backend: format!("kv.{name}"),
                        reason: err.to_string(),
                    })?;
                Arc::new(store)
            }
        };
        tracing::info!(
            storage = %name,
            driver = %storage.driver(),
            "kv storage ready"
        );
        stores.insert(name.clone(), store);
    }
    Ok(stores)
}

/// Build the lock backend, once.
///
/// # Why this is not a map like `build_stores`
///
/// A lock is named by its **resource**, so one deployment has one lock namespace and there is nothing for
/// a second backend to mean: two of them would not see each other's locks, and two processes locked on
/// `"pdf:create"` through different ones would both believe they were inside the section. `[lock]` is a
/// single table for that reason, and this returns a single backend for the same one.
///
/// Falls back to [`volucer_lock::MemoryLocks`] when no `[lock]` table is configured — but the caller only
/// uses the result for backends that were *granted* `lock`, and `Config::validate` refuses that grant
/// without a table. So the fallback is for a `Config` built in a test and never validated, and it is the
/// memory driver rather than a refusal because a test wanting to exercise a lock namespace should not
/// have to write a `[lock]` table to do it.
pub(super) fn build_locks(config: &Config) -> Result<Option<Arc<dyn volucer_lock::Locks>>> {
    let Some(lock) = &config.lock else {
        return Ok(None);
    };

    let locks: Arc<dyn volucer_lock::Locks> = match lock {
        LockConfig::Memory(_) => Arc::new(volucer_lock::MemoryLocks::new()),
        #[cfg(feature = "redis")]
        LockConfig::Redis(redis) => {
            // Built here rather than lazily on the first acquisition: an unreachable server is a startup
            // failure, exactly as it is for a KV storage, rather than a 500 on the first request that
            // needs a lock — and `connect` is what `PING`s to find out.
            let locks = volucer_lock::RedisLocks::connect(
                &redis.url,
                redis.pool_size,
                redis.read_timeout.as_duration(),
            )
            .map_err(|err| ServerError::Misconfigured {
                backend: "lock".to_string(),
                reason: err.to_string(),
            })?;
            Arc::new(locks)
        }
    };
    tracing::info!(driver = %lock.driver(), "lock backend ready");
    Ok(Some(locks))
}
