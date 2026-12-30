//! `[server.cache]`: the HTTP cache, its pools, its rules, and its control plane.
//!
//! # Why this is not part of a route
//!
//! A route answers "which layer or backend serves this request". A cache rule answers "may this
//! response be stored, and for how long". The two overlap on paths constantly, and the overlap is
//! expected rather than a sign that one table should own the other:
//!
//! - a cache rule may match a path no route mentions, because the default backend serves it;
//! - a route may name a backend whose responses a rule caches without ever spelling the backend;
//! - a backend can be changed without touching cache policy, and a TTL can be changed without
//!   touching routing;
//! - neither table can silently disable the other: cache bypass conditions are hard, and route
//!   redirects, static-versus-dynamic policy and backend selection are unchanged.
//!
//! It is also the shape a CDN configuration is written in everywhere else, and it keeps the cache
//! readable on its own: an operator can review caching without reading the route table, and add
//! routes without re-deciding TTLs.
//!
//! # One table, and the pools inside it
//!
//! `[server.cache]` **is** the default pool. It is not a separate global object plus a pool; the
//! table holds the default pool's storage beside the policy every site inherits, and
//! `[server.cache.pools.<name>]` adds more pools with the same storage keys. A site that names no
//! `pool` uses the default, so a simple deployment writes exactly one table.
//!
//! The three table-valued blocks differ deliberately, and each difference is documented where it
//! is applied — see [`crate::cache`] for `rules` replacing, `bypass` merging additively, and `key`
//! inheriting key by key.

use super::*;

/// The HTTP cache: storage, bounds, default policy, and the ordered rules.
///
/// Absent means no cache at all, which is the default for every deployment that upgrades.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Whether this deployment caches at all.
    ///
    /// **Required, with no default**, and that is the one place this table departs from the
    /// presence-is-the-switch rule the other features follow. A cache changes which responses
    /// reach a backend and how old a client's copy may be, so it is a statement a deployment makes
    /// rather than one it discovers: a table whose other keys were written while an operator was
    /// still deciding must not start storing responses because it parses.
    ///
    /// A site may state its own `enabled`, which is what lets one host cache and another not.
    pub enabled: bool,

    /// Which storage driver holds the pool's entries.
    ///
    /// `memory` keeps entries in this process's heap; `disk` stores each entry in one file under
    /// [`CacheConfig::path`] and keeps only the metadata and a mapping in memory. Invalidation sharing is a
    /// separate axis: see [`CacheConfig::epoch`].
    #[serde(default)]
    pub driver: CacheDriver,

    /// Whether this cache's pools live per worker or are shared by the deployment.
    ///
    /// Absent means [`CacheScope::Worker`]. See [`CacheScope`] for what each value means.
    #[serde(default)]
    pub scope: Option<CacheScope>,

    /// The directory a `driver = "disk"` pool stores its files in, relative to the configuration file.
    ///
    /// A named pool that states no `path` gets its own subdirectory of this one, so two pools can never
    /// share a directory. Refused when the pool's driver is `memory`, where nothing would read it.
    #[serde(default)]
    pub path: Option<PathBuf>,

    /// How many bytes of responses this pool may hold.
    ///
    /// Counted as body bytes plus an estimate for the metadata beside them, and the documentation
    /// says so beside the number: the map's own overhead is roughly two to three times the counted
    /// bytes, so `"256MiB"` is a process that may hold substantially more heap.
    ///
    /// **Not a policy.** It states how much may be held; what happens when a new entry does not fit
    /// is [`CacheConfig::eviction`], and the cache evicts rather than refusing, because a cached
    /// response is by definition a copy the origin can produce again.
    #[serde(default = "default_cache_max_bytes")]
    pub max_bytes: ByteSize,

    /// The largest single response that may be stored.
    ///
    /// A response larger than this is streamed to the client and never committed, which is what
    /// keeps one large download from evicting a shard's worth of pages. `0` is refused rather than
    /// read as "unlimited": an uncapped object is an out-of-memory risk taken on behalf of a client
    /// that asked for a page.
    #[serde(default = "default_cache_max_object_bytes")]
    pub max_object_bytes: ByteSize,

    /// What to evict when a new entry does not fit.
    #[serde(default)]
    pub eviction: CacheEviction,

    /// How long a request may wait for an identical request already filling the same key.
    ///
    /// The bound on request collapse. A wait that expires is an ordinary origin request, because a
    /// cache must never make a site unavailable: the request path may not depend on a fill
    /// finishing.
    #[serde(default = "default_cache_lock_wait")]
    pub lock_wait: TimeSpan,

    /// Whether a response's own `Cache-Control`/`Expires` may state a longer lifetime than a rule.
    ///
    /// Default `true`, and the consequence is worth stating: the static layer emits
    /// `Cache-Control: public, max-age=3600` by default, so a rule that serves static files with
    /// `ttl = "15s"` and leaves this on would cache them for an hour. A rule that must win states
    /// `respect_origin_headers = false`, and the static documentation says so beside
    /// `cache_control`.
    #[serde(default = "default_true")]
    pub respect_origin_headers: bool,

    /// The longest lifetime any entry may have, whatever a rule or an origin says.
    ///
    /// A safety cap rather than a policy: it bounds how stale a response may be after a purge
    /// fails, and how long a mistyped `ttl = "30d"` can live. It caps the freshness lifetime, not
    /// the stale windows below it.
    #[serde(default = "default_cache_max_ttl")]
    pub max_ttl: TimeSpan,

    /// The lifetime of a response whose origin states none, when a rule states none either.
    ///
    /// `"0s"` means **"the application must state freshness"** rather than "cache forever". It is
    /// the default because heuristic freshness is not applied: a response with no lifetime is
    /// cached only when a matching rule states one.
    #[serde(default)]
    pub default_ttl: TimeSpan,

    /// A separate lifetime for cached `404` and `410` responses.
    ///
    /// Its own key because a missing page often becomes present later, so it must not inherit a
    /// page's lifetime. With no value, a `404`/`410` is cached only when the origin states a
    /// lifetime or a rule opts in by listing the status in its own `status_codes`.
    #[serde(default)]
    pub negative_ttl: Option<TimeSpan>,

    /// How long a stale entry may be served while one request refreshes it.
    #[serde(default = "default_cache_stale_while_revalidate")]
    pub stale_while_revalidate: TimeSpan,

    /// How long a stale entry may be served when the origin fails.
    #[serde(default = "default_cache_stale_if_error")]
    pub stale_if_error: TimeSpan,

    /// Whether a rule may store a file the static layer served.
    ///
    /// Off by default **even when dynamic caching is on**, because a static cache hit can outlive
    /// the deploy that replaced the file. A deployment that wants it either has versioned URLs or
    /// an invalidation path it has tested; both are statements rather than defaults.
    #[serde(default)]
    pub allow_static: bool,

    /// Whether every response carries an `X-Volucer-Cache` outcome header.
    ///
    /// Off by default, and server-only. A cache that announced itself on every public response would
    /// be telling the internet how a deployment is built, and the header is worth having exactly when
    /// an operator is *investigating* — where it saves the difference between "the cache is not
    /// working" and "this rule does not match", which otherwise takes a configuration read to
    /// distinguish.
    ///
    /// The value is a closed set — `HIT`, `MISS`, `STALE`, `REFRESH`, `ERROR`, `BYPASS`, `UNCACHED` —
    /// and never a key, a tag, a pool name or a backend name: see `docs/15-HTTP-CACHE.md` for why the
    /// last three are one word in a public header.
    #[serde(default)]
    pub diagnostic: bool,

    /// The hard denial conditions, consulted before any rule.
    #[serde(default)]
    pub bypass: CacheBypassConfig,

    /// What the primary and variant key are made of.
    #[serde(default)]
    pub key: CacheKeyConfig,

    /// Tag ingestion and purge behaviour.
    #[serde(default)]
    pub purge: CachePurgeConfig,

    /// Where the invalidation epoch lives, and how a shared one is reached.
    ///
    /// One per process rather than per pool: an invalidation names a URL and reaches every pool, so a
    /// fleet either shares its counter or does not.
    #[serde(default)]
    pub epoch: CacheEpochConfig,

    /// Ordered cache rules: **the first one whose selectors all match wins**.
    ///
    /// The same first-match convention the route table uses, applied to a different question, and
    /// the order is load-bearing rather than incidental: a rule that selects by status must come
    /// last, or it claims every response with that status.
    #[serde(default)]
    pub rules: Vec<CacheRuleConfig>,

    /// Additional pools, by name, holding the same storage keys as this table.
    ///
    /// A `BTreeMap`, so a report lists pools in a stable order that does not depend on how the file
    /// happened to be laid out. A pool a site names must be declared here; a pool no site names is
    /// reported by `volucer check` rather than allocating memory nothing will fill.
    #[serde(default)]
    pub pools: BTreeMap<String, CachePoolConfig>,
}

