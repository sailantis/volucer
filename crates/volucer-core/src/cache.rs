//! The cache as the request path sees it: pools, per-site policy, and the rule matcher.
//!
//! # Why this sits beside the site table rather than inside it
//!
//! The same argument [`crate::route_limits`] makes: a front-end must be able to answer "may this
//! response be stored" from the *same* generation as the site it resolved, and a value that lived
//! on [`ResolvedSite`](crate::sites::ResolvedSite) would force every site-shaped caller — the
//! certificates, the reload watcher, two front-ends' constructors — to carry a cache it never
//! reads. A table keyed by site name, built once per generation and held by the reloadable
//! snapshot, gives the request path one `BTreeMap` lookup and leaves every other caller alone.
//!
//! # What this module decides, and what it does not
//!
//! It decides **policy**: whether a request may be cached at all, and which rule's lifetime and
//! stale windows apply. It decides nothing about bytes: no store is created here, no entry is
//! looked up, and no response is inspected. That split is deliberate — policy is a pure function of
//! configuration and the request, so it is testable without a socket, a clock or an allocator, and
//! the storage phase that follows builds on an answer it can trust.
//!
//! # Two stages, because a status arrives later
//!
//! A request-side answer cannot know the response's status, so the decision is in two parts and
//! both are here:
//!
//! 1. [`ResolvedSiteCache::decide`] takes the method, path, host and headers, and answers
//!    *disabled*, *bypassed* with a reason, or *the policy that governs this request*.
//! 2. [`EffectiveCachePolicy::for_status`] answers, once the response exists, whether that policy
//!    may store it and for how long.
//!
//! The reason the second is not folded into the first is [`CacheRuleConfig::status_codes`]: a rule
//! that selects *only* by status cannot be matched against a request at all — every request would be
//! its answer. Such a rule is therefore an **overlay**, held separately in
//! [`ResolvedSiteCache::status_rules`] and consulted only by the second stage. That is what makes
//! `negative-caching` correct wherever it is written, instead of correct only when it happens to be
//! last.

use std::collections::{BTreeMap, BTreeSet};

use crate::clientip::HeaderLookup;
use crate::config::{
    host_matches, CacheBypassConfig, CacheConfig, CacheEviction, CacheKeyConfig, CacheOverrides,
    CacheRuleConfig, SiteConfig,
};
use crate::extensions::Extensions;
use crate::quantity::{ByteSize, TimeSpan};

/// The name of the pool `[server.cache]` itself describes.
///
/// Spelled `"default"` rather than `"<default>"` (the site table's name for `[server]`) because the
/// two are different things: this names a pool, and `<default>` names a *site*. A deployment cannot
/// declare a pool called `default`, because then one name would be two tables.
pub const DEFAULT_POOL_NAME: &str = "default";

/// How many shards the whole process's cache may have, divided across its pools.
///
/// The same sixteen the existing memory KV store uses, and fixed rather than derived from the CPU
/// count for the same reason that store gives: the shard count is a property of the deployment's
/// memory budget, and a lock count that silently changed with the machine would make two hosts
/// with one configuration behave differently under load.
pub const CACHE_SHARD_BUDGET: usize = 16;

/// How many shards a `scope = "shared"` pool may have, divided across the shared pools.
///
/// A pool every `embedded_prefork` worker maps is one set of shard locks for the whole deployment
/// rather than one set per worker, so a shard's lock is taken by every worker at once: the
/// sixteen a per-worker pool divides between its own threads would serialise ten workers onto one
/// shard for a hot key. A shared pool therefore gets a larger budget — fixed, for the same reason
/// the per-worker one is fixed, so two hosts with one configuration behave alike under load.
///
/// It is a ceiling rather than a count: the budget is divided evenly across the shared pools, and
/// what a shard holds is still sized from `max_bytes / shards`, so a small pool with many shards
/// pays nothing per shard but its header, bucket table and a minimum arena.
pub const CACHE_SHARED_SHARD_BUDGET: usize = 64;

/// The fewest shards a pool may have.
///
/// A pool with one shard serialises every hit in the pool, so it is a floor rather than a good
/// choice; it exists because a deployment with more pools than the budget must still be able to
/// start, and a pool with zero shards would be a pool that silently caches nothing.
pub const CACHE_MIN_SHARDS: usize = 1;

/// The statuses this cache is able to store at all.
///
/// A rule's `status_codes` chooses among these; it cannot widen beyond them, and validation refuses
/// a value that tries. The set is conservative on purpose:
///
/// - `200`, `203` — the ordinary answers to a cacheable request;
/// - `204` — no body, but a real representation of "nothing here", and storable per RFC 9111;
/// - `301`, `308` — permanent redirects. `302`, `303` and `307` are absent because a temporary
///   redirect is a statement about *now*, and caching one is how a migration outlives itself;
/// - `404`, `410` — negative caching, which is what [`CacheConfig::negative_ttl`] exists for.
///
/// `206` is absent and must stay absent: a partial response is a fragment of a representation, and
/// storing one under the URL that denotes the whole is a correctness bug with no visible cause.
pub const STORABLE_STATUSES: &[u16] = &[200, 203, 204, 301, 308, 404, 410];

/// The statuses a rule stores when it states no `status_codes` of its own.
///
/// Equal to [`STORABLE_STATUSES`], kept as its own constant so that narrowing the storability set
/// and changing what a rule stores by default stay two decisions rather than one.
pub const DEFAULT_STATUSES: &[u16] = STORABLE_STATUSES;

/// The methods the cache stores, which is also the set a rule's `methods` chooses from.
pub const CACHED_METHODS: &[&str] = &["GET", "HEAD"];

/// Why a request does not touch the cache.
///
/// A closed set, because it is a Prometheus label: `volucer_cache_bypass_total{reason="…"}` may only
/// ever take these values. A path or a host in a label is unbounded cardinality, and the plan says
/// so — a diagnostic may name what happened, a metric may not name what was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BypassReason {
    /// The method is not `GET` or `HEAD`, so there is no safe representation to store.
    Method,
    /// An `Authorization` header is present, in this release unconditionally.
    Authorization,
    /// A `Cookie` header is present, in this release unconditionally.
    Cookie,
    /// A `Range` header is present: a range never reads or fills this cache.
    Range,
    /// A header named by `[server.cache.bypass] headers_present` is present.
    Header,
    /// The path matches `[server.cache.bypass] paths`.
    Path,
    /// The response's status is one `[server.cache.bypass] status_codes` refuses.
    Status,
}

impl BypassReason {
    /// The label a metric or a log line uses. Stable, and part of the metrics contract.
    pub fn as_str(self) -> &'static str {
        match self {
            BypassReason::Method => "method",
            BypassReason::Authorization => "authorization",
            BypassReason::Cookie => "cookie",
            BypassReason::Range => "range",
            BypassReason::Header => "header",
            BypassReason::Path => "path",
            BypassReason::Status => "status",
        }
    }
}

impl std::fmt::Display for BypassReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the cache decided about one request, before any response exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDecision<'a> {
    /// This site's cache is off, so no policy was consulted.
    ///
    /// Distinct from [`CacheDecision::Bypass`] on purpose: a bypass is a decision about one
    /// request, while this is a statement about the whole site, and a metric that merged them would
    /// report a deployment with caching switched off as a deployment where every request happened
    /// to be uncacheable.
    Disabled,
    /// The cache is on, and this request is not eligible.
    Bypass(BypassReason),
    /// The cache is on and this request is eligible, under this policy.
    Cache(EffectiveCachePolicy<'a>),
}

impl<'a> CacheDecision<'a> {
    /// The policy in force, or `None` when nothing will be stored.
    pub fn policy(&self) -> Option<&EffectiveCachePolicy<'a>> {
        match self {
            CacheDecision::Cache(policy) => Some(policy),
            _ => None,
        }
    }
}

