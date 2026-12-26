//! `[server.cache]`: the rules no single table can answer on its own.
//!
//! Separate from `validate` only because it is long; the two are one rule set and are always called
//! together. Everything here is a *refusal*, not a warning: a cache that starts with a configuration
//! it cannot honour is worse than one that does not start, because the failure is a response served
//! to the wrong client rather than a message in a log.
//!
//! What is deliberately a warning instead lives in [`crate::cache::ResolvedSiteCache::unreachable_rules`]:
//! a rule no request can reach is harmless — the deployment caches what the earlier rule says — and
//! refusing it would reject a file whose intended behaviour is unambiguous.

use super::*;
use crate::cache::{CachePools, SiteCache, CACHE_MIN_SHARDS, DEFAULT_POOL_NAME};

impl Config {
    /// The cache's own rules.
    ///
    /// Runs last among the per-family checks, and it is the one that resolves the whole cache:
    /// [`SiteCache::from_config`] compiles every rule of every site, so a bad selector is refused
    /// with the path it was written at rather than discovered on the first request that matches it.
    /// `check` and `serve` both build the same value, so what a report says and what a listener
    /// stores cannot disagree.
    pub(super) fn validate_cache(&self) -> Result<()> {
        let cache = &self.server.cache;
        if cache.scope.is_some() {
            self.validate_cache_scope()?;
        }
        if !cache.enabled {
            // A table that is switched off still has to be *readable* as the deployment's intentions,
            // but nothing in it can hurt: nothing is allocated and nothing is stored. Reporting a
            // mistake here would make `enabled = false` a thing an operator cannot write their next
            // change behind, so only the checks that would refuse a *starting* server are skipped —
            // and the site-only keys are caught before a type is built at all.
            return Ok(());
        }

        // The two bounds that cannot be zero. `max_object_bytes = 0` would mean "a cache that may
        // store nothing", which `enabled = false` already says; `max_bytes = 0` is the same statement
        // one level up. Both are refused rather than read as "unlimited", because the reading that
        // fails dangerously here is the one that turns a bound into an omission.
        if cache.max_bytes.is_zero() {
            return Err(Error::Config(
                "server.cache.max_bytes is 0, so the cache could hold nothing; give it a bound such \
                 as \"256MiB\", or set server.cache.enabled = false and allocate nothing at all"
                    .to_string(),
            ));
        }
        if cache.max_object_bytes.is_zero() {
            return Err(Error::Config(
                "server.cache.max_object_bytes is 0, so no response could ever be stored; give it a \
                 bound such as \"2MiB\", or set server.cache.enabled = false"
                    .to_string(),
            ));
        }
        // An object bound above the pool bound is a setting that can never apply: no single response
        // could both fit the object limit and fit the pool. Refused rather than silently narrowed,
        // because an operator who wrote `max_object_bytes = "8MiB"` for a 4 MiB pool meant to raise
        // the pool.
        if cache.max_object_bytes > cache.max_bytes {
            return Err(Error::Config(format!(
                "server.cache.max_object_bytes ({} bytes) is larger than server.cache.max_bytes ({} \
                 bytes), so the object bound could never be reached; raise max_bytes, or lower the \
                 object bound",
                cache.max_object_bytes.as_u64(),
                cache.max_bytes.as_u64()
            )));
        }
        // `lock_wait = "0s"` is accepted and is not a mistake: it is how a deployment says "never
        // wait for another request's fill", which turns off the collapse half of the cache while the
        // cache itself keeps running. Nothing else in the file can express that, so there is no rule
        // to state here.
        if cache.max_ttl.is_zero() {
            return Err(Error::Config(
                "server.cache.max_ttl is 0, so no entry could have a lifetime; write a ceiling such \
                 as \"365d\", or remove the key to keep the default"
                    .to_string(),
            ));
        }
        if cache.default_ttl > cache.max_ttl {
            return Err(Error::Config(format!(
                "server.cache.default_ttl ({}) is longer than server.cache.max_ttl ({}), so every \
                 entry would be capped below the lifetime the file states; raise max_ttl, or lower \
                 default_ttl",
                cache.default_ttl, cache.max_ttl
            )));
        }
        if let Some(negative) = cache.negative_ttl {
            if negative > cache.max_ttl {
                return Err(Error::Config(format!(
                    "server.cache.negative_ttl ({negative}) is longer than server.cache.max_ttl \
                     ({})",
                    cache.max_ttl
                )));
            }
        }

        self.validate_cache_pools()?;
        self.validate_cache_epoch()?;

        // Every site's cache, resolved and compiled. This is one pass over the rule lists of the
        // deployment and of every site, and it is the place a bad selector, an empty name or an
        // unreachable status set is refused — with the configuration path it was written at.
        //
        // A pool no site names, and a rule no request can reach, are *not* refusals: the file is
        // unambiguous, and a pool written one commit before the site that uses it is a normal
        // intermediate state. `volucer check` reports both.
        SiteCache::from_config(self).map_err(Error::Config)?;

        Ok(())
    }