impl CacheConfig {
    /// Whether this table asks for a working cache, as opposed to settings prepared for later.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Which lifetime this cache's pools have within a deployment.
    ///
    /// The knob for a multi-process deployment: under `embedded_prefork` the default `"worker"`
    /// gives every worker its own pools, and `"shared"` puts one pool in a shared-memory region
    /// the supervisor creates before it forks, so every worker reads and writes the same entries.
    /// A single-process deployment has one process either way, so the key is refused there rather
    /// than silently ignored.
    pub fn scope(&self) -> CacheScope {
        self.scope.unwrap_or_default()
    }

    /// The pool a site's `pool` key selects, with inheritance applied.
    ///
    /// `None` when the name was never declared, which validation refuses; a caller that skipped
    /// validation gets `None` and therefore caches nothing rather than inventing a pool.
    pub fn pool(&self, name: &str) -> Option<CachePoolConfig> {
        self.pools.get(name).map(|pool| pool.resolved_against(self))
    }

    /// The default pool, which is this table's own storage keys.
    pub fn default_pool(&self) -> CachePoolConfig {
        CachePoolConfig {
            driver: Some(self.driver),
            path: self.path.clone(),
            max_bytes: Some(self.max_bytes),
            max_object_bytes: Some(self.max_object_bytes),
            eviction: Some(self.eviction),
            lock_wait: Some(self.lock_wait),
        }
    }
}

/// The default command deadline for a shared pool.
///
/// **Short, and deliberately so.** This is the bound on how long a cache may delay a request it was
/// meant to accelerate; a Redis that cannot answer in two seconds is a miss, not a stall. It is far
/// below the KV store's default for the opposite reason — a KV read is the request's answer, while a
/// cache lookup has an origin to fall back to.
fn default_cache_read_timeout() -> TimeSpan {
    TimeSpan::from_secs(2)
}