/// The policy that governs one request, with every inherited value already applied.
///
/// Borrowed from the resolved site's rule list rather than owned, because the request path must not
/// allocate to ask "may I store this".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveCachePolicy<'a> {
    /// The winning rule's name, or `None` when no rule matched and the site's scalars apply.
    ///
    /// Part of the cache key: an entry stored under one rule must not be served after that rule's
    /// selectors change, and the name is the cheapest component that makes the two distinguishable.
    pub rule: Option<&'a str>,
    /// The lifetime to give a response whose origin states none.
    pub ttl: TimeSpan,
    /// How long a stale entry may be served while one request refreshes it.
    pub stale_while_revalidate: TimeSpan,
    /// How long a stale entry may be served when the origin fails.
    pub stale_if_error: TimeSpan,
    /// Whether the origin's own `Cache-Control`/`Expires` may state the lifetime.
    pub respect_origin_headers: bool,
    /// Whether this policy may store a file the static layer served.
    pub allow_static: bool,
    /// Whether the response must say `public` (or carry `s-maxage`) before it is stored.
    pub require_public: bool,
    /// The statuses this policy may store.
    pub statuses: &'a [u16],
    /// The separate lifetime this site gives a cached `404`/`410`.
    pub negative_ttl: Option<TimeSpan>,
    /// The rules that select by status alone, consulted by [`Self::for_status`].
    ///
    /// **They are not consulted here, and they cannot be.** A rule that states no path, extension,
    /// host or method selector can only be decided once the response's status exists, so it is not a
    /// candidate for "which rule governs this request" — otherwise `negative-caching` would either
    /// claim every request (placed last) or make every later rule unreachable (placed first). It is
    /// instead an *overlay*: it decides the lifetime of the statuses it names and leaves everything
    /// else to the rule that matched.
    pub status_rules: &'a [CompiledCacheRule],
    /// Whether `Surrogate-Key` / `Cache-Tag` is accepted as a tag source.
    ///
    /// Carried on the policy so a fill has one object to ask, and **server-wide rather than per rule**: accepting a tag
    /// is also what decides the header is stripped before the response reaches a client, and a per-rule switch would
    /// make one route leak an invalidation handle the deployment believes is hidden.
    pub enable_tags: bool,
    /// The browser `max-age` this rule states when serving from this server's cache, if any.
    pub browser_ttl: Option<TimeSpan>,
    /// Whether the browser directive carries `immutable`.
    pub immutable: bool,
}

/// What one policy says about one response, once its status is known.
///
/// The second half of the two-stage decision, and the value the storage phase acts on. Split out
/// rather than kept as methods so that "what may be stored" is one answer instead of three questions
/// a caller could ask in three orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponsePolicy<'a> {
    /// Whether this response may be stored at all.
    pub stores: bool,
    /// The lifetime to give it when the origin states none.
    pub ttl: TimeSpan,
    /// How long it may be served stale while one request refreshes it.
    pub stale_while_revalidate: TimeSpan,
    /// How long it may be served stale when the origin fails.
    pub stale_if_error: TimeSpan,
    /// Whether the response must say `public` (or carry `s-maxage`) before it is stored.
    ///
    /// Here rather than read off the request-stage policy, because a status-only rule may state it: it is an
    /// admission condition, and admission is decided once the status exists. Reading the request-stage value
    /// instead would make `require_public` on a status overlay a key that parses and does nothing.
    pub require_public: bool,
    /// The rule that decided this response, if any did.
    ///
    /// Part of the cache key, like [`EffectiveCachePolicy::rule`]: a rule naming one status is a
    /// policy, and an entry stored under it must not be served after that rule's lifetime changes.
    pub rule: Option<&'a str>,
}

impl<'a> EffectiveCachePolicy<'a> {
    /// Whether this policy may store a response with this status, ignoring status-only overlays.
    ///
    /// The request-stage answer, for a caller that wants only the matched rule's own set. A caller
    /// deciding what to do with a real response wants [`Self::for_status`], which consults the
    /// overlays as well.
    pub fn stores_status(&self, status: u16) -> bool {
        self.statuses.contains(&status)
    }

    /// What this policy says about a response with this status.
    ///
    /// Four rules, in this order, and each has a stated reason:
    ///
    /// 1. **A status-only rule that names this status wins.** That is what such a rule is for: it
    ///    says "a `404` lives for a minute whatever page it was on".
    /// 2. **A `404`/`410` with a configured `negative_ttl` uses it**, because a missing page often
    ///    becomes present later and must not inherit the page's lifetime.
    /// 3. **The matched rule's own set decides storability.** Outside it, nothing is stored — which is
    ///    how a rule narrows to `[200]` and refuses to negative-cache at all.
    /// 4. **The rule's `ttl` is the fallback lifetime.** A "do not store" answer is not produced here:
    ///    `ttl = "0s"` with `respect_origin_headers` on still stores a response the origin measured,
    ///    which is the whole point of that key.
    pub fn for_status(&'a self, status: u16) -> ResponsePolicy<'a> {
        if let Some(rule) = self
            .status_rules
            .iter()
            .find(|rule| rule.stores_status(status))
        {
            return ResponsePolicy {
                stores: true,
                ttl: rule.ttl.unwrap_or(self.ttl),
                stale_while_revalidate: rule
                    .stale_while_revalidate
                    .unwrap_or(self.stale_while_revalidate),
                stale_if_error: rule.stale_if_error.unwrap_or(self.stale_if_error),
                // **Or-ed, not replaced.** `require_public` is an admission condition that only ever *refuses*
                // more, so an overlay that says nothing about it must not remove the one the matched rule stated —
                // the same direction the bypass tables merge in. `CompiledCacheRule` keeps it as a plain `bool`, so
                // "unstated" and "stated false" are indistinguishable here and OR is the only safe reading.
                require_public: rule.require_public || self.require_public,
                rule: Some(rule.name.as_str()),
            };
        }
        let stores = self.stores_status(status);
        ResponsePolicy {
            stores,
            ttl: match status {
                404 | 410 => self.negative_ttl.unwrap_or(self.ttl),
                _ => self.ttl,
            },
            stale_while_revalidate: self.stale_while_revalidate,
            stale_if_error: self.stale_if_error,
            require_public: self.require_public,
            rule: self.rule,
        }
    }
}

/// One site's cache, resolved: which pool, which scalars, and the compiled rule list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSiteCache {
    /// Whether this site's cache is on.
    pub enabled: bool,
    /// The pool this site's entries live in.
    pub pool: String,
    /// The lifetime given to a response whose origin states none.
    pub default_ttl: TimeSpan,
    /// The lifetime of a cached `404`/`410`, when the deployment configured one.
    pub negative_ttl: Option<TimeSpan>,
    /// The ceiling on any entry's lifetime.
    pub max_ttl: TimeSpan,
    /// How long a stale entry may be served while one request refreshes it.
    pub stale_while_revalidate: TimeSpan,
    /// How long a stale entry may be served when the origin fails.
    pub stale_if_error: TimeSpan,
    /// Whether an origin may state its own lifetime.
    pub respect_origin_headers: bool,
    /// Whether a rule may store a file from this site's document root.
    pub allow_static: bool,
    /// Whether every response on this site carries an `X-Volucer-Cache` outcome header.
    ///
    /// **Server-only in configuration, inherited here.** A site may not *state* it — it is a statement
    /// about the deployment, not about one site's policy — but it is resolved per site so that the
    /// request path asks one object instead of reaching past its policy to the server table.
    pub diagnostic: bool,
    /// Whether `Surrogate-Key` / `Cache-Tag` is accepted from an origin as a tag source.
    ///
    /// **Server-only, like `diagnostic`**, and for a sharper reason: these headers are this server's control
    /// metadata, so accepting them is also what decides they are stripped before the response reaches a public
    /// client. A site that could turn that off would be a site leaking the invalidation handle to everybody.
    ///
    /// Off by default. A tag nothing purges by is a string stored and indexed for nothing.
    pub enable_tags: bool,
    /// The hard denial conditions, with the server's and this site's merged.
    ///
    /// Public because a fill has to consult [`ResolvedBypass::refuses_status`] once the response exists: the
    /// request-stage [`Self::decide`] can test the method, the headers and the path, and a status is the one
    /// condition it cannot see.
    pub bypass: ResolvedBypass,
    /// The key policy, with inheritance applied key by key.
    pub key: CacheKeyConfig,
    /// **Every** rule in this site's list, in declaration order, including the status-only ones.
    ///
    /// Kept whole for `volucer check`, which has to print the file's order — a report that listed the
    /// overlays separately would no longer answer "what does my file say and in what order".
    pub rules: Vec<CompiledCacheRule>,
    /// The rules that select by status alone, which [`Self::decide`] cannot consult.
    ///
    /// A separate list, built once here rather than filtered per request: `decide` scans
    /// [`Self::rules`] and this is what [`EffectiveCachePolicy::for_status`] consults once the
    /// response's status exists.
    status_rules: Vec<CompiledCacheRule>,
}

