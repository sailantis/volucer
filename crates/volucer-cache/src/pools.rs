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
        if plan.is_empty() {
            return Arc::new(Pools::default());
        }
        let mut stores = BTreeMap::new();
        for pool in plan.iter() {
            // **An unused pool is not allocated.** `check` reports it as memory nothing will fill; a process
            // that allocated it anyway would be a deployment whose resident size an operator cannot explain
            // from the file.
            if !pool.is_used() {
                continue;
            }
            stores.insert(pool.name.clone(), Store::new(pool));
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
        Arc::new(Pools { stores, by_site })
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
        let cache = volucer_core::cache::SiteCache::from_config(config)?;
        let pools = Pools::build(
            cache.pools(),
            cache
                .iter()
                // A site whose cache is switched off is not assigned to a pool. Assigning it would make the pool "used"
                // and allocate memory no request can reach.
                .filter(|(_, policy)| policy.enabled)
                .map(|(name, policy)| (name.clone(), policy.pool.clone())),
        );
        Ok((cache, pools))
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
        Arc::new(Pools { stores, by_site })
    }
}