/// The default key prefix for a shared pool.
fn default_cache_key_prefix() -> String {
    DEFAULT_CACHE_KEY_PREFIX.to_string()
}

/// Which lifetime a cache's pools have within a deployment.
///
/// A single-process deployment has one process, so the question does not arise there and the key
/// is refused. Under `embedded_prefork` there are `processes` workers and the answer matters:
///
/// - `Worker` (the default) — every worker process builds and owns its own pools, so a cold entry
///   is fetched once per worker and the control plane fans an invalidation out to every worker.
/// - `Shared` — one pool for the whole deployment, built over a shared-memory region the supervisor
///   maps before it forks: a fill in one worker is a hit in every other, the accounting is one bound
///   for the deployment rather than `processes` of them, and a purge reaches all of them at once.
///   It needs Linux (memfd plus robust process-shared mutexes) and works with either driver: a
///   shared memory pool keeps entries in the region, a shared disk pool keeps one index in the
///   region and the bodies in one file per variant under the pool's `path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    /// Each worker process owns its own pool (the default).
    #[default]
    Worker,
    /// One pool shared by the whole deployment, in a shared-memory region every worker maps.
    ///
    /// Implemented under `embedded_prefork` on Linux for both drivers: the supervisor creates one
    /// memfd region per pool before it forks, so the manager's workers inherit the same mapping and
    /// a hit in one worker is a hit in all of them. For `driver = "disk"` the region holds the
    /// index (metadata, `Vary` table, purge records and locks) and the bodies stay one cache file
    /// per variant under `path`; the supervisor holds the directory lock and rebuilds the index by
    /// scanning the directory and replaying the invalidation journal before forking. It is refused
    /// on other platforms, which have no process-shared robust mutex to guard the region.
    Shared,
}

impl CacheScope {
    /// The scope's name, as it is written in configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheScope::Worker => "worker",
            CacheScope::Shared => "shared",
        }
    }

    /// Whether this scope promises one pool for the whole deployment.
    pub fn is_shared(self) -> bool {
        matches!(self, CacheScope::Shared)
    }
}

/// Which storage driver holds cache entries.
///
/// `memory` keeps entries in this process's heap; `disk` stores each entry in one file under the pool's
/// `path` and keeps only the metadata and a mapping in memory. The invalidation epoch is a separate table,
/// [`CacheEpochConfig`], so a deployment can pair a disk pool with either a local or a shared counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheDriver {
    /// This process's heap.
    #[default]
    Memory,
    /// One file per variant under the pool's `path`.
    Disk,
}

impl CacheDriver {
    /// The driver's name, as it is written in configuration. For `check` and for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheDriver::Memory => "memory",
            CacheDriver::Disk => "disk",
        }
    }

    /// Whether this driver keeps its entries in files on disk.
    pub fn is_disk(self) -> bool {
        matches!(self, CacheDriver::Disk)
    }

    /// Whether this driver enforces its byte bound itself.
    ///
    /// Both drivers do; the method exists because the reporting code and the `check` output ask the
    /// question rather than matching on the enum in two places.
    pub fn enforces_its_own_bound(self) -> bool {
        true
    }
}

/// What to evict when a new entry does not fit a pool's bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheEviction {
    /// Least recently used, per shard. The default, and what a mixed work load wants.
    #[default]
    Lru,
    /// Soonest expiry first. Suits a pool dominated by many short-lived objects with different
    /// lifetimes — immutable assets beside a short page TTL, for instance.
    TtlFirst,
}

impl CacheEviction {
    /// The policy's name, as it is written in configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheEviction::Lru => "lru",
            CacheEviction::TtlFirst => "ttl-first",
        }
    }
}

/// One pool's storage keys, every one of them optional because a pool inherits what it omits.
///
/// **Storage only.** A pool owns memory, a driver and a bound; a site owns policy. Keeping the two
/// apart is what makes "give this tenant its own byte budget" a single table rather than a second
/// inheritance path for TTLs, and it is why `[[server.cache.pools.x.rules]]` cannot be written:
/// `deny_unknown_fields` refuses it with the name of the key.
///
/// # The driver's own keys are flat, and refused beside the wrong driver
///
/// `url`, `pool_size`, `read_timeout` and `key_prefix` sit beside `driver` rather than inside a nested
/// table, following `services.rs`: a nested `[server.cache.pools.assets.redis]` would be a level of
/// indirection that exists only to look like another file format, and an untyped `config` table is the
/// failure that module names — a misspelled key parses, is ignored, and leaves an operator with a
/// client pointed somewhere they did not write.
///
/// The cost of flat is that the keys are legal TOML beside `driver = "memory"`, where they mean
/// nothing. That is caught by name in validation rather than left silent, which is the whole reason
/// the check exists.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachePoolConfig {
    /// This pool's driver, inherited from `[server.cache]` when omitted.
    #[serde(default)]
    pub driver: Option<CacheDriver>,
    /// The directory this pool's files live in, for `driver = "disk"`.
    ///
    /// Refused beside `driver = "memory"`. A named pool that omits it gets a subdirectory of the
    /// server's path named after the pool, so two pools cannot share one directory.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// This pool's byte bound.
    ///
    /// Counted from the stored files for a disk pool and from body plus metadata for a memory pool.
    #[serde(default)]
    pub max_bytes: Option<ByteSize>,
    /// The largest response this pool may store.
    #[serde(default)]
    pub max_object_bytes: Option<ByteSize>,
    /// This pool's eviction policy.
    #[serde(default)]
    pub eviction: Option<CacheEviction>,
    /// This pool's collapse wait.
    #[serde(default)]
    pub lock_wait: Option<TimeSpan>,
}

