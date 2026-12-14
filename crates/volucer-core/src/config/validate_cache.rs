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
