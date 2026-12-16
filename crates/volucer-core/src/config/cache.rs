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

    /// Which driver holds the pool's **invalidation epoch**.
    ///
    /// **One driver per process**, so this key is server-only; a site states `pool` instead. `memory`
    /// is this process's own counter; `redis` is a counter in a server another process owns, shared
    /// between Volucer instances and surviving a restart of one. `redis` exists only behind the `redis`
    /// cargo feature, so a build without it refuses the table at *parse* time rather than starting a
    /// server whose every lookup fails.
    ///
    /// **The entries stay in this process's heap either way.** `redis` moves the counter, never the
    /// bytes: the hit path reads memory and never touches the network, which is the whole reason the
    /// lookup can stay a comparison of numbers it already holds. What a shared counter buys is that a
    /// purge in one instance is seen by the others within `[server.cache.purge] epoch_refresh` — so a
    /// `redis` pool with `epoch = "local"` shares nothing at all.
    ///
    /// Its own settings — `url`, `pool_size`, `read_timeout`, `key_prefix` — are flat siblings of this
    /// key and are refused by name when `driver = "memory"`, where nothing would read them.
    #[serde(default)]
    pub driver: CacheDriver,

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

    /// The Redis URL, for `driver = "redis"`, and the default for every pool that states none.
    ///
    /// Flat beside `driver` for the reason [`CachePoolConfig`] documents. **Redacted by `check` and
    /// `config.describe`**, because it may carry a password.
    #[serde(default)]
    pub url: Option<String>,

    /// How many connections a shared pool keeps, inherited by every pool that states none.
    ///
    /// `Option` rather than a defaulted number, so "the file wrote `pool_size`" stays distinguishable
    /// from "resolution filled it in" — which is what makes a redis key written beside a heap driver
    /// detectable at all. [`CacheConfig::default_pool`] applies the default.
    #[serde(default)]
    pub pool_size: Option<usize>,

    /// How long one Redis command may take before the lookup fails open, inherited by every pool.
    #[serde(default)]
    pub read_timeout: Option<TimeSpan>,

    /// The key prefix a shared pool's keys carry, inherited by every pool that states none.
    ///
    /// The pool's own name is appended to it, so two pools cannot share entries whatever this says.
    #[serde(default)]
    pub key_prefix: Option<String>,
}

impl CacheConfig {
    /// Whether this table asks for a working cache, as opposed to settings prepared for later.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The pool a site's `pool` key selects, with inheritance applied.
    ///
    /// `None` when the name was never declared, which validation refuses; a caller that skipped
    /// validation gets `None` and therefore caches nothing rather than inventing a pool.
    pub fn pool(&self, name: &str) -> Option<CachePoolConfig> {
        self.pools.get(name).map(|pool| pool.resolved_against(self))
    }

    /// The default pool, which is this table's own storage keys.
    ///
    /// The shared driver's three non-optional keys are defaulted **here** rather than by `serde` on the
    /// table, so that the file's own spelling stays `Option` and "was it written" is answerable. The
    /// URL is the exception and stays `Option`: a shared pool with no server is a refusal, and a default
    /// of `127.0.0.1:6379` would be a cache that silently points somewhere an operator never named.
    pub fn default_pool(&self) -> CachePoolConfig {
        CachePoolConfig {
            driver: Some(self.driver),
            max_bytes: Some(self.max_bytes),
            max_object_bytes: Some(self.max_object_bytes),
            eviction: Some(self.eviction),
            lock_wait: Some(self.lock_wait),
            url: self.url.clone(),
            pool_size: Some(self.pool_size.unwrap_or(DEFAULT_CACHE_REDIS_POOL_SIZE)),
            read_timeout: Some(self.read_timeout.unwrap_or_else(default_cache_read_timeout)),
            key_prefix: Some(
                self.key_prefix
                    .clone()
                    .unwrap_or_else(default_cache_key_prefix),
            ),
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

/// Which storage driver holds cache entries.
///
/// Two variants, and the second is behind the `redis` cargo feature for the reason every other
/// driver in this tree gives: a build that cannot construct the store refuses the table at *parse*
/// time rather than starting a server whose every lookup fails.
///
/// **A `Copy` enum rather than a tagged table**, unlike `KvStorageConfig`. The difference is that a
/// cache pool's driver is one of a fixed set and its settings are flat siblings of `driver` — so a
/// tagged enum would mean either duplicating `max_bytes`, `eviction` and `lock_wait` into each arm or
/// inventing an untyped table, and the second is exactly what `services.rs` argues against. The
/// driver-specific keys are refused by name beside `driver = "memory"` instead, which is a check that
/// can name the mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheDriver {
    /// This process's own counter, and its own heap.
    #[default]
    Memory,
    /// A Redis server another process owns: the counter is shared between Volucer instances.
    ///
    /// **The counter, not the entries.** The heap is still this process's, which is why this is not
    /// called a "store" driver: what crosses the process boundary is one number.
    ///
    /// Behind the `redis` cargo feature, so `driver = "redis"` is a parse error in a build without it
    /// rather than a table whose store cannot be built.
    #[cfg(feature = "redis")]
    Redis,
}

impl CacheDriver {
    /// The driver's name, as it is written in configuration. For `check` and for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheDriver::Memory => "memory",
            #[cfg(feature = "redis")]
            CacheDriver::Redis => "redis",
        }
    }