impl ResolvedSiteCache {
    /// This site's cache, with `site`'s answers applied over the deployment's.
    ///
    /// `where_` is the configuration path the table was written at, so a message points at the line
    /// that has to change. `site` is `None` for the default site, which has no override table —
    /// `[server.cache]` *is* its policy.
    pub fn resolve(
        cache: &CacheConfig,
        site: Option<&CacheOverrides>,
        where_: &str,
    ) -> Result<Self, String> {
        let bypass = ResolvedBypass::merge(
            &cache.bypass,
            site.and_then(|site| site.bypass.as_ref()),
            where_,
        )?;
        let key = match site.and_then(|site| site.key.as_ref()) {
            Some(overrides) => overrides.apply_to(&cache.key),
            None => cache.key.clone(),
        };
        let rules = match site.and_then(|site| site.rules.as_deref()) {
            Some(rules) => rules,
            None => cache.rules.as_slice(),
        };
        let mut compiled_rules = Vec::with_capacity(rules.len());
        for (index, rule) in rules.iter().enumerate() {
            compiled_rules.push(CompiledCacheRule::compile(
                rule,
                &format!("{where_}.rules[{index}]"),
            )?);
        }
        let status_rules: Vec<CompiledCacheRule> = compiled_rules
            .iter()
            .filter(|rule| rule.is_status_only())
            .cloned()
            .collect();
        let max_ttl = apply(site.and_then(|site| site.max_ttl), cache.max_ttl);
        for (index, rule) in compiled_rules.iter().enumerate() {
            if let Some(browser_ttl) = rule.browser_ttl {
                if browser_ttl > max_ttl {
                    return Err(format!(
                        "{where_}.rules[{index}] ({}) sets browser_ttl = {browser_ttl}, above this \
                         site's max_ttl = {max_ttl}; a browser copy cannot be purged, so a browser \
                         lifetime longer than the server's entry would outlive every purge — lower \
                         browser_ttl or raise max_ttl",
                        rule.name
                    ));
                }
            }
        }

        Ok(ResolvedSiteCache {
            enabled: site.and_then(|site| site.enabled).unwrap_or(cache.enabled),
            pool: site
                .and_then(|site| site.pool.clone())
                .unwrap_or_else(|| DEFAULT_POOL_NAME.to_string()),
            default_ttl: apply(site.and_then(|site| site.default_ttl), cache.default_ttl),
            negative_ttl: site
                .and_then(|site| site.negative_ttl)
                .or(cache.negative_ttl),
            max_ttl,
            stale_while_revalidate: apply(
                site.and_then(|site| site.stale_while_revalidate),
                cache.stale_while_revalidate,
            ),
            stale_if_error: apply(
                site.and_then(|site| site.stale_if_error),
                cache.stale_if_error,
            ),
            respect_origin_headers: site
                .and_then(|site| site.respect_origin_headers)
                .unwrap_or(cache.respect_origin_headers),
            allow_static: site
                .and_then(|site| site.allow_static)
                .unwrap_or(cache.allow_static),
            // **Not overridable by a site**, which is why it reads the server table alone: a site key for it is
            // refused by name rather than silently ignored. See `SERVER_ONLY_CACHE_KEYS`.
            diagnostic: cache.diagnostic,
            // One control plane, so the tag switch is server-only for the same reason `diagnostic` is: it decides
            // whether a header is *accepted from an origin*, which is a fact about the deployment rather than about
            // one site's policy.
            enable_tags: cache.purge.enable_tags,
            bypass,
            key,
            rules: compiled_rules,
            status_rules,
        })
    }

    /// Whether this request may be cached, and under which policy.
    ///
    /// The order is the security property, and it is the order the plan states:
    ///
    /// 1. **the site's switch.** Off is off, whatever a rule says.
    /// 2. **the hard header conditions.** `Authorization`, `Range`, and any `Cookie` are refused
    ///    before a path is even looked at, because they are what make a response *this client's*.
    /// 3. **the method.** Only `GET` and `HEAD` can be stored.
    /// 4. **the bypass path list**, which is where `/admin`, a checkout and a private API live.
    /// 5. **the rule list**, first match wins.
    /// 6. **the site's scalars**, for a request no rule named.
    ///
    /// `path` is the request path **without** its query string: a rule matches a path, and the query
    /// reaches the key rather than the matcher. Callers with a `path?query` string split it first —
    /// matching an extension against `"/a.css?v=1"` would find none, which is the failure this
    /// sentence exists to prevent.
    pub fn decide<'a>(&'a self, request: &CacheRequest<'_>) -> CacheDecision<'a> {
        if !self.enabled {
            return CacheDecision::Disabled;
        }
        // The path a matcher sees is the canonical one: routing and access control resolve percent
        // escapes and `..` before deciding, so a bypass that read the raw spelling would miss
        // `/%61dmin/users` while the router still sent it to `/admin`.
        let canonical = crate::path::canonical_path(request.path);
        let canonical_request = CacheRequest {
            method: request.method,
            path: canonical.as_ref(),
            host: request.host,
            headers: request.headers,
        };
        if let Some(reason) = self.bypass.reason(&canonical_request) {
            return CacheDecision::Bypass(reason);
        }
        if let Some(rule) = self
            .request_rules()
            .find(|rule| rule.matches(&canonical_request))
        {
            return CacheDecision::Cache(rule.policy(self));
        }
        CacheDecision::Cache(self.policy())
    }

