//! The pools: one store per planned pool, and the site→pool mapping the request path needs.
//!
//! # Why the mapping is here rather than on the site table
//!
//! A site names a pool, and which pool a site's entries live in is a property of *storage* — the same split
//! [`volucer_core::cache`] documents for policy. Keeping the mapping here means the request path asks one
//! object for "this site's store" instead of resolving a name twice and hoping the two resolutions agree.
//!
//! # What a deployment that does not cache allocates
//!
//! Nothing. [`Pools::build`] returns an empty value when the plan is empty, so a process with no
//! `[server.cache]` or `enabled = false` holds one small struct and no shard array at all. That promise is
//! what makes the feature safe to ship on by default in the sense that matters: an upgrade costs nothing
//! until an operator writes a table.

use std::collections::BTreeMap;
use std::sync::Arc;

use volucer_core::cache::CachePools;

use crate::metrics;
use crate::store::Store;

/// Every pool this deployment runs, and which one each site uses.
///
/// Built once per process — **not** once per configuration generation. A reload that changed a pool's bound
/// would have to replace the stores, and replacing a store drops every entry in it; that is a decision for a
/// later phase with a documented answer, and until then `[server.cache.pools]` is restart-only, which
/// `volucer check` states.
pub struct Pools {
    /// The stores, by pool name, in the planner's order.
    stores: BTreeMap<String, Arc<Store>>,
    /// The shared-epoch readers, by pool name. Empty for every deployment with a local epoch, which is the
    /// default and costs one empty map.
    #[cfg(feature = "redis")]
    epochs: BTreeMap<String, Arc<crate::epoch::EpochReader>>,
    /// Which pool each site uses, by site name.
    by_site: BTreeMap<String, String>,
}

impl std::fmt::Debug for Pools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pools")
            .field("pools", &self.stores.len())
            .field("entries", &self.total_entries())
            .field("used_bytes", &self.used_bytes())
            .finish_non_exhaustive()
    }
}

impl Default for Pools {
    /// No pools at all: a deployment that does not cache.
    fn default() -> Self {
        Pools {
            stores: BTreeMap::new(),
            #[cfg(feature = "redis")]
            epochs: BTreeMap::new(),
            by_site: BTreeMap::new(),
        }
    }
}

impl Pools {
    /// Build every store the plan asks for.
    ///
    /// `site_pools` is the resolved site→pool assignment, which [`volucer_core::cache::SiteCache`] already
    /// computed for its policy — passed rather than recomputed, because two computations of "which pool" is
    /// the drift this whole arrangement exists to prevent.
    pub fn build(
        plan: &CachePools,
        site_pools: impl Iterator<Item = (String, String)>,
    ) -> Arc<Self> {
        Self::build_in(plan, site_pools, std::path::Path::new("."))
            .expect("in-memory pools cannot fail to open")
    }

