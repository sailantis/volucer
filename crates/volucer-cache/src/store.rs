//! The store: a sharded, byte-bounded map whose eviction policy is part of the design.
//!
//! # Why not `DashMap`, and why not `volucer-kv`
//!
//! `volucer-kv` cannot be reused, for a reason unrelated to its quality: its trait is
//! `get`/`set`/`delete`/`ttl`/`clear` over one opaque blob. A cache entry stored as a blob would have
//! to be re-parsed on every hit — a deserialization in front of every served byte, which is precisely
//! the cost that crate is proudest of avoiding.
//!
//! `DashMap` is a `HashMap` with per-shard `RwLock`s, which is the shape this needs, and it is **still**
//! the wrong tool: an HTTP cache's byte bound is not a limit bolted onto a map, it *is* the data
//! structure. Every insert must answer "does this fit", which means the byte total and the shard holding
//! the entry must move under one lock, and eviction must choose a victim that is not the entry being
//! read. `DashMap::insert` offers no hook that makes "check the budget, evict, then insert" atomic.
//!
//! # Read guards on the hit path
//!
//! A hit is a read and takes a read guard, so two hits on different shards never contend and two hits on
//! one shard contend only with a fill. A `Mutex` on the hit path would serialise exactly the traffic a
//! cache exists to speed up.
//!
//! Recency is stamped lazily: a hit takes the **write** guard only when its entry's stamp has fallen
//! behind the shard's latest mutation. Under a burst of hits — the shape a cache is for — that is no
//! writes at all. The cost is that eviction order is coarse *between* bursts, which is the trade every
//! sharded cache makes; exact per-hit ordering would turn reads into writes.
//!
//! # The bound, stated honestly
//!
//! Each shard is bounded at its share of `max_bytes`, so the pool can never exceed `max_bytes` and an
//! eviction always takes exactly one lock. The cost is approximate fairness — a hot shard evicts while a
//! cold one keeps entries — which is the reason a pool wants a shard count proportional to its traffic
//! rather than to its byte bound.
//!
//! The total is an [`AtomicUsize`] adjusted **while the shard lock is held**, so it agrees with the shards
//! taken together even though two shards can be written at once. It is what a metric reports, not what the
//! bound is enforced against — each insert is checked against its own shard's share.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use volucer_core::cache::CachePoolPlan;
use volucer_core::config::CacheEviction;

use crate::freshness::Entry;
use crate::key::{PrimaryKey, VariantKey};

/// How many entries one insert may evict before it gives up and is not cached.
///
/// **This is the ceiling that keeps an LRU from becoming a flush.** Without it, admitting one 1 MiB
/// object could evict a hundred hot 10 KiB pages, and the failure follows exactly: one expensive response
/// empties a shard. Sixty-four is larger than any plausible burst of expired entries beside the new one
/// and far smaller than a shard's capacity.
pub(crate) const EVICTION_BUDGET: usize = 64;

/// The outcome of a lookup.
#[derive(Debug)]
pub enum Lookup {
    /// An entry is present and was not past every window at the moment it was read.
    ///
    /// Freshness itself is *not* decided here: the entry carries the metadata that decision needs, and a
    /// caller deciding between "serve" and "revalidate" must also consider what the origin may return. The
    /// store's job is to hand over the bytes it has.
    Hit(Arc<Entry>),
    /// Nothing is stored under this key.
    Miss,
}

impl Lookup {
    /// Whether this was a hit.
    pub fn is_hit(&self) -> bool {
        matches!(self, Lookup::Hit(_))
    }
}

/// Why an entry was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eviction {
    /// Its last servable instant had passed.
    Expired,
    /// It was the least recently used entry in its shard.
    LeastRecentlyUsed,
    /// Its freshness ended soonest in its shard, under `eviction = "ttl-first"`.
    SoonestToExpire,
}

impl Eviction {
    /// The label a metric uses. A closed set, because it is a Prometheus label.
    pub fn as_str(self) -> &'static str {
        match self {
            Eviction::Expired => "expired",
            Eviction::LeastRecentlyUsed => "lru",
            Eviction::SoonestToExpire => "ttl-first",
        }
    }
}

/// Why an insert did not happen.
///
/// Distinct from [`Eviction`] because the two answer different questions: an eviction is something that was
/// dropped to make room, a refusal is something that was not stored at all. A metric that merged them would
/// report a cache that is too small as one that is evicting a lot, which is the opposite diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The entry is larger than the pool's `max_object_bytes`.
    TooLarge,
    /// Making room would have needed more than [`EVICTION_BUDGET`] evictions.
    EvictionBudget,
    /// An invalidation arrived while this fill was at the origin, so the answer describes a state that was asked to
    /// be forgotten.
    ///
    /// Not a statement about the response's suitability — the response was storable and is now untrustworthy — which
    /// is why a caller distinguishes it from the other two rather than treating it as "not cacheable".
    Invalidated,
}

impl Refusal {
    /// The label a metric uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::TooLarge => "too-large",
            Refusal::EvictionBudget => "eviction-budget",
            Refusal::Invalidated => "invalidated",
        }
    }
}

/// What a pool has done, so far.
///
/// Plain counters rather than metric calls in the store: this is exercised by unit tests with no registry,
/// and [`volucer_metrics::Registry`] is not `Clone`. [`crate::metrics`] reads these at scrape time.
#[derive(Debug, Default)]
pub struct PoolStats {
    /// Entries served from memory.
    pub hits: AtomicU64,
    /// Lookups that found nothing usable.
    pub misses: AtomicU64,
    /// Entries stored, whether replacing an older one or not.
    pub inserts: AtomicU64,
    /// Entries dropped because their last servable instant had passed.
    pub evicted_expired: AtomicU64,
    /// Dropped by the recency policy.
    pub evicted_lru: AtomicU64,
    /// Dropped by the expiry policy.
    pub evicted_ttl_first: AtomicU64,
    /// Entries replaced by a newer one for the same key.
    pub replaced: AtomicU64,
    /// Inserts refused because the entry was larger than the pool's object bound.
    pub refused_too_large: AtomicU64,
    /// Inserts refused because evicting room would have exceeded the eviction budget.
    pub refused_eviction_budget: AtomicU64,
    /// Inserts refused because an invalidation arrived while the fill was at the origin.
    ///
    /// **A count worth watching**: it is the number of origin responses this process fetched and then threw away
    /// because a purge, ban or clear landed in between. A steady climb means the two are racing often, which is a
    /// deployment purging more than its TTLs suggest it needs to.
    pub refused_invalidated: AtomicU64,
    /// Entries served past their freshness lifetime.
    ///
    /// Two causes, counted apart because they describe opposite situations: a `while_revalidate` serve is
    /// the happy path of a busy site, and an `if_error` serve means the origin is failing. A deployment
    /// alerting on staleness wants the second and not the first.
    pub stale_while_revalidate: AtomicU64,
    /// Entries served because the origin failed and `stale-if-error` permitted it.
    pub stale_if_error: AtomicU64,
    /// Lookups that found a stale entry and had to ask the origin, because no window permitted serving it.
    ///
    /// The number that says "this cache is not answering": every one of these reached a backend.
    pub revalidations: AtomicU64,
    /// Requests that waited for another request's fill and found its result.
    pub collapsed: AtomicU64,
    /// Requests whose wait for another request's fill expired, and which then asked the origin themselves.
    pub collapse_timeouts: AtomicU64,
    /// Lookups answered from an entry inside its lifetime.
    ///
    /// **The five outcome counters — `served`, `missed`, `stale_*`, `revalidations` and `bypassed` — are a
    /// partition.** Each request that reaches the cache records exactly one, at the point the decision is made,
    /// which is why they are separate from [`PoolStats::hits`] and [`PoolStats::misses`]: those describe what a
    /// *shard* found, and a refresh both finds an entry and is not answered from it. A ratio computed from
    /// `hits` would count a refresh as a hit and flatter the cache.
    pub served: AtomicU64,
    /// Lookups that found nothing usable and reached a producer.
    pub missed: AtomicU64,
    /// Lookups refused by a bypass table or a disabled site.
    pub bypassed: AtomicU64,
}

impl PoolStats {
    /// How many evictions of any kind.
    pub fn evictions(&self) -> u64 {
        self.evicted_expired.load(Ordering::Relaxed)
            + self.evicted_lru.load(Ordering::Relaxed)
            + self.evicted_ttl_first.load(Ordering::Relaxed)
    }
}

// The window between `Store::insert_at_generation`'s generation check and its shard lock, as a barrier a test can
// stand in.
//
// **A process-wide slot rather than a thread-local**, because the fill that has to be parked is the one running on a
// *different* thread from the test that invalidates the store. A thread-local looked correct and was silently useless:
// the test installed the receiver on its own thread and the fill — on its own — saw `None`, so the test passed against
// code with the check removed.
//
// **Scoped to the Store that installed it, not to the process.** A single process-wide slot was taken by whichever
// insertion reached it first, and `cargo test` runs this module's tests in parallel: a different test's `insert` on a
// different store could take the barrier, park *itself* on the release channel nobody would send to, and leave this
// test's fill to run straight through its window. The symptom was `assert_eq!(removed, 0)` failing with 1 on macOS —
// the fill had published before the clear because the barrier had been stolen. Keying the slot by the store's address
// means an insertion only stops at the barrier its own store installed.
//
// The sender half of `parked` is how a test learns the fill has *arrived* rather than merely been spawned. Without it
// the test's invalidation can run before the fill's first check, which makes the fill refuse at the wrong check and
// the test pass for a reason it did not intend.
#[cfg(test)]
static INSERT_BARRIERS: std::sync::Mutex<Vec<(usize, InsertBarrier)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
struct InsertBarrier {
    /// Blocks the insertion until the test releases it.
    release: std::sync::mpsc::Receiver<()>,
    /// Signalled once the insertion is inside the window, so the test knows to invalidate now.
    parked: std::sync::mpsc::Sender<()>,
}

/// Block at the insertion barrier, when a test installed one for this store.
#[cfg(test)]
pub(crate) fn barrier_inside_insert(store: usize) {
    // Taken out while it blocks, so only one insertion ever waits: a second one on this store — a nested fill — finds
    // nothing and proceeds. An insertion on another store does not match and is untouched.
    let waiting = {
        let mut barriers = INSERT_BARRIERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let found = barriers.iter().position(|(id, _)| *id == store);
        found.map(|index| barriers.remove(index).1)
    };
    if let Some(barrier) = waiting {
        // Told before blocking, so a test that waits on this cannot deadlock against a fill that has not started.
        let _ = barrier.parked.send(());
        let _ = barrier.release.recv();
    }
}

/// Install a barrier the next insertion into `store` stops at.
///
/// Returns the sender that releases it and the receiver that reports it has arrived. **Both are needed**: the release
/// alone lets a test invalidate before the fill has reached the window, which would exercise the wrong check and pass
/// against code with the right one deleted.
#[cfg(test)]
pub(crate) fn park_next_insert(
    store: usize,
) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
    let (release, released) = std::sync::mpsc::channel();
    let (parked, arrived) = std::sync::mpsc::channel();
    INSERT_BARRIERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((
            store,
            InsertBarrier {
                release: released,
                parked,
            },
        ));
    (release, arrived)
}