    /// The scope rules: `"shared"` is a shared-memory pool under prefork on Linux, and the key
    /// itself is refused outside a multi-process deployment where it would have nothing to decide.
    fn validate_cache_scope(&self) -> Result<()> {
        let cache = &self.server.cache;
        let prefork = self
            .backends
            .values()
            .any(|backend| matches!(backend, BackendConfig::EmbeddedPrefork(_)));
        match (cache.scope(), prefork) {
            (CacheScope::Worker, true) => Ok(()),
            (CacheScope::Shared, true) => self.validate_shared_scope(),
            (_, false) => Err(Error::Config(
                "server.cache.scope is only meaningful beside an embedded_prefork backend, where \
                 there is more than one process to share or not share a cache with; remove the key"
                    .to_string(),
            )),
        }
    }

    /// What a shared pool needs: the memory driver, and a platform with a process-shared mutex.
    ///
    /// **Memory only, because a disk pool cannot be shared this way and does not need to be.** The
    /// disk driver already gives every worker its own directory; putting one directory behind two
    /// processes is what its exclusive lock exists to refuse.
    fn validate_shared_scope(&self) -> Result<()> {
        let cache = &self.server.cache;

        // The shared region is a memfd mapping with robust process-shared pthread mutexes inside
        // it, so an operating system without those has nothing to build it from.
        if !cfg!(target_os = "linux") {
            return Err(Error::Config(
                "server.cache.scope = \"shared\" needs a Linux shared-memory region (memfd plus \
                 robust process-shared mutexes); this build cannot serve it. Use scope = \"worker\" \
                 (the default), or run on Linux"
                    .to_string(),
            ));
        }

        // A shared region has one invalidation counter inside it, so a remote epoch would be a
        // second, contradictory answer to the same question.
        if cache.epoch.driver.is_shared() {
            return Err(Error::Config(
                "server.cache.scope = \"shared\" and server.cache.epoch.driver = \"redis\" cannot \
                 both be set: a shared pool's invalidation counter already lives in the shared \
                 memory every worker maps. Leave epoch.driver as \"local\", or use scope = \"worker\""
                    .to_string(),
            ));
        }

        let default_driver = cache.driver;
        if default_driver.is_disk() {
            return Err(Error::Config(
                "server.cache.scope = \"shared\" needs driver = \"memory\": a disk pool already \
                 gives each worker its own directory under path, and one directory cannot be \
                 shared. Use scope = \"worker\", or driver = \"memory\""
                    .to_string(),
            ));
        }
        for (name, pool) in &cache.pools {
            let resolved = pool.resolved_against(cache);
            if resolved.driver.unwrap_or(default_driver).is_disk() {
                return Err(Error::Config(format!(
                    "server.cache.pools.{name} uses driver = \"disk\" under \
                     server.cache.scope = \"shared\", which needs driver = \"memory\": a disk pool \
                     already gives each worker its own directory under path. Use scope = \"worker\", \
                     or driver = \"memory\""
                )));
            }
        }
        Ok(())
    }

    /// The shared-epoch rules: what it needs, and why a zero refresh would defeat the point.
    fn validate_cache_epoch(&self) -> Result<()> {
        let cache = &self.server.cache;
        let epoch = &cache.epoch;

        if !epoch.driver.is_shared() {
            return Ok(());
        }

        #[cfg(not(feature = "redis"))]
        return Err(Error::Config(
            "server.cache.epoch.driver is \"redis\", which needs the Redis client this build does \
             not have; rebuild with --features redis, or set driver = \"local\" and purge every \
             instance"
                .to_string(),
        ));

        #[cfg(feature = "redis")]
        {
            let Some(url) = epoch.url.as_deref() else {
                return Err(Error::Config(
                    "server.cache.epoch.driver is \"redis\" but no url is stated, so there is \
                     nothing to connect to; add url = \"redis://127.0.0.1:6379\""
                        .to_string(),
                ));
            };
            super::services::validate_redis("server.cache.epoch", url, epoch.pool_size)?;
            if epoch.refresh.is_zero() {
                return Err(Error::Config(
                    "server.cache.epoch.refresh is \"0s\", which would read the shared counter on \
                     every cache hit — a network round trip in front of every served byte. Use a \
                     value such as \"1s\", which is the visibility window a purge costs"
                        .to_string(),
                ));
            }
            if epoch.key_prefix.trim().is_empty() {
                return Err(Error::Config(
                    "server.cache.epoch.key_prefix is empty, so the epoch key would be the bare \
                     \"epoch\" and could collide with another deployment's; remove the key to use \
                     the default"
                        .to_string(),
                ));
            }
            if epoch.key_prefix.chars().any(char::is_whitespace) {
                return Err(Error::Config(
                    "server.cache.epoch.key_prefix contains whitespace, which Redis permits in a \
                     key and a `SCAN MATCH` pattern reads literally; use a prefix of printable \
                     characters"
                        .to_string(),
                ));
            }
            Ok(())
        }
    }