    /// Build every store, resolving disk paths against `config_dir`.
    pub fn build_in(
        plan: &CachePools,
        site_pools: impl Iterator<Item = (String, String)>,
        config_dir: &std::path::Path,
    ) -> std::result::Result<Arc<Self>, String> {
        if plan.is_empty() {
            return Ok(Arc::new(Pools::default()));
        }
        let mut stores = BTreeMap::new();
        // A pool's epoch reader is a connection, so it cannot be built here — `from_config` dials it and
        // `with_epochs` installs it. A `build` with no readers is the local-epoch case, which is the default.
        #[cfg(feature = "redis")]
        let epochs = BTreeMap::new();
        for pool in plan.iter() {
            // **An unused pool is not allocated.** `check` reports it as memory nothing will fill; a process
            // that allocated it anyway would be a deployment whose resident size an operator cannot explain
            // from the file.
            if !pool.is_used() {
                continue;
            }
            let store = {
                // SAFETY of scope: a shared pool is one region its supervisor created and named in the
                // environment before forking, so every process that builds this pool maps the same pages.
                // A shared disk pool attaches that region as its index and resolves the file names it
                // carries under the pool's configured directory; the supervisor holds the directory
                // lock, so the workers do not open it themselves.
                #[cfg(target_os = "linux")]
                if pool.scope.is_shared() {
                    let root = if pool.driver.is_disk() {
                        let relative = pool.path.as_deref().ok_or_else(|| {
                            format!(
                                "cache pool {}: driver is \"disk\" but no path reached the plan",
                                pool.name
                            )
                        })?;
                        Some(volucer_core::config::resolve_cache_path(
                            relative, config_dir,
                        ))
                    } else {
                        None
                    };
                    let region = crate::shared::SharedRegion::attach(pool)?;
                    match root.as_deref() {
                        Some(root) => region.store_at(pool, root),
                        None => region.store(pool),
                    }
                } else if pool.driver.is_disk() {
                    let relative = pool.path.as_deref().ok_or_else(|| {
                        format!(
                            "cache pool {}: driver is \"disk\" but no path reached the plan",
                            pool.name
                        )
                    })?;
                    let root = volucer_core::config::resolve_cache_path(relative, config_dir);
                    Store::open_disk(pool, root)?
                } else {
                    Store::new(pool)
                }
                #[cfg(not(target_os = "linux"))]
                if pool.driver.is_disk() {
                    let relative = pool.path.as_deref().ok_or_else(|| {
                        format!(
                            "cache pool {}: driver is \"disk\" but no path reached the plan",
                            pool.name
                        )
                    })?;
                    let root = volucer_core::config::resolve_cache_path(relative, config_dir);
                    Store::open_disk(pool, root)?
                } else {
                    Store::new(pool)
                }
            };
            stores.insert(pool.name.clone(), store);
        }
        let mut by_site = BTreeMap::new();
        for (site, pool) in site_pools {
            // A site naming a pool the plan has no store for is refused by validation; a process that skipped
            // validation caches nothing for that site rather than inventing a store beside the one an operator
            // sized.
            if stores.contains_key(&pool) {
                by_site.insert(site, pool);
            }
        }
        Ok(Arc::new(Pools {
            stores,
            #[cfg(feature = "redis")]
            epochs,
            by_site,
        }))
    }

    /// Resolve a configuration's cache into the pair a front-end needs, allocating the stores.
    ///
    /// **One function, so `serve`, a test harness and an embedder cannot resolve it three ways.** It is the whole of
    /// what a process does at startup for this feature:
    ///
    /// 1. compile every site's rules, so a bad selector is a startup failure naming the line rather than a request
    ///    that silently caches under a rule nobody could read;
    /// 2. allocate one store per pool a site actually names, and no store for a pool nothing uses.
    ///
    /// `Err` carries the configuration path that has to change. The stores are allocated once and never replaced by a
    /// reload — they own bytes, and emptying them on every `SIGHUP` would be a stampede nobody asked for — which is why
    /// the pool table is restart-only.
    pub fn from_config(
        config: &volucer_core::config::Config,
    ) -> std::result::Result<(volucer_core::cache::SiteCache, Arc<Self>), String> {
        Self::from_config_in(config, std::path::Path::new("."))
    }

    /// Resolve a configuration and open its pools with disk paths relative to `config_dir`.
    ///
    /// The relative base matters for disk pools: a `path = "var/cache"` resolves against the
    /// configuration file's directory exactly as a disk pool's path does in `check` and `serve`.
    pub fn from_config_in(
        config: &volucer_core::config::Config,
        config_dir: &std::path::Path,
    ) -> std::result::Result<(volucer_core::cache::SiteCache, Arc<Self>), String> {
        let cache = volucer_core::cache::SiteCache::from_config(config)?;
        let pools = Pools::build_in(
            cache.pools(),
            cache
                .iter()
                // A site whose cache is switched off is not assigned to a pool. Assigning it would make the pool "used"
                // and allocate memory no request can reach.
                .filter(|(_, policy)| policy.enabled)
                .map(|(name, policy)| (name.clone(), policy.pool.clone())),
            config_dir,
        )?;
        Ok((cache, pools))
    }

    /// Resolve a configuration's cache for one `embedded_prefork` worker.
    ///
    /// A disk pool's directory is private to one process — the driver holds an exclusive lock for
    /// the life of the process — so each worker gets its own `worker-<index>` subdirectory under
    /// the configured path. Memory pools are unaffected: each worker already has its own, and a
    /// `scope = "shared"` pool is the one region the supervisor created and named in the
    /// environment, which this process maps.
    pub fn from_config_prefork(
        config: &volucer_core::config::Config,
        config_dir: &std::path::Path,
        worker_index: usize,
    ) -> std::result::Result<(volucer_core::cache::SiteCache, Arc<Self>), String> {
        let cache = volucer_core::cache::SiteCache::from_config(config)?;
        let mut plan = cache.pools().clone();
        plan.assign_worker_directories(worker_index);
        let pools = Pools::build_in(
            &plan,
            cache
                .iter()
                .filter(|(_, policy)| policy.enabled)
                .map(|(name, policy)| (name.clone(), policy.pool.clone())),
            config_dir,
        )?;
        Ok((cache, pools))
    }

