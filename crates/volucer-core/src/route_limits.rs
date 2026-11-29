//! The per-site and per-route rate limits, resolved once and shared by both front-ends.
//!
//! # Why this is a separate type rather than a field on the site
//!
//! `[server.rate_limit]` is one policy for the process, and it lives in a
//! [`RateLimitCell`](volucer_watch::RateLimitCell) because both front-ends must consult *the same*
//! buckets. A site or a route may now state its own limit, and the same argument applies one level
//! down: two front-ends, one set of buckets. So the policies live here, keyed by what names them, and
//! the site table carries only the configuration that produced them.
//!
//! # Why it is additive, and what that buys
//!
//! The process limit is consulted in `prepare` **before** the site is resolved, so a refused request
//! costs a map lookup and a clock read rather than the `stat` and the body it meant to spend. That
//! ordering is the whole value of a rate limit. Moving it after routing so a route could *replace* it
//! would give every request a `stat` it did not need.
//!
//! So these are a second gate, applied after routing. The consequence is a rule worth stating plainly:
//! **a route or site limit can only narrow, never loosen.** A deployment that raises
//! `[server.rate_limit]` so its dashboard is comfortable does not lose the tight limit on its
//! collector, because the route's limit is a separate bucket that the deployment's allowance does not
//! touch.
//!
//! # What is not shared
//!
//! Two policies over one client are **two buckets, not one**. They have to be: a bucket's identity is
//! (who, *which limit*), so folding them into one counter would make the deployment's limit and a
//! route's limit a single allowance, which is the opposite of what two limits mean. `RateLimitPolicy`
//! owns its own table, so this falls out of the design rather than being arranged here.

use std::collections::BTreeMap;

use crate::config::{RateLimitConfig, RouteConfig};
use crate::ratelimit::RateLimitPolicy;
use crate::sites::{ResolvedSite, Sites};

/// Every per-site and per-route limit this generation configured.
///
/// Built once from a [`Sites`], held by the reloadable snapshot, and consulted after routing on both
/// front-ends. Empty is the ordinary case — a deployment with only `[server.rate_limit]` — and costs
/// one `is_empty` check on the request path.
///
/// # Keyed by position, not by name
///
/// A route's limit is stored in a vector aligned with the site's own `routes`, so the lookup after
/// `select_route` is one `get` on a slice rather than a map probe that would have to build a key —
/// and building a key means a `String` allocation per request on the one path whose whole purpose is
/// to cost nothing. A site's limit is keyed by the site's name, which the request already holds.
#[derive(Debug, Default)]
pub struct RouteLimits {
    /// The limit a site states for itself.
    by_site: BTreeMap<String, RateLimitPolicy>,
    /// Per site name, one entry per route **in the same order as `ResolvedSite::routes`**.
    by_route: BTreeMap<String, Vec<Option<RateLimitPolicy>>>,
    /// How many limits are configured, for `volucer check`.
    count: usize,
}

impl RouteLimits {
    /// Build every limit a site table configures, or say which one is not usable.
    ///
    /// A limit that cannot be built is an error rather than a skipped entry, and `validate` refuses
    /// the same values at startup: a rate is one of the settings where a silent correction is worse
    /// than a refusal, because nobody can tell whether they are being throttled or not.
    pub fn from_sites(sites: &Sites) -> std::result::Result<Self, String> {
        let mut limits = RouteLimits::default();

        for site in sites
            .named()
            .values()
            .chain(std::iter::once(sites.default_site()))
        {
            if let Some(limit) = &site.rate_limit {
                limits.by_site.insert(
                    site.name.clone(),
                    limit.policy(&format!("sites.{}.rate_limit", site.name))?,
                );
                limits.count += 1;
            }
            if !site.routes.iter().any(|route| route.rate_limit.is_some()) {
                continue;
            }
            let mut aligned = Vec::with_capacity(site.routes.len());
            for (index, route) in site.routes.iter().enumerate() {
                match &route.rate_limit {
                    Some(limit) => {
                        aligned.push(Some(limit.policy(&format!(
                            "sites.{}.routes[{index}] ({}).rate_limit",
                            site.name,
                            label_of(route)
                        ))?));
                        limits.count += 1;
                    }
                    None => aligned.push(None),
                }
            }
            limits.by_route.insert(site.name.clone(), aligned);
        }

        Ok(limits)
    }