    /// The rules that can be decided from a request, in declaration order.
    ///
    /// A rule that states only `status_codes` — or only `status_codes` and a lifetime — cannot be
    /// decided before the response exists, so it is excluded here and consulted by
    /// [`EffectiveCachePolicy::for_status`] instead. Including it would be the bug the ordering
    /// advice is about: last, it would claim the lifetime of every request; first, it would make
    /// every later rule unreachable.
    ///
    /// A rule that states *nothing* is not excluded: it is a catch-all, which is a legitimate — if
    /// blunt — request-side statement, and `validate` refuses only the file that has no rule at all
    /// to fall through to.
    fn request_rules(&self) -> impl Iterator<Item = &CompiledCacheRule> + '_ {
        self.rules.iter().filter(|rule| !rule.is_status_only())
    }

    /// The rules that decide a response's lifetime from its status alone.
    fn status_rules(&self) -> &[CompiledCacheRule] {
        &self.status_rules
    }

    /// The policy a request gets when no rule matches it.
    pub fn policy(&self) -> EffectiveCachePolicy<'_> {
        EffectiveCachePolicy {
            rule: None,
            ttl: self.default_ttl,
            stale_while_revalidate: self.stale_while_revalidate,
            stale_if_error: self.stale_if_error,
            respect_origin_headers: self.respect_origin_headers,
            allow_static: self.allow_static,
            require_public: false,
            statuses: DEFAULT_STATUSES,
            negative_ttl: self.negative_ttl,
            status_rules: self.status_rules(),
            enable_tags: self.enable_tags,
            browser_ttl: None,
            immutable: false,
        }
    }

    /// The names of rules no request can reach, because an earlier rule matches everything they do.
    ///
    /// **Request selectors only**, which is now exact rather than approximate: [`Self::request_rules`]
    /// is the list `decide` scans, so a rule is unreachable exactly when an earlier request-side rule
    /// covers it. A status-only rule is never reported, because it is not in that list — it is an
    /// overlay that applies wherever it is written.
    ///
    /// Reported by `volucer check` as a warning rather than refused by validation, because an
    /// unreachable rule is harmless — the deployment caches what the earlier rule says — and
    /// refusing it would reject a file whose intended behaviour is unambiguous.
    pub fn unreachable_rules(&self) -> Vec<UnreachableRule<'_>> {
        let mut shadowed = Vec::new();
        for (index, rule) in self.rules.iter().enumerate() {
            if rule.is_status_only() {
                continue;
            }
            if let Some(earlier) = self.rules[..index]
                .iter()
                .filter(|earlier| !earlier.is_status_only())
                .find(|earlier| earlier.covers(rule))
            {
                shadowed.push(UnreachableRule {
                    name: &rule.name,
                    shadowed_by: &earlier.name,
                });
            }
        }
        shadowed
    }
}

/// A rule an earlier one makes unreachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreachableRule<'a> {
    /// The rule no request can reach.
    pub name: &'a str,
    /// The earlier rule that matches everything it would.
    pub shadowed_by: &'a str,
}

/// What the matcher needs to know about a request.
///
/// Deliberately a borrowing view rather than a request type: both front-ends have their own header
/// map, and [`HeaderLookup`] is the trait they already implement for [`crate::clientip`]. One
/// abstraction, so a bypass header and a client address are looked up the same way.
pub struct CacheRequest<'a> {
    /// The request method, as it arrived.
    pub method: &'a str,
    /// The request path **without** its query string.
    pub path: &'a str,
    /// The `Host` header's value, if the request carried one.
    pub host: Option<&'a str>,
    /// The request headers, for `headers_present`, `Authorization`, `Cookie` and `Range`.
    pub headers: &'a dyn HeaderLookup,
}

/// The compiled bypass conditions: the deployment's lists and a site's, merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedBypass {
    /// Statuses refused after the response exists, in addition to the safe default.
    statuses: BTreeSet<u16>,
    /// Header names whose presence bypasses, lowercase.
    headers: Vec<String>,
    /// Whether any `Cookie` header bypasses. True unless a future release names an allow-list.
    any_cookie: bool,
    /// Path patterns, in the order the two tables stated them.
    paths: Vec<PathSelector>,
}

impl ResolvedBypass {
    /// Merge the deployment's table with a site's, which is **additive**.
    ///
    /// A site's conditions are added to the server's and never remove one. That asymmetry is the
    /// point: a bypass is a safety statement, so a site may tighten what is cached and may not
    /// re-enable a path the deployment refuses. There is therefore no spelling for "cache this even
    /// though `[server.cache.bypass]` says otherwise", and that absence is deliberate.
    pub fn merge(
        server: &CacheBypassConfig,
        site: Option<&CacheBypassConfig>,
        where_: &str,
    ) -> Result<Self, String> {
        let mut statuses = BTreeSet::new();
        let mut headers = Vec::new();
        let mut paths = Vec::new();
        let mut any_cookie = true;

        for table in [Some(server), site].into_iter().flatten() {
            // The key as it would be written, so the refusal reaches the table that was written:
            // `server.cache.bypass` or `sites.<name>.cache.bypass`. `where_` is the enclosing cache
            // table, and the site's own case needs no second reading of which it is.
            let at = format!("{where_}.bypass");
            statuses.extend(table.status_codes.iter().copied());
            for header in &table.headers_present {
                let lower = header.trim().to_ascii_lowercase();
                // The three names `reason` refuses before consulting this list. Keeping them would be
                // harmless but would make `check` print one condition twice, once as part of the safe
                // default and once as though the file had added it — so they are dropped here rather
                // than deduplicated at every reading site.
                if matches!(lower.as_str(), "authorization" | "cookie" | "range") {
                    continue;
                }
                if !headers.contains(&lower) {
                    headers.push(lower);
                }
            }
            for pattern in &table.paths {
                let selector = PathSelector::parse(pattern)
                    .map_err(|reason| format!("{at}.paths contains {pattern:?}, which {reason}"))?;
                if !paths.contains(&selector) {
                    paths.push(selector);
                }
            }
            // A cookie list can only ever make the bypass wider, and widening it is what a name list
            // does by accident. `["*"]` is the honest spelling of "any cookie", and an empty list is
            // indistinguishable from the key being absent, so both leave this true.
            if !table.cookies_present.is_empty() && !table.cookies_present.iter().any(|c| c == "*")
            {
                return Err(format!(
                    "{at}.cookies_present names individual cookies, which fails open: a response \
                     personalised through `cart_v2` would be stored for every client the day an \
                     application adds it. Write [\"*\"] — which is already the default — or remove \
                     the key"
                ));
            }
            any_cookie = true;
        }

        Ok(ResolvedBypass {
            statuses,
            headers,
            any_cookie,
            paths,
        })
    }

    /// The reason this request bypasses, or `None` if it does not.
    ///
    /// The order is documented on [`ResolvedSiteCache::decide`]; within it, the cheap header tests
    /// come before the path walk so a refusal costs no string comparison.
    pub fn reason(&self, request: &CacheRequest<'_>) -> Option<BypassReason> {
        // `Authorization` and `Cookie` are part of the safe default, so they are always checked even
        // when no table names them: the deployment cannot spell "cache a personalised response".
        if request.headers.header("authorization").is_some() {
            return Some(BypassReason::Authorization);
        }
        if self.any_cookie && request.headers.header("cookie").is_some() {
            return Some(BypassReason::Cookie);
        }
        if request.headers.header("range").is_some() {
            return Some(BypassReason::Range);
        }
        for name in &self.headers {
            if matches!(name.as_str(), "authorization" | "cookie" | "range") {
                // Already refused above; naming it again would only change the reason a metric
                // reports, and the earlier, more specific reason is the more useful one.
                continue;
            }
            if request.headers.header(name).is_some() {
                return Some(BypassReason::Header);
            }
        }
        if !CACHED_METHODS
            .iter()
            .any(|method| method.eq_ignore_ascii_case(request.method))
        {
            return Some(BypassReason::Method);
        }
        if self.paths.iter().any(|path| path.matches(request.path)) {
            return Some(BypassReason::Path);
        }
        None
    }

    /// Whether a response with this status is refused by the bypass table.
    pub fn refuses_status(&self, status: u16) -> bool {
        self.statuses.contains(&status)
    }

    /// The path patterns, for `volucer check`.
    pub fn path_patterns(&self) -> impl Iterator<Item = String> + '_ {
        self.paths.iter().map(PathSelector::to_pattern)
    }

    /// The header names, lowercase, for `volucer check`.
    pub fn header_names(&self) -> &[String] {
        &self.headers
    }

    /// Whether any cookie bypasses, which in this release is always true.
    pub fn any_cookie(&self) -> bool {
        self.any_cookie
    }

    /// The additional refused statuses, for `volucer check`.
    pub fn refused_statuses(&self) -> impl Iterator<Item = u16> + '_ {
        self.statuses.iter().copied()
    }
}