    /// The pool table: names, bounds, paths, and the shard budget.
    fn validate_cache_pools(&self) -> Result<()> {
        let cache = &self.server.cache;

        // A pool named `default` would be one name for two tables: the table `[server.cache]` *is*,
        // and one beside it. Refused by name rather than left to resolution order.
        if cache.pools.contains_key(DEFAULT_POOL_NAME) {
            return Err(Error::Config(format!(
                "server.cache.pools.{DEFAULT_POOL_NAME} collides with the default pool, which is \
                 [server.cache] itself; rename it, or move those keys into [server.cache]"
            )));
        }

        for (name, pool) in &cache.pools {
            if name.trim().is_empty() {
                return Err(Error::Config(
                    "server.cache.pools contains a pool with an empty name".to_string(),
                ));
            }
            let resolved = pool.resolved_against(cache);
            let bound = resolved.max_bytes.unwrap_or(cache.max_bytes);
            let object = resolved.max_object_bytes.unwrap_or(cache.max_object_bytes);
            if bound.is_zero() {
                return Err(Error::Config(format!(
                    "server.cache.pools.{name}.max_bytes is 0, so this pool could hold nothing; give \
                     it a bound, or remove the pool and let its sites use the default one"
                )));
            }
            if object.is_zero() {
                return Err(Error::Config(format!(
                    "server.cache.pools.{name}.max_object_bytes is 0, so no response could ever be \
                     stored in this pool"
                )));
            }
            if object > bound {
                return Err(Error::Config(format!(
                    "server.cache.pools.{name}.max_object_bytes ({} bytes) is larger than \
                     max_bytes ({} bytes), so the object bound could never be reached",
                    object.as_u64(),
                    bound.as_u64()
                )));
            }
            validate_cache_pool_path(cache, &format!("server.cache.pools.{name}"), &resolved)?;
        }
        let default = cache.default_pool();
        validate_cache_pool_path(cache, "server.cache", &default)?;

        // A site naming a pool nobody declared would be a request path reaching for a store that was
        // never built. Refused with both candidate readings named, because the two mistakes — a typo,
        // and a pool written but not declared — are indistinguishable from the site's own line.
        let declared: Vec<&str> = std::iter::once(DEFAULT_POOL_NAME)
            .chain(cache.pools.keys().map(String::as_str))
            .collect();
        for (name, site) in &self.sites {
            let Some(pool) = site.cache.as_ref().and_then(|cache| cache.pool.as_deref()) else {
                continue;
            };
            if !declared.contains(&pool) {
                return Err(Error::Config(format!(
                    "sites.{name}.cache.pool is {pool:?}, which is not a declared pool; the pools \
                     are {} — declare it with [server.cache.pools.{pool}], or name one of them",
                    declared
                        .iter()
                        .map(|pool| format!("{pool:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }

        // The shard budget divides evenly across the pools, so the total is a property of the file
        // rather than of the machine. When there are more pools than the budget every pool still
        // gets at least one shard, which makes the total exceed it — stated rather than refused,
        // because a pool with no shard caches nothing and that is not a configuration this server
        // should run.
        let pools = CachePools::plan(cache, &self.sites);
        if pools.len() > crate::cache::CACHE_SHARD_BUDGET && CACHE_MIN_SHARDS > 0 {
            tracing::debug!(
                pools = pools.len(),
                shards = pools.total_shards(),
                "more cache pools than shards in the budget; each pool still gets at least one"
            );
        }

        Ok(())
    }
}

/// A pool's disk path: required for `disk`, refused for `memory`.
fn validate_cache_pool_path(
    cache: &CacheConfig,
    label: &str,
    pool: &CachePoolConfig,
) -> Result<()> {
    let driver = pool.driver.unwrap_or(cache.driver);
    if driver.is_disk() {
        let path = pool
            .path
            .as_ref()
            .filter(|path| !path.as_os_str().is_empty());
        if path.is_none() {
            return Err(Error::Config(format!(
                "{label}.driver is \"disk\" but no path is stated, so there is nowhere to store \
                 entries; add path = \"var/cache/http\", or use driver = \"memory\""
            )));
        }
    } else if pool.path.is_some() {
        return Err(Error::Config(format!(
            "{label}.path is stated while driver is \"memory\", which stores entries in this \
             process's heap; either add driver = \"disk\" to that table, or remove path"
        )));
    }
    Ok(())
}