/// What a walk of a pool's shards found, as the independent check of its accounting.
///
/// See [`Store::recount`] for why this exists and why it is not on the request path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recount {
    /// Entries physically present in the shards.
    pub entries: usize,
    /// Bytes those entries account for, summed from each entry.
    pub bytes: usize,
}

/// One reading of one pool, for a control route and a log line.
///
/// **A snapshot with no live handles in it**, which is what makes it safe to hand to a caller that will serialize it
/// outside a lock: every number here is a plain value read once, so a pool that changes while the answer is being
/// written cannot produce a document whose parts disagree with each other.
///
/// See [`Store::report`] for why these fields and not others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolReport {
    /// The pool's name, as configured.
    pub name: String,
    /// The storage driver, as configured. Only `"memory"` and `"disk"` exist today.
    pub driver: &'static str,
    /// Whether this pool is one per worker or one shared by the deployment.
    pub scope: &'static str,
    /// Bytes accounted for, body plus metadata estimate.
    pub bytes: usize,
    /// The bound those bytes count against.
    pub max_bytes: usize,
    /// The largest single object this pool will store.
    pub max_object_bytes: usize,
    /// Live entries, including any expired but not yet looked at.
    pub entries: usize,
    /// URLs the `Vary` index holds a field list for.
    pub tracked_urls: usize,
    /// How many shards the pool was divided into.
    pub shards: usize,
    /// Fills in flight — requests currently at a producer on this pool's behalf.
    pub filling: usize,
    /// The invalidation generation, which correlates a purge with a refused fill.
    pub invalidation: u64,
    /// Entries dropped because their last servable instant had passed.
    pub evicted_expired: u64,
    /// Entries dropped by the recency policy.
    pub evicted_lru: u64,
    /// Entries dropped by the expiry-ordered policy.
    pub evicted_ttl_first: u64,
    /// Inserts refused for being larger than [`PoolReport::max_object_bytes`].
    pub refused_too_large: u64,
    /// Inserts refused because evicting room would have cost more than the eviction budget.
    pub refused_eviction_budget: u64,
    /// Inserts refused because an invalidation arrived while the fill was at the origin.
    pub refused_invalidated: u64,
    /// The resolved directory of a disk pool, if this is one.
    pub disk_path: Option<String>,
    /// `Some(true)` while a disk pool's background scan is still running.
    pub disk_loading: Option<bool>,
    /// Entries loaded from disk since startup.
    pub disk_loaded: Option<u64>,
    /// Files rejected as corrupt or from another policy.
    pub disk_corrupt: Option<u64>,
    /// Disk writes or journal appends that failed.
    pub disk_write_failures: Option<u64>,
}

/// The disk-specific fields of a [`PoolReport`], gathered so the report builder keeps one shape.
struct DiskFields {
    path: Option<String>,
    loading: Option<bool>,
    loaded: Option<u64>,
    corrupt: Option<u64>,
    write_failures: Option<u64>,
}

impl PoolReport {
    /// How many evictions of any kind this reading records.
    pub fn evictions(&self) -> u64 {
        self.evicted_expired + self.evicted_lru + self.evicted_ttl_first
    }

    /// Whether the pool is at its bound, which is the reading that decides whether eviction matters.
    pub fn is_full(&self) -> bool {
        self.max_bytes > 0 && self.bytes >= self.max_bytes
    }
}

/// One shard: a map, its recency clock, and the bytes it holds.
///
/// A `std::collections::HashMap` rather than an ordered map plus an LRU list. Recency is a `u64` stamp on
/// each entry and eviction scans for the smallest, which is O(n) — but it happens only when a shard is
/// full, takes a write guard that was needed anyway, and is a single pass with no pointer surgery. An
/// intrusive list would need an `unsafe` arena or `Rc` to make an operation nobody measures cheaper.
#[derive(Default)]
struct Shard {
    entries: HashMap<Vec<u8>, Slot>,
    /// The bytes this shard accounts for, kept in step with `entries` under this shard's lock.
    bytes: usize,
    /// A tick handed out on every mutation, so recency comparisons need no clock read.
    tick: u64,
}

/// One stored entry, with what the store needs to order and expire it.
struct Slot {
    entry: Arc<Entry>,
    /// The tick of the last hit, which is the LRU ordering.
    last_used: u64,
    /// When the entry stops being fresh, which is the `ttl-first` ordering.
    expires_at: Instant,
    /// When it stops being servable at all — freshness plus the longest stale window its policy permits.
    ///
    /// Precomputed so a sweep is one comparison rather than the freshness arithmetic. Past this instant an
    /// entry cannot be served under any policy, which is the only condition under which the store may drop
    /// it without being asked.
    dead_at: Instant,
    /// The URL this variant belongs to, so a purge can find siblings.
    primary: PrimaryKey,
    /// The bytes this slot accounts against its shard.
    ///
    /// The entry's estimated size in memory, or the actual file length for a disk pool. Kept here rather
    /// than recomputed from `entry` so every removal subtracts exactly what insertion added.
    accounted: usize,
    /// The disk file this slot owns, when the pool is disk-backed.
    disk: Option<crate::disk::DiskMapping>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Dropping a slot is every eviction, purge, ban and clear — but also the store itself shutting
        // down. `keep_files` tells those apart: a shutdown leaves files for the next start, while a
        // removal marks the file for deletion once its last mapping owner (possibly an in-flight
        // response) has dropped.
        if let Some(disk) = &self.disk {
            if !disk.keep_files.load(Ordering::Acquire) {
                disk.remove_on_drop.store(true, Ordering::Release);
            }
        }
    }
}

/// One URL's `Vary` field list, and how many stored entries still carry it.
///
/// The count is what makes the index self-limiting: a record is removed when its last entry leaves, so the index
/// can hold no more records than the pool holds entries. See [`Store::vary_fields`].
struct VaryRecord {
    /// The canonicalised field names, sorted.
    fields: Vec<String>,
    /// How many entries in the shards were stored under this list.
    ///
    /// Approximate by construction, exactly like the shards' own fairness: it counts the entries this store put
    /// there, so an entry removed by an eviction on one shard and a purge on another still settles at zero. Every
    /// path that removes an entry decrements it once, which is the only property the pruning needs.
    entries: usize,
}

/// The stamp an entry carries before anybody has told it when its fetch began.
///
/// `u64::MAX` rather than `0`, so that "no stamp" and "stamp zero" are different answers. A purge is at least
/// epoch 1, so a zero stamp reads as *older than every purge* — the correct meaning for an entry whose
/// provenance is unknown — while `UNSTAMPED` is the absence of an answer, which [`Store::insert`] fills in.
pub const UNSTAMPED: u64 = u64::MAX;

/// How long a purge record is kept.
///
/// `[server.cache] max_ttl`'s default, written out here because this crate is handed answers rather than a
/// configuration and reading one would invert that. It is a **memory bound rather than a correctness one**: the
/// record exists to catch an entry stored before the purge, and no such entry can outlive `max_ttl`. A
/// deployment that raised `max_ttl` above this keeps records for less time than its entries live, which costs
/// one revalidation per stale read and cannot serve purged bytes — because a lookup whose record has gone still
/// compares the entry's epoch against the *global* counter, and a purge always advances that.
pub(crate) const PURGE_RECORD_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(365 * 24 * 60 * 60);

/// One URL's purge record: the epoch it was purged at, what was named, and when to forget it.
///
/// The deadline exists so a URL purged once and never cached again does not keep a record for ever. It is
/// `max_ttl` because that is the longest an entry stored *before* the purge could still be alive — past it,
/// every entry the record was written to catch has expired on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PurgeRecord {
    /// The epoch the purge produced. An entry stamped below this was stored before it.
    epoch: u64,
    /// The selector the operator named, so the remaining dimensions can be compared per entry.
    selector: crate::key::UrlSelector,
    /// When this record stops being consulted, from a monotonic clock.
    forget_after: std::time::Instant,
}