/// One compiled cache rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledCacheRule {
    /// The rule's name, which is also part of the cache key.
    pub name: String,
    /// The operator's description, printed by `check`.
    pub description: Option<String>,
    /// Path patterns; empty means "every path".
    paths: Vec<PathSelector>,
    /// Extensions; `None` means "every extension".
    extensions: Option<Extensions>,
    /// Host patterns; empty means "every host".
    hosts: Vec<String>,
    /// The methods this rule matches. Always populated, defaulting to [`CACHED_METHODS`].
    methods: Vec<String>,
    /// The statuses this rule may store. Always populated, defaulting to [`DEFAULT_STATUSES`].
    statuses: Vec<u16>,
    /// The statuses the file actually named, empty when it named none.
    ///
    /// Kept separately from [`statuses`](Self::statuses) so that [`Self::is_status_only`] can tell "a
    /// rule about statuses" from "a rule that happens to accept the default set": every rule accepts
    /// some statuses, and treating that as a status selector would make every rule an overlay.
    explicit_statuses: Vec<u16>,
    /// The lifetime for a response whose origin states none.
    ttl: Option<TimeSpan>,
    /// This rule's stale-while-revalidate window.
    stale_while_revalidate: Option<TimeSpan>,
    /// This rule's stale-if-error window.
    stale_if_error: Option<TimeSpan>,
    /// Whether the response must say `public` before this rule stores it.
    require_public: bool,
    /// Whether the origin may state the lifetime.
    respect_origin_headers: Option<bool>,
    /// Whether this rule may store a static file.
    allow_static: Option<bool>,
    /// Browser `max-age` stated when serving from the server cache.
    browser_ttl: Option<TimeSpan>,
    /// Whether the browser directive carries `immutable`.
    immutable: bool,
}

impl CompiledCacheRule {
    /// Compile one configured rule, or say which selector is not usable.
    pub fn compile(rule: &CacheRuleConfig, where_: &str) -> Result<Self, String> {
        if rule.name.trim().is_empty() {
            return Err(format!("{where_}.name is empty"));
        }
        let at = format!("{where_} ({}), which", rule.name);
        let mut paths = Vec::with_capacity(rule.paths.len());
        for pattern in &rule.paths {
            paths
                .push(PathSelector::parse(pattern).map_err(|reason| {
                    format!("{at} is under paths {pattern:?}, which {reason}")
                })?);
        }
        let extensions = match &rule.extensions {
            Some(list) => Some(
                Extensions::from_config(list, &format!("{at} is in extensions"))
                    .map_err(|error| error.to_string())?,
            ),
            None => None,
        };
        let methods = match &rule.methods {
            Some(list) => {
                let mut normalised = Vec::with_capacity(list.len());
                for method in list {
                    let upper = method.trim().to_ascii_uppercase();
                    if !CACHED_METHODS.contains(&upper.as_str()) {
                        return Err(format!(
                            "{at} is under methods, which names {method:?}: this cache stores only \
                             GET and HEAD, so any other method is refused before a rule is \
                             consulted — remove it, or remove the key to accept both"
                        ));
                    }
                    if !normalised.contains(&upper) {
                        normalised.push(upper);
                    }
                }
                if normalised.is_empty() {
                    return Err(format!(
                        "{at} states an empty methods list, so it could never match; remove the key \
                         to accept GET and HEAD"
                    ));
                }
                normalised
            }
            None => CACHED_METHODS.iter().map(|m| (*m).to_string()).collect(),
        };
        let explicit_statuses = rule.status_codes.clone().unwrap_or_default();
        for status in &explicit_statuses {
            if !STORABLE_STATUSES.contains(status) {
                return Err(format!(
                    "{at} is under status_codes, which names {status}: this cache can only store \
                     {}, because a status outside that set is either an error page, a temporary \
                     redirect or a partial response — remove it",
                    STORABLE_STATUSES
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if rule
            .status_codes
            .as_ref()
            .is_some_and(|list| list.is_empty())
        {
            return Err(format!(
                "{at} states an empty status_codes list, so it could never store anything; remove \
                 the key to accept the default set"
            ));
        }
        let statuses = match &rule.status_codes {
            Some(list) => list.clone(),
            None => DEFAULT_STATUSES.to_vec(),
        };
        if rule.immutable && rule.browser_ttl.is_none() {
            return Err(format!(
                "{at} sets immutable = true without a browser_ttl; `immutable` only adds a word to \
                 the browser Cache-Control, so write the browser_ttl it applies to or remove \
                 immutable"
            ));
        }
        if rule.browser_ttl.is_some_and(TimeSpan::is_zero) {
            return Err(format!(
                "{at} sets browser_ttl = 0, which would tell a browser never to reuse the response; \
                 remove the key to leave the origin's Cache-Control in place"
            ));
        }
        let status_only = paths.is_empty()
            && extensions.is_none()
            && rule.hosts.is_empty()
            && methods.len() == CACHED_METHODS.len()
            && !explicit_statuses.is_empty();
        if status_only && (rule.browser_ttl.is_some() || rule.immutable) {
            return Err(format!(
                "{at} is a status-only rule and sets browser_ttl or immutable, which describe how a \
                 response is served and need a rule that matches requests; move it to the rule that \
                 governs the request"
            ));
        }

        Ok(CompiledCacheRule {
            name: rule.name.clone(),
            description: rule.description.clone(),
            paths,
            extensions,
            hosts: rule.hosts.clone(),
            methods,
            statuses,
            explicit_statuses,
            ttl: rule.ttl,
            stale_while_revalidate: rule.stale_while_revalidate,
            stale_if_error: rule.stale_if_error,
            require_public: rule.require_public,
            respect_origin_headers: rule.respect_origin_headers,
            allow_static: rule.allow_static,
            browser_ttl: rule.browser_ttl,
            immutable: rule.immutable,
        })
    }

    /// Whether every selector this rule states matches the request.
    ///
    /// Status is not here: it is a property of the response, and the two-stage split is documented
    /// on [`EffectiveCachePolicy::for_status`].
    pub fn matches(&self, request: &CacheRequest<'_>) -> bool {
        if !self.paths.is_empty() && !self.paths.iter().any(|path| path.matches(request.path)) {
            return false;
        }
        if let Some(extensions) = &self.extensions {
            if !extensions.matches(request.path) {
                return false;
            }
        }
        if !self.hosts.is_empty()
            && !self
                .hosts
                .iter()
                .any(|pattern| host_matches(pattern, request.host))
        {
            return false;
        }
        self.methods
            .iter()
            .any(|method| method.eq_ignore_ascii_case(request.method))
    }

    /// Whether every selector that could be decided from a request is unstated, leaving only the
    /// status list and the lifetime.
    ///
    /// The predicate [`ResolvedSiteCache::request_rules`] filters on, and what `check` asks to say
    /// "by response status" instead of "every request" — because the two spellings read as opposite
    /// policies.
    pub fn is_status_only(&self) -> bool {
        self.paths.is_empty()
            && self.extensions.is_none()
            && self.hosts.is_empty()
            && self.methods.len() == CACHED_METHODS.len()
            && !self.explicit_statuses.is_empty()
    }

    /// This rule's policy, with `base`'s scalars supplying whatever it does not state.
    pub fn policy<'a>(&'a self, base: &'a ResolvedSiteCache) -> EffectiveCachePolicy<'a> {
        EffectiveCachePolicy {
            rule: Some(&self.name),
            ttl: self.ttl.unwrap_or(base.default_ttl),
            stale_while_revalidate: self
                .stale_while_revalidate
                .unwrap_or(base.stale_while_revalidate),
            stale_if_error: self.stale_if_error.unwrap_or(base.stale_if_error),
            respect_origin_headers: self
                .respect_origin_headers
                .unwrap_or(base.respect_origin_headers),
            allow_static: self.allow_static.unwrap_or(base.allow_static),
            require_public: self.require_public,
            statuses: &self.statuses,
            negative_ttl: base.negative_ttl,
            status_rules: base.status_rules(),
            enable_tags: base.enable_tags,
            browser_ttl: self.browser_ttl,
            immutable: self.immutable,
        }
    }

    /// Whether every request this rule matches is also matched by `self`.
    ///
    /// The relation [`ResolvedSiteCache::unreachable_rules`] needs, and the reason it is a
    /// *sufficient* test rather than an exact one: "no request can reach it" is a safe thing to
    /// report and a false accusation would be a warning an operator learns to ignore. A rule that
    /// only *overlaps* a later one is not reported, which is why the plan's `images` example is
    /// only partly shadowed — `/logo.png` outside `static-assets-long`'s paths still reaches it.
    fn covers(&self, other: &Self) -> bool {
        let covers_paths = if self.paths.is_empty() {
            true
        } else if other.paths.is_empty() {
            false
        } else {
            other
                .paths
                .iter()
                .all(|later| self.paths.iter().any(|earlier| earlier.covers(later)))
        };
        let covers_extensions = match (&self.extensions, &other.extensions) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(earlier), Some(later)) => later
                .as_slice()
                .iter()
                .all(|extension| earlier.as_slice().contains(extension)),
        };
        let covers_hosts = if self.hosts.is_empty() {
            true
        } else if other.hosts.is_empty() {
            false
        } else {
            other
                .hosts
                .iter()
                .all(|later| self.hosts.iter().any(|earlier| host_covers(earlier, later)))
        };
        let covers_methods = other
            .methods
            .iter()
            .all(|later| self.methods.iter().any(|earlier| earlier == later));
        covers_paths && covers_extensions && covers_hosts && covers_methods
    }

    /// The statuses this rule stores, for `check`.
    pub fn statuses(&self) -> &[u16] {
        &self.statuses
    }

    /// This rule's own `respect_origin_headers`, when it states one, for `check`.
    ///
    /// `None` means the rule inherits the pool's answer, which is the common case and is why this returns an
    /// `Option` rather than a resolved `bool`: a report that printed "respected" for every rule would be repeating
    /// the pool line on each of them and hiding the one rule that disagrees with it.
    pub fn respect_origin_headers(&self) -> Option<bool> {
        self.respect_origin_headers
    }

    /// Whether every selector that could be decided from a request is unstated, leaving only the
    /// status list and the lifetime.
    ///
    /// Exposed so `check` can say "by response status" instead of "every request" for a rule that
    /// matches no *request* at all — the wording matters, because the two read as opposite policies.
    pub fn is_overlay(&self) -> bool {
        self.is_status_only()
    }
    /// Whether this rule may store a response with this status.
    ///
    /// The same question [`EffectiveCachePolicy::stores_status`] asks, answered against the rule's own
    /// set rather than an inherited one: a status-only overlay is consulted through this, which is
    /// why the two cannot disagree about a status a rule names explicitly.
    pub fn stores_status(&self, status: u16) -> bool {
        self.statuses.contains(&status)
    }

    /// The path patterns as written, for `check`.
    pub fn path_patterns(&self) -> impl Iterator<Item = String> + '_ {
        self.paths.iter().map(PathSelector::to_pattern)
    }

    /// The extensions as written, for `check`.
    pub fn extensions(&self) -> Option<&Extensions> {
        self.extensions.as_ref()
    }

    /// The host patterns as written, for `check`.
    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    /// The methods, for `check`.
    pub fn methods(&self) -> &[String] {
        &self.methods
    }

    /// The rule's own lifetime, before inheritance, for `check`.
    pub fn ttl(&self) -> Option<TimeSpan> {
        self.ttl
    }
}

/// One path pattern: an exact path, or a prefix that ends on a segment boundary.
///
/// The two shapes exist because one reading has to serve two tables — `[server.cache.bypass] paths`
/// and a rule's `paths` — and because a `*` in the middle of a segment is the one spelling that
/// makes a policy unpredictable: `/admin*` also matches `/administrator`, and an operator who wrote
/// it meant `/admin` and everything under it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PathSelector {
    /// One path, compared byte for byte.
    Exact(String),
    /// A prefix, compared byte for byte. `"/"` matches everything.
    Prefix(String),
}