impl CachePoolConfig {
    /// This pool's keys with `base`'s supplying whatever the pool did not state.
    pub fn resolved_against(&self, base: &CacheConfig) -> CachePoolConfig {
        CachePoolConfig {
            driver: Some(self.driver.unwrap_or(base.driver)),
            path: self.path.clone().or_else(|| base.path.clone()),
            max_bytes: Some(self.max_bytes.unwrap_or(base.max_bytes)),
            max_object_bytes: Some(self.max_object_bytes.unwrap_or(base.max_object_bytes)),
            eviction: Some(self.eviction.unwrap_or(base.eviction)),
            lock_wait: Some(self.lock_wait.unwrap_or(base.lock_wait)),
        }
    }
}

/// How many connections a shared pool keeps unless configured otherwise.
///
/// Unlike the KV store, where one call blocks one worker and the pool is sized to the worker count,
/// a cache lookup is driven by an asynchronous request. Sixteen is the same number `volucer-kv` uses
/// for the same reason — one per concurrent caller covers a pool of that size with none waiting — and
/// a deployment that needs more is one measuring a queue on the pool rather than on the server.
pub const DEFAULT_CACHE_REDIS_POOL_SIZE: usize = 16;

/// The prefix every key of a shared pool carries unless configured otherwise.
///
/// Ends in a colon, and the store appends the pool's name to it, so two pools in one deployment cannot
/// share entries even if an operator gives them the same prefix. It is a constant rather than an empty
/// default because an unprefixed key in a Redis somebody shares is a key that can collide with theirs.
pub const DEFAULT_CACHE_KEY_PREFIX: &str = "volucer:cache:";

/// The hard denial conditions: a matching request never touches the cache.
///
/// **Hard means before every rule, and it cannot be loosened.** A site's table adds to the server's
/// lists rather than replacing them, because a bypass is a safety statement: a site can tighten
/// what is cached and never re-enable a path the deployment bypasses.
///
/// The `status_codes` key reads differently here than on a rule, and the difference is not
/// cosmetic: **here it is a deny-list** (a status that would otherwise be stored is refused), and
/// on a rule it is an **allow-list** (only the statuses named may be stored).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheBypassConfig {
    /// Request methods that never touch the cache.
    ///
    /// Only the methods this cache would otherwise store are refused, so `GET` and `HEAD` cannot be
    /// written here — a deployment that wants no caching writes `enabled = false`. Everything else
    /// bypasses whether or not it is listed; listing it is documentation.
    #[serde(default)]
    pub methods: Vec<String>,

    /// Response statuses that are never stored, whatever a rule says.
    ///
    /// Origin errors are already refused by the safe default — every `5xx`, and every `4xx` except
    /// `404` and `410`, because those two are what negative caching is for. Writing a status here
    /// adds to that set, which is how a deployment refuses a `301` it is about to retire.
    #[serde(default)]
    pub status_codes: Vec<u16>,

    /// Request headers whose presence bypasses.
    ///
    /// `Authorization` is in the safe default and cannot be removed: a response to an authenticated
    /// request is the request's, not the next client's. Names are matched case-insensitively.
    #[serde(default)]
    pub headers_present: Vec<String>,

    /// Request cookies that bypass.
    ///
    /// **Any cookie bypasses unless this key says otherwise, and in this release the only value it
    /// may state is `["*"]`.** A name list is refused rather than honoured, because it fails open:
    /// `cookies_present = ["session"]` misses `cart_v2` the day an application adds it, and the bug
    /// that follows is one client's page served to another.
    #[serde(default)]
    pub cookies_present: Vec<String>,

    /// Request paths that bypass.
    ///
    /// A trailing `*` makes the entry a prefix (`"/admin/*"` matches `/admin/users`), and an entry
    /// with no `*` is an exact match (`"/login"` does not match `/login-help`). Literal rather than
    /// regular expressions, so what a rule can match is bounded by what a reader can see.
    #[serde(default)]
    pub paths: Vec<String>,
}