    /// Build only the pools that are shared between processes.
    ///
    /// For a process that observes and controls a deployment's cache but does not serve from it —
    /// the `embedded_prefork` sidecar. A worker-scope pool is one each worker owns, so a second,
    /// empty copy in the sidecar would describe nothing; a shared-scope pool is the same region
    /// every process maps, so the sidecar's status routes and purges reach the workers' cache.
    #[cfg(target_os = "linux")]
    pub fn from_config_shared(
        config: &volucer_core::config::Config,
        config_dir: &std::path::Path,
    ) -> std::result::Result<(volucer_core::cache::SiteCache, Arc<Self>), String> {
        let cache = volucer_core::cache::SiteCache::from_config(config)?;
        let mut stores = BTreeMap::new();
        for pool in cache.pools().iter() {
            if !pool.is_used() || !pool.scope.is_shared() {
                continue;
            }
            let root = if pool.driver.is_disk() {
                let relative = pool.path.as_deref().ok_or_else(|| {
                    format!(
                        "cache pool {}: driver is \"disk\" but no path reached the plan",
                        pool.name
                    )
                })?;
                Some(volucer_core::config::resolve_cache_path(
                    relative, config_dir,
                ))
            } else {
                None
            };
            let region = crate::shared::SharedRegion::attach(pool)?;
            stores.insert(
                pool.name.clone(),
                match root.as_deref() {
                    Some(root) => region.store_at(pool, root),
                    None => region.store(pool),
                },
            );
        }
        let mut by_site = BTreeMap::new();
        for (site, policy) in cache.iter() {
            if policy.enabled && stores.contains_key(&policy.pool) {
                by_site.insert(site.clone(), policy.pool.clone());
            }
        }
        Ok((
            cache,
            Arc::new(Pools {
                stores,
                #[cfg(feature = "redis")]
                epochs: BTreeMap::new(),
                by_site,
            }),
        ))
    }

    /// Dial every shared epoch this deployment asked for, and install the readers.
    ///
    /// **A separate pass because dialling is asynchronous and `from_config` is not.** `serve` calls this once at
    /// startup and treats a failure as a startup failure — a deployment that asked for a shared epoch and cannot
    /// reach it must not start believing its purges are fleet-wide. `check` never calls it, because `check` must
    /// not require a reachable server.
    ///
    /// A pool with a local epoch gets no reader, which is what keeps the hit path at one comparison for every
    /// deployment that did not ask for one.
    #[cfg(feature = "redis")]
    pub async fn dial_epochs(
        pools: Arc<Self>,
        plan: &volucer_core::cache::CachePools,
    ) -> Result<Arc<Self>, String> {
        let mut epochs = BTreeMap::new();
        for pool in plan.iter() {
            let (true, Some(settings)) = (pool.shared_epoch, pool.shared.as_ref()) else {
                continue;
            };
            let reader = crate::epoch::EpochReader::connect(settings, &pool.name).await?;
            // **Read once before serving**, so the first request of a restart compares against the fleet's
            // counter rather than against zero — which would serve every entry this process stored before the
            // restart as though no purge had ever happened.
            let epoch = reader.read(&pool.name).await;
            if let Some(store) = pools.stores.get(&pool.name) {
                store.observe_epoch(epoch);
            }
            epochs.insert(pool.name.clone(), Arc::new(reader));
        }
        Ok(Arc::new(Pools {
            stores: pools.stores.clone(),
            epochs,
            by_site: pools.by_site.clone(),
        }))
    }