impl PathSelector {
    /// Read a pattern, or say why it cannot be one.
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err("is empty".to_string());
        }
        match trimmed.strip_suffix('*') {
            None => {
                if !trimmed.starts_with('/') {
                    return Err(format!(
                        "does not start with '/', so it cannot be a request path; paths in this \
                         file are absolute (write \"/{trimmed}\")"
                    ));
                }
                Ok(PathSelector::Exact(trimmed.to_string()))
            }
            Some(stem) => {
                if !stem.starts_with('/') {
                    return Err(format!(
                        "names a prefix that does not start with '/', so it cannot be a request \
                         path; write \"/*\" for every path, or \"/{stem}*\" for one subtree"
                    ));
                }
                // The star must end a segment, so the prefix it leaves either is "/" or ends with
                // "/". `/admin*` is refused rather than read as `/admin`, because it would also
                // claim `/administrator` — the classic over-broad bypass.
                if stem != "/" && !stem.ends_with('/') {
                    return Err(format!(
                        "ends a prefix in the middle of a path segment, so it would also match \
                         paths that merely start with those letters; write \"{stem}/*\" to match \
                         everything below {stem:?}, or \"{stem}\" for that path alone"
                    ));
                }
                Ok(PathSelector::Prefix(stem.to_string()))
            }
        }
    }

    /// Whether this selector claims a request path.
    pub fn matches(&self, path: &str) -> bool {
        match self {
            PathSelector::Exact(exact) => path == exact,
            PathSelector::Prefix(prefix) => path.starts_with(prefix.as_str()),
        }
    }

    /// Whether every path this selector matches is also matched by `self`.
    fn covers(&self, other: &Self) -> bool {
        match (self, other) {
            (PathSelector::Prefix(prefix), _) => match other {
                PathSelector::Exact(path) => path.starts_with(prefix.as_str()),
                PathSelector::Prefix(later) => later.starts_with(prefix.as_str()),
            },
            (PathSelector::Exact(_), PathSelector::Exact(later)) => {
                matches!(self, PathSelector::Exact(earlier) if earlier == later)
            }
            (PathSelector::Exact(_), PathSelector::Prefix(_)) => false,
        }
    }

    /// The pattern as it would be written, for `check`.
    pub fn to_pattern(&self) -> String {
        match self {
            PathSelector::Exact(path) => path.clone(),
            PathSelector::Prefix(prefix) => format!("{prefix}*"),
        }
    }
}

/// Whether every host `later` claims is also claimed by `earlier`.
fn host_covers(earlier: &str, later: &str) -> bool {
    match (earlier.strip_prefix("*."), later.strip_prefix("*.")) {
        // A wildcard covers a narrower wildcard: `*.a.test` covers `*.b.a.test`.
        (Some(scope), Some(narrow)) => narrow == scope || narrow.ends_with(&format!(".{scope}")),
        // A wildcard never covers one exact name by accident, but it does cover every name under
        // it — which is what `host_matches` already answers.
        (Some(_), None) => host_matches(earlier, Some(later)),
        // An exact name covers only itself.
        (None, None) => earlier.eq_ignore_ascii_case(later),
        (None, Some(_)) => false,
    }
}

/// `site`'s value when it states one, otherwise the deployment's.
fn apply(value: Option<TimeSpan>, fallback: TimeSpan) -> TimeSpan {
    value.unwrap_or(fallback)
}