/// What the primary and variant key are made of.
///
/// The defaults are the safe ones: the host and the scheme are part of the key, and the query
/// string is taken exactly as it arrived. Each of the three departures is available and none is
/// the default, because each merges responses that may differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyConfig {
    /// Include the request's scheme (`http`/`https`) in the key.
    ///
    /// Supported as `false` and not recommended: it merges the cleartext and TLS answers to one
    /// URL, which may be two different responses — a redirect to HTTPS being the ordinary case.
    #[serde(default = "default_true")]
    pub include_scheme: bool,

    /// Include the `Host` header in the key.
    ///
    /// On by default, so two sites served from one process cannot share an entry even if they
    /// somehow reach the same pool. Turning it off is only meaningful for a deployment that has
    /// deliberately declared one cache namespace across names.
    #[serde(default = "default_true")]
    pub include_host: bool,

    /// Sort a query string's parameters before they reach the key.
    ///
    /// Off by default: parameter order and repeated parameters can be significant to an
    /// application, so merging `?a=1&a=2` with `?a=2&a=1` is a decision the deployment makes.
    #[serde(default)]
    pub query_sort: bool,

    /// Parameters that are dropped before the key is built.
    ///
    /// The only spelling of this key. It exists for campaign parameters (`utm_source`, `fbclid`),
    /// and it is deliberately not called "global": a deployment that needs a second policy for a
    /// second site states it on that site's `key` table.
    #[serde(default)]
    pub query_ignore: Vec<String>,

    /// Request headers that separate variants in addition to whatever the response's `Vary` names.
    ///
    /// A key policy that augments `Vary` also rewrites the public `Vary` header, so a downstream
    /// cache sees the same representation boundary this one does.
    #[serde(default)]
    pub vary_headers: Vec<String>,
}

impl Default for CacheKeyConfig {
    fn default() -> Self {
        CacheKeyConfig {
            include_scheme: true,
            include_host: true,
            query_sort: false,
            query_ignore: Vec::new(),
            vary_headers: Vec::new(),
        }
    }
}

/// Tag ingestion and purge behaviour.
///
/// One control plane per process, so this table is server-only: a site cannot choose a different
/// purge story, because a purge names a URL and the process routes it to whichever pool holds that
/// site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachePurgeConfig {
    /// Accept `Surrogate-Key` / `Cache-Tag` from a backend or origin as a cache-tag source.
    ///
    /// These are control metadata for this server, so when they are read they are stripped before
    /// the response reaches a client — the same reasoning that already strips `X-Sendfile`.
    #[serde(default)]
    pub enable_tags: bool,

    /// Mark an entry stale instead of removing it when a purge names it.
    ///
    /// A soft purge serves the stale copy once while one request revalidates, which is what a site
    /// with a large edge wants after changing a template. A request may override it per operation.
    #[serde(default)]
    pub soft_purge: bool,

    /// What a **completed** roll does to the cache.
    ///
    /// A deploy replaces the code behind every URL, so whatever is in the cache describes a version of the
    /// site that no longer exists. This is the one hook that lets a roll say so, and the default is `none`
    /// because invalidating is a decision rather than a side effect of restarting a worker.
    ///
    /// - `none` — the cache is left alone. What every deployment gets unless it asks.
    /// - `stale` — every entry is marked for revalidation. A warm cache stays warm: one request per URL goes
    ///   to the origin and the rest are served from the entry in the meantime. This is what most sites want.
    /// - `clear` — every pool is emptied. The most correct answer and the most expensive one: every hot URL
    ///   becomes a miss at once, which the origin sees as a spike right after a deploy.
    ///
    /// **Only a completed roll acts.** A sweep that left a slot behind has not deployed everything, so
    /// invalidating then would throw away entries for a deploy that has not finished — and the next sweep,
    /// which does complete, would invalidate again.
    #[serde(default)]
    pub on_roll: CacheOnRoll,
}

/// What a completed roll does to the cache.
///
/// Separate from [`CachePurgeConfig::soft_purge`] because they answer different questions: that one is what
/// an operator's *purge* does, and this one is what a *deploy* does. A site can want a hard purge and a soft
/// roll, or the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheOnRoll {
    /// Leave the cache alone.
    #[default]
    None,
    /// Mark every entry for revalidation.
    Stale,
    /// Empty every pool.
    Clear,
}

impl CacheOnRoll {
    /// The value's name, as it is written in configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheOnRoll::None => "none",
            CacheOnRoll::Stale => "stale",
            CacheOnRoll::Clear => "clear",
        }
    }

    /// Whether a roll invalidates at all.
    pub fn invalidates(self) -> bool {
        !matches!(self, CacheOnRoll::None)
    }
}

impl Default for CachePurgeConfig {
    fn default() -> Self {
        CachePurgeConfig {
            enable_tags: false,
            soft_purge: false,
            on_roll: CacheOnRoll::None,
        }
    }
}

/// Where the cache's invalidation epoch lives, and how a shared one is reached.
///
/// Separate from the storage driver because the two answer different questions: a disk pool can keep
/// entries locally while still sharing its invalidation counter, and a memory pool can share one too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheEpochConfig {
    /// Which driver holds the invalidation counter.
    ///
    /// `local` is this process's own counter and needs nothing. `redis` reads and publishes one counter in
    /// a server another process owns, so a purge reaches every instance within [`CacheEpochConfig::refresh`].
    #[serde(default)]
    pub driver: CacheEpochDriver,

    /// How often a shared epoch is refreshed from the server.
    ///
    /// **This is the visibility window, and it is not zero.** A purge in another instance is noticed when this
    /// process next reads the counter, so a `"1s"` value means up to a second of a peer serving what was just
    /// invalidated. `"0s"` is refused — it would put a network round trip on every hit.
    #[serde(default = "default_cache_epoch_refresh")]
    pub refresh: TimeSpan,

    /// The Redis URL, for `driver = "redis"`. May carry a credential, so reports redact the userinfo.
    #[serde(default)]
    pub url: Option<String>,

    /// How many connections a shared epoch keeps.
    #[serde(default = "default_cache_epoch_pool_size")]
    pub pool_size: usize,

    /// How long one Redis command may take before the read fails back to the last value this process saw.
    #[serde(default = "default_cache_read_timeout")]
    pub read_timeout: TimeSpan,

    /// The prefix the epoch key carries; the deployment shares one counter under it.
    #[serde(default = "default_cache_key_prefix")]
    pub key_prefix: String,
}