    /// Whether any limit exists beyond the deployment's own.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// How many limits this generation configures, for `volucer check`.
    pub fn len(&self) -> usize {
        self.count
    }

    /// The limit a site states for itself, if it states one.
    pub fn for_site(&self, site: &str) -> Option<&RateLimitPolicy> {
        self.by_site.get(site)
    }

    /// The limit the route at `index` states, if it states one.
    pub fn for_route(&self, site: &str, index: usize) -> Option<&RateLimitPolicy> {
        self.by_route.get(site)?.get(index)?.as_ref()
    }

    /// The limit that applies to one request: the matched route's, or failing that its site's.
    ///
    /// **The route's wins rather than both applying.** Two buckets for one request would make the
    /// site's limit an unavoidable floor under every route that tried to be tighter, which is the
    /// opposite of what a route-level key is for. The rule is the route table's own: the more
    /// specific answer is the one that applies.
    pub fn effective(
        &self,
        site: &ResolvedSite,
        route_index: Option<usize>,
    ) -> Option<&RateLimitPolicy> {
        route_index
            .and_then(|index| self.for_route(&site.name, index))
            .or_else(|| self.for_site(&site.name))
    }

    /// Give a successor generation this generation's buckets, where the policy is unchanged.
    ///
    /// The same rule [`RateLimitPolicy::adopt_buckets`] implements for the process limit, applied per
    /// entry: a reload that changes only a `rate` keeps every caller in the bucket they were in, and
    /// one that changes the identity starts fresh. A limit that was removed or added simply appears
    /// or disappears, which is the honest answer — there is nothing to carry onto a bucket that did
    /// not exist.
    ///
    /// Returns how many entries carried their buckets, so a reload can report it rather than leaving
    /// an operator to infer it from traffic.
    pub fn adopt_buckets(&mut self, previous: &RouteLimits) -> usize {
        let mut carried = 0;
        for (name, policy) in self.by_site.iter_mut() {
            if let Some(previous) = previous.by_site.get(name) {
                if policy.adopt_buckets(previous) {
                    carried += 1;
                }
            }
        }
        for (name, aligned) in self.by_route.iter_mut() {
            let Some(previous) = previous.by_route.get(name) else {
                continue;
            };
            // Position-aligned, which is why a reload compares routes by index rather than by
            // matcher: reordering a table is a different configuration, and handing one route's
            // buckets to another would be worse than starting fresh.
            for (policy, previous) in aligned.iter_mut().zip(previous.iter()) {
                if let (Some(policy), Some(previous)) = (policy, previous) {
                    if policy.adopt_buckets(previous) {
                        carried += 1;
                    }
                }
            }
        }
        carried
    }

    /// Every limit, described, in a stable order — for `volucer check`.
    pub fn describe(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .by_site
            .keys()
            .map(|name| format!("sites.{name}.rate_limit"))
            .collect();
        for (name, aligned) in &self.by_route {
            for (index, policy) in aligned.iter().enumerate() {
                if policy.is_some() {
                    out.push(format!("sites.{name}.routes[{index}].rate_limit"));
                }
            }
        }
        out
    }
}

/// A route's identity in the terms its operator wrote it, for a build message.
///
/// The same idea as `config::rules::route_label`, which is private to the validation path. A route's
/// *runtime* identity is its position, so this is only ever read when a limit fails to build.
fn label_of(route: &RouteConfig) -> String {
    let mut parts = Vec::new();
    if let Some(prefix) = &route.path_prefix {
        parts.push(format!("path_prefix = {prefix:?}"));
    }
    if let Some(suffix) = &route.path_suffix {
        parts.push(format!("path_suffix = {suffix:?}"));
    }
    if let Some(host) = &route.host {
        parts.push(format!("host = {host:?}"));
    }
    if parts.is_empty() {
        "no matcher".to_string()
    } else {
        parts.join(", ")
    }
}

/// The limit a site table asks for, as one answer for `volucer check`.
///
/// Reads through the same `RateLimitConfig::policy` every other path uses, so a `check` that prints a
/// limit cannot print one the server would refuse to build.
pub fn configured(site: &ResolvedSite) -> Option<std::result::Result<RateLimitPolicy, String>> {
    site.rate_limit
        .as_ref()
        .map(|limit: &RateLimitConfig| limit.policy(&format!("sites.{}.rate_limit", site.name)))
}