/// One pool, planned: its storage keys, its shard count, and the sites assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePoolPlan {
    /// The pool's name; [`DEFAULT_POOL_NAME`] for the table `[server.cache]` describes.
    pub name: String,
    /// Which driver holds it.
    pub driver: crate::config::CacheDriver,
    /// Whether this pool is one per worker or one shared by the whole deployment.
    ///
    /// Carried on the plan so the store, `check` and the status listener all answer from one word
    /// rather than re-reading the configuration. See [`crate::config::CacheScope`] for what a shared
    /// pool means for each driver.
    pub scope: crate::config::CacheScope,
    /// The directory a disk pool stores its files in, relative to the configuration file, with a named
    /// pool's own subdirectory appended. `None` for a memory pool, or for a disk pool whose path the
    /// file omitted (validation refuses that).
    pub path: Option<std::path::PathBuf>,
    /// Its byte bound.
    pub max_bytes: ByteSize,
    /// The largest response it may store.
    pub max_object_bytes: ByteSize,
    /// What it evicts when full.
    pub eviction: CacheEviction,
    /// A stable fingerprint of the policy that decides what an entry means.
    ///
    /// A cache key includes the reload generation, which starts at zero on every restart. A disk entry
    /// persisted under one configuration therefore cannot rely on that number alone to become
    /// unreachable when the configuration changes; this fingerprint is stored beside it and a mismatch
    /// discards the old file.
    pub fingerprint: u64,
    /// How long a request may wait for an in-flight fill of the same key.
    pub lock_wait: TimeSpan,
    /// How many shards it gets: out of [`CACHE_SHARD_BUDGET`], or out of
    /// [`CACHE_SHARED_SHARD_BUDGET`] for a `scope = "shared"` pool.
    pub shards: usize,
    /// The sites whose entries live here, by name, `"<default>"` for `[server]`.
    pub sites: Vec<String>,
    /// Where a shared driver keeps it, or `None` for a heap.
    ///
    /// Carried on the plan rather than resolved again by the store, for the reason the plan exists at
    /// all: two resolutions of "which server, which prefix" would be two answers, and the one a
    /// `clear` used would eventually be the wrong one.
    pub shared: Option<SharedCacheSettings>,
    /// Whether this pool's invalidation epoch is shared with other processes.
    ///
    /// **What decides how coarse the lookup's purge check has to be.** A `local` epoch means every purge this
    /// store can see also left a per-URL record here, so the check stays exact and an unrelated purge does not
    /// disturb an entry. A shared epoch means a purge may have happened in another process with no record
    /// here, so a lookup must also compare the entry's stamp against the global counter — over-invalidating
    /// rather than risking serving a copy somebody asked to forget.
    pub shared_epoch: bool,
    /// How often a shared epoch is re-read, and therefore the window a purge takes to be visible here.
    ///
    /// Carried on the plan rather than read per request, so the request path compares two numbers instead of
    /// consulting a configuration.
    pub epoch_refresh: TimeSpan,
}

/// Where a shared pool's entries live, and how long its commands may take.
///
/// One struct rather than four fields on the plan, so a memory pool cannot carry a half of one — a
/// store opened against an empty URL is the shape of failure nobody notices until the first miss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedCacheSettings {
    /// The Redis URL. **Carries a credential**, so it is never printed: see [`Self::redacted_url`].
    pub url: String,
    /// How many connections to keep.
    pub pool_size: usize,
    /// How long one command may take before the lookup fails open.
    pub read_timeout: TimeSpan,
    /// The prefix every key of this pool carries, **already including the pool's name**.
    ///
    /// Resolved here rather than in the driver so two pools of one deployment cannot be given the same
    /// prefix by a file that names one for both: the pool's name is appended unconditionally.
    pub key_prefix: String,
}

impl SharedCacheSettings {
    /// The URL with any userinfo removed, for `check`, logs and `config.describe`.
    ///
    /// The same rule `RedisKvConfig::url` states: the address is what an operator is checking, and a
    /// password in a report is a password in a log file, a terminal scrollback and a support ticket.
    /// A malformed URL is reported as `"redis://<unparseable>"` rather than truncated at an `@` that
    /// may not be a userinfo separator at all.
    pub fn redacted_url(&self) -> String {
        let Some((scheme, rest)) = self.url.split_once("://") else {
            return "<unparseable>".to_string();
        };
        const SCHEMES: [&str; 2] = ["redis", "rediss"];
        if !SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) {
            return "<unparseable>".to_string();
        }
        match rest.rsplit_once('@') {
            // The host is everything after the last `@`, which is the only reading that cannot leak a
            // password containing an `@` of its own.
            Some((_, host)) => format!("{scheme}://{host}"),
            None => self.url.clone(),
        }
    }
}

impl CachePoolPlan {
    /// Whether any site's entries live here.
    ///
    /// A pool no site names is memory allocated for nothing, so `volucer check` reports it rather
    /// than leaving an operator to wonder why their process is larger than the sum they wrote.
    pub fn is_used(&self) -> bool {
        !self.sites.is_empty()
    }
}

/// Every pool this deployment declares, planned as one set.
///
/// Empty means no cache: `[server.cache]` absent or `enabled = false`, which is what makes a
/// deployment that does not use this feature allocate nothing at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePools {
    pools: Vec<CachePoolPlan>,
}

impl CachePools {
    /// Plan the pools this configuration declares.
    ///
    /// `sites` is the configuration's site table, consulted only to answer "which sites selected
    /// this pool" — the assignment a site states is `[sites.<name>.cache] pool`, and a site that
    /// states none is in the default pool.
    ///
    /// **A pool a site names but this table does not declare is absent from the plan**, which is
    /// what validation refuses by name; a caller that skipped validation therefore caches nothing
    /// for that site rather than inventing a pool whose bound nobody wrote.
    pub fn plan(cache: &CacheConfig, sites: &BTreeMap<String, SiteConfig>) -> Self {
        Self::plan_with_shared_shards(cache, sites, CACHE_SHARED_SHARD_BUDGET)
    }