impl Default for CacheEpochConfig {
    fn default() -> Self {
        CacheEpochConfig {
            driver: CacheEpochDriver::Local,
            refresh: default_cache_epoch_refresh(),
            url: None,
            pool_size: default_cache_epoch_pool_size(),
            read_timeout: default_cache_read_timeout(),
            key_prefix: default_cache_key_prefix(),
        }
    }
}

/// Which driver holds the cache's invalidation epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheEpochDriver {
    /// This process's own counter. Correct for one node, and the default.
    #[default]
    Local,
    /// One counter for the fleet, read from Redis.
    ///
    /// Behind the `redis` cargo feature in effect: `validate` refuses it in a build that cannot read the
    /// counter, and a build without the feature has no way to parse it meaningfully.
    Redis,
}

impl CacheEpochDriver {
    /// The value's name, as it is written in configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheEpochDriver::Local => "local",
            CacheEpochDriver::Redis => "redis",
        }
    }

    /// Whether a purge reaches other processes.
    pub fn is_shared(self) -> bool {
        matches!(self, CacheEpochDriver::Redis)
    }
}

/// How often a shared epoch is refreshed.
///
/// One second: fast enough that an operator who purges and then loads the page sees the new answer, slow
/// enough that a busy pool reads the counter once per thousand requests rather than once per request.
fn default_cache_epoch_refresh() -> TimeSpan {
    TimeSpan::from_secs(1)
}

fn default_cache_epoch_pool_size() -> usize {
    DEFAULT_CACHE_REDIS_POOL_SIZE
}

/// One ordered cache rule: its selectors, and the policy it applies to what they select.
///
/// Every selector that is written must match; the first such rule wins. A rule that states no
/// selector at all would match every request, so it is refused — `default_ttl` is what says "this
/// applies when nothing else does".
///
/// A key a rule does not state is inherited from the plan's scalars, which is what makes a rule
/// list read as a series of exceptions rather than a restatement of the whole policy. The two
/// exceptions are `require_public` and `allow_static`, which are opt-ins: a rule that does not
/// state them does not require a public response and does not cache a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheRuleConfig {
    /// This rule's name.
    ///
    /// **Required**, and not decoration: the name is part of the cache key, so changing a rule's
    /// selectors cannot serve an entry stored under the old rule's policy. It is also what
    /// `volucer check` reports and what a shadowed-rule warning has to quote.
    pub name: String,

    /// What this rule is for, in the operator's own words. Printed by `check`.
    #[serde(default)]
    pub description: Option<String>,

    /// Path patterns this rule matches.
    ///
    /// A trailing `*` is a prefix, and an entry without one is an exact match — the same rule
    /// `[server.cache.bypass] paths` follows, so one reading of a path pattern serves both.
    #[serde(default)]
    pub paths: Vec<String>,

    /// File extensions this rule matches, case-insensitively and with the leading dot optional.
    ///
    /// The cache owns its own matcher, so a list works here where a route's single `path_suffix`
    /// cannot: `extensions = ["css", "js", "png"]` is one rule rather than three.
    #[serde(default)]
    pub extensions: Option<Vec<String>>,

    /// Host patterns this rule matches, in the same spelling a site's `hosts` uses.
    #[serde(default)]
    pub hosts: Vec<String>,

    /// Methods this rule matches. Absent means `GET` and `HEAD`, which are the only methods stored.
    #[serde(default)]
    pub methods: Option<Vec<String>>,

    /// Which response statuses this rule may store. Absent means the default set.
    ///
    /// **An allow-list**, unlike the deny-list of the same name on `[server.cache.bypass]`. A rule
    /// that lists `404` or `410` is the negative-cache opt-in described by
    /// [`CacheConfig::negative_ttl`].
    #[serde(default)]
    pub status_codes: Option<Vec<u16>>,

    /// The lifetime to give a matched response whose origin states none.
    ///
    /// A fallback, never an override: with `respect_origin_headers` on, a shorter origin directive
    /// still wins, and `max_ttl` still caps both.
    #[serde(default)]
    pub ttl: Option<TimeSpan>,

    /// This rule's stale-while-revalidate window, inherited when omitted.
    #[serde(default)]
    pub stale_while_revalidate: Option<TimeSpan>,

    /// This rule's stale-if-error window, inherited when omitted.
    #[serde(default)]
    pub stale_if_error: Option<TimeSpan>,

    /// Require the response to say `public` (or carry `s-maxage`) before this rule stores it.
    ///
    /// An opt-in, and the reason is the one this whole feature keeps returning to: a response that
    /// says nothing about cacheability is not this server's to cache. `private`, `no-store` and an
    /// unsafe cookie or authorization context still bypass.
    #[serde(default)]
    pub require_public: bool,

    /// Whether this rule lets the origin state a longer lifetime. Inherited when omitted.
    ///
    /// The key exists per rule because of the overlap with the static layer: a rule serving files
    /// must state `false` to win against the `Cache-Control` that layer emits.
    #[serde(default)]
    pub respect_origin_headers: Option<bool>,

    /// Whether this rule may store a file the static layer served. Inherited when omitted.
    #[serde(default)]
    pub allow_static: Option<bool>,

    /// The `Cache-Control: max-age` a browser is told when this server answers from its cache.
    ///
    /// A browser copy cannot be purged, so validation refuses a value above the site's `max_ttl`.
    /// Refused on a status-only rule, which cannot govern how a response is served.
    #[serde(default)]
    pub browser_ttl: Option<TimeSpan>,

    /// Add `immutable` to the browser `Cache-Control`. Requires `browser_ttl`.
    #[serde(default)]
    pub immutable: bool,
}