    /// Whether this driver's storage is shared between processes.
    ///
    /// The question the request path and the control plane both have to ask, and the reason it is one
    /// function: a purge that answered `synchronous` about a store it could not reach, or a
    /// documentation table that described the wrong half, would each be a separate place for the same
    /// fact to be wrong.
    pub fn is_shared(self) -> bool {
        match self {
            CacheDriver::Memory => false,
            #[cfg(feature = "redis")]
            CacheDriver::Redis => true,
        }
    }

    /// Whether this driver enforces its byte bound itself.
    ///
    /// `false` for a shared driver, where the bound belongs to the server (`maxmemory`) and covers
    /// every pool and every other user of that server. `check` reports the owner rather than a number
    /// volucer does not apply, and warns when a pool states one of the keys that then does nothing.
    pub fn enforces_its_own_bound(self) -> bool {
        !self.is_shared()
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
    /// This pool's byte bound.
    ///
    /// **Enforced by volucer for `memory`, and by the server for `redis`.** A shared pool's `max_bytes`
    /// is not the bound that applies — `maxmemory` is, and it covers every pool and every other user of
    /// that Redis — so `check` reports the owner and warns rather than printing a number nothing
    /// enforces.
    #[serde(default)]
    pub max_bytes: Option<ByteSize>,
    /// The largest response this pool may store.
    ///
    /// The one bound that applies to **both** drivers: it is checked at admission, before the store is
    /// asked to insert anything.
    #[serde(default)]
    pub max_object_bytes: Option<ByteSize>,
    /// This pool's eviction policy.
    ///
    /// `memory` only, for the same reason `max_bytes` is: a shared driver's eviction is
    /// `maxmemory-policy` on the server.
    #[serde(default)]
    pub eviction: Option<CacheEviction>,
    /// This pool's collapse wait.
    ///
    /// Local to the process in every driver, because request collapse is never distributed: a miss
    /// must not wait on a network round trip to decide whether to ask the origin.
    #[serde(default)]
    pub lock_wait: Option<TimeSpan>,

    /// The Redis URL, for `driver = "redis"`. `redis://127.0.0.1:6379`, optionally with a username,
    /// a password and a database number.
    ///
    /// **May carry a credential, so `config.describe` and `check` redact the userinfo** and keep the
    /// host and database, which is what an operator is checking. Refused beside `driver = "memory"`,
    /// where it would be a client nobody constructs.
    ///
    /// A `unix:` URL is not accepted even where the client supports it, for the reason
    /// `RedisKvConfig::url` gives: a socket path is spelled differently by every client, and an
    /// operator copying one would get a connection error rather than a message about the spelling.
    #[serde(default)]
    pub url: Option<String>,

    /// How many connections a shared pool keeps.
    ///
    /// A lookup is one or two round trips and the request path is asynchronous, so unlike the KV store
    /// this is a bound on concurrency rather than one connection per worker. Defaults to
    /// [`DEFAULT_CACHE_REDIS_POOL_SIZE`].
    #[serde(default)]
    pub pool_size: Option<usize>,

    /// How long one Redis command may take before the lookup fails open to the origin.
    ///
    /// **The key that keeps a cache from becoming an outage.** A cache must never make a site
    /// unavailable, so a command past this deadline is a miss rather than a stall. Defaults to
    /// [`default_cache_read_timeout`].
    #[serde(default)]
    pub read_timeout: Option<TimeSpan>,

    /// The prefix every key of this pool carries.
    ///
    /// Two deployments may share one Redis — a staging and a production, or two applications with
    /// different TTLs — and a `clear` on one must not empty the other. Redis's `FLUSHDB` would, so
    /// `clear` walks this prefix with `SCAN` instead, and a shared prefix is how two pools would come
    /// to share entries. Defaults to `volucer:cache:`.
    #[serde(default)]
    pub key_prefix: Option<String>,
}

impl CachePoolConfig {
    /// This pool's keys with `base`'s supplying whatever the pool did not state.
    pub fn resolved_against(&self, base: &CacheConfig) -> CachePoolConfig {
        CachePoolConfig {
            driver: Some(self.driver.unwrap_or(base.driver)),
            max_bytes: Some(self.max_bytes.unwrap_or(base.max_bytes)),
            max_object_bytes: Some(self.max_object_bytes.unwrap_or(base.max_object_bytes)),
            eviction: Some(self.eviction.unwrap_or(base.eviction)),
            lock_wait: Some(self.lock_wait.unwrap_or(base.lock_wait)),
            url: self.url.clone().or_else(|| base.url.clone()),
            pool_size: self.pool_size.or(base.pool_size),
            read_timeout: self.read_timeout.or(base.read_timeout),
            key_prefix: self.key_prefix.clone().or_else(|| base.key_prefix.clone()),
        }
    }