    /// Plan the pools with an explicit shard budget for the shared ones.
    ///
    /// [`CachePools::plan`] with the deployment's fixed [`CACHE_SHARED_SHARD_BUDGET`]; this exists so
    /// a test can pin the budget without depending on the constant's value.
    pub fn plan_with_shared_shards(
        cache: &CacheConfig,
        sites: &BTreeMap<String, SiteConfig>,
        shared_shards: usize,
    ) -> Self {
        if !cache.enabled {
            return CachePools::default();
        }
        let mut names: Vec<String> = vec![DEFAULT_POOL_NAME.to_string()];
        names.extend(cache.pools.keys().cloned());

        let shards = if cache.scope().is_shared() {
            divide_shards_from(names.len(), shared_shards)
        } else {
            divide_shards(names.len())
        };
        let fingerprint = cache_fingerprint(cache, sites);
        let mut pools = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let resolved = match cache.pools.get(name) {
                Some(pool) => pool.resolved_against(cache),
                None => cache.default_pool(),
            };
            let driver = resolved.driver.unwrap_or_default();
            // **The epoch is one per process, not per pool.** Every pool carries the same settings so a
            // store can ask its plan without reaching for a second table; the shared key itself carries
            // no pool suffix because an invalidation names a URL and reaches every pool.
            let shared = if cache.epoch.driver.is_shared() {
                cache.epoch.url.as_deref().map(|url| SharedCacheSettings {
                    url: url.to_string(),
                    pool_size: cache.epoch.pool_size,
                    read_timeout: cache.epoch.read_timeout,
                    key_prefix: cache.epoch.key_prefix.clone(),
                })
            } else {
                None
            };
            // **A named disk pool gets its own directory.** Two pools with one path would each keep
            // their own index over files the other writes, which is the single-process bug the lock
            // exists for. The default pool uses the configured path as written.
            let path = if driver.is_disk() {
                resolved.path.as_ref().map(|base| {
                    if name == DEFAULT_POOL_NAME {
                        base.clone()
                    } else {
                        base.join(name)
                    }
                })
            } else {
                None
            };
            let mut assigned = Vec::new();
            if name == DEFAULT_POOL_NAME {
                assigned.push(crate::config::DEFAULT_SITE_KEY.to_string());
            }
            for (site_name, site) in sites {
                let pool = site
                    .cache
                    .as_ref()
                    .and_then(|cache| cache.pool.as_deref())
                    .unwrap_or(DEFAULT_POOL_NAME);
                if pool == name {
                    assigned.push(site_name.clone());
                }
            }
            let max_bytes = resolved
                .max_bytes
                .unwrap_or_else(|| ByteSize::from_bytes(0));
            let max_object_bytes = resolved
                .max_object_bytes
                .unwrap_or_else(|| ByteSize::from_bytes(0));
            // **A shared pool may not be so finely sharded that an allowed object no longer fits a
            // shard.** A shard's share is `max_bytes / shards`, so a shard count computed from the
            // shared budget alone could put an object the pool says it may hold above every shard's
            // bound. The count is therefore capped at `max_bytes / max_object_bytes`, the largest
            // shard count that still admits any object the object bound admits. A worker pool keeps
            // the count it was always given, so its plan is unchanged.
            let shards_for_pool = if cache.scope().is_shared() && max_object_bytes.as_u64() > 0 {
                let floor = max_bytes.as_u64() / max_object_bytes.as_u64();
                shards[index].min(
                    usize::try_from(floor)
                        .unwrap_or(usize::MAX)
                        .max(CACHE_MIN_SHARDS),
                )
            } else {
                shards[index]
            };
            pools.push(CachePoolPlan {
                name: name.clone(),
                driver,
                scope: cache.scope(),
                path,
                max_bytes,
                max_object_bytes,
                eviction: resolved.eviction.unwrap_or_default(),
                lock_wait: resolved.lock_wait.unwrap_or_default(),
                shards: shards_for_pool,
                sites: assigned,
                fingerprint,
                shared,
                // **A local epoch answers exactly**, because every purge it can see left a record here.
                // A shared one also compares against the fleet counter, which is what catches a purge another
                // instance performed — at the cost of over-invalidating rather than under-.
                shared_epoch: cache.epoch.driver.is_shared(),
                epoch_refresh: cache.epoch.refresh,
            });
        }
        CachePools { pools }
    }

    /// Whether this deployment has a cache at all.
    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    /// How many pools are declared.
    pub fn len(&self) -> usize {
        self.pools.len()
    }

    /// Every pool, in a stable order: the default first, then by name.
    pub fn iter(&self) -> impl Iterator<Item = &CachePoolPlan> + '_ {
        self.pools.iter()
    }

    /// One pool by name.
    pub fn get(&self, name: &str) -> Option<&CachePoolPlan> {
        self.pools.iter().find(|pool| pool.name == name)
    }

    /// The pools no site names, which `check` reports as memory nothing will fill.
    pub fn unused(&self) -> impl Iterator<Item = &CachePoolPlan> + '_ {
        self.pools.iter().filter(|pool| !pool.is_used())
    }

    /// How many shards every pool has, summed — the number of locks this cache will take.
    pub fn total_shards(&self) -> usize {
        self.pools.iter().map(|pool| pool.shards).sum()
    }

    /// Give every per-worker disk pool a private subdirectory for one forked worker.
    ///
    /// A per-worker disk pool takes an exclusive lock on its directory for the life of the process,
    /// and a forked worker is its own process; the same directory cannot be held by both. So each
    /// worker gets `worker-<index>` beneath the configured path, which keeps the single-process
    /// invariant the disk driver is written for while letting one deployment use the disk driver.
    ///
    /// A `scope = "shared"` disk pool is exempt: its directory is one for the whole deployment, the
    /// supervisor holds its lock, and the region every worker maps is the shared index over it.
    pub fn assign_worker_directories(&mut self, worker_index: usize) {
        for pool in &mut self.pools {
            if pool.driver.is_disk() && !pool.scope.is_shared() {
                if let Some(path) = &mut pool.path {
                    *path = path.join(format!("worker-{worker_index}"));
                }
            }
        }
    }
}

/// A stable fingerprint of the policy that decides what an entry means.
///
/// Hashing the `Debug` form is enough here because it is compared only against a file written by the
/// same binary family; a change to a type's debug format changes the hash and conservatively discards
/// old disk entries, which is the fail-safe direction. Pool storage settings are deliberately absent:
/// resizing a pool or moving its directory does not change whether an entry is storable or fresh.
fn cache_fingerprint(cache: &CacheConfig, sites: &BTreeMap<String, SiteConfig>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!(
        "{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}",
        cache.key,
        cache.max_ttl,
        cache.default_ttl,
        cache.negative_ttl,
        cache.respect_origin_headers,
        cache.stale_while_revalidate,
        cache.stale_if_error,
        cache.purge,
        cache.rules,
        sites.values().map(|site| &site.cache).collect::<Vec<_>>()
    )
    .hash(&mut hasher);
    hasher.finish()
}

/// Divide the shard budget across `count` pools.
///
/// Even, with the remainder going to the pools in declaration order — the default pool first, then
/// the additional ones by name. Even rather than proportional to `max_bytes`, because a shard count
/// derived from a byte bound would change when an operator resized a pool, and lock contention is
/// about the number of *keys* a pool holds rather than the bytes they occupy.
///
/// When there are more pools than the budget, every pool still gets [`CACHE_MIN_SHARDS`], so the
/// total exceeds the budget. That is the honest outcome: a pool with no shard is a pool that caches
/// nothing, and refusing to start would be a configuration this server could run but declines to.
fn divide_shards(count: usize) -> Vec<usize> {
    divide_shards_from(count, CACHE_SHARD_BUDGET)
}

/// Divide `budget` across `count` pools, evenly with the remainder to the pools in declaration
/// order — the divisor [`divide_shards`] and the shared-pool budget share.
fn divide_shards_from(count: usize, budget: usize) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    let even = (budget / count).max(CACHE_MIN_SHARDS);
    let spent = even * count;
    let remainder = budget.saturating_sub(spent);
    (0..count)
        .map(|index| if index < remainder { even + 1 } else { even })
        .collect()
}

/// Every site's cache, resolved, plus the pools they select from.
///
/// Built once per configuration generation. The request path asks it for one site's policy, which
/// is one `BTreeMap` lookup on a name it already holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteCache {
    /// The pools, empty when the deployment has no cache.
    pools: CachePools,
    /// One entry per site, the unnamed one included under [`crate::config::DEFAULT_SITE_KEY`].
    by_site: BTreeMap<String, ResolvedSiteCache>,
}

impl SiteCache {
    /// Resolve every site's cache from a configuration.
    ///
    /// Sites are resolved even when the deployment's cache is off, so `check` can say *why* a site's
    /// table does nothing. Nothing is allocated: a [`ResolvedSiteCache`] is configuration, not
    /// storage.
    pub fn from_config(config: &crate::config::Config) -> Result<Self, String> {
        let cache = &config.server.cache;
        let mut by_site = BTreeMap::new();
        by_site.insert(
            crate::config::DEFAULT_SITE_KEY.to_string(),
            ResolvedSiteCache::resolve(cache, None, "server.cache")?,
        );
        for (name, site) in &config.sites {
            by_site.insert(
                name.clone(),
                ResolvedSiteCache::resolve(
                    cache,
                    site.cache.as_ref(),
                    &format!("sites.{name}.cache"),
                )?,
            );
        }

        Ok(SiteCache {
            pools: CachePools::plan(cache, &config.sites),
            by_site,
        })
    }

    /// The pools this deployment declares.
    pub fn pools(&self) -> &CachePools {
        &self.pools
    }

    /// Whether the deployment has a cache at all.
    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    /// One site's policy, or `None` for a name this configuration does not serve.
    pub fn for_site(&self, name: &str) -> Option<&ResolvedSiteCache> {
        self.by_site.get(name)
    }

    /// Every site's policy, the unnamed one first, for `check`.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &ResolvedSiteCache)> + '_ {
        self.by_site.iter()
    }
}