/// A sharded, bounded cache store for one pool.
pub struct Store {
    plan: CachePoolPlan,
    shards: Box<[RwLock<Shard>]>,
    /// The accounted bytes across every shard.
    used_bytes: AtomicUsize,
    /// How many entries are live.
    entries: AtomicUsize,
    /// The `Vary` field names each URL was last stored with, and how many entries still carry it.
    ///
    /// **A lookup cannot compute a variant key without this**, and that is the whole reason it exists: which
    /// representations exist is a property of what was *stored*, so a lookup has to ask the same question the
    /// fill answered. Without an index the only alternatives are to try every field name in the request — which
    /// is every header — or to store the entry under the primary key and check `Vary` afterwards, which would
    /// mean two entries for one URL could not coexist.
    ///
    /// A `RwLock` of its own rather than a shard's, because it is consulted once per lookup and written only on
    /// a fill that changes a URL's field list, which is rare — `Vary` is a property of the route, not of the
    /// request.
    ///
    /// **The count is what bounds it.** A URL's field list is dropped when its last entry leaves, so the index
    /// can hold no more records than the pool holds entries: without the count it kept one record per URL ever
    /// stored — one for every crawler hit since boot — and those bytes were outside `used_bytes`, so an
    /// operator sizing a pool could not see them.
    vary_fields: RwLock<HashMap<Vec<u8>, VaryRecord>>,
    /// The fills in flight in this pool.
    ///
    /// Per pool rather than per process, because a site in its own pool must not have its fills held up by
    /// another site's — the same isolation `max_bytes` exists for. Sharded exactly like the entries, so a
    /// burst on one key does not stop a lookup for another.
    ///
    /// **Here rather than in the request path**, because which requests share a fill is a fact about the
    /// store: two requests own one fill exactly when they would have been answered by one entry.
    collapse: Arc<crate::collapse::Collapse>,
    /// Bumped by every invalidation, so a fill that started before one cannot publish after it.
    ///
    /// **This is the race the control plane has to win.** A purge and an in-flight fill are concurrent by
    /// construction: the fill asked the origin before the purge arrived and would store its answer after. Removing
    /// the entry is not enough — the fill would put it back, and the operator who purged a page and then saw the old
    /// one would have to purge twice, with no statement anywhere saying so.
    ///
    /// A monotonic counter rather than a per-key tombstone: a tombstone has to be stored somewhere and expire
    /// somewhere, and both are states to get wrong. The generation is one word, and the fill's cost of checking it is
    /// a single relaxed load. The trade is that a purge refuses *every* concurrent fill, not only the ones it named,
    /// which costs a request or two at the origin and cannot be wrong.
    invalidation: AtomicU64,
    /// The ban list: which URLs have been purged, at which epoch, and until when the record matters.
    ///
    /// **Indexed by path, because that is the one component a selector always states.** A selector may name a
    /// scheme and a host as well, and an entry that has never existed has no primary key to key a record by —
    /// which is precisely the case that has to be caught: a fill that publishes after a purge it never saw. The
    /// entry's own [`crate::key::UrlParts`] are compared against each record for that path, so a purge of
    /// `/a` on one host does not reach `/a` on another.
    ///
    /// The vector per path is small — purges are rare and each record is forgotten after `max_ttl` — so the
    /// scan is a handful of comparisons. This is Varnish's ban list with the ordering replaced by an expiry,
    /// and the honesty of it is that a deployment purging every second would rather have a TTL.
    purged: RwLock<HashMap<String, Vec<PurgeRecord>>>,
    /// How many records `purged` holds across its paths, maintained by every writer.
    ///
    /// A relaxed load lets a hit skip the ban list entirely when nothing has ever been purged, instead of
    /// taking its write lock to prune records that do not exist.
    purged_len: AtomicUsize,
    /// When this process last read a shared epoch from its server.
    ///
    /// `None` means never, which is also the answer for a local epoch — so the first lookup of a shared pool
    /// reads the counter rather than waiting out the refresh interval. `Cell` rather than an atomic because it
    /// is read and written on one thread at a time; a `Relaxed` load of the interval is the whole cost when the
    /// epoch is local.
    last_epoch_read: RwLock<Option<Instant>>,
    stats: PoolStats,
    /// Why requests were not cached, counted per process rather than in the shared region so a
    /// shared pool needs no layout change. Published as `volucer_cache_bypass_total{pool,reason}`.
    bypass_reasons: [AtomicU64; crate::metrics::BYPASS_REASON_COUNT],
    /// The disk directory, lock and journal for a disk pool.
    disk: Option<Arc<crate::disk::DiskBacking>>,
    /// Set when this store is dropped, so disk slots left at shutdown keep their files.
    keep_files: Arc<std::sync::atomic::AtomicBool>,
    /// The store over a shared-memory region, when `scope = "shared"`.
    ///
    /// `Some` makes every method below dispatch to it; the fields above are then unused
    /// placeholders (empty shards, zero counters) so the `Store` keeps one shape. Collapse stays
    /// here in both cases, because in-flight fills are per worker.
    #[cfg(target_os = "linux")]
    shared: Option<crate::shared::SharedStore>,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.keep_files.store(true, Ordering::Release);
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("pool", &self.plan.name)
            .field("shards", &self.shards.len())
            .field("max_bytes", &self.plan.max_bytes)
            .field("used_bytes", &self.used_bytes())
            .field("entries", &self.len())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// A store for one planned pool.
    ///
    /// The shard count comes from the plan, which divided the process's budget across pools — so ten pools
    /// do not multiply the lock count. The planner guarantees at least one shard, and `max(1)` here means a
    /// hand-built plan cannot produce a store that caches nothing.
    pub fn new(plan: &CachePoolPlan) -> Arc<Self> {
        let shards = (0..plan.shards.max(1))
            .map(|_| RwLock::new(Shard::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Arc::new(Store {
            plan: plan.clone(),
            shards,
            used_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            vary_fields: RwLock::new(HashMap::new()),
            // The same count as the shards, so the two structures shard together and neither is the one
            // that turned into a bottleneck.
            collapse: crate::collapse::Collapse::new(plan.shards.max(1)),
            invalidation: AtomicU64::new(0),
            purged: RwLock::new(HashMap::new()),
            purged_len: AtomicUsize::new(0),
            last_epoch_read: RwLock::new(None),
            stats: PoolStats::default(),
            bypass_reasons: std::array::from_fn(|_| AtomicU64::new(0)),
            disk: None,
            keep_files: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            shared: None,
        })
    }

    /// A store over a shared-memory region its supervisor created.
    ///
    /// The region is the pool: every worker's `Store` for this plan points at the same pages, so the
    /// entries, the accounting and the invalidation counter are one set. What stays per worker is
    /// [`Store::collapse`], because an in-flight fill is a fact about one process.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_shared(
        plan: &CachePoolPlan,
        region: Arc<crate::shared::SharedMapping>,
        root: Option<std::path::PathBuf>,
    ) -> Arc<Self> {
        let shards = (0..plan.shards.max(1))
            .map(|_| RwLock::new(Shard::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let shared = crate::shared::SharedStore::from_region(plan, region, root);
        Arc::new(Store {
            plan: plan.clone(),
            shards,
            used_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            vary_fields: RwLock::new(HashMap::new()),
            collapse: crate::collapse::Collapse::new(plan.shards.max(1)),
            invalidation: AtomicU64::new(0),
            purged: RwLock::new(HashMap::new()),
            purged_len: AtomicUsize::new(0),
            last_epoch_read: RwLock::new(None),
            stats: PoolStats::default(),
            bypass_reasons: std::array::from_fn(|_| AtomicU64::new(0)),
            disk: None,
            keep_files: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shared: Some(shared),
        })
    }

    /// A disk-backed store rooted at `root`.
    ///
    /// The directory must already be resolved against the configuration file. Opening takes the
    /// exclusive directory lock and replays the invalidation journal; the file scan runs on a background
    /// thread, so callers can bind immediately and serve loaded entries as they appear.
    pub fn open_disk(
        plan: &CachePoolPlan,
        root: std::path::PathBuf,
    ) -> std::result::Result<Arc<Self>, String> {
        let backing = crate::disk::DiskBacking::open(&root, plan.fingerprint).map_err(|err| {
            format!(
                "cache pool {}: cannot open disk directory {}: {err}",
                plan.name,
                root.display()
            )
        })?;
        let shards = (0..plan.shards.max(1))
            .map(|_| RwLock::new(Shard::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let store = Arc::new(Store {
            plan: plan.clone(),
            shards,
            used_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            vary_fields: RwLock::new(HashMap::new()),
            collapse: crate::collapse::Collapse::new(plan.shards.max(1)),
            // A restart continues from the journal's epoch rather than from zero, so an entry written
            // before a purge cannot look newer than the purge after a restart.
            invalidation: AtomicU64::new(backing.restored_epoch()),
            purged: RwLock::new(HashMap::new()),
            purged_len: AtomicUsize::new(0),
            last_epoch_read: RwLock::new(None),
            stats: PoolStats::default(),
            bypass_reasons: std::array::from_fn(|_| AtomicU64::new(0)),
            disk: Some(Arc::clone(&backing)),
            keep_files: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            shared: None,
        });
        backing.start_scan(Arc::downgrade(&store));
        Ok(store)
    }

    /// Whether this store's entries live in files on disk.
    ///
    /// True for a per-worker disk pool and for a shared pool whose driver is `disk` (a shared index
    /// over cache files under the pool's directory).
    pub fn is_disk(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.is_disk();
        }
        self.disk.is_some()
    }

    /// Whether any in-memory slot is mapping `path`.
    ///
    /// The background scan can restart after a concurrent invalidation; it must not mistake a file
    /// it already admitted for a duplicate or a corrupt leftover.
    pub fn is_loaded_path(&self, path: &std::path::Path) -> bool {
        for shard in self.shards.iter() {
            let guard = shard
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard
                .entries
                .values()
                .any(|slot| slot.disk.as_ref().is_some_and(|disk| disk.path == path))
            {
                return true;
            }
        }
        false
    }

    /// The disk directory, when this is a disk pool.
    pub fn disk_root(&self) -> Option<&std::path::Path> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.disk_root();
        }
        self.disk.as_ref().map(|disk| disk.root.as_path())
    }

    /// The fills in flight in this pool.
    pub fn collapse(&self) -> &Arc<crate::collapse::Collapse> {
        &self.collapse
    }

    /// How long a request may wait for another request's fill of the same key.
    ///
    /// Read from the plan, so it is the pool's answer rather than the caller's: a pool declared with a
    /// longer `lock_wait` is one an operator expects to hold waiters longer.
    pub fn lock_wait(&self) -> std::time::Duration {
        self.plan.lock_wait.as_duration()
    }

    /// The pool this store implements.
    pub fn plan(&self) -> &CachePoolPlan {
        &self.plan
    }

    /// The pool's name.
    pub fn name(&self) -> &str {
        &self.plan.name
    }

    /// The bytes currently accounted for.
    pub fn used_bytes(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.used_bytes();
        }
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// How many entries are live, including any that have expired but not yet been found.
    ///
    /// Not a defect: an expired entry still holds its bytes until something looks at it, and a count that
    /// hid them would disagree with [`Store::used_bytes`], the number an operator sizes a pool by.
    pub fn len(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.len();
        }
        self.entries.load(Ordering::Relaxed)
    }

    /// Whether the store holds nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The counters a scrape reads.
    pub fn stats(&self) -> &PoolStats {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.stats_ref();
        }
        &self.stats
    }