    /// The Redis keys this pool states, by name, that its driver will ignore.
    ///
    /// **The list an operator needs and a number would hide.** `max_bytes` and `eviction` describe a
    /// heap; a shared driver's bound is `maxmemory` and its policy is `maxmemory-policy`, both owned by
    /// the server and shared with every other user of it. A pool configured with either is a setting
    /// that looks applied and is not — the exact shape `check` exists to name.
    ///
    /// `max_object_bytes` and `lock_wait` are deliberately **not** here: both apply unchanged to a
    /// shared driver, one at admission and the other because collapse is never distributed.
    pub fn stated_keys_ignored_by(&self, driver: CacheDriver) -> Vec<&'static str> {
        let mut ignored = Vec::new();
        if driver.enforces_its_own_bound() {
            return ignored;
        }
        if self.max_bytes.is_some() {
            ignored.push("max_bytes");
        }
        if self.eviction.is_some() {
            ignored.push("eviction");
        }
        ignored
    }

    /// The Redis keys stated on this table, for a pool that has no server to reach.
    ///
    /// Read only from what a file **declares**, never from a resolved pool: `resolved_against` fills
    /// the inherited defaults in, so a resolved memory pool always appears to state `pool_size` and
    /// every ordinary deployment would refuse itself. The caller passes the table it read, not the
    /// value resolution produced.
    pub fn stray_redis_keys(&self) -> Vec<&'static str> {
        let mut stray = Vec::new();
        for (key, stated) in [
            ("url", self.url.is_some()),
            ("pool_size", self.pool_size.is_some()),
            ("read_timeout", self.read_timeout.is_some()),
            ("key_prefix", self.key_prefix.is_some()),
        ] {
            if stated {
                stray.push(key);
            }
        }
        stray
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

    /// Whether an invalidation reaches only this process or every instance.
    ///
    /// **`local` is the default and answers exactly**, because every purge this process can see also left a
    /// record here. `shared` makes the counter one key for the fleet, so a purge in one instance is seen by the
    /// others — and the lookup then also compares an entry's stamp against that counter, which over-invalidates
    /// rather than risking an entry a peer's purge named.
    ///
    /// A `shared` epoch needs the `redis` cargo feature and a `driver = "redis"` pool to reach, but it does
    /// **not** put entries in Redis: the hit path never touches the network.
    #[serde(default)]
    pub epoch: CacheEpoch,

    /// How often a shared epoch is refreshed from the server.
    ///
    /// **This is the visibility window, and it is not zero.** A purge in another instance is noticed when this
    /// process next reads the counter, so a `"1s"` value means up to a second of a peer serving what was just
    /// invalidated. `"0s"` is refused rather than accepted, because it would put a network round trip on every
    /// hit — the one thing this design exists to avoid.
    #[serde(default = "default_cache_epoch_refresh")]
    pub epoch_refresh: TimeSpan,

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
            epoch: CacheEpoch::Local,
            epoch_refresh: default_cache_epoch_refresh(),
            on_roll: CacheOnRoll::None,
        }
    }
}

/// Where a cache's invalidation epoch lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheEpoch {
    /// This process's own counter. Correct for one node, and the default.
    #[default]
    Local,
    /// One counter for the fleet, read from the pool's Redis.
    ///
    /// Behind the `redis` cargo feature in effect rather than in name: `validate` refuses it in a build that
    /// cannot read the counter, because the alternative is a deployment that believes its purges are shared.
    Shared,
}

impl CacheEpoch {
    /// The value's name, as it is written in configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheEpoch::Local => "local",
            CacheEpoch::Shared => "shared",
        }
    }

    /// Whether a purge reaches other processes.
    pub fn is_shared(self) -> bool {
        matches!(self, CacheEpoch::Shared)
    }
}

/// How often a shared epoch is refreshed.
///
/// One second: fast enough that an operator who purges and then loads the page sees the new answer, slow
/// enough that a busy pool reads the counter once per thousand requests rather than once per request.
fn default_cache_epoch_refresh() -> TimeSpan {
    TimeSpan::from_secs(1)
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