/// `[sites.<name>.cache]`: this site's own policy, with inheritance applied.
///
/// Not a copy of `[server.cache]`. The keys that describe *this process* stay server-only, and the
/// keys that describe *this site's traffic* may be overridden — the same shape the file already
/// uses for compression and static files.
///
/// The three table-valued blocks differ, and each difference is deliberate:
///
/// - `rules` **replaces** the server's list. `routes` already behaves this way — "a host that states
///   one route does not inherit the other twenty" — and it is what makes a site's rule order a
///   property of that site.
/// - `bypass` **merges additively**. A bypass is a safety statement, so a site can tighten but not
///   loosen; there is deliberately no way to re-enable caching for a path the server bypasses.
/// - `key` **inherits key by key**, so a site that changes `query_ignore` keeps the server's
///   `include_host`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheOverrides {
    /// Which pool holds this site's entries. Absent means the default pool.
    ///
    /// The one key that selects storage without naming a bound, which is what keeps the pool model
    /// from becoming a per-site sizing exercise: a site says where its working set lives, and the
    /// pool says how large that is.
    #[serde(default)]
    pub pool: Option<String>,

    /// Whether this site caches at all.
    #[serde(default)]
    pub enabled: Option<bool>,

    /// This site's fallback lifetime for a response whose origin states none.
    #[serde(default)]
    pub default_ttl: Option<TimeSpan>,

    /// This site's lifetime for cached `404` and `410` responses.
    ///
    /// A site can state a negative lifetime; it cannot remove one it would otherwise inherit,
    /// because "unset" and "inherit" would then be two spellings of one key.
    #[serde(default)]
    pub negative_ttl: Option<TimeSpan>,

    /// This site's ceiling on any entry's lifetime.
    #[serde(default)]
    pub max_ttl: Option<TimeSpan>,

    /// This site's stale-while-revalidate window.
    #[serde(default)]
    pub stale_while_revalidate: Option<TimeSpan>,

    /// This site's stale-if-error window.
    #[serde(default)]
    pub stale_if_error: Option<TimeSpan>,

    /// Whether this site's origin may state a lifetime of its own.
    #[serde(default)]
    pub respect_origin_headers: Option<bool>,

    /// Whether this site's rules may store files from its document root.
    #[serde(default)]
    pub allow_static: Option<bool>,

    /// This site's bypass conditions, **added to** the server's.
    #[serde(default)]
    pub bypass: Option<CacheBypassConfig>,

    /// This site's key policy, **inherited key by key** from the server's.
    #[serde(default)]
    pub key: Option<CacheKeyOverrides>,

    /// This site's rule list, which **replaces** the server's for this site only.
    ///
    /// The one surprising consequence is worth stating in the documentation rather than left to be
    /// discovered: a site that writes any rule loses the server's whole list, so a server rule for
    /// `/assets/*` no longer applies there, and that site's `/assets/logo.png` falls to its own
    /// `default_ttl`.
    #[serde(default)]
    pub rules: Option<Vec<CacheRuleConfig>>,
}

/// A site's `[sites.<name>.cache.key]`, every key optional so inheritance is per key.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyOverrides {
    #[serde(default)]
    pub include_scheme: Option<bool>,
    #[serde(default)]
    pub include_host: Option<bool>,
    #[serde(default)]
    pub query_sort: Option<bool>,
    #[serde(default)]
    pub query_ignore: Option<Vec<String>>,
    #[serde(default)]
    pub vary_headers: Option<Vec<String>>,
}

impl CacheKeyOverrides {
    /// The server's key policy with this site's answers applied over it.
    pub fn apply_to(&self, base: &CacheKeyConfig) -> CacheKeyConfig {
        CacheKeyConfig {
            include_scheme: self.include_scheme.unwrap_or(base.include_scheme),
            include_host: self.include_host.unwrap_or(base.include_host),
            query_sort: self.query_sort.unwrap_or(base.query_sort),
            query_ignore: self
                .query_ignore
                .clone()
                .unwrap_or_else(|| base.query_ignore.clone()),
            vary_headers: self
                .vary_headers
                .clone()
                .unwrap_or_else(|| base.vary_headers.clone()),
        }
    }
}