    /// Whether this deployment has a cache at all.
    pub fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }

    /// The store a site's entries live in.
    ///
    /// `None` when the site is not in this deployment, or when its pool was not allocated — both of which mean
    /// "do not cache this request", which is the fail-open direction a cache owes its site.
    pub fn for_site(&self, site: &str) -> Option<&Arc<Store>> {
        // A site this assignment has no entry for is one the plan did not list; falling back to the default pool's store
        // would silently mix one site's entries into another's bound. `None` is "do not cache", which is the fail-open
        // direction a cache owes its site.
        let pool = self.by_site.get(site)?;
        self.stores.get(pool)
    }

    /// One pool by name.
    pub fn store(&self, pool: &str) -> Option<&Arc<Store>> {
        self.stores.get(pool)
    }

    /// Refresh a shared epoch if it is due, before a lookup consults it.
    ///
    /// **Called once per request, and almost always does nothing.** With a local epoch the whole cost is one
    /// `Option` check. With a shared one it is a comparison against `epoch_refresh` and, at most once per
    /// interval, one `GET`.
    ///
    /// A failure is deliberately silent here: the reader keeps its last value and logs, and the store then
    /// compares against an epoch at most one interval old. That is the fail-closed direction for invalidation —
    /// nothing becomes fresh, it only becomes less promptly stale.
    #[cfg(feature = "redis")]
    pub async fn refresh_epoch(&self, pool: &str) {
        let Some(store) = self.stores.get(pool) else {
            return;
        };
        let Some(reader) = self.epochs.get(pool) else {
            return;
        };
        // Read the clock only once a reader exists: a deployment with a local epoch would
        // otherwise pay a clock read per request for a check that cannot matter.
        if !store.take_epoch_read(std::time::Instant::now()) {
            return;
        }
        let epoch = reader.read(pool).await;
        store.observe_epoch(epoch);
    }

    /// The same, for a build that cannot have a shared epoch: nothing to read.
    #[cfg(not(feature = "redis"))]
    pub async fn refresh_epoch(&self, _pool: &str) {}

    /// Publish an invalidation's epoch so the rest of the fleet sees it.
    ///
    /// **Called by every purge, ban and clear, after the store has done its work.** Publishing first would announce
    /// an invalidation that had not happened yet; publishing last means a failed publish is a purge this instance
    /// applied and a peer did not hear about, which is why the caller treats it as a failure rather than a warning.
    ///
    /// A no-op for a local epoch and for a deployment with no reader, which is every deployment that did not ask
    /// for one.
    #[cfg(feature = "redis")]
    pub async fn publish_epoch(&self, pool: &str, epoch: u64) -> Result<(), String> {
        match self.epochs.get(pool) {
            Some(reader) => reader.publish(epoch).await,
            None => Ok(()),
        }
    }

    /// The same, for a build that cannot have a shared epoch.
    #[cfg(not(feature = "redis"))]
    pub async fn publish_epoch(&self, _pool: &str, _epoch: u64) -> Result<(), String> {
        Ok(())
    }

    /// Publish one epoch to **every** pool, stopping at the first failure.
    ///
    /// **Every pool is told, because an invalidation names no pool.** A purge of a URL, a roll and a clear all
    /// reach every store this deployment has, so a peer that hears about only some of them is the failure a
    /// shared epoch exists to prevent. The first failure is reported rather than collected: one message naming
    /// the server is what an operator can act on, and the pools left unpublishable after it are the same server.
    pub async fn publish_all_epochs(&self, epoch: u64) -> Result<(), String> {
        for (pool, _) in self.iter() {
            self.publish_epoch(pool, epoch).await?;
        }
        Ok(())
    }

    /// Every store, in name order, for a scrape and for `check`.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Arc<Store>)> + '_ {
        self.stores.iter()
    }

    /// The accounted bytes across every pool.
    pub fn used_bytes(&self) -> usize {
        self.stores.values().map(|store| store.used_bytes()).sum()
    }

    /// The live entries across every pool.
    pub fn total_entries(&self) -> usize {
        self.stores.values().map(|store| store.len()).sum()
    }

    /// The pools a policy needs that this process never allocated.
    ///
    /// **The half of "a reload cannot add a cache" that is detectable.** If the process started with
    /// `[server.cache] enabled = false` it allocated no stores at all, and a reload that turns caching on resolves a
    /// policy whose sites name pools nothing holds — so `for_site` answers `None` and every request is served
    /// uncached. Nothing else fails, which is exactly the shape of a setting an operator believes is applied.
    ///
    /// Returned rather than reported here so the caller decides how loud it is: a reload names them at `error`, and
    /// `check` could list them too. Empty for the ordinary case, including the ordinary `enabled = false`, where the
    /// policy names no pool either.
    pub fn unallocated(&self, cache: &volucer_core::cache::SiteCache) -> Vec<String> {
        cache
            .iter()
            // A site whose cache is off needs nothing allocated, which is why this filter matches
            // `Pools::from_config`'s assignment rather than listing every site name.
            .filter(|(_, policy)| policy.enabled)
            .map(|(_, policy)| policy.pool.clone())
            .filter(|pool| !self.stores.contains_key(pool))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Remove every entry whose URL matches `selector` — or mark it stale, when `soft`.
    ///
    /// **Every pool is asked**, because a URL does not name a pool: the same path may be cached under two sites, and a
    /// purge that searched only the one the operator was thinking of would leave the other serving the page they asked
    /// to forget. The comparison is against the URL components each key carries, so nothing has to be reconstructed.
    ///
    /// Returns how many entries were removed or marked, and the newest generation.
    pub fn purge_selector(&self, selector: &crate::key::UrlSelector, soft: bool) -> (usize, u64) {
        let mut matched = 0;
        let mut generation = 0;
        for store in self.stores.values() {
            matched += if soft {
                store.expire_matching(selector)
            } else {
                store.purge_matching(selector)
            };
            generation = generation.max(store.invalidation());
        }
        (matched, generation)
    }

    /// Remove every entry carrying one of `tags`, across every pool.
    pub fn ban_tags<S: AsRef<str>>(&self, tags: &[S]) -> (usize, u64) {
        let mut matched = 0;
        let mut generation = 0;
        for store in self.stores.values() {
            matched += store.ban_tags(tags);
            generation = generation.max(store.invalidation());
        }
        (matched, generation)
    }

    /// Remove every entry whose path starts with one of `prefixes`, across every pool.
    pub fn ban_prefixes<S: AsRef<str>>(&self, prefixes: &[S]) -> (usize, u64) {
        let mut matched = 0;
        let mut generation = 0;
        for store in self.stores.values() {
            matched += store.ban_prefixes(prefixes);
            generation = generation.max(store.invalidation());
        }
        (matched, generation)
    }

    /// Empty every pool.
    pub fn clear(&self) -> (usize, u64) {
        let mut matched = 0;
        let mut generation = 0;
        for store in self.stores.values() {
            matched += store.clear();
            generation = generation.max(store.invalidation());
        }
        (matched, generation)
    }

    /// Mark every entry in every pool stale, without dropping one.
    ///
    /// What a completed roll does when `[server.cache.purge] on_roll = "stale"`: the deploy changed the code
    /// behind every URL, so nothing stored is known to describe it any more — but the bytes are still valid
    /// answers to hand a client while one request revalidates them.
    ///
    /// Returns what [`Pools::clear`] returns and for the same reason: how many entries were marked, and the
    /// generation the caller publishes so the rest of the fleet hears about it.
    pub fn mark_all_stale(&self) -> (usize, u64) {
        let mut matched = 0;
        let mut generation = 0;
        for store in self.stores.values() {
            matched += store.mark_all_stale();
            generation = generation.max(store.invalidation());
        }
        (matched, generation)
    }

    /// Publish this process's cache numbers into the metric registry.
    ///
    /// Reads every counter once and writes one gauge per pool, which is what a scrape wants: a graph with a
    /// per-pool line is how an operator sees which pool is full, and a single process-wide total would hide
    /// exactly that.
    pub fn publish_metrics(&self, registry: &volucer_metrics::Registry) {
        metrics::publish(registry, self);
    }

    /// One pool around one store, for a test.
    ///
    /// A constructor rather than a `pub` field, so the shape stays a property of this file: a test that reached in
    /// and built the `BTreeMap` itself would be a second encoding of what a pool is, and the metric test would then
    /// be asserting on its own fixture rather than on the real one.
    #[cfg(test)]
    pub(crate) fn for_test(pool: &str, store: Arc<Store>) -> Arc<Self> {
        let mut stores = BTreeMap::new();
        stores.insert(pool.to_string(), store);
        let mut by_site = BTreeMap::new();
        by_site.insert("<default>".to_string(), pool.to_string());
        Arc::new(Pools {
            stores,
            #[cfg(feature = "redis")]
            epochs: BTreeMap::new(),
            by_site,
        })
    }
}