    /// What the shards actually hold, counted by walking them.
    ///
    /// **The independent answer to what [`Store::len`] and [`Store::used_bytes`] claim.** Those two are atomics
    /// maintained beside the maps, so they are fast and they are the numbers a scrape and a bound consult — but they
    /// are a second copy of a fact the maps already hold, and a removal path that decremented once too often (or not
    /// at all) leaves them describing bytes that are not there. That failure is invisible without a recount: a pool
    /// that reports itself full while holding nothing behaves exactly like a pool that is full.
    ///
    /// `O(entries)` and it takes each shard's read guard, so it is a **diagnostic, not a request-path call**: nothing
    /// here is cheap enough to run per lookup. It exists so a test can assert the two agree, which is the only way
    /// the accounting is checkable at all.
    pub fn recount(&self) -> Recount {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.recount();
        }
        let mut entries = 0usize;
        let mut bytes = 0usize;
        for shard in self.shards.iter() {
            let guard = shard
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            entries += guard.entries.len();
            // Summed from the entries rather than reading `guard.bytes`, which is the *other* derivative of the same
            // fact. A recount that used it would agree with a broken decrement and prove nothing.
            bytes += guard
                .entries
                .values()
                .map(|slot| slot.accounted)
                .sum::<usize>();
        }
        Recount { entries, bytes }
    }

    /// How many URLs the `Vary` index holds a field list for.
    ///
    /// Exposed because the index's size is a claim — "no more records than live entries" — and a claim nothing
    /// can read is a claim nobody checks. It is also the number an operator would need if a pool's resident size
    /// ever came up short of `used_bytes`.
    pub fn tracked_urls(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.tracked_urls();
        }
        self.vary_fields
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Everything one reading of this pool should answer, as the numbers a route or a log line reports.
    ///
    /// **One function rather than a field list at the call site**, because the numbers only mean anything read
    /// together: an occupancy against its bound says whether the pool is full, and the eviction and refusal counters
    /// beside it say whether "full" is the problem. A caller that assembled the reading itself would invite a route
    /// that forgot one of them, and a report with missing numbers is worse than no report — it reads as zero.
    ///
    /// A plain struct rather than a JSON value, which is this crate's rule everywhere else: `volucer-cache` knows a
    /// store and a plan, not an encoding, and the front-end that serves the answer already has a serializer.
    ///
    /// **No URL, no key and no tag is in it**, which is the plan's rule for this surface: an operator needs to know
    /// that a pool is full rather than which page filled it, and a body of URLs on a listener that is
    /// unauthenticated by default would be an inventory of everything the deployment serves.
    pub fn report(&self) -> PoolReport {
        #[cfg(target_os = "linux")]
        let stats = match &self.shared {
            Some(shared) => shared.stats_ref(),
            None => &self.stats,
        };
        #[cfg(not(target_os = "linux"))]
        let stats = &self.stats;
        #[cfg(target_os = "linux")]
        let shared_disk = self.shared.as_ref().filter(|shared| shared.is_disk());
        let disk = {
            #[cfg(target_os = "linux")]
            if let Some(shared) = shared_disk {
                let (loaded, corrupt, write_failures) = shared.disk_counters();
                DiskFields {
                    path: shared.disk_root().map(|root| root.display().to_string()),
                    // The supervisor's startup scan finished before any worker was forked.
                    loading: Some(false),
                    loaded: Some(loaded),
                    corrupt: Some(corrupt),
                    write_failures: Some(write_failures),
                }
            } else {
                self.disk_fields()
            }
            #[cfg(not(target_os = "linux"))]
            self.disk_fields()
        };
        PoolReport {
            name: self.plan.name.clone(),
            driver: self.plan.driver.as_str(),
            scope: self.plan.scope.as_str(),
            bytes: self.used_bytes(),
            max_bytes: self.plan.max_bytes.as_usize(),
            max_object_bytes: self.plan.max_object_bytes.as_usize(),
            entries: self.len(),
            tracked_urls: self.tracked_urls(),
            shards: self.shards.len(),
            // In flight, not cumulative: a build-up here is the one reading that explains a slow deployment no hit
            // rate accounts for, because it is requests waiting on each other.
            filling: self.filling(),
            invalidation: self.invalidation(),
            // **The eviction counters, because they answer the question an occupancy raises.** A pool at its bound
            // that is also evicting is too small; one at its bound and not evicting is simply full and warm.
            evicted_expired: stats.evicted_expired.load(Ordering::Relaxed),
            evicted_lru: stats.evicted_lru.load(Ordering::Relaxed),
            evicted_ttl_first: stats.evicted_ttl_first.load(Ordering::Relaxed),
            // And the refusals, which are the responses this pool fetched and then *did not keep* — the difference
            // between a cache that is small and one that is being handed more than it was sized for.
            refused_too_large: stats.refused_too_large.load(Ordering::Relaxed),
            refused_eviction_budget: stats.refused_eviction_budget.load(Ordering::Relaxed),
            refused_invalidated: stats.refused_invalidated.load(Ordering::Relaxed),
            disk_path: disk.path,
            disk_loading: disk.loading,
            disk_loaded: disk.loaded,
            disk_corrupt: disk.corrupt,
            disk_write_failures: disk.write_failures,
        }
    }

    /// The disk fields of a per-worker disk pool, or `None` for a memory pool.
    fn disk_fields(&self) -> DiskFields {
        DiskFields {
            path: self
                .disk
                .as_ref()
                .map(|disk| disk.root.display().to_string()),
            loading: self
                .disk
                .as_ref()
                .map(|disk| disk.loading.load(Ordering::Acquire)),
            loaded: self
                .disk
                .as_ref()
                .map(|disk| disk.loaded.load(Ordering::Relaxed)),
            corrupt: self
                .disk
                .as_ref()
                .map(|disk| disk.corrupt_files.load(Ordering::Relaxed)),
            write_failures: self
                .disk
                .as_ref()
                .map(|disk| disk.write_failures.load(Ordering::Relaxed)),
        }
    }

    /// The `Vary` field names this URL was last stored with, or `None` if it has never been stored.
    ///
    /// A caller builds its variant key from this: `None` means a lookup cannot match anything, so it is a miss
    /// without touching a shard. The `Vec` is cloned rather than borrowed because the caller needs it after the
    /// lock is released, and it is a handful of short strings.
    pub fn vary_fields(&self, primary: &PrimaryKey) -> Option<Vec<String>> {
        self.with_vary_fields(primary, |fields| fields.to_vec())
    }

    /// Borrow the `Vary` field names for `primary` while the index's read lock is held.
    ///
    /// The lookup path only needs the names long enough to build a [`VariantKey`], so cloning the
    /// `Vec` and every `String` in it — which `vary_fields` does — is allocation per request that
    /// a cache hit never uses again. `body` must not re-enter the store: the lock is held for its
    /// duration, and the shard locks are taken after this guard is released.
    pub fn with_vary_fields<R>(
        &self,
        primary: &PrimaryKey,
        body: impl FnOnce(&[String]) -> R,
    ) -> Option<R> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.with_vary_fields(primary, body);
        }
        self.vary_fields
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(primary.as_bytes())
            .map(|record| body(&record.fields))
    }

    /// Record removals and one addition in the `Vary` index, under one lock.
    ///
    /// **Called only after every shard guard is released**, which is what keeps the lock order one-way: a lookup
    /// reads this index and then a shard, so nothing may hold a shard while taking this.
    ///
    /// Decrements happen before the addition so that replacing a URL's last entry with a fresh one cannot
    /// momentarily drop the record — an interval in which a concurrent lookup would miss a URL that is stored.
    fn adjust_vary(&self, removed: &[PrimaryKey], added: Option<(&PrimaryKey, Vec<String>)>) {
        if removed.is_empty() && added.is_none() {
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            let removed: Vec<Vec<u8>> = removed
                .iter()
                .map(|primary| primary.as_bytes().to_vec())
                .collect();
            shared.adjust_vary(&removed, added);
            return;
        }
        let mut index = self
            .vary_fields
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for primary in removed {
            let key = primary.as_bytes();
            // The borrow of the record ends before the removal, which the compiler requires of a map edited
            // while an entry of it is still in scope.
            let emptied = match index.get_mut(key) {
                Some(record) => {
                    record.entries = record.entries.saturating_sub(1);
                    record.entries == 0
                }
                // An entry removed without a record: it was stored before this index counted, or a purge already
                // dropped the record. Nothing to prune and nothing wrong.
                None => false,
            };
            if emptied {
                index.remove(key);
            }
        }
        if let Some((primary, fields)) = added {
            index
                .entry(primary.as_bytes().to_vec())
                .and_modify(|record| {
                    record.fields = fields.clone();
                    record.entries += 1;
                })
                .or_insert(VaryRecord { fields, entries: 1 });
        }
    }

    /// What one shard may hold, so the pool as a whole cannot exceed `max_bytes`.
    ///
    /// `max_bytes / shards` would lose the remainder and leave a pool holding less than it was given, so
    /// the remainder goes to the last shard: 100 bytes over 3 shards is 33/33/34. The difference is a few
    /// bytes, but a bound an operator wrote and a bound the store honours being different is exactly what
    /// turns up in a memory investigation.
    fn share_of(&self, index: usize) -> usize {
        let shards = self.shards.len();
        let total = self.plan.max_bytes.as_usize();
        let even = total / shards;
        if index + 1 == shards {
            total - even * (shards - 1)
        } else {
            even
        }
    }

    /// The index of the shard a key belongs to.
    ///
    /// `DefaultHasher` rather than a hand-rolled FNV, for the reason `volucer-kv`'s memory store gives: the
    /// hash decides only *which lock* is taken, so an adversary who can pick colliding keys makes the store
    /// slower and not wrong. SipHash is already here with no dependency of its own.
    fn shard_of(&self, key: &[u8]) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() as usize) % self.shards.len()
    }

    /// Look one representation up, recording the hit or miss.
    ///
    /// The read guard covers the lookup and the clone of an `Arc`. An entry past its last servable instant is
    /// not served and is dropped on sight — the one removal the store performs without being asked, because
    /// such an entry cannot be served under any policy.
    ///
    /// **The purge check happens here, at the read, and that is what makes invalidation correct.** An entry
    /// whose stamp predates a purge that names its URL is reported as [`Lookup::Purged`] rather than as a hit,
    /// so a request served after a purge cannot be answered from a copy the purge was raised against — including
    /// one a fill published *after* the purge returned, which is the case a counter compared only at insert
    /// cannot catch. See [`Store::purged_since`] and [`Store::purged_under`].
    pub fn lookup(&self, key: &VariantKey, now: Instant) -> Lookup {
        self.lookup_key(key.as_bytes(), key.primary().url(), now)
    }

    /// The same, with the key bytes and the URL they name passed separately.
    ///
    /// For the request path, which builds the key bytes straight from the primary key it already holds:
    /// a [`VariantKey`] clones the primary — bytes, URL parts and an `Arc` bump — for a value that is
    /// dropped as soon as the lookup returns.
    pub fn lookup_key(&self, key: &[u8], url: &crate::key::UrlParts, now: Instant) -> Lookup {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.lookup_key(key, url, now);
        }
        let index = self.shard_of(key);
        let shard = &self.shards[index];
        let mut dead = false;
        let found = {
            let guard = shard
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.entries.get(key) {
                Some(slot) if slot.dead_at > now => {
                    Some((Arc::clone(&slot.entry), slot.last_used, guard.tick))
                }
                Some(_) => {
                    dead = true;
                    None
                }
                None => None,
            }
        };
        if let Some((entry, last_used, tick)) = found {
            // **Two comparisons, because there are two ways a purge can have named this entry.**
            //
            // 1. The per-url records answer an *exact* purge or a prefix ban this process performed. They are
            //    precise: an unrelated purge does not disturb a sibling.
            // 2. The global counter answers a purge **another process** performed, which this store has no
            //    record of. It is coarse on purpose — an advancement this entry predates might have named
            //    something else entirely — and it is only consulted when the epoch is shared, because that is
            //    the only case where a `local` store could not have refused the insert instead.
            //
            // The coarse half costs one revalidation per entry per fleet-wide invalidation, which is the price
            // of correctness without a shared ban list. Varnish avoids it by keeping the ban list in each node
            // and comparing positions; a shared counter cannot, so it over-invalidates rather than under-.
            let purged = self.purge_epoch(url, now);
            if let Some(epoch) = purged {
                if entry.epoch < epoch {
                    // **Served as stale, not refused**, which is exactly what a soft purge does and reuses the
                    // same arithmetic: zeroing the lifetime makes `EntryTiming::freshness` answer
                    // `Stale { WhileRevalidate }`, so this request is served from the copy while one refreshes
                    // it and everybody after that is a hit on the new answer. Refusing outright would turn a
                    // purge into a herd, which is the failure `/cache/clear` already requires a `confirm` for.
                    //
                    // The clone is one refcount bump for the body: `Bytes` is shared.
                    let mut stale = (*entry).clone();
                    stale.lifetime = std::time::Duration::ZERO;
                    stale.timing.purged_at = Some(now);
                    self.stats.revalidations.fetch_add(1, Ordering::Relaxed);
                    return Lookup::Hit(Arc::new(stale));
                }
            }
            self.stats.hits.fetch_add(1, Ordering::Relaxed);
            self.touch(last_used, tick, key, shard);
            return Lookup::Hit(entry);
        }
        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        if dead {
            // Removed under the write guard the caller would have needed to store anyway, so a lookup that
            // finds a dead entry leaves the shard as it found it minus one unusable entry.
            self.drop_key(index, key, Eviction::Expired);
        }
        Lookup::Miss
    }

    /// The newest purge epoch that names `url`, or `None` when no purge can apply.
    ///
    /// **The ban list is usually empty, and the common case must not touch it.** Both readers below take a
    /// write lock to prune expired records, so on a deployment that never purged this was a write lock on
    /// every hit. One relaxed load of the record count answers the empty case with a shared read and no
    /// locking at all; the writers maintain the count.
    fn purge_epoch(&self, url: &crate::key::UrlParts, now: Instant) -> Option<u64> {
        let mut epoch = if self.purged_len.load(Ordering::Relaxed) == 0 {
            None
        } else {
            let since = self.purged_since(url, now);
            let under = self.purged_under(url, now);
            match (since, under) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };
        if self.plan.shared_epoch {
            epoch = epoch.max(Some(self.invalidation()));
        }
        epoch
    }

    /// Borrow the entry for `key` without counting a hit or miss.
    ///
    /// For a caller that has already counted the request's outcome — the lookup path counts a hit when it
    /// serves one and the collapse path counts a joined waiter as a hit — so counting it again here would
    /// double a hit ratio. Returns `None` when nothing is stored under the key at `now`.
    pub fn peek(&self, key: &[u8], now: Instant) -> Option<Arc<Entry>> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.peek(key, now);
        }
        let shard = &self.shards[self.shard_of(key)];
        let guard = shard
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.entries.get(key) {
            Some(slot) if slot.dead_at > now => Some(Arc::clone(&slot.entry)),
            _ => None,
        }
    }

    /// Refresh the recency stamp, if this entry has not already been stamped at the shard's latest
    /// mutation.
    ///
    /// The cheap case — an entry already at the current tick — is decided under a **read** guard, so a shard
    /// being hit and not written performs no writes at all. Only a stamp behind the shard's tick takes the
    /// write guard, which happens at most once per entry per mutation. Recency is therefore exact within a
    /// burst of hits and coarse between bursts.
    ///
    /// `last_used` and `tick` are passed in rather than re-read: the caller's own read guard already saw the
    /// slot and the shard's tick, so the common case — an entry already at the current tick — takes no lock
    /// here at all. A shard that changed tick between the caller's read and this one only makes `last_used`
    /// look older, never newer, and a stale stamp is refreshed by the next hit — the same approximation the
    /// read-before-write already had.
    fn touch(&self, last_used: u64, tick: u64, key: &[u8], shard: &RwLock<Shard>) {
        // Already stamped: there is nothing to write.
        if last_used >= tick {
            return;
        }
        let mut guard = shard
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tick = guard.tick;
        if let Some(slot) = guard.entries.get_mut(key) {
            slot.last_used = tick;
        }
    }

    /// Store an entry, making room first.
    ///
    /// `Ok(evicted)` names the reason the last entry was dropped to make room, or `None` when none was.
    /// `Err` is a refusal, and every refusal is a *decision* rather than an error: a cache that could not
    /// make room still serves the response, it simply does not keep a copy.
    ///
    /// The order inside the shard's write guard is the whole of the policy:
    ///
    /// 1. **the object is larger than the pool's bound** → refuse, *before anything is evicted*: emptying a
    ///    shard to store something that will not fit is the failure the object bound exists to prevent;
    /// 2. **an entry for this key already exists** → remove it, and the accounting moves by the difference;
    /// 3. **sweep entries past every window**, which is the cheapest room there is;
    /// 4. **evict by the pool's policy**, within [`EVICTION_BUDGET`], refusing if that is not enough.
    pub fn insert(
        &self,
        key: &VariantKey,
        entry: Entry,
        now: Instant,
    ) -> std::result::Result<Option<Eviction>, Refusal> {
        self.insert_at_generation(key, entry, now, self.invalidation())
    }

    /// [`Store::insert`] on behalf of a fill that read the store at `seen`.
    ///
    /// **`Refusal::Invalidated` when an invalidation arrived after the fill began.** A fill asks the origin before it
    /// stores, so its answer describes the state a purge was raised against; storing it would undo the purge, and the
    /// operator would have to purge twice with nothing saying so. The check is one relaxed load against a word this
    /// process already holds, so the ordinary path pays a comparison and nothing else.
    ///
    /// Every other refusal keeps its existing meaning. This one is *not* a "the response was unsuitable" decision —
    /// it is "the response was suitable and is now out of date" — which is why the caller re-fetches rather than
    /// answering without a cache.
    pub fn insert_at_generation(
        &self,
        key: &VariantKey,
        mut entry: Entry,
        now: Instant,
        seen: u64,
    ) -> std::result::Result<Option<Eviction>, Refusal> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.insert_at_generation(key, entry, now, seen);
        }
        if self.invalidation() != seen {
            self.stats
                .refused_invalidated
                .fetch_add(1, Ordering::Relaxed);
            return Err(Refusal::Invalidated);
        }
        // **The stamp is the fill's, and this store only fills in an absent one.** It is the entry's own
        // provenance — the epoch current when the request left for the origin — not the current one. A caller
        // that produces an entry locally leaves it [`UNSTAMPED`] and gets the current epoch, which is the honest
        // answer for something this process just produced; a fill that knows when its fetch began sets its own,
        // and that value must survive because it is the only record of when the fetch started.
        //
        // Stamped *before* any disk write, because the epoch written into the file is what a later restart
        // compares against the journal. Leaving it `UNSTAMPED` would write `u64::MAX` and make the entry
        // survive every purge after a restart.
        if entry.epoch == UNSTAMPED {
            entry.epoch = seen;
        }
        let estimated = entry.counted_bytes();
        if estimated > self.plan.max_object_bytes.as_usize() {
            self.stats.refused_too_large.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                pool = %self.plan.name,
                bytes = estimated,
                max_object_bytes = self.plan.max_object_bytes.as_usize(),
                "a response was not cached because it is larger than the pool's object bound"
            );
            return Err(Refusal::TooLarge);
        }
        let mut disk_mapping = None;
        if let Some(backing) = &self.disk {
            // **The file is written before any shard lock is taken.** A disk write can block; holding a
            // shard lock through it would stall every lookup on that shard for the duration of a filesystem
            // call. The generation is checked again below, and a superseded write is simply removed.
            let plan = match crate::disk::plan_write(&backing.root, key.as_bytes()) {
                Ok(plan) => plan,
                Err(err) => {
                    backing.write_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(pool = %self.plan.name, %err, "could not prepare a disk cache file");
                    self.stats
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(Refusal::EvictionBudget);
                }
            };
            let header = crate::disk::encode_header(&entry, key, backing.fingerprint);
            let body_offset = header.len();
            let body_len = entry.response.body.len();
            let written = match crate::disk::write_entry(&plan, &header, &entry.response.body) {
                Ok(len) => len,
                Err(err) => {
                    backing.write_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(pool = %self.plan.name, path = %plan.final_path.display(), %err, "could not write a disk cache file");
                    self.stats
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(Refusal::EvictionBudget);
                }
            };
            if written as usize > self.plan.max_object_bytes.as_usize() {
                let _ = std::fs::remove_file(&plan.final_path);
                self.stats.refused_too_large.fetch_add(1, Ordering::Relaxed);
                return Err(Refusal::TooLarge);
            }
            match crate::disk::map_written(&plan.final_path, body_offset, body_len) {
                Ok((body, mut mapping)) => {
                    mapping.keep_files = Arc::clone(&self.keep_files);
                    entry.response.body = body;
                    disk_mapping = Some(mapping);
                }
                Err(err) => {
                    backing.write_failures.fetch_add(1, Ordering::Relaxed);
                    let _ = std::fs::remove_file(&plan.final_path);
                    tracing::warn!(pool = %self.plan.name, path = %plan.final_path.display(), %err, "could not map a disk cache file");
                    self.stats
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(Refusal::EvictionBudget);
                }
            }
        }
        let counted = if let Some(mapping) = &disk_mapping {
            // The actual file length, so `max_bytes` bounds disk space rather than the in-memory estimate.
            std::fs::metadata(&mapping.path)
                .map(|meta| meta.len() as usize)
                .unwrap_or(estimated)
        } else {
            estimated
        };
        let vary = entry.metadata.vary.clone();
        let stale = entry
            .metadata
            .stale_while_revalidate
            .unwrap_or_default()
            .max(entry.metadata.stale_if_error.unwrap_or_default());
        let expires_at = now + entry.lifetime;
        let dead_at = expires_at.checked_add(stale).unwrap_or(expires_at);

        let index = self.shard_of(key.as_bytes());
        let share = self.share_of(index);
        let shard = &self.shards[index];
        // **A test stands in the window here**, and nowhere else. The race this store has to win is the span between
        // the generation check above and the write guard below, so the only way to test it deterministically is to
        // name that span: a test sets the barrier, this thread blocks in it, another thread invalidates, and then the
        // fill resumes and has to notice. Racing two threads and hoping is a test that passes for the wrong reason.
        #[cfg(test)]
        crate::store::barrier_inside_insert(self as *const Store as usize);
        let mut guard = shard
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // **The generation is checked a second time, and this is the check that makes the guarantee true.**
        //
        // The comparison above happens before any lock is taken. An invalidation advances the generation and *then*
        // walks the shards one lock at a time, so between that comparison and this write guard there is a window: a
        // fill can pass the check at `g`, let a purge advance to `g + 1` and finish walking *this* shard, and then
        // take the lock and publish an answer the purge was raised against. `POST /cache/clear` would answer
        // `"synchronous"` over a cache holding one entry.
        //
        // Re-checking under the lock closes it with no extra lock and no ordering assumption: because
        // `advance_invalidation` strictly precedes every shard walk, a fill holding this guard either (a) sees the
        // new generation and refuses, or (b) wrote before the purge reached this shard, in which case the purge is
        // still going to arrive and remove what was written. Both directions are correct, which is why one
        // comparison is enough — and it is a relaxed load against a word already in hand, so nothing is paid.
        if self.invalidation() != seen {
            if let Some(mapping) = &disk_mapping {
                mapping.remove_on_drop.store(true, Ordering::Release);
            }
            self.stats
                .refused_invalidated
                .fetch_add(1, Ordering::Relaxed);
            return Err(Refusal::Invalidated);
        }

        let tick = guard.tick + 1;
        guard.tick = tick;

        // Replacing: the new bytes take the old ones' place, so no eviction is needed unless the new entry
        // is larger than what was free.
        //
        // **Every removal's URL is collected**, so the `Vary` index can be told after the shard is released.
        // Recording it here rather than re-deriving it afterwards is what keeps the index exact: the shard is
        // the only place that knows an entry has gone.
        let mut removed: Vec<PrimaryKey> = Vec::new();
        let mut stored = false;
        // **One labelled block so every exit path reaches the index.** A `return` from beside an eviction would
        // skip the pruning, and the URL whose entries it had just dropped would keep its field list for ever —
        // which is the leak this exists to prevent, reintroduced by the error path.
        let outcome = 'admit: {
            if let Some(slot) = guard.entries.remove(key.as_bytes()) {
                let bytes = slot.accounted;
                guard.bytes = guard.bytes.saturating_sub(bytes);
                self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
                self.stats.replaced.fetch_add(1, Ordering::Relaxed);
                removed.push(slot.primary.clone());
            }

            // Sweep the dead before evicting a live entry: they are free to remove and their bytes are exactly
            // what is not coming back.
            if guard.bytes + counted > share {
                let dead: Vec<Vec<u8>> = guard
                    .entries
                    .iter()
                    .filter(|(_, slot)| slot.dead_at <= now)
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in dead {
                    if guard.bytes + counted <= share {
                        break;
                    }
                    if let Some(slot) = guard.entries.remove(&key) {
                        let bytes = slot.accounted;
                        guard.bytes = guard.bytes.saturating_sub(bytes);
                        self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                        self.entries.fetch_sub(1, Ordering::Relaxed);
                        self.stats.evicted_expired.fetch_add(1, Ordering::Relaxed);
                        removed.push(slot.primary.clone());
                    }
                }
            }

            // Then the pool's own victim, within the budget.
            let mut evicted = 0usize;
            let mut last = None;
            while guard.bytes + counted > share {
                if evicted >= EVICTION_BUDGET {
                    // **The refusal that protects the rest of the shard.** The entry this one replaced is
                    // already gone and cannot be restored, but the new one is not stored, so the shard keeps
                    // every other entry instead of being flushed for one object.
                    self.stats
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        pool = %self.plan.name,
                        bytes = counted,
                        budget = EVICTION_BUDGET,
                        "a response was not cached because evicting room for it would have cost more than the \
                         eviction budget"
                    );
                    break 'admit Err(Refusal::EvictionBudget);
                }
                let Some(victim) = self.victim(&guard) else {
                    // The shard holds nothing and the entry still does not fit, which the object bound should
                    // have caught. Refused rather than stored over the bound.
                    self.stats
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    break 'admit Err(Refusal::EvictionBudget);
                };
                let Some(slot) = guard.entries.remove(&victim) else {
                    continue;
                };
                let bytes = slot.accounted;
                guard.bytes = guard.bytes.saturating_sub(bytes);
                self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                self.entries.fetch_sub(1, Ordering::Relaxed);
                removed.push(slot.primary.clone());
                let reason = match self.plan.eviction {
                    CacheEviction::Lru => {
                        self.stats.evicted_lru.fetch_add(1, Ordering::Relaxed);
                        Eviction::LeastRecentlyUsed
                    }
                    CacheEviction::TtlFirst => {
                        self.stats.evicted_ttl_first.fetch_add(1, Ordering::Relaxed);
                        Eviction::SoonestToExpire
                    }
                };
                evicted += 1;
                last = Some(reason);
            }

            guard.bytes += counted;
            guard.entries.insert(
                key.as_bytes().to_vec(),
                Slot {
                    entry: Arc::new(entry),
                    last_used: tick,
                    expires_at,
                    dead_at,
                    primary: key.primary().clone(),
                    accounted: counted,
                    disk: disk_mapping.take(),
                },
            );
            self.used_bytes.fetch_add(counted, Ordering::Relaxed);
            self.entries.fetch_add(1, Ordering::Relaxed);
            self.stats.inserts.fetch_add(1, Ordering::Relaxed);
            stored = true;
            break 'admit Ok(last);
        };
        drop(guard);

        let refused_mapping = if !stored { disk_mapping } else { None };
        if let Some(mapping) = &refused_mapping {
            // The file was written before the shard lock was taken; a refusal means no slot now owns it.
            mapping.remove_on_drop.store(true, Ordering::Release);
        }

        // **The `Vary` index is written after the shard is released**, and that ordering is deliberate: the
        // index is consulted before a shard is even chosen, so a lookup reads it and then a shard's, while a
        // fill would take a shard's and then this one. Two orders for two locks is a deadlock waiting for two
        // threads; releasing first makes the only order "index, then shard".
        //
        // A stale field list is not a correctness bug: a later fill overwrites it, and an entry stored under
        // the old list is unreachable under the new one — which is the same answer a changed `Vary` should
        // give.
        self.adjust_vary(
            &removed,
            if stored {
                Some((key.primary(), vary))
            } else {
                None
            },
        );
        outcome
    }

    /// Admit one entry loaded from a disk file, without writing it back.
    ///
    /// Returns `Ok(true)` when admitted, `Ok(false)` when a newer entry already occupies the key, and
    /// `Err(())` when an invalidation landed during admission, which tells the loader to restart its scan.
    #[allow(clippy::result_unit_err)]
    pub fn admit_loaded(
        &self,
        key: VariantKey,
        entry: Entry,
        mut mapping: crate::disk::DiskMapping,
        file_len: usize,
        seen: u64,
        stale_deadline: Option<Instant>,
    ) -> std::result::Result<bool, ()> {
        mapping.keep_files = Arc::clone(&self.keep_files);
        if self.invalidation() != seen {
            return Err(());
        }
        if file_len > self.plan.max_object_bytes.as_usize() {
            mapping.remove_on_drop.store(true, Ordering::Release);
            return Ok(false);
        }
        let now = Instant::now();
        let stale = entry
            .metadata
            .stale_while_revalidate
            .unwrap_or_default()
            .max(entry.metadata.stale_if_error.unwrap_or_default());
        // A loaded entry has already spent part of its lifetime on disk. `EntryTiming::age` counts that
        // offset; the slot deadlines must too, or an eviction sweep would see an already-aged entry as new.
        let already_aged = entry.timing.age_offset;
        let expires_at = now + entry.lifetime.saturating_sub(already_aged);
        let dead_at = stale_deadline.unwrap_or_else(|| {
            now + (entry.lifetime.saturating_add(stale)).saturating_sub(already_aged)
        });
        if dead_at <= now {
            mapping.remove_on_drop.store(true, Ordering::Release);
            return Ok(false);
        }
        let index = self.shard_of(key.as_bytes());
        let share = self.share_of(index);
        let shard = &self.shards[index];
        let mut guard = shard
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.invalidation() != seen {
            return Err(());
        }
        if let Some(existing) = guard.entries.get(key.as_bytes()) {
            // A request or an earlier scan already filled this key. Prefer the entry with the newer
            // wall-clock store time; ties keep the one already in memory. Never delete the file the
            // existing slot is still mapping when a restart rescans the same path.
            if existing.entry.timing.stored_wall >= entry.timing.stored_wall {
                let same_file = existing
                    .disk
                    .as_ref()
                    .is_some_and(|disk| disk.path == mapping.path);
                if !same_file {
                    mapping.remove_on_drop.store(true, Ordering::Release);
                }
                return Ok(false);
            }
        }
        // The loader obeys the same per-shard bound as an insert: if this entry does not fit, it is
        // skipped rather than evicting a hot entry during startup.
        if guard.bytes.saturating_add(file_len) > share {
            mapping.remove_on_drop.store(true, Ordering::Release);
            return Ok(false);
        }
        let tick = guard.tick + 1;
        guard.tick = tick;
        if let Some(old) = guard.entries.remove(key.as_bytes()) {
            let bytes = old.accounted;
            guard.bytes = guard.bytes.saturating_sub(bytes);
            self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
            self.entries.fetch_sub(1, Ordering::Relaxed);
        }
        let primary = key.primary().clone();
        let vary = entry.metadata.vary.clone();
        guard.bytes += file_len;
        guard.entries.insert(
            key.as_bytes().to_vec(),
            Slot {
                entry: Arc::new(entry),
                last_used: tick,
                expires_at,
                dead_at,
                primary: primary.clone(),
                accounted: file_len,
                disk: Some(mapping),
            },
        );
        self.used_bytes.fetch_add(file_len, Ordering::Relaxed);
        self.entries.fetch_add(1, Ordering::Relaxed);
        drop(guard);
        self.adjust_vary(&[], Some((&primary, vary)));
        Ok(true)
    }

    /// Count one lookup that found nothing, for a caller that could not even build a variant key.
    ///
    /// **[`Store::lookup`] counts its own misses; this is for the miss that happens before it.** A URL with no
    /// stored field list has no representation to look up, so the caller returns early — and before this existed
    /// that early return was invisible, which made `misses` a count of misses *on URLs already cached*. A cold
    /// cache reported `miss` 0, which is the precise moment an operator looks at it and the worst moment to lie.
    pub fn count_miss(&self) {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.count_miss();
        }
        self.stats.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// The entry to drop, by the pool's policy.
    ///
    /// `lru` takes the oldest recency stamp; `ttl-first` takes the earliest `expires_at`. Both are one pass
    /// over the shard's map, under a write guard that was already needed.
    fn victim(&self, shard: &Shard) -> Option<Vec<u8>> {
        match self.plan.eviction {
            CacheEviction::Lru => shard
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(key, _)| key.clone()),
            CacheEviction::TtlFirst => shard
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.expires_at)
                .map(|(key, _)| key.clone()),
        }
    }

    /// Drop everything stored for one primary key, whatever its variants.
    ///
    /// What a purge of one URL needs. It lives here rather than in the control plane because the mapping
    /// from a URL to its variants is the shards' — a purge that did not walk them would be a full scan under
    /// contention.
    ///
    /// Returns how many entries were removed. Purging a URL that was never cached is `0`, which is the honest
    /// answer rather than an error.
    ///
    /// **The generation advances first**, so a fill that started before this call cannot publish what it fetched
    /// afterwards — see [`Store::insert`]. That is the whole race the control plane has to win: a purge that
    /// removed the entry and then let the in-flight fill put it back would be a purge that silently did nothing.
    pub fn purge_primary(&self, primary: &PrimaryKey) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.purge_primary(primary);
        }
        let epoch = self.advance_invalidation();
        let selector = crate::key::UrlSelector {
            scheme: Some(primary.url().scheme.clone()).filter(|scheme| !scheme.is_empty()),
            host: Some(primary.url().host.clone()).filter(|host| !host.is_empty()),
            path: primary.url().path.clone(),
            query: Some(primary.url().query.clone()),
        };
        // **Every purge records itself, and records before it removes.** The record is what catches a fill that
        // publishes after this returns with an answer the purge was raised against: it is not the entries the
        // purge found that matter, but the ones that did not exist yet.
        self.record_purge(&selector, epoch, self.forget_after());
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::HardUrl(selector, epoch));
        }
        let mut removed = 0;
        // Counted removals, so the `Vary` record is decremented by exactly as many as were taken — a purge that
        // dropped the record wholesale would lose the count of a variant a concurrent fill had just stored.
        let mut drained: Vec<PrimaryKey> = Vec::new();
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let doomed: Vec<Vec<u8>> = guard
                .entries
                .iter()
                .filter(|(_, slot)| &slot.primary == primary)
                .map(|(key, _)| key.clone())
                .collect();
            for key in doomed {
                if let Some(slot) = guard.entries.remove(&key) {
                    let bytes = slot.accounted;
                    guard.bytes = guard.bytes.saturating_sub(bytes);
                    self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                    self.entries.fetch_sub(1, Ordering::Relaxed);
                    drained.push(slot.primary.clone());
                    removed += 1;
                }
            }
        }
        self.adjust_vary(&drained, None);
        removed
    }

    /// The current invalidation generation.
    ///
    /// Taken by a fill **before it goes to the origin** and compared before it stores: a difference means an
    /// invalidation arrived in between, and the answer it fetched describes the state the operator just asked to
    /// forget. That refusal is now an **optimisation** rather than the guarantee — [`Store::purged_since`] is
    /// what makes a purged entry unservable — but it is worth keeping, because it avoids storing an answer that
    /// is already known to be dead.
    pub fn invalidation(&self) -> u64 {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.invalidation();
        }
        self.invalidation.load(Ordering::Acquire)
    }

    /// When a purge raised now stops needing its record.
    ///
    /// `max_ttl`, because that is the longest an entry stored *before* the purge could still be alive. The store
    /// does not know `max_ttl` — it is site policy, and this crate is handed answers rather than a configuration —
    /// so the pool's plan carries the ceiling as [`PURGE_RECORD_RETENTION`], which is the same value
    /// `[server.cache] max_ttl` defaults to. A site that raises its own `max_ttl` above the default therefore
    /// keeps a record for less time than its entries can live; the cost is one extra revalidation, and the
    /// alternative is a store that reads a file.
    fn forget_after(&self) -> Instant {
        Instant::now() + PURGE_RECORD_RETENTION
    }

    /// The newest epoch at which this URL was purged by a selector that names it, if the record still matters.
    ///
    /// **The read that makes invalidation correct without an atomic compare-and-write.** A global counter says
    /// an entry is old; this says whether *this URL* was one an operator named. The caller compares the answer
    /// against the entry's own [`Entry::epoch`] and treats an older stamp as stale rather than fresh — which
    /// catches an entry a fill published after a purge it never saw, the one case a counter alone cannot.
    ///
    /// `None` once every record for this path has passed its deadline, and the dead ones are removed here
    /// rather than by a sweep, so the map is bounded by what is still reachable.
    pub fn purged_since(&self, url: &crate::key::UrlParts, now: Instant) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            let now_mono = crate::shared::monotonic_at(now);
            return shared.purged_since_for(url, now_mono);
        }
        let mut records = self
            .purged
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let list = records.get_mut(&url.path)?;
        let before = list.len();
        list.retain(|record| record.forget_after > now);
        self.purged_len
            .fetch_sub(before - list.len(), Ordering::Relaxed);
        if list.is_empty() {
            records.remove(&url.path);
            return None;
        }
        // A selector naming only the path matches every host and scheme, so the newest matching *record* wins
        // rather than the first: two purges of `/a` and `/a` on one host must leave the later one in force for
        // both, and a record that does not match must not contribute.
        list.iter()
            .filter(|record| url.matches(&record.selector))
            .map(|record| record.epoch)
            .max()
    }

    /// Take a reading of the fleet's counter, which a shared epoch supplies from another process.
    ///
    /// **The method a shared deployment needs and a local one never calls.** With `epoch = "local"` every purge
    /// this store can see also left a record here, so the counter only ever moves through this store's own
    /// invalidations. With a shared epoch the counter is one key for the fleet, and a purge in another process
    /// moves it without this store knowing — so a reader compares against whatever value arrived most recently,
    /// which is what makes an entry a peer published during a purge fail its lookup.
    ///
    /// **Monotonic, deliberately.** A lower reading is ignored rather than stored, because a delayed reply from
    /// a slower server must not walk the counter backwards and make a purged entry look fresh again. That is the
    /// fail-closed direction: the cost of ignoring a lower value is one extra revalidation.
    pub fn observe_epoch(&self, epoch: u64) {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            shared.observe_epoch(epoch);
            return;
        }
        let mut current = self.invalidation.load(Ordering::Acquire);
        while epoch > current {
            match self.invalidation.compare_exchange_weak(
                current,
                epoch,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Whether this pool's epoch should be read from its server, and how often.
    ///
    /// `Some(interval)` when the pool is shared **and** the configuration asked for a shared epoch, so the
    /// caller knows both that a read is wanted and when the last one goes stale. `None` is the ordinary case
    /// and costs one comparison.
    pub fn epoch_refresh_every(&self) -> Option<std::time::Duration> {
        if self.plan.shared_epoch {
            Some(self.plan.epoch_refresh.as_duration())
        } else {
            None
        }
    }

    /// Whether a shared epoch is due to be re-read, and mark it as read.
    ///
    /// **One call that answers and stamps**, so a caller cannot check the deadline and then forget to record
    /// the read — two lookups in the same instant would otherwise both fetch the counter.
    pub fn take_epoch_read(&self, now: Instant) -> bool {
        let Some(interval) = self.epoch_refresh_every() else {
            return false;
        };
        let mut last = self
            .last_epoch_read
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *last {
            Some(previous) if now.duration_since(previous) < interval => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }

    /// The epoch at which `path` was purged, counting a **prefix** record as a match.
    ///
    /// [`Store::purged_since`] compares with [`crate::key::UrlSelector::matches`], which is exact-path — the
    /// right question for a purge naming one URL, and the wrong one for a ban whose path is a prefix. This is
    /// the prefix form, kept separate rather than folded in because the two selectors mean different things:
    /// `/products/` as a purge names a path that happens to end in a slash, and as a ban names a subtree.
    pub fn purged_under(&self, url: &crate::key::UrlParts, now: Instant) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            let now_mono = crate::shared::monotonic_at(now);
            return shared.purge_epoch_for(url, now_mono, true);
        }
        let mut records = self
            .purged
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        records.retain(|_, list| {
            let before = list.len();
            list.retain(|record| record.forget_after > now);
            self.purged_len
                .fetch_sub(before - list.len(), Ordering::Relaxed);
            !list.is_empty()
        });
        records
            .values()
            .flatten()
            .filter(|record| {
                // The prefix form: the record's path is a prefix of the entry's path, and every other stated
                // dimension still has to match.
                url.path.starts_with(&record.selector.path)
                    && record
                        .selector
                        .scheme
                        .as_deref()
                        .is_none_or(|scheme| scheme == url.scheme)
                    && record
                        .selector
                        .host
                        .as_deref()
                        .is_none_or(|host| host == url.host)
                    && record
                        .selector
                        .query
                        .as_deref()
                        .is_none_or(|query| query == url.query)
            })
            .map(|record| record.epoch)
            .max()
    }

    /// How many purge records this pool holds, for a test that asserts they are forgotten.
    pub fn tracked_purges(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.tracked_purges_public();
        }
        self.purged
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Vec::len)
            .sum()
    }

    /// Record that everything `selector` names was purged at `epoch`, until `forget_after`.
    ///
    /// Stored under the selector's path, which a selector always states. A record never replaces an earlier one
    /// with a lower epoch: two purges of one URL must leave the record naming the newer epoch, or an entry
    /// stored between them would escape the first.
    fn record_purge(&self, selector: &crate::key::UrlSelector, epoch: u64, forget_after: Instant) {
        let mut records = self
            .purged
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let list = records.entry(selector.path.clone()).or_default();
        match list.iter_mut().find(|record| record.selector == *selector) {
            Some(existing) => {
                if epoch > existing.epoch {
                    existing.epoch = epoch;
                    existing.forget_after = forget_after;
                }
            }
            None => {
                list.push(PurgeRecord {
                    epoch,
                    selector: selector.clone(),
                    forget_after,
                });
                self.purged_len.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Refuse every fill that read the store before now.
    ///
    /// Called by every invalidation before it removes anything, so the ordering a caller relies on is: no fill
    /// that started earlier can publish after this returns. A `fetch_add` rather than a store, because two purges
    /// must produce two distinct generations — a store would let a fill that read `g`, missed two purges, and then
    /// compared against `g` again believe nothing had happened.
    fn advance_invalidation(&self) -> u64 {
        self.invalidation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Mark every variant of one URL stale instead of removing it.
    ///
    /// What `soft_purge = true` or an explicit `"mode": "soft"` asks for: the entry stays, and the next request finds
    /// it past its lifetime and refreshes it — one client waits at the origin and everybody after that is a hit,
    /// instead of every concurrent request racing to fill an empty key.
    ///
    /// **Implemented by rewriting the entry's lifetime to zero**, not by adding a "soft" flag. A flag would be a
    /// second notion of freshness for [`EntryTiming::freshness`] to disagree with, and the whole point of reusing
    /// [`Freshness`] here is that a soft purge behaves like an entry that simply reached its lifetime — which is to
    /// say `stale-while-revalidate` and `stale-if-error` keep working exactly as configured. That is the property
    /// that makes a soft purge pleasant rather than merely different: the next request is answered from the copy
    /// while it refreshes, instead of making everybody wait.
    ///
    /// Costs one clone of the entry's `Bytes`, which is a refcount bump rather than a copy of the body.
    ///
    /// Returns how many entries were marked. The generation advances, so a fill that started before this cannot
    /// publish a copy the operator asked to have revalidated.
    pub fn expire_primary(&self, primary: &PrimaryKey) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.expire_primary(primary);
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            let selector = crate::key::UrlSelector {
                scheme: Some(primary.url().scheme.clone()).filter(|scheme| !scheme.is_empty()),
                host: Some(primary.url().host.clone()).filter(|host| !host.is_empty()),
                path: primary.url().path.clone(),
                query: Some(primary.url().query.clone()),
            };
            disk.record(crate::disk::JournalRecord::SoftUrl(selector, epoch));
        }
        let now = Instant::now();
        let mut marked = 0;
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for slot in guard.entries.values_mut() {
                if &slot.primary != primary {
                    continue;
                }
                // Already stale: refreshing it again would be a second write for the same answer, and an entry past
                // its last servable instant is the store's to drop rather than this call's to resurrect.
                if slot.expires_at <= now {
                    continue;
                }
                let mut entry = (*slot.entry).clone();
                entry.lifetime = std::time::Duration::ZERO;
                slot.entry = Arc::new(entry);
                slot.expires_at = now;
                // **The stale window is kept**, which is what leaves `stale-while-revalidate` and `stale-if-error`
                // working: a soft purge asks for revalidation, not for the entry to become unservable.
                let stale = slot
                    .entry
                    .metadata
                    .stale_while_revalidate
                    .unwrap_or_default()
                    .max(slot.entry.metadata.stale_if_error.unwrap_or_default());
                slot.dead_at = now.checked_add(stale).unwrap_or(now);
                marked += 1;
            }
        }
        marked
    }

    /// Remove every entry whose URL matches `selector`.
    ///
    /// **The comparison is against the key's own URL components**, not against a set of candidate keys. Reconstructing
    /// the keys a URL could have been stored under would mean enumerating every rule and every policy a fill might
    /// have used, and any rule added later would silently not be purged. Comparing what the fill actually wrote cannot
    /// drift, because there is one copy of the fact.
    pub fn purge_matching(&self, selector: &crate::key::UrlSelector) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.purge_matching(selector);
        }
        let epoch = self.advance_invalidation();
        self.record_purge(selector, epoch, self.forget_after());
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::HardUrl(selector.clone(), epoch));
        }
        self.remove_matching(|slot| slot.primary.url.matches(selector))
    }

    /// Mark every entry whose URL matches `selector` stale instead of removing it.
    ///
    /// The soft form of [`Store::purge_matching`], and implemented the same way
    /// [`Store::expire_primary`] is: the entry's lifetime becomes zero, which the request path already treats as
    /// "stale, serve it while one request refreshes". The stale window survives, which is what makes the next request
    /// a refresh rather than a wait.
    pub fn expire_matching(&self, selector: &crate::key::UrlSelector) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.expire_matching(selector);
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::SoftUrl(selector.clone(), epoch));
        }
        let now = Instant::now();
        let mut marked = 0;
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for slot in guard.entries.values_mut() {
                if !slot.primary.url.matches(selector) || self.mark_stale(slot, now) {
                    continue;
                }
                marked += 1;
            }
        }
        marked
    }

    /// Mark **every** entry stale, without removing one.
    ///
    /// What `[server.cache.purge] on_roll = "stale"` asks for after a deploy: the cheapest way to say "code
    /// changed, so nothing in here is known to describe it any more" without emptying a warm cache.
    ///
    /// **Not `clear`, and the difference is the point.** A clear drops the bytes, so the next request of every
    /// hot URL is a miss and the origin sees the deploy as a traffic spike. This zeroes the lifetime instead,
    /// which the request path already treats as "serve it once while one request refreshes" — so a deploy
    /// costs one revalidation per URL rather than one cold fill each, and a URL nobody asks for keeps nothing
    /// alive.
    ///
    /// The stale window still bounds it: an entry with no `stale_while_revalidate` and no `stale_if_error`
    /// becomes unservable immediately and is dropped at the next lookup, which is the same behaviour a soft
    /// purge of it would have had.
    ///
    /// **The epoch advances, and a record is written for the root path.** A roll is not a purge of a URL, so
    /// there is no selector to record — but on a **local** epoch no record would mean the epoch moving had no
    /// effect at all, since only a record makes a lookup decline an entry. The root-path record is the prefix
    /// form, and every path starts with `/`, so it catches an entry a fill publishes after this returns. On a
    /// shared epoch the counter alone would do, and the record costs one extra revalidation of the root.
    pub fn mark_all_stale(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.mark_all_stale();
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::StaleAll(epoch));
        }
        self.record_purge(
            &crate::key::UrlSelector {
                scheme: None,
                host: None,
                path: "/".to_string(),
                query: None,
            },
            epoch,
            self.forget_after(),
        );
        let now = Instant::now();
        let mut marked = 0;
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for slot in guard.entries.values_mut() {
                // Already stale is skipped rather than rewritten: the second write would be for the same
                // answer, and an entry past its last servable instant is the store's to drop.
                if self.mark_stale(slot, now) {
                    continue;
                }
                marked += 1;
            }
        }
        marked
    }

    /// Zero one live entry's lifetime, keeping its stale window. `true` when there was nothing to do.
    ///
    /// Shared by [`Store::expire_matching`] and [`Store::mark_all_stale`] so the two cannot disagree about what
    /// "stale" means — which is the whole of what `soft_purge` and `on_roll = "stale"` both ask for.
    fn mark_stale(&self, slot: &mut Slot, now: Instant) -> bool {
        if slot.expires_at <= now {
            return true;
        }
        let mut entry = (*slot.entry).clone();
        entry.lifetime = std::time::Duration::ZERO;
        entry.timing.purged_at = Some(now);
        slot.entry = Arc::new(entry);
        slot.expires_at = now;
        // **The stale window is kept**, which is what leaves `stale-while-revalidate` and `stale-if-error`
        // working: this asks for revalidation, not for the entry to become unservable.
        let stale = slot
            .entry
            .metadata
            .stale_while_revalidate
            .unwrap_or_default()
            .max(slot.entry.metadata.stale_if_error.unwrap_or_default());
        slot.dead_at = now.checked_add(stale).unwrap_or(now);
        false
    }

    /// Remove every entry carrying one of `tags`.
    ///
    /// A ban is a set intersection rather than a key match, which is the whole reason tags exist: a deployment that
    /// tags a page with `product:7` and `category:shoes` can invalidate both dimensions without knowing a single URL.
    ///
    /// **A linear walk, deliberately.** Every entry's tag set is already in memory and bounded by
    /// [`CachingMetadata::MAX_TAGS`], so a ban compares a handful of short strings per entry — and it is an operator
    /// action, not a request-path one. An inverted index would be the right structure if bans were frequent enough to
    /// measure, and it is the wrong one to build before that.
    ///
    /// Returns how many entries were removed.
    pub fn ban_tags<S: AsRef<str>>(&self, tags: &[S]) -> usize {
        if tags.is_empty() {
            return 0;
        }
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.ban_tags(tags);
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::HardTags(
                tags.iter().map(|tag| tag.as_ref().to_string()).collect(),
                epoch,
            ));
        }
        self.remove_matching(|slot| slot.entry.metadata.matches_any_tag(tags))
    }

    /// Remove every entry whose URL starts with one of `prefixes`.
    ///
    /// Literal prefixes rather than regular expressions, which is the plan's decision and the right one: an operator
    /// writes `/products/` and gets what they meant, and no pattern can be written that makes a ban cost more than
    /// the string comparison it is.
    ///
    /// The comparison is against the **path**, not the whole key. A key carries the site, the scheme, the generation
    /// and the rule, so a prefix tested against it would match or miss for reasons nobody could predict from the URL
    /// they wrote. `PrimaryKey::path` is what the operator sees in their access log.
    pub fn ban_prefixes<S: AsRef<str>>(&self, prefixes: &[S]) -> usize {
        if prefixes.is_empty() {
            return 0;
        }
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.ban_prefixes(prefixes);
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            for prefix in prefixes {
                disk.record(crate::disk::JournalRecord::HardPrefix(
                    prefix.as_ref().to_string(),
                    epoch,
                ));
            }
        }
        // **A prefix ban records the prefix as a path selector, so a fill that publishes afterwards is caught.**
        // The record's path is the prefix itself, and `purged_since` is asked with an entry's own URL — which is
        // why the path comparison here is a prefix test rather than equality. A prefix of `""` records under `""`
        // and matches every entry, which is the same rail the control plane makes cost a `confirm`.
        let forget_after = self.forget_after();
        for prefix in prefixes {
            self.record_purge(
                &crate::key::UrlSelector {
                    scheme: None,
                    host: None,
                    path: prefix.as_ref().to_string(),
                    query: None,
                },
                epoch,
                forget_after,
            );
        }
        self.remove_matching(|slot| {
            prefixes
                .iter()
                .any(|prefix| slot.primary.url.path.starts_with(prefix.as_ref()))
        })
    }

    /// Empty the pool. Returns how many entries were dropped.
    pub fn clear(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.clear();
        }
        let epoch = self.advance_invalidation();
        if let Some(disk) = &self.disk {
            disk.record(crate::disk::JournalRecord::Clear(epoch));
        }
        // Every record is redundant once nothing is stored: a clear leaves no entry to catch, and a fill that
        // publishes afterwards carries the new epoch. Keeping them would be a ban list that only grows.
        {
            let mut records = self
                .purged
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            records.clear();
            self.purged_len.store(0, Ordering::Relaxed);
        }
        let mut removed = 0;
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            removed += guard.entries.len();
            guard.entries.clear();
            guard.bytes = 0;
            guard.tick = 0;
        }
        self.used_bytes.store(0, Ordering::Relaxed);
        self.entries.store(0, Ordering::Relaxed);
        self.vary_fields
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        removed
    }

    /// Remove every entry a predicate selects, keeping the accounting and the `Vary` index in step.
    ///
    /// The one removal routine a selector ban needs. It takes the shard guard per shard rather than across all of
    /// them, so a ban does not stop a lookup for a shard it has already finished with — and it decrements the
    /// `Vary` record per removed entry, exactly like [`Store::purge_primary`], because a record dropped wholesale
    /// would lose the count of a variant a concurrent fill had just stored.
    fn remove_matching<F>(&self, doomed: F) -> usize
    where
        F: Fn(&Slot) -> bool,
    {
        let mut removed = 0;
        let mut drained: Vec<PrimaryKey> = Vec::new();
        for shard in self.shards.iter() {
            let mut guard = shard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let keys: Vec<Vec<u8>> = guard
                .entries
                .iter()
                .filter(|(_, slot)| doomed(slot))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(slot) = guard.entries.remove(&key) {
                    let bytes = slot.accounted;
                    guard.bytes = guard.bytes.saturating_sub(bytes);
                    self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                    self.entries.fetch_sub(1, Ordering::Relaxed);
                    drained.push(slot.primary.clone());
                    removed += 1;
                }
            }
        }
        self.adjust_vary(&drained, None);
        removed
    }

    /// Remove one key from one shard, adjusting the accounting if it was there.
    ///
    /// Used by the lookup path when it finds an entry past its last servable instant, which is the one removal
    /// the store performs without being asked. The `Vary` record is decremented **after** the shard guard is
    /// released, so the one lock order holds on this path too.
    fn drop_key(&self, index: usize, key: &[u8], reason: Eviction) {
        let removed = {
            let mut guard = self.shards[index]
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.entries.remove(key) {
                Some(slot) => {
                    let bytes = slot.accounted;
                    guard.bytes = guard.bytes.saturating_sub(bytes);
                    self.used_bytes.fetch_sub(bytes, Ordering::Relaxed);
                    self.entries.fetch_sub(1, Ordering::Relaxed);
                    if reason == Eviction::Expired {
                        self.stats.evicted_expired.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(slot.primary.clone())
                }
                None => None,
            }
        };
        if let Some(primary) = removed {
            self.adjust_vary(std::slice::from_ref(&primary), None);
        }
    }

    /// Count one request's cache outcome, which is the label a hit ratio should be built from.
    ///
    /// Called once per request, at the point the decision is final, so the outcomes partition the traffic that
    /// reached the cache. See [`PoolStats::served`] for why this is not the same number as [`PoolStats::hits`].
    pub fn count_outcome(&self, outcome: crate::metrics::Result) {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.count_outcome(outcome);
        }
        use crate::metrics::Result;
        let counter = match outcome {
            Result::Hit => &self.stats.served,
            Result::Miss => &self.stats.missed,
            Result::Stale => &self.stats.stale_while_revalidate,
            Result::StaleIfError => &self.stats.stale_if_error,
            Result::Revalidated => &self.stats.revalidations,
            Result::Bypass => &self.stats.bypassed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Count why a request was not served by the cache. Process-local, even for a shared pool.
    pub fn count_bypass_reason(&self, reason: crate::metrics::BypassReason) {
        self.bypass_reasons[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// How many requests this process saw for one bypass reason.
    pub fn bypass_reason_count(&self, reason: crate::metrics::BypassReason) -> u64 {
        self.bypass_reasons[reason.index()].load(Ordering::Relaxed)
    }

    /// Count one stale entry served, and which window permitted it.
    ///
    /// Called by the request path only where the serve *is* the outcome — see [`Store::count_outcome`]. A
    /// `stale-if-error` serve is reached after the request counted a revalidation on its way to the origin, and it is
    /// re-settled here as the outcome it turned out to be, so one request records one counter either way.
    pub fn count_stale(&self, cause: crate::freshness::StaleCause) {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.count_stale(cause);
        }
        match cause {
            crate::freshness::StaleCause::WhileRevalidate => {
                self.count_outcome(crate::metrics::Result::Stale);
            }
            crate::freshness::StaleCause::IfError => {
                self.count_outcome(crate::metrics::Result::StaleIfError);
            }
        }
    }

    /// Count a request that joined another's fill, and how the wait ended.
    pub fn count_collapse(&self, waited: crate::collapse::Waited) {
        #[cfg(target_os = "linux")]
        if let Some(shared) = &self.shared {
            return shared.count_collapse(waited);
        }
        match waited {
            crate::collapse::Waited::Joined => {
                self.stats.collapsed.fetch_add(1, Ordering::Relaxed);
            }
            crate::collapse::Waited::TimedOut => {
                self.stats.collapse_timeouts.fetch_add(1, Ordering::Relaxed);
            }
            // Nothing was in flight: the request that would have been the owner. Not a collapse, and not a
            // timeout — counting it as either would make a quiet cache look contended.
            crate::collapse::Waited::NotFilling => {}
        }
    }

    /// How many fills are running in this pool right now.
    pub fn filling(&self) -> usize {
        self.collapse.in_flight()
    }
}