/// The keys a site's cache table may not state, with the reason each is server-only.
///
/// **Refused by name rather than by `deny_unknown_fields`**, because "unknown field `driver`" is
/// true and explains nothing: the key exists, it is simply not this table's to state. Each reason
/// names where the key does belong, so the message reaches the line that has to change.
pub const SERVER_ONLY_CACHE_KEYS: &[(&str, &str)] = &[
    (
        "driver",
        "one driver per process, so it is chosen on [server.cache]",
    ),
    (
        "path",
        "the disk directory describes a pool, and pools are declared on [server.cache] and \
         [server.cache.pools.<name>]",
    ),
    (
        "epoch",
        "there is one invalidation epoch per process, so it is configured on [server.cache.epoch]",
    ),
    (
        "max_bytes",
        "a byte bound describes a pool, and pools are declared on [server.cache] and \
         [server.cache.pools.<name>]",
    ),
    (
        "max_object_bytes",
        "an object bound describes a pool, and pools are declared on [server.cache] and \
         [server.cache.pools.<name>]",
    ),
    (
        "eviction",
        "an eviction policy describes a pool, and pools are declared on [server.cache] and \
         [server.cache.pools.<name>]",
    ),
    (
        "lock_wait",
        "the collapse wait describes this process's pools, not one site's traffic",
    ),
    (
        "diagnostic",
        "the diagnostic header is a statement about this deployment, not about one site: it exposes \
         that a cache exists on every response, which is not a per-site policy",
    ),
    (
        "pools",
        "a site may not define a pool; name one with `pool = \"<name>\"`",
    ),
    (
        "purge",
        "there is one purge plane and one grant list, so it is configured on [server.cache.purge]",
    ),
];

/// Refuse a site-only-wrong cache key before any type is built.
///
/// A table-level scan, like the unit-key migration's, and for the same reason: it covers every
/// site however many there are, and it reports the key the operator actually wrote. Returns the
/// configuration path of the first offending key, with a sentence naming where it belongs.
pub fn find_server_only_site_cache_key(table: &toml::Table) -> Option<String> {
    let sites = table.get("sites")?.as_table()?;
    for (name, site) in sites {
        let Some(cache) = site
            .as_table()
            .and_then(|site| site.get("cache"))
            .and_then(toml::Value::as_table)
        else {
            continue;
        };
        for (key, reason) in SERVER_ONLY_CACHE_KEYS {
            if cache.contains_key(*key) {
                return Some(format!(
                    "sites.{name}.cache.{key} is not a site key: {reason} \
                     (sites.{name}.cache states only this site's policy, and `pool` to choose \
                     where its entries live)"
                ));
            }
        }
    }
    None
}

/// Refuse the cache spellings this release moved, before deserialization reports them as unknown.
///
/// `driver = "redis"` used to mean a shared invalidation epoch rather than a storage driver, and its
/// connection keys sat flat on `[server.cache]` or a pool. They now live on `[server.cache.epoch]`.
pub fn find_legacy_cache_key(table: &toml::Table) -> Option<String> {
    let cache = table
        .get("server")
        .and_then(toml::Value::as_table)
        .and_then(|server| server.get("cache"))
        .and_then(toml::Value::as_table)?;

    if matches!(
        cache.get("driver").and_then(toml::Value::as_str),
        Some("redis")
    ) {
        return Some(
            "server.cache.driver = \"redis\" no longer selects storage: the cache stores entries in \
             `memory` or on `disk`, and a shared invalidation epoch is configured on \
             [server.cache.epoch] with driver = \"redis\""
                .to_string(),
        );
    }
    for key in ["url", "pool_size", "read_timeout", "key_prefix"] {
        if cache.contains_key(key) {
            return Some(format!(
                "server.cache.{key} moved to server.cache.epoch.{key}, because it configures the \
                 shared invalidation epoch rather than the storage driver"
            ));
        }
    }
    if let Some(purge) = cache.get("purge").and_then(toml::Value::as_table) {
        for (old, new) in [("epoch", "driver"), ("epoch_refresh", "refresh")] {
            if purge.contains_key(old) {
                return Some(format!(
                    "server.cache.purge.{old} moved to server.cache.epoch.{new}; the invalidation \
                     epoch now has its own [server.cache.epoch] table"
                ));
            }
        }
    }
    for (name, pool) in cache
        .get("pools")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
    {
        let Some(pool) = pool.as_table() else {
            continue;
        };
        if matches!(
            pool.get("driver").and_then(toml::Value::as_str),
            Some("redis")
        ) {
            return Some(format!(
                "server.cache.pools.{name}.driver = \"redis\" no longer selects storage: use \
                 driver = \"memory\" or \"disk\" on the pool, and configure the shared epoch on \
                 [server.cache.epoch]"
            ));
        }
        for key in ["url", "pool_size", "read_timeout", "key_prefix"] {
            if pool.contains_key(key) {
                return Some(format!(
                    "server.cache.pools.{name}.{key} was removed: the shared invalidation epoch is \
                     configured once on server.cache.epoch.{key}, not per pool"
                ));
            }
        }
    }
    None
}

fn default_cache_max_bytes() -> ByteSize {
    ByteSize::from_bytes(256 * 1024 * 1024)
}

fn default_cache_max_object_bytes() -> ByteSize {
    ByteSize::from_bytes(2 * 1024 * 1024)
}

fn default_cache_lock_wait() -> TimeSpan {
    TimeSpan::from_secs(1)
}

fn default_cache_max_ttl() -> TimeSpan {
    TimeSpan::from_secs(365 * 24 * 60 * 60)
}

fn default_cache_stale_while_revalidate() -> TimeSpan {
    TimeSpan::from_secs(30)
}

fn default_cache_stale_if_error() -> TimeSpan {
    TimeSpan::from_secs(60)
}
