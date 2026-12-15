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
use crate::config::cache::DEFAULT_CACHE_REDIS_POOL_SIZE;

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
        self.validate_cache_shared()?;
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

    /// Every key `driver = "redis"` needs, and every key it makes pointless.
    ///
    /// Three refusals, each of which would otherwise be a cache that starts and does not work:
    ///
    /// - a shared pool with no `url` has nothing to connect to;
    /// - a `url` beside `driver = "memory"` is a client nobody constructs, and left silent it is an
    ///   operator who believes the cache is in Redis;
    /// - a `url` that carries a password over `redis://` is a credential on the wire, which every other
    ///   Redis table in this tree already refuses.
    ///
    /// `max_bytes` and `eviction` beside a shared driver are **not** refused. They are reported by
    /// `check` as keys the server owns instead, because an operator may be writing one file that names
    /// either driver, and a refusal would make that file un-editable rather than informative.
    fn validate_cache_shared(&self) -> Result<()> {
        let cache = &self.server.cache;

        // **The stray-key check reads the raw table, not a resolved pool.** `default_pool()` fills the
        // inherited defaults in, so a resolved pool always looks as though `pool_size` was written —
        // which made every ordinary memory pool refuse itself. What this needs is "did the file say
        // it", and that is only answerable before resolution.
        if !cache.driver.is_shared() {
            for (key, stated) in [
                ("url", cache.url.is_some()),
                ("pool_size", cache.pool_size.is_some()),
                ("read_timeout", cache.read_timeout.is_some()),
                ("key_prefix", cache.key_prefix.is_some()),
            ] {
                if stated {
                    return Err(Error::Config(format!(
                        "server.cache.{key} is stated while driver is \"memory\", which has no server \
                         to reach; either add driver = \"redis\" to this table, or remove it"
                    )));
                }
            }
        }
        for (name, pool) in &cache.pools {
            // **The inherited driver, not the pool's own line.** A pool that states `key_prefix` and no
            // `driver` takes `[server.cache]`'s, so reading only `pool.driver` made every pool of a
            // shared deployment look like a heap — and refused the ordinary case of one `driver` line
            // at the top with several pools below it.
            let driver = pool.driver.unwrap_or(cache.driver);
            if driver.is_shared() {
                continue;
            }
            if let Some(first) = pool.stray_redis_keys().first() {
                return Err(Error::Config(format!(
                    "server.cache.pools.{name}.{first} is stated while driver is \"memory\", which has \
                     no server to reach; either add driver = \"redis\" to that pool, or remove it"
                )));
            }
        }

        // Every pool the file can describe, resolved, so a pool's answer comes from the same
        // inheritance the store will use.
        let mut pools: Vec<(String, CachePoolConfig)> =
            vec![("server.cache".to_string(), cache.default_pool())];
        for (name, pool) in &cache.pools {
            pools.push((
                format!("server.cache.pools.{name}"),
                pool.resolved_against(cache),
            ));
        }

        for (label, pool) in pools {
            let driver = pool.driver.unwrap_or_default();
            if !driver.is_shared() {
                continue;
            }
            let Some(url) = pool.url.as_deref() else {
                return Err(Error::Config(format!(
                    "{label}.driver is \"redis\" but no url is stated, so there is nothing to connect \
                     to; add url = \"redis://127.0.0.1:6379\", or state it once on [server.cache] for \
                     every pool to inherit"
                )));
            };
            // **The same helper every other Redis table uses**, rather than a fourth copy of "does it
            // start with redis://, and is a password crossing the wire in the clear". `pool_size` is
            // passed as 1 because this pool's count is `Option` and may be inherited; the zero case is
            // checked below, once it is resolved.
            #[cfg(feature = "redis")]
            super::services::validate_redis(&label, url, 1)?;
            // Without the feature a `driver = "redis"` never parses, so this arm is unreachable; the
            // binding is still consumed so the code is identical in both builds.
            #[cfg(not(feature = "redis"))]
            let _ = url;
            if let Some(prefix) = pool.key_prefix.as_deref() {
                if prefix.trim().is_empty() {
                    return Err(Error::Config(format!(
                        "{label}.key_prefix is empty, so this pool's keys would be the bare \
                         \"{{pool}}:entry:...\" and could collide with another deployment's; remove \
                         the key to use the default"
                    )));
                }
                if prefix.chars().any(char::is_whitespace) {
                    return Err(Error::Config(format!(
                        "{label}.key_prefix contains whitespace, which Redis permits in a key and a \
                         `SCAN MATCH` pattern reads literally; use a prefix of printable characters"
                    )));
                }
            }
            if pool.pool_size == Some(0) {
                return Err(Error::Config(format!(
                    "{label}.pool_size is 0, so no lookup could ever complete; remove the key to use \
                     the default of {DEFAULT_CACHE_REDIS_POOL_SIZE}"
                )));
            }
            if pool.read_timeout.is_some_and(|timeout| timeout.is_zero()) {
                return Err(Error::Config(format!(
                    "{label}.read_timeout is 0, so every command would time out before it was sent and \
                     the cache would never serve a hit; remove the key to use the default"
                )));
            }
        }

        Ok(())
    }

    /// The shared-epoch rules: what it needs, and why a zero refresh would defeat the point.
    ///
    /// Three refusals, each of which would otherwise be a deployment that believes its purges are shared:
    ///
    /// - `epoch = "shared"` in a build with no `redis` feature cannot read a counter at all;
    /// - `epoch = "shared"` with no `driver = "redis"` pool has no server to read it from;
    /// - `epoch_refresh = "0s"` would put a round trip on every hit, which is the cost this design exists to
    ///   avoid — and a *silently* slow cache is worse than a refused one.
    ///
    /// A `shared` epoch does **not** require entries in Redis, and that asymmetry is the point: the counter is
    /// shared, the bytes are not.
    fn validate_cache_epoch(&self) -> Result<()> {
        let cache = &self.server.cache;
        let epoch = cache.purge.epoch;

        if !epoch.is_shared() {
            return Ok(());
        }

        #[cfg(not(feature = "redis"))]
        return Err(Error::Config(
            "server.cache.purge.epoch is \"shared\", which needs the Redis client this build does not have; \
             rebuild with --features redis, or set epoch = \"local\" and purge every instance"
                .to_string(),
        ));

        #[cfg(feature = "redis")]
        {
            let has_shared_pool = cache.driver.is_shared()
                || cache
                    .pools
                    .values()
                    .any(|pool| pool.driver.unwrap_or(cache.driver).is_shared());
            if !has_shared_pool {
                return Err(Error::Config(
                    "server.cache.purge.epoch is \"shared\" but no pool has driver = \"redis\", so there is \
                     no server to read the counter from; set a pool's driver, or set epoch = \"local\""
                        .to_string(),
                ));
            }
            if cache.purge.epoch_refresh.is_zero() {
                return Err(Error::Config(
                    "server.cache.purge.epoch_refresh is \"0s\", which would read the shared counter on every \
                     cache hit — a network round trip in front of every served byte. Use a value such as \
                     \"1s\", which is the visibility window a purge costs"
                        .to_string(),
                ));
            }
            Ok(())
        }
    }
    /// The pool table: names, bounds and the shard budget.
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
        }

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
