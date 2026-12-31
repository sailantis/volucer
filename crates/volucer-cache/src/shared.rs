//! Shared-memory pools: one cache every `embedded_prefork` worker maps.
//!
//! # Why
//!
//! A per-worker pool is one per worker process: a cold URL is filled once per worker, `max_bytes`
//! is a bound *per worker*, and a purge only reaches the worker that served the request.
//! `scope = "shared"` replaces that with **one** pool — one region of shared memory, created by the
//! supervisor before it forks and mapped by every worker — so a fill in one worker is a hit in every
//! other, `max_bytes` bounds the deployment, and a purge reaches everyone at once.
//!
//! # How the bytes are shared
//!
//! The supervisor creates a **memfd** (`memfd_create`), sizes it (`ftruncate`) and maps it
//! `MAP_SHARED`. `MAP_SHARED` of one memfd is one set of pages, so a write in one worker is visible
//! to all of them. The descriptor number and length are published per pool in the environment
//! (`VOLUCER_SHARED_CACHE_<hex pool name>` = `<fd>:<len>`) and inherited by the manager and every
//! worker, each of which maps the same descriptor at its own address.
//!
//! **Every reference inside the region is an offset from its base, never a pointer**, because a
//! mapping's address is per-process.
//!
//! # Locking, and surviving a worker killed while it holds a shard
//!
//! Each shard has **one process-shared, robust `pthread_mutex_t`**. Robust is what makes a killed
//! worker survivable: when a process dies holding the lock, the next `pthread_mutex_lock` returns
//! `EOWNERDEAD`. The new owner calls `pthread_mutex_consistent` and then repairs that shard — the
//! `Vary` table is rebuilt from its blocks, the block chain in the entry arena is walked to rebuild
//! the free list, and the shard's entry index is re-derived from the blocks that are still intact.
//! A worker killed mid-insert loses at most the half-written entry.
//!
//! A plain mutex rather than a reader-writer lock: robust process-shared *rwlocks* are not portable
//! (`pthread_rwlockattr_setkind_np` is a glibc extension, and libc does not even expose
//! `pthread_rwlockattr_setpshared` for Linux), and a prefork worker is single-threaded, so the only
//! contention a shard sees is between processes on different cores. A plain mutex is what POSIX
//! standardises as robust.
//!
//! # Bound and accounting
//!
//! The byte bound is the same estimate the local store enforces — an entry's `counted_bytes()` is
//! charged against its shard's share of `max_bytes` under the shard's lock — and the region is a
//! little larger than `max_bytes` in the same way the local store's heap is: an entry's blocks also
//! carry a block header, a small metadata record and its key. The shared totals (`used_bytes`,
//! `entries`, statistics) are `AtomicU64`s in the region, so every process reads one consistent set.
//!
//! # What is not shared
//!
//! Request collapse stays per worker: it is a guard over an in-flight fill and sharing it would need
//! a cross-process wakeup. Two workers can fill the same cold key at once; every request after that
//! is a hit.
//!
//! # What a purge does to a fill already at the origin
//!
//! The invalidation counter is one word in the region, and every purge, ban, clear and stale-mark
//! advances it (under the shard locks before the entries are removed) before its sweep. A fill reads
//! it before it goes to the origin and compares it before storing, under the shard lock, exactly as
//! the local store does; a fill that started before a purge therefore refuses its answer. A lookup
//! whose entry was stamped below the newest purge record naming its URL (or below the newest epoch,
//! when `[server.cache]` asks for a fleet-wide epoch) serves it as stale rather than fresh.

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use volucer_core::cache::CachePoolPlan;

use crate::disk::{encode_header, JournalRecord};
use crate::freshness::Entry;
use crate::key::UrlParts;
use crate::store::{PoolStats, Store, UNSTAMPED};

/// A cache file that a removal took out of the index, to be unlinked once the shard lock is
/// released.
///
/// Unlinking under the lock would hold every other worker off the shard for the duration of a
/// filesystem call; unlinking after it is safe because a mapping already open keeps the inode alive
/// until its last owner drops.
type DoomedFiles = Vec<std::path::PathBuf>;

/// The first eight bytes of the region.
const MAGIC: u64 = 0x564f_4c55_4345_5348;
/// Bumped from 2 when the payload kind joined the header: a region created by a build that predates
/// the shared-index disk mode must be rebuilt rather than misread.
const VERSION: u32 = 3;

/// What a region's entry blocks carry after `EntryMeta + key`.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PayloadKind {
    /// The `[header][body]` blob itself, for `driver = "memory"`.
    Memory = 1,
    /// A relative cache-file name, for `driver = "disk"` (the shared region is the index; the
    /// bodies stay one file per variant under the pool's directory).
    Disk = 2,
}

/// Block layout inside an arena: a header, then the payload, padded to `BLOCK_ALIGN`, with the
/// block's size repeated in the last eight bytes so coalescing with the previous block is one read.
const BLOCK_HEADER: u64 = 16;
const BLOCK_ALIGN: u64 = 16;
/// Zero is "no block" in a bucket, so no block lives at offset zero.
const ARENA_START: u64 = 32;
/// A split leaving less than this is not made.
const MIN_SPLIT: u64 = 64;

/// How many purge records the region holds, and the longest selector one may state.
const PURGE_SLOTS: usize = 256;
const SELECTOR_MAX: usize = 512;
/// How many bytes of `Vary` field names one record may carry.
const VARY_FIELDS_MAX: usize = 512;

/// The environment variable that carries a pool's region to the children of the process that
/// created it: one variable per pool, named `<prefix><hex of the pool name>`, holding `<fd>:<len>`.
pub const ENV_PREFIX: &str = "VOLUCER_SHARED_CACHE_";

/// The name of the environment variable for one pool.
pub fn env_var(pool: &str) -> String {
    format!("{ENV_PREFIX}{}", crate::key::hex(pool.as_bytes()))
}

extern "C" {
    // Not exposed by `libc` for Linux, and the three calls that turn a plain mutex into a
    // process-shared robust one. Declared here beside the code that needs them.
    fn pthread_mutexattr_setpshared(
        attr: *mut libc::pthread_mutexattr_t,
        pshared: libc::c_int,
    ) -> libc::c_int;
    fn pthread_mutexattr_setrobust(
        attr: *mut libc::pthread_mutexattr_t,
        robustness: libc::c_int,
    ) -> libc::c_int;
    fn pthread_mutex_consistent(mutex: *mut libc::pthread_mutex_t) -> libc::c_int;
}

// ---------------------------------------------------------------------------------------------
// In-region layout
// ---------------------------------------------------------------------------------------------

/// The region's first bytes: where everything else is, and whose region this is.
#[repr(C)]
struct Header {
    magic: u64,
    version: u32,
    /// The payload kind this region's entry blocks carry: [`PayloadKind::Memory`] or
    /// [`PayloadKind::Disk`]. Part of the attach check so a reload that changed the driver cannot
    /// map an incompatible region.
    payload_kind: u32,
    shards: u32,
    _pad: u32,
    max_bytes: u64,
    max_object_bytes: u64,
    fingerprint: u64,
    len: u64,
    stats_off: u64,
    counters_off: u64,
    purge_lock_off: u64,
    shards_off: u64,
    shard_stride: u64,
    purge_off: u64,
    purge_slots: u64,
}

/// The whole region's shared totals.
#[repr(C)]
struct Counters {
    used_bytes: AtomicU64,
    entries: AtomicU64,
    invalidation: AtomicU64,
    purged_len: AtomicU64,
    /// The next sequence number for an entry block. Monotonic for the life of the region and
    /// never reset — a per-worker decoded-entry memo uses it to tell a current block at an offset
    /// from an older one that occupied the same bytes.
    sequence: AtomicU64,
    /// Files admitted into the region by the supervisor's startup scan.
    disk_loaded: AtomicU64,
    /// Files rejected as corrupt, truncated or from another policy by that scan or a hit.
    disk_corrupt: AtomicU64,
    /// Disk writes or journal appends a worker could not complete.
    disk_write_failures: AtomicU64,
}

fn empty_counters() -> Counters {
    Counters {
        used_bytes: AtomicU64::new(0),
        entries: AtomicU64::new(0),
        invalidation: AtomicU64::new(0),
        purged_len: AtomicU64::new(0),
        sequence: AtomicU64::new(0),
        disk_loaded: AtomicU64::new(0),
        disk_corrupt: AtomicU64::new(0),
        disk_write_failures: AtomicU64::new(0),
    }
}

/// One shard's header, holding its lock, its counters and the offsets of its tables and arenas.
///
/// Every field is written once by the creator before the mapping is published, and after that only
/// through its own pointer (never `&mut ShardHeader`), because the structure lives in shared memory.
#[repr(C)]
struct ShardHeader {
    lock: libc::pthread_mutex_t,
    tick: AtomicU64,
    bytes: AtomicU64,
    entries: AtomicU64,
    entry_buckets_off: AtomicU64,
    entry_bucket_count: AtomicU64,
    entry_arena_off: AtomicU64,
    entry_arena_len: AtomicU64,
    entry_free_head: AtomicU64,
    entry_bump: AtomicU64,
    vary_buckets_off: AtomicU64,
    vary_bucket_count: AtomicU64,
    vary_arena_off: AtomicU64,
    vary_arena_len: AtomicU64,
    vary_free_head: AtomicU64,
    vary_bump: AtomicU64,
    vary_entries: AtomicU64,
}

/// One bucket in a shard's open-addressed entry index. `offset == 0` is empty.
#[repr(C)]
#[derive(Clone, Copy)]
struct Bucket {
    hash: u64,
    offset: u64,
}

/// One bucket in a shard's open-addressed `Vary` index. `offset == 0` is empty.
#[repr(C)]
#[derive(Clone, Copy)]
struct VaryBucket {
    hash: u64,
    offset: u64,
    len: u32,
    primary_len: u32,
    entries: u32,
    _pad: u32,
}

/// The fixed part of one entry's block, followed by its variant key bytes and then the same
/// `[header][body]` blob the disk driver writes. Eviction, expiry and recency are decided from this
/// record alone; only a hit, a sweep or a purge decodes the blob.
#[repr(C)]
#[derive(Clone, Copy)]
struct EntryMeta {
    hash: u64,
    key_len: u64,
    blob_len: u64,
    accounted: u64,
    epoch: u64,
    expires_at: u64,
    dead_at: u64,
    last_used: u64,
    /// Set once a soft purge marked the entry stale; a stale entry is built with a zero lifetime.
    stale: u64,
    /// The block's sequence number from [`Counters::sequence`], unique for the region's lifetime.
    /// A reader tells a block it has already decoded from whatever previously occupied the same
    /// bytes by comparing this.
    sequence: u64,
}

/// One block header at the front of a block.
#[repr(C)]
struct BlockHeader {
    size: u64,
    free: u64,
}

/// One purge record: the epoch it established, when to forget it, and its encoded selector.
#[repr(C)]
struct PurgeSlot {
    epoch: u64,
    forget_after: u64,
    len: u32,
    present: u32,
    bytes: [u8; SELECTOR_MAX],
}

fn empty_purge_slot() -> PurgeSlot {
    PurgeSlot {
        epoch: 0,
        forget_after: 0,
        len: 0,
        present: 0,
        bytes: [0; SELECTOR_MAX],
    }
}

fn empty_vary_bucket() -> VaryBucket {
    VaryBucket {
        hash: 0,
        offset: 0,
        len: 0,
        primary_len: 0,
        entries: 0,
        _pad: 0,
    }
}

fn empty_bucket() -> Bucket {
    Bucket { hash: 0, offset: 0 }
}

// ---------------------------------------------------------------------------------------------
// The mapping
// ---------------------------------------------------------------------------------------------

/// One mapped shared region.
///
/// `fd` is the descriptor this process created the region from, kept open so a child forked later
/// inherits it; a process that attached only maps the inherited descriptor and closes nothing.
pub(crate) struct Region {
    base: *mut u8,
    len: usize,
    fd: libc::c_int,
}

// SAFETY: the region is shared by design and every mutation goes through the in-region locks.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: `base`/`len` are the mapping this process made, and `fd` (when open) is its own.
        unsafe {
            libc::munmap(self.base.cast(), self.len);
            if self.fd >= 0 {
                libc::close(self.fd);
            }
        }
    }
}

impl Region {
    fn header(&self) -> *mut Header {
        self.base.cast()
    }

    /// A typed pointer at `off` bytes from the base.
    ///
    /// # Safety
    ///
    /// The caller must have established that `off` names a live `T` inside this mapping.
    unsafe fn at<T>(&self, off: u64) -> *mut T {
        self.base.add(off as usize).cast()
    }

    /// The header. Immutable after the creator wrote it.
    fn header_ref(&self) -> &Header {
        // SAFETY: the header is written before the mapping is published and never mutated.
        unsafe { &*self.header() }
    }

    fn stats(&self) -> *mut PoolStats {
        // SAFETY: `stats_off` was laid out and initialised by the creator.
        unsafe { self.at(self.header_ref().stats_off) }
    }

    fn counters(&self) -> *mut Counters {
        // SAFETY: `counters_off` was laid out and initialised by the creator.
        unsafe { self.at(self.header_ref().counters_off) }
    }

    fn shard(&self, index: usize) -> *mut ShardHeader {
        let header = self.header_ref();
        // SAFETY: `index < header.shards` and each shard sits inside its stride.
        unsafe { self.at(header.shards_off + index as u64 * header.shard_stride) }
    }

    fn purge_lock(&self) -> *mut libc::pthread_mutex_t {
        // SAFETY: the purge lock was laid out and initialised by the creator.
        unsafe { self.at(self.header_ref().purge_lock_off) }
    }

    fn purge_slots(&self) -> (*mut PurgeSlot, u64) {
        let header = self.header_ref();
        // SAFETY: the purge table was laid out and zeroed by the creator.
        unsafe { (self.at::<PurgeSlot>(header.purge_off), header.purge_slots) }
    }
}

/// The shared mapping a [`Store`] was opened over, for the crate's own facade.
pub(crate) type SharedMapping = Region;

/// One caller-supplied [`Instant`] on the monotonic scale the records carry their deadlines on.
///
/// The façade's `purged_since` takes an `Instant`, which has no representation inside the region;
/// this is the translation, so a test passing a parked `Instant` sees a record forget at the exact
/// moment it names.
pub(crate) fn monotonic_at(now: Instant) -> i128 {
    Clock::now().at(now)
}

/// One pool's shared-memory region, as the supervisor holds it.
///
/// [`SharedRegion::create`] lays out and initialises a region and names it in the environment for
/// its children; [`SharedRegion::attach`] maps the region a parent created. Dropping it unmaps this
/// process's view; the pages live while any process still maps the descriptor.
pub struct SharedRegion {
    inner: Arc<Region>,
}

impl SharedRegion {
    /// Create a region for `plan` and publish its descriptor in the environment.
    ///
    /// Called by the prefork supervisor before any fork, so every child inherits the descriptor. The
    /// environment variable is set here rather than by the caller so the name and the value cannot
    /// disagree about which pool the region belongs to.
    pub fn create(plan: &CachePoolPlan) -> Result<SharedRegion, String> {
        Self::create_with(plan, 0)
    }

    /// [`SharedRegion::create`] with the invalidation epoch the region starts at.
    ///
    /// A shared disk pool's region is rebuilt at every start, so its counter must resume from the
    /// journal's floor rather than from zero; otherwise an entry stored before a purge would look
    /// newer than the purge after a restart.
    pub fn create_with(plan: &CachePoolPlan, epoch: u64) -> Result<SharedRegion, String> {
        let label = format!("cache pool {}: shared region", plan.name);
        let shards = plan.shards.max(1);
        let layout = Layout::compute(plan, shards);

        let name = std::ffi::CString::new(format!("volucer-{}", plan.name))
            .map_err(|_| format!("{label}: the pool name contains a NUL byte"))?;
        // SAFETY: `name` is a valid NUL-terminated string. Flags are 0 rather than `MFD_CLOEXEC` so
        // the descriptor survives an `exec`, which is how a test harness reaches the region; prefork
        // itself only forks, and each child maps the descriptor and leaves its own copy to the
        // region's owner.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
        if fd < 0 {
            return Err(format!(
                "{label}: memfd_create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let len = layout.len;
        let Ok(len_i) = libc::off_t::try_from(len) else {
            // SAFETY: `fd` is ours.
            unsafe { libc::close(fd) };
            return Err(format!(
                "{label}: region of {len} bytes is too large to map"
            ));
        };
        // SAFETY: `fd` is open and `len_i` is a non-negative length.
        if unsafe { libc::ftruncate(fd, len_i) } != 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fd` is ours.
            unsafe { libc::close(fd) };
            return Err(format!("{label}: ftruncate failed: {err}"));
        }
        // SAFETY: `fd` is open for read and write and `len` is the size just set.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fd` is ours.
            unsafe { libc::close(fd) };
            return Err(format!("{label}: mmap failed: {err}"));
        }
        let region = Arc::new(Region {
            base: base.cast(),
            len,
            fd,
        });
        // SAFETY: the mapping is fresh, zeroed and private to this process until the fork.
        unsafe { layout.initialise(&region, plan) };
        if epoch > 0 {
            // SAFETY: `counters` was just initialised by `layout.initialise` and no other process
            // maps the region yet.
            unsafe {
                (*region.counters())
                    .invalidation
                    .store(epoch, Ordering::Release);
            }
        }
        std::env::set_var(env_var(&plan.name), format!("{fd}:{len}"));
        Ok(SharedRegion { inner: region })
    }

    /// The directory of the shared disk pool this region is for, if it is a disk pool.
    fn payload_kind(plan: &CachePoolPlan) -> PayloadKind {
        if plan.driver.is_disk() {
            PayloadKind::Disk
        } else {
            PayloadKind::Memory
        }
    }

    /// Publish this region's descriptor in the environment again.
    ///
    /// The supervisor calls this when a reload attempt that created a replacement region failed and
    /// the generation still running must keep its own: without it, the next child forked would
    /// inherit the abandoned region's descriptor and cache into pages nobody else maps.
    pub fn publish_env(&self, pool: &str) {
        if self.inner.fd >= 0 {
            std::env::set_var(
                env_var(pool),
                format!("{}:{}", self.inner.fd, self.inner.len),
            );
        }
    }

    /// Map the region a parent created and published for `plan`.
    pub fn attach(plan: &CachePoolPlan) -> Result<SharedRegion, String> {
        let label = format!("cache pool {}: shared region", plan.name);
        let var = env_var(&plan.name);
        let value = std::env::var(&var).map_err(|_| {
            format!(
                "{label}: server.cache.scope = \"shared\" needs the region its supervisor creates, \
                 but {var} is not set — start the deployment through `volucer serve` on a prefork \
                 backend, or set scope = \"worker\""
            )
        })?;
        let (fd_text, len_text) = value
            .split_once(':')
            .ok_or_else(|| format!("{label}: {var} is malformed ({value:?})"))?;
        let fd: libc::c_int = fd_text
            .parse()
            .map_err(|_| format!("{label}: {var} names no descriptor ({value:?})"))?;
        let len: usize = len_text
            .parse()
            .map_err(|_| format!("{label}: {var} names no length ({value:?})"))?;
        // SAFETY: the descriptor was inherited from the process that created the region, and
        // mapping it again is what a process that re-mapped after an exec does.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(format!(
                "{label}: mmap of descriptor {fd} failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let region = Arc::new(Region {
            base: base.cast(),
            len,
            // The descriptor belongs to the process that created the region; this process keeps
            // only its mapping.
            fd: -1,
        });
        let header = region.header_ref();
        if header.magic != MAGIC || header.version != VERSION {
            return Err(format!(
                "{label}: the region named by {var} is not a shared cache region this build \
                 understands (magic {:x}, version {})",
                header.magic, header.version
            ));
        }
        if header.fingerprint != plan.fingerprint
            || header.max_bytes != plan.max_bytes.as_u64()
            || header.max_object_bytes != plan.max_object_bytes.as_u64()
            || header.shards as usize != plan.shards.max(1)
        {
            return Err(format!(
                "{label}: the region was created with a different pool policy (fingerprint {:x}, \
                 max_bytes {}, {} shard(s)) than this configuration (fingerprint {:x}, max_bytes \
                 {}, {} shard(s)); changing a shared pool needs a restart",
                header.fingerprint,
                header.max_bytes,
                header.shards,
                plan.fingerprint,
                plan.max_bytes.as_u64(),
                plan.shards.max(1)
            ));
        }
        let wanted = Self::payload_kind(plan);
        if header.payload_kind != wanted as u32 {
            return Err(format!(
                "{label}: the region carries entries in {:?} form while this configuration asks \
                 for {:?}; changing a shared pool's driver needs a restart",
                header.payload_kind, wanted
            ));
        }
        Ok(SharedRegion { inner: region })
    }

    /// A store over this region for `plan` (memory driver).
    pub fn store(&self, plan: &CachePoolPlan) -> Arc<Store> {
        Store::open_shared(plan, Arc::clone(&self.inner), None)
    }

    /// A store over this region for a shared **disk** pool.
    ///
    /// `root` is the pool's resolved directory; the region is the index and the files under `root`
    /// hold the bodies.
    pub fn store_at(&self, plan: &CachePoolPlan, root: &std::path::Path) -> Arc<Store> {
        Store::open_shared(plan, Arc::clone(&self.inner), Some(root.to_path_buf()))
    }

    /// Take the pool directory's exclusive lock for the deployment's lifetime.
    pub fn lock_directory(root: &std::path::Path) -> std::io::Result<crate::disk::DirLock> {
        crate::disk::lock_directory(root)
    }

    /// The newest epoch and clear floor in a pool directory's journal.
    pub fn journal_floors(root: &std::path::Path) -> (u64, u64) {
        let (_records, epoch_floor, clear_floor) = crate::disk::read_journal(root);
        (epoch_floor, clear_floor)
    }

    /// Admit the pool directory's surviving cache files into this freshly created region.
    ///
    /// The supervisor calls this before forking any worker, so every child inherits a warm index;
    /// the region is private to the supervisor at that point.
    pub fn scan_disk(&self, plan: &CachePoolPlan, root: &std::path::Path) -> usize {
        let store =
            SharedStore::from_region(plan, Arc::clone(&self.inner), Some(root.to_path_buf()));
        store.scan_disk()
    }

    /// The number of entries the supervisor's startup scan admitted (disk pools).
    pub fn disk_loaded(&self) -> u64 {
        // SAFETY: the counters block lives in the mapping this region owns and is an atomic.
        unsafe { (*self.inner.counters()).disk_loaded.load(Ordering::Relaxed) }
    }
}

// ---------------------------------------------------------------------------------------------
// Region layout
// ---------------------------------------------------------------------------------------------

struct Layout {
    len: usize,
    shards: usize,
    stats_off: u64,
    counters_off: u64,
    purge_lock_off: u64,
    shards_off: u64,
    shard_stride: u64,
    purge_off: u64,
    entry_buckets: Vec<u64>,
    entry_bucket_count: u64,
    entry_arena: Vec<u64>,
    entry_arena_len: u64,
    vary_buckets: Vec<u64>,
    vary_bucket_count: u64,
    vary_arena: Vec<u64>,
    vary_arena_len: u64,
}

fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

fn next_pow2(value: u64) -> u64 {
    value.max(1).next_power_of_two()
}

impl Layout {
    fn compute(plan: &CachePoolPlan, shards: usize) -> Layout {
        let max_bytes = plan.max_bytes.as_u64().max(1);
        let share = (max_bytes / shards as u64).max(1);
        // Sized from the byte bound: an entry accounts at least its key and metadata, so a bucket
        // table with one slot per 128 bytes of share stays under a load factor of one for anything
        // the bound admits.
        let entry_bucket_count = next_pow2((share / 128).clamp(512, 1 << 18));
        // The arena is larger than the counted bound on purpose: an entry's block also carries its
        // block header, its metadata record and its key, none of which `accounted` charges for. The
        // mapping is sparse — untouched pages cost nothing — so headroom is free.
        let entry_arena_len = align_up((share * 3).max(256 * 1024), 64);
        let vary_bucket_count = next_pow2((share / 2048).clamp(128, 1 << 15));
        let vary_arena_len = align_up((share / 8).max(64 * 1024), 64);

        let mut cursor = 4096u64;
        let stats_off = cursor;
        cursor = align_up(cursor + std::mem::size_of::<PoolStats>() as u64, 64);
        let counters_off = cursor;
        cursor = align_up(cursor + std::mem::size_of::<Counters>() as u64, 64);
        let purge_lock_off = cursor;
        cursor = align_up(
            cursor + std::mem::size_of::<libc::pthread_mutex_t>() as u64,
            64,
        );
        let shards_off = align_up(cursor, 4096);

        let header_len = align_up(std::mem::size_of::<ShardHeader>() as u64, 64);
        let entry_buckets_len = align_up(entry_bucket_count * 16, 64);
        let entry_arena_len = align_up(entry_arena_len, 64);
        let vary_buckets_len = align_up(vary_bucket_count * 32, 64);
        let vary_arena_len = align_up(vary_arena_len, 64);
        let shard_stride =
            header_len + entry_buckets_len + entry_arena_len + vary_buckets_len + vary_arena_len;

        let mut entry_buckets = Vec::with_capacity(shards);
        let mut entry_arena = Vec::with_capacity(shards);
        let mut vary_buckets = Vec::with_capacity(shards);
        let mut vary_arena = Vec::with_capacity(shards);
        let mut base = shards_off;
        for _ in 0..shards {
            let eb = base + header_len;
            let ea = eb + entry_buckets_len;
            let vb = ea + entry_arena_len;
            let va = vb + vary_buckets_len;
            entry_buckets.push(eb);
            entry_arena.push(ea);
            vary_buckets.push(vb);
            vary_arena.push(va);
            base += shard_stride;
        }
        let purge_off = align_up(base, 64);
        let purge_len = std::mem::size_of::<PurgeSlot>() as u64 * PURGE_SLOTS as u64;
        let len = align_up(purge_off + purge_len, 4096);

        Layout {
            len: usize::try_from(len).expect("region length fits in a usize"),
            shards,
            stats_off,
            counters_off,
            purge_lock_off,
            shards_off,
            shard_stride,
            purge_off,
            entry_buckets,
            entry_bucket_count,
            entry_arena,
            entry_arena_len,
            vary_buckets,
            vary_bucket_count,
            vary_arena,
            vary_arena_len,
        }
    }

    /// Write the header, the counters, the purge lock and the zeroed purge table, and one
    /// initialised shard header per shard.
    ///
    /// # Safety
    ///
    /// `region` must be a freshly mapped, writable region sized for this layout, and this must be
    /// the only writer.
    unsafe fn initialise(&self, region: &Region, plan: &CachePoolPlan) {
        std::ptr::write(
            region.header(),
            Header {
                magic: MAGIC,
                version: VERSION,
                payload_kind: SharedRegion::payload_kind(plan) as u32,
                shards: self.shards as u32,
                _pad: 0,
                max_bytes: plan.max_bytes.as_u64(),
                max_object_bytes: plan.max_object_bytes.as_u64(),
                fingerprint: plan.fingerprint,
                len: self.len as u64,
                stats_off: self.stats_off,
                counters_off: self.counters_off,
                purge_lock_off: self.purge_lock_off,
                shards_off: self.shards_off,
                shard_stride: self.shard_stride,
                purge_off: self.purge_off,
                purge_slots: PURGE_SLOTS as u64,
            },
        );
        std::ptr::write(region.stats(), PoolStats::default());
        std::ptr::write(region.counters(), empty_counters());
        init_shared_mutex(region.purge_lock());
        let (slots, count) = region.purge_slots();
        for slot in 0..count as usize {
            std::ptr::write(slots.add(slot), empty_purge_slot());
        }
        for index in 0..self.shards {
            let off = self.shards_off + index as u64 * self.shard_stride;
            let s = region.at::<ShardHeader>(off);
            // Each scalar is written through its own pointer: a `ShardHeader` value is never
            // constructed, so none of these is ever a shared reference to a non-atomic.
            std::ptr::write(std::ptr::addr_of_mut!((*s).tick), AtomicU64::new(0));
            std::ptr::write(std::ptr::addr_of_mut!((*s).bytes), AtomicU64::new(0));
            std::ptr::write(std::ptr::addr_of_mut!((*s).entries), AtomicU64::new(0));
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_buckets_off),
                AtomicU64::new(self.entry_buckets[index]),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_bucket_count),
                AtomicU64::new(self.entry_bucket_count),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_arena_off),
                AtomicU64::new(self.entry_arena[index]),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_arena_len),
                AtomicU64::new(self.entry_arena_len),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_free_head),
                AtomicU64::new(0),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).entry_bump),
                AtomicU64::new(ARENA_START),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_buckets_off),
                AtomicU64::new(self.vary_buckets[index]),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_bucket_count),
                AtomicU64::new(self.vary_bucket_count),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_arena_off),
                AtomicU64::new(self.vary_arena[index]),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_arena_len),
                AtomicU64::new(self.vary_arena_len),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_free_head),
                AtomicU64::new(0),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*s).vary_bump),
                AtomicU64::new(ARENA_START),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*s).vary_entries), AtomicU64::new(0));
            init_shared_mutex(std::ptr::addr_of_mut!((*s).lock));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Process-shared robust mutexes
// ---------------------------------------------------------------------------------------------

/// Initialise a process-shared robust mutex in place.
///
/// # Safety
///
/// `ptr` must point to writable memory inside the shared region that is not yet an initialised mutex.
unsafe fn init_shared_mutex(ptr: *mut libc::pthread_mutex_t) {
    let mut attr: libc::pthread_mutexattr_t = std::mem::zeroed();
    libc::pthread_mutexattr_init(&mut attr);
    pthread_mutexattr_setpshared(&mut attr, libc::PTHREAD_PROCESS_SHARED);
    pthread_mutexattr_setrobust(&mut attr, libc::PTHREAD_MUTEX_ROBUST);
    libc::pthread_mutex_init(ptr, &attr);
    libc::pthread_mutexattr_destroy(&mut attr);
}

/// A held shard lock, released on drop.
struct Held {
    ptr: *mut libc::pthread_mutex_t,
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: this guard exists only after a successful lock, and this is its one unlock.
        unsafe { libc::pthread_mutex_unlock(self.ptr) };
    }
}

/// Lock a mutex, reporting whether the previous owner died holding it.
///
/// `None` is the unrecoverable state (`ENOTRECOVERABLE`): the caller treats the shard as unusable
/// for this operation — a miss, a refusal — rather than taking a worker down over a cache.
///
/// # Safety
///
/// `ptr` must point to an initialised process-shared mutex inside a live mapping.
unsafe fn lock_mutex(ptr: *mut libc::pthread_mutex_t) -> Option<(Held, bool)> {
    // A prefork worker is single-threaded, so a shard lock is only ever contended across processes
    // on different cores — and the critical section is a few hundred nanoseconds. Blocking in the
    // kernel (`pthread_mutex_lock` sleeping on a futex) costs microseconds to wake, so a worker
    // that would wait a moment spins first and only blocks if the lock stays taken. The spin
    // budget is small enough that a genuinely long critical section (a repair, a sweep) still
    // sleeps rather than burning a core.
    for _ in 0..256 {
        let rc = libc::pthread_mutex_trylock(ptr);
        if rc == 0 {
            return Some((Held { ptr }, false));
        }
        if rc == libc::EOWNERDEAD {
            pthread_mutex_consistent(ptr);
            return Some((Held { ptr }, true));
        }
        if rc != libc::EBUSY {
            return None;
        }
        std::hint::spin_loop();
    }
    let rc = libc::pthread_mutex_lock(ptr);
    if rc == 0 {
        return Some((Held { ptr }, false));
    }
    if rc == libc::EOWNERDEAD {
        // The owner died holding it. Making the mutex consistent hands ownership to us; the shard's
        // contents may be half-written, which is what the caller's repair pass puts right.
        pthread_mutex_consistent(ptr);
        return Some((Held { ptr }, true));
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Arenas: blocks inside one shard's slice of the region
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Arena {
    base: *mut u8,
    len: u64,
}

// SAFETY: plain address range inside the shared region; access is serialised by the shard lock.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

impl Arena {
    /// A typed pointer at `off` bytes into this arena.
    ///
    /// # Safety
    ///
    /// `off` must be a valid aligned offset inside the arena.
    unsafe fn at<T>(&self, off: u64) -> *mut T {
        self.base.add(off as usize).cast()
    }

    /// A byte pointer at `off` bytes into this arena.
    ///
    /// # Safety
    ///
    /// `off` must be inside the arena.
    unsafe fn raw(&self, off: u64) -> *mut u8 {
        self.base.add(off as usize)
    }

    /// Whether `off` could name a block in this arena. A bucket's offset is never trusted blindly:
    /// a worker killed while writing a bucket could leave an offset naming nothing.
    fn valid(&self, off: u64) -> bool {
        off >= ARENA_START
            && off.is_multiple_of(BLOCK_ALIGN)
            && off
                .checked_add(BLOCK_HEADER)
                .is_some_and(|end| end <= self.len)
    }

    /// A block's size, without checking it. Callers use this only on a valid offset.
    ///
    /// # Safety
    ///
    /// `off` is a valid block offset.
    unsafe fn block_size(&self, off: u64) -> u64 {
        (*self.at::<BlockHeader>(off)).size
    }

    /// Whether the block at `off` is on the free list.
    ///
    /// The flag is `BlockHeader::free`; the link that follows it in the list is kept in the payload
    /// (`free_next`), because the tail of the list has no link and a zero there would otherwise be
    /// indistinguishable from an allocated block.
    ///
    /// # Safety
    ///
    /// `off` is a valid block offset.
    unsafe fn is_free(&self, off: u64) -> bool {
        (*self.at::<BlockHeader>(off)).free != 0
    }

    /// The next block on the free list.
    ///
    /// # Safety
    ///
    /// `off` is a valid block offset and is free.
    unsafe fn free_next(&self, off: u64) -> u64 {
        *self.at::<u64>(off + BLOCK_HEADER)
    }

    /// Set the next block on the free list.
    ///
    /// # Safety
    ///
    /// `off` is a valid block offset with room for a list link in its payload.
    unsafe fn set_free_next(&self, off: u64, next: u64) {
        *self.at::<u64>(off + BLOCK_HEADER) = next;
    }

    /// Whether `off` names a block whose header and size are inside this arena.
    ///
    /// # Safety
    ///
    /// `off` is a valid block offset.
    unsafe fn block_intact(&self, off: u64) -> bool {
        let size = self.block_size(off);
        size >= BLOCK_HEADER
            && size.is_multiple_of(BLOCK_ALIGN)
            && off.checked_add(size).is_some_and(|end| end <= self.len)
    }

    /// Write the block's footer, which repeats its size for constant-time backward coalescing.
    ///
    /// # Safety
    ///
    /// `off` is a block whose `size` is inside the arena.
    unsafe fn write_footer(&self, off: u64, size: u64) {
        self.raw(off + size - 8).cast::<u64>().write(size);
    }

    /// The previous block's size, read from the footer just before `off`.
    ///
    /// # Safety
    ///
    /// `off` is inside the arena and above `ARENA_START`.
    unsafe fn read_footer(&self, off: u64) -> u64 {
        self.raw(off - 8).cast::<u64>().read()
    }

    /// Allocate one block of at least `size` payload bytes; returns its offset.
    ///
    /// First fit over the free list, then the bump pointer. `bump` and `head` live in the shard
    /// header and are only touched under the shard's lock; they are atomics so that no `&mut` is
    /// ever formed over shared memory.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and `bump`/`head` are this arena's.
    unsafe fn alloc(&self, bump: &AtomicU64, head: &AtomicU64, size: u64) -> Option<u64> {
        // Room for the payload plus the eight-byte footer that sits at the end of the block.
        let need = align_up(BLOCK_HEADER + size + 8, BLOCK_ALIGN);
        let mut previous = 0u64;
        let mut current = head.load(Ordering::Relaxed);
        let mut walked = 0u64;
        let limit = self.len / BLOCK_HEADER + 1;
        while current != 0 && walked < limit {
            walked += 1;
            if !self.valid(current) || !self.block_intact(current) || !self.is_free(current) {
                break;
            }
            let block_size = self.block_size(current);
            if block_size >= need {
                let next_free = self.free_next(current);
                if previous == 0 {
                    head.store(next_free, Ordering::Relaxed);
                } else {
                    self.set_free_next(previous, next_free);
                }
                (*self.at::<BlockHeader>(current)).free = 0;
                return Some(self.carve(current, block_size, need, head));
            }
            previous = current;
            current = self.free_next(current);
        }
        let start = bump.load(Ordering::Relaxed);
        let end = start.checked_add(need)?;
        if end > self.len {
            return None;
        }
        let block = self.at::<BlockHeader>(start);
        (*block).size = need;
        (*block).free = 0;
        self.write_footer(start, need);
        bump.store(end, Ordering::Relaxed);
        Some(start)
    }

    /// Mark an allocated block, splitting off a remainder when it is large enough.
    ///
    /// # Safety
    ///
    /// `offset` is a block of `block_size` bytes in this arena, just unlinked from the free list.
    unsafe fn carve(&self, offset: u64, block_size: u64, need: u64, head: &AtomicU64) -> u64 {
        let block = self.at::<BlockHeader>(offset);
        if block_size - need >= MIN_SPLIT {
            let remainder = offset + need;
            let remainder_size = block_size - need;
            let rem = self.at::<BlockHeader>(remainder);
            (*rem).size = remainder_size;
            (*rem).free = 1;
            self.set_free_next(remainder, head.load(Ordering::Relaxed));
            self.write_footer(remainder, remainder_size);
            head.store(remainder, Ordering::Relaxed);
            (*block).size = need;
            self.write_footer(offset, need);
        }
        (*block).free = 0;
        offset
    }

    /// Release one block, coalescing with free neighbours.
    ///
    /// # Safety
    ///
    /// `offset` is an allocated block in this arena and the caller holds the shard lock.
    unsafe fn free(&self, offset: u64, head: &AtomicU64) {
        if !self.valid(offset) || !self.block_intact(offset) {
            return;
        }
        let block = self.at::<BlockHeader>(offset);
        if self.is_free(offset) {
            // Already free: a double free would corrupt the list, so it is refused.
            return;
        }
        let mut start = offset;
        let mut size = (*block).size;
        // Forward: absorb the next block when it is free.
        let next = start + size;
        if next < self.len && self.valid(next) && self.block_intact(next) && self.is_free(next) {
            let next_size = self.block_size(next);
            if self.unlink(head, next) {
                size += next_size;
                (*block).size = size;
            }
        }
        // Backward: the previous block's footer names its size, and its header says whether it is
        // free. A footer that does not describe a block reaching `start` is ignored rather than
        // trusted.
        if start > ARENA_START {
            let prev_size = self.read_footer(start);
            if prev_size >= BLOCK_HEADER
                && prev_size.is_multiple_of(BLOCK_ALIGN)
                && prev_size <= start - ARENA_START
            {
                let prev = start - prev_size;
                if self.valid(prev)
                    && self.block_intact(prev)
                    && self.block_size(prev) == prev_size
                    && self.is_free(prev)
                    && self.unlink(head, prev)
                {
                    start = prev;
                    size += prev_size;
                }
            }
        }
        let block = self.at::<BlockHeader>(start);
        (*block).size = size;
        (*block).free = 1;
        self.set_free_next(start, head.load(Ordering::Relaxed));
        self.write_footer(start, size);
        head.store(start, Ordering::Relaxed);
    }

    /// Take `target` out of the free list, reporting whether it was there.
    ///
    /// # Safety
    ///
    /// `head` is this arena's free-list head and the caller holds the shard lock.
    unsafe fn unlink(&self, head: &AtomicU64, target: u64) -> bool {
        let mut previous = 0u64;
        let mut current = head.load(Ordering::Relaxed);
        let mut walked = 0u64;
        let limit = self.len / BLOCK_HEADER + 1;
        while current != 0 && walked < limit {
            walked += 1;
            if !self.valid(current) || !self.block_intact(current) {
                return false;
            }
            if current == target {
                let next_free = self.free_next(current);
                if previous == 0 {
                    head.store(next_free, Ordering::Relaxed);
                } else {
                    self.set_free_next(previous, next_free);
                }
                (*self.at::<BlockHeader>(current)).free = 0;
                return true;
            }
            previous = current;
            current = self.free_next(current);
        }
        false
    }

    /// Rebuild the free list and the bump pointer by walking the block chain from the start.
    ///
    /// Returns every allocated block's offset, so the caller can check them against its index. The
    /// chain is self-describing — each block states its size — so a walk finds every block however
    /// the free list was left; a header that does not make sense ends the chain and the rest of the
    /// arena is reclaimed as one free block. This is the repair a shard runs when its lock is
    /// recovered from a dead owner: the free list the dead worker was midway through changing is
    /// discarded and the blocks themselves are the truth.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn rebuild(&self, bump: &AtomicU64, head: &AtomicU64) -> Vec<u64> {
        head.store(0, Ordering::Relaxed);
        let mut allocated = Vec::new();
        let mut free_tail = 0u64;
        let old_bump = bump.load(Ordering::Relaxed).min(self.len);
        let mut offset = ARENA_START;
        while offset < old_bump {
            let block = self.at::<BlockHeader>(offset);
            let size = (*block).size;
            if size < BLOCK_HEADER || !size.is_multiple_of(BLOCK_ALIGN) || offset + size > self.len
            {
                break;
            }
            self.write_footer(offset, size);
            if self.is_free(offset) {
                self.set_free_next(offset, 0);
                if free_tail == 0 {
                    head.store(offset, Ordering::Relaxed);
                } else {
                    self.set_free_next(free_tail, offset);
                }
                free_tail = offset;
            } else {
                allocated.push(offset);
            }
            offset += size;
        }
        // Anything past the last valid block was never carved, or was lost to a corrupt header:
        // hand it back as one free block.
        if offset < self.len && self.len - offset >= BLOCK_HEADER + MIN_SPLIT {
            let block = self.at::<BlockHeader>(offset);
            let size = self.len - offset;
            (*block).size = size;
            (*block).free = 1;
            self.set_free_next(offset, 0);
            self.write_footer(offset, size);
            if free_tail == 0 {
                head.store(offset, Ordering::Relaxed);
            } else {
                self.set_free_next(free_tail, offset);
            }
            bump.store(self.len, Ordering::Relaxed);
        } else {
            bump.store(offset, Ordering::Relaxed);
        }
        allocated
    }
}

// ---------------------------------------------------------------------------------------------
// Monotonic time across processes
// ---------------------------------------------------------------------------------------------

/// The system-wide monotonic clock in nanoseconds.
///
/// `Instant` has no representation that can be written into shared memory — it is opaque and
/// process-relative — while `CLOCK_MONOTONIC` is one clock for the whole machine, so a deadline
/// stored as nanoseconds on it is comparable by every process. Conversion to the caller's
/// [`Instant`] happens at the edges through a [`Clock`] anchor.
fn monotonic_nanos() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable `timespec`.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// One reading of the monotonic clock, paired with an [`Instant`] the caller chose.
///
/// Deadlines inside the region are stored as `u64` nanoseconds on the monotonic clock, and a
/// caller-supplied `Instant` (a test passes parked instants rather than sleeping) is translated
/// into that scale against this anchor. Signed because a test may pass an instant before the
/// anchor as well as after it.
#[derive(Clone, Copy)]
struct Clock {
    mono: i128,
    anchor: Instant,
}

impl Clock {
    fn now() -> Clock {
        Clock {
            mono: monotonic_nanos() as i128,
            anchor: Instant::now(),
        }
    }

    /// The monotonic reading of one caller instant.
    fn at(&self, instant: Instant) -> i128 {
        let delta = if instant >= self.anchor {
            instant.duration_since(self.anchor).as_nanos() as i128
        } else {
            -(self.anchor.duration_since(instant).as_nanos() as i128)
        };
        self.mono + delta
    }
}

/// A monotonic nanosecond reading as a stored `u64`; a reading before the epoch (only reachable from
/// a test passing an instant before the anchor while the machine's uptime is tiny) saturates to 0.
fn to_stored(value: i128) -> u64 {
    value.clamp(0, u64::MAX as i128) as u64
}

/// The `Instant` a soft-purged entry was marked stale, reconstructed from the stored monotonic
/// deadline: a soft purge sets `EntryMeta::expires_at` to the purge time, so the stale window is
/// measured from there rather than from the original fill.
fn purge_instant(now: Instant, expires_at: u64) -> Instant {
    let clock = Clock::now();
    let elapsed = clock.mono - expires_at as i128;
    if elapsed <= 0 {
        return now;
    }
    now.checked_sub(Duration::from_nanos(elapsed.min(u64::MAX as i128) as u64))
        .unwrap_or(now)
}

// ---------------------------------------------------------------------------------------------
// The shared store
// ---------------------------------------------------------------------------------------------

/// One pool's store inside a shared region.
///
/// One decoded entry this worker has seen, kept so the next hit on it neither copies the body out
/// of the mapping nor decodes the header again.
///
/// Keyed by the block's region-wide `sequence`, which is unique for the life of the region, so a
/// memo entry can never be mistaken for a later block that reuses the same bytes. `stale` records
/// the soft-purge flag the entry was decoded with; a block whose flag has since been set is
/// re-decoded rather than served with the lifetime it no longer has.
struct MemoEntry {
    stale: bool,
    bytes: usize,
    entry: Arc<Entry>,
}

/// The per-worker decoded-entry memo.
///
/// The mapping is the authoritative copy; this is a read-through cache of decoded `Entry`s bounded
/// both in entries and in accounted bytes, so a worker that hits a small hot set repeatedly pays
/// one shard lock and a bucket probe per hit instead of a copy and a decode. A worker that hits many
/// cold keys pays one extra small table lookup and an insert.
struct Memo {
    entries: std::collections::HashMap<u64, MemoEntry>,
    order: std::collections::VecDeque<u64>,
    bytes: usize,
    budget: usize,
    max_entries: usize,
}

impl Memo {
    fn new(budget: usize) -> Memo {
        Memo {
            entries: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            bytes: 0,
            budget,
            max_entries: 4096,
        }
    }

    fn get(&self, sequence: u64, stale: bool) -> Option<Arc<Entry>> {
        let found = self.entries.get(&sequence)?;
        if found.stale != stale {
            return None;
        }
        Some(Arc::clone(&found.entry))
    }

    fn insert(&mut self, sequence: u64, stale: bool, entry: Arc<Entry>) {
        if self.budget == 0 || self.entries.contains_key(&sequence) {
            return;
        }
        let bytes = entry.counted_bytes() + 256;
        if bytes > self.budget {
            return;
        }
        while self.bytes + bytes > self.budget || self.entries.len() >= self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
        self.bytes += bytes;
        self.order.push_back(sequence);
        self.entries.insert(
            sequence,
            MemoEntry {
                stale,
                bytes,
                entry,
            },
        );
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

/// `Store` holds one of these when its plan says `scope = "shared"`; every method here mirrors the
/// local store's method of the same name and makes the same decisions, with the difference being
/// only where the entries and the counters live.
pub(crate) struct SharedStore {
    plan: CachePoolPlan,
    region: Arc<Region>,
    shards: usize,
    /// The resolved directory of a shared disk pool; `None` for a memory pool.
    root: Option<std::path::PathBuf>,
    /// Decoded entries this worker has already built, bounded by bytes and count. Local to the
    /// worker, never shared, so no lock of the region is ever held while it is touched except by
    /// this process's own single thread.
    memo: std::sync::Mutex<Memo>,
}

// SAFETY: every mutation goes through the in-region locks, and the raw addresses point into a
// mapping whose lifetime `region` owns.
unsafe impl Send for SharedStore {}
unsafe impl Sync for SharedStore {}

impl SharedStore {
    pub(crate) fn from_region(
        plan: &CachePoolPlan,
        region: Arc<Region>,
        root: Option<std::path::PathBuf>,
    ) -> SharedStore {
        // A memo of at most a sixty-fourth of the pool's bytes, an eighth of a megabyte at the
        // floor and two mebibytes at the ceiling: enough that a worker's hot set stays decoded,
        // small enough that it is not a second copy of the pool.
        let budget = (plan.max_bytes.as_u64() / 64).clamp(128 * 1024, 2 * 1024 * 1024) as usize;
        SharedStore {
            plan: plan.clone(),
            region,
            shards: plan.shards.max(1),
            root,
            memo: std::sync::Mutex::new(Memo::new(budget)),
        }
    }

    /// Whether this store's entry blocks carry cache-file names instead of `[header][body]` blobs.
    pub(crate) fn is_disk(&self) -> bool {
        self.root.is_some()
    }

    /// The directory of a shared disk pool.
    pub(crate) fn disk_root(&self) -> Option<&std::path::Path> {
        self.root.as_deref()
    }

    /// Counters of the region, for `PoolReport`'s disk fields.
    pub(crate) fn disk_counters(&self) -> (u64, u64, u64) {
        let counters = self.counters();
        (
            counters.disk_loaded.load(Ordering::Relaxed),
            counters.disk_corrupt.load(Ordering::Relaxed),
            counters.disk_write_failures.load(Ordering::Relaxed),
        )
    }

    fn memo_get(&self, sequence: u64, stale: bool) -> Option<Arc<Entry>> {
        let memo = self
            .memo
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        memo.get(sequence, stale)
    }

    fn memo_insert(&self, sequence: u64, stale: bool, entry: Arc<Entry>) {
        let mut memo = self
            .memo
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        memo.insert(sequence, stale, entry);
    }

    fn memo_clear(&self) {
        let mut memo = self
            .memo
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        memo.clear();
    }

    // --- shared totals ------------------------------------------------------------------------

    fn stats(&self) -> &PoolStats {
        // SAFETY: the stats block lives in the mapping this store owns and every field is an atomic.
        unsafe { &*self.region.stats() }
    }

    fn counters(&self) -> &Counters {
        // SAFETY: as `stats`; every field is an atomic.
        unsafe { &*self.region.counters() }
    }

    pub(crate) fn used_bytes(&self) -> usize {
        self.counters().used_bytes.load(Ordering::Relaxed) as usize
    }

    pub(crate) fn len(&self) -> usize {
        self.counters().entries.load(Ordering::Relaxed) as usize
    }

    pub(crate) fn invalidation(&self) -> u64 {
        self.counters().invalidation.load(Ordering::Acquire)
    }

    fn advance_invalidation(&self) -> u64 {
        self.counters().invalidation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn observe_epoch(&self, epoch: u64) {
        let counter = &self.counters().invalidation;
        let mut current = counter.load(Ordering::Acquire);
        while epoch > current {
            match counter.compare_exchange_weak(current, epoch, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    // --- shard helpers ------------------------------------------------------------------------

    /// The hash a key is indexed under. The same as the local store's shard hash and bucket hash
    /// in one value, which means one hash per lookup.
    fn hash(key: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    }

    fn shard_of(&self, hash: u64) -> usize {
        (hash as usize) % self.shards
    }

    /// The full path of a cache file named by a block's payload, refusing anything that could walk
    /// out of the pool's directory.
    ///
    /// `name` is a relative `xx/yy/<name>.cache`; anything else is refused, because a worker killed
    /// while writing a block could leave arbitrary bytes there.
    fn file_path(&self, name: &[u8]) -> Option<std::path::PathBuf> {
        let root = self.root.as_deref()?;
        let text = std::str::from_utf8(name).ok()?;
        crate::disk::under_root(root, text)
    }

    /// Append one invalidation record to the pool's journal, if this is a shared disk pool.
    ///
    /// Called under no shard lock (after a sweep released every guard), so a slow filesystem append
    /// never stalls a lookup on a shard. The journal is what a restart replays to drop entries a
    /// purge, ban or clear removed while the region was alive.
    fn journal(&self, record: JournalRecord) {
        if !self.is_disk() {
            return;
        }
        let Some(root) = self.root.as_deref() else {
            return;
        };
        // The journal is appended per record as one whole line with `O_APPEND`: the deployment's
        // supervisor owns the directory lock and compacted the journal before forking, and two
        // workers appending at once cannot interleave a line.
        if crate::disk::append_journal_at(root, &record).is_err() {
            self.counters()
                .disk_write_failures
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// What one shard may hold, so the pool as a whole cannot exceed `max_bytes`. The remainder goes
    /// to the last shard so a bound is never lost to integer division.
    fn share_of(&self, index: usize) -> u64 {
        let total = self.plan.max_bytes.as_u64();
        let even = total / self.shards as u64;
        if index + 1 == self.shards {
            total - even * (self.shards - 1) as u64
        } else {
            even
        }
    }

    /// The shard's entry bucket table and its length.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn buckets(&self, shard: *mut ShardHeader) -> (*mut Bucket, u64) {
        let off = (*shard).entry_buckets_off.load(Ordering::Relaxed);
        let count = (*shard).entry_bucket_count.load(Ordering::Relaxed);
        (self.region.at(off), count)
    }

    /// The shard's entry arena.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn entry_arena(&self, shard: *mut ShardHeader) -> Arena {
        Arena {
            base: self
                .region
                .at((*shard).entry_arena_off.load(Ordering::Relaxed)),
            len: (*shard).entry_arena_len.load(Ordering::Relaxed),
        }
    }

    /// The shard's `Vary` bucket table and its length.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_buckets(&self, shard: *mut ShardHeader) -> (*mut VaryBucket, u64) {
        let off = (*shard).vary_buckets_off.load(Ordering::Relaxed);
        let count = (*shard).vary_bucket_count.load(Ordering::Relaxed);
        (self.region.at(off), count)
    }

    /// The shard's `Vary` arena.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_arena(&self, shard: *mut ShardHeader) -> Arena {
        Arena {
            base: self
                .region
                .at((*shard).vary_arena_off.load(Ordering::Relaxed)),
            len: (*shard).vary_arena_len.load(Ordering::Relaxed),
        }
    }

    // --- entry blocks -------------------------------------------------------------------------

    /// What one block holds besides its key: an inline `[header][body]` blob (memory driver) or the
    /// cache file's relative name (disk driver).
    ///
    /// The two payload kinds are one field in [`EntryMeta`] (`blob_len` is the payload's length
    /// either way), so every walk — eviction, expiry, repair, recount — reads one record and never
    /// has to decode the body to decide what to do with an entry.
    ///
    /// The fixed record, key and payload of the entry a bucket names, if the block is intact.
    ///
    /// Returns nothing rather than reading out of the mapping when any length in the record fails
    /// its bounds check — the state a worker killed while writing an entry leaves behind.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock of the shard `arena` belongs to.
    unsafe fn entry_at<'a>(
        &self,
        arena: &Arena,
        offset: u64,
    ) -> Option<(&'a EntryMeta, &'a [u8], &'a [u8])> {
        if !arena.valid(offset) {
            return None;
        }
        let size = arena.block_size(offset);
        if size < BLOCK_HEADER
            || !size.is_multiple_of(BLOCK_ALIGN)
            || offset.checked_add(size)? > arena.len
        {
            return None;
        }
        let payload = arena.raw(offset + BLOCK_HEADER);
        let meta = &*(payload as *const EntryMeta);
        if meta.key_len == 0 || meta.blob_len == 0 {
            return None;
        }
        // Offsets inside the payload: `payload` is already past the block header, so the key starts
        // at `size_of::<EntryMeta>()`, and the footer's eight bytes must still fit after the blob.
        let key_start = std::mem::size_of::<EntryMeta>();
        let key_end = key_start.checked_add(usize::try_from(meta.key_len).ok()?)?;
        let blob_end = key_end.checked_add(usize::try_from(meta.blob_len).ok()?)?;
        if (BLOCK_HEADER as usize) + blob_end + 8 > size as usize {
            return None;
        }
        let key = std::slice::from_raw_parts(payload.add(key_start), meta.key_len as usize);
        let blob = std::slice::from_raw_parts(payload.add(key_end), meta.blob_len as usize);
        Some((meta, key, blob))
    }

    /// The primary key bytes inside a variant key: everything before the `0xff` separator
    /// [`VariantKey::build`](crate::key::VariantKey::build) wrote. UTF-8 never contains `0xff`, so
    /// the first one is the separator.
    fn primary_prefix(key: &[u8]) -> &[u8] {
        match key.iter().position(|byte| *byte == 0xff) {
            Some(index) => &key[..index],
            None => key,
        }
    }

    // --- the entry bucket table ---------------------------------------------------------------

    /// Find a key's bucket: its slot index and its block offset.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn bucket_find(
        &self,
        buckets: *mut Bucket,
        count: u64,
        arena: &Arena,
        hash: u64,
        key: &[u8],
    ) -> Option<(u64, u64)> {
        let mask = count - 1;
        let mut index = hash & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let bucket = *buckets.add(index as usize);
            if bucket.offset == 0 {
                return None;
            }
            if bucket.hash == hash {
                if let Some((_, stored_key, _)) = self.entry_at(arena, bucket.offset) {
                    if stored_key == key {
                        return Some((index, bucket.offset));
                    }
                }
            }
            index = (index + 1) & mask;
        }
        None
    }

    /// Insert into the first empty slot of a bucket table, reporting whether there was one.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn bucket_insert_new(
        &self,
        buckets: *mut Bucket,
        count: u64,
        hash: u64,
        offset: u64,
    ) -> bool {
        let mask = count - 1;
        let mut index = hash & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let bucket = buckets.add(index as usize);
            if (*bucket).offset == 0 {
                *bucket = Bucket { hash, offset };
                return true;
            }
            index = (index + 1) & mask;
        }
        false
    }

    /// Empty one bucket and close the probing gap behind it by backward shift, so a lookup never
    /// meets an empty slot before the entry it is looking for.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and `index` names a live bucket.
    unsafe fn bucket_remove(&self, buckets: *mut Bucket, count: u64, index: u64) {
        let mask = count - 1;
        let mut hole = index;
        *buckets.add(hole as usize) = empty_bucket();
        let mut cursor = (hole + 1) & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let entry = *buckets.add(cursor as usize);
            if entry.offset == 0 {
                return;
            }
            let home = entry.hash & mask;
            let to_hole = hole.wrapping_sub(home) & mask;
            let to_cursor = cursor.wrapping_sub(home) & mask;
            if to_hole < to_cursor {
                *buckets.add(hole as usize) = entry;
                *buckets.add(cursor as usize) = empty_bucket();
                hole = cursor;
            }
            cursor = (cursor + 1) & mask;
        }
    }

    // --- the Vary index -----------------------------------------------------------------------

    /// Borrow the `Vary` field names stored for `primary`.
    ///
    /// The field list's bytes are copied out of the mapping under the shard lock and decoded
    /// after it is released, so the variant-key build the caller does with them does not hold
    /// the shard.
    pub(crate) fn with_vary_fields<R>(
        &self,
        primary: &crate::key::PrimaryKey,
        body: impl FnOnce(&[String]) -> R,
    ) -> Option<R> {
        let key = primary.as_bytes();
        let hash = Self::hash(key);
        let shard = self.region.shard(self.shard_of(hash));
        // SAFETY: an initialised process-shared mutex; the guard unlocks on drop; a dead owner's
        // shard is repaired below.
        let (guard, recovered) = unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) }?;
        if recovered {
            unsafe { self.repair(shard) };
        }
        let arena = unsafe { self.vary_arena(shard) };
        let (buckets, count) = unsafe { self.vary_buckets(shard) };
        // SAFETY: the shard lock is held.
        let found = unsafe { self.vary_find(buckets, count, &arena, hash, key) };
        // Copy the field list's bytes out under the lock and decode them after releasing it, so
        // the variant-key build the caller does with them does not hold the shard.
        let copied = found.and_then(|(offset, fields_len)| unsafe {
            self.vary_copy(&arena, offset, key.len(), fields_len)
        });
        drop(guard);
        let fields = copied.map(|bytes| decode_fields(&bytes));
        fields.as_deref().map(body)
    }

    /// Find the `Vary` bucket naming `primary`, comparing the stored primary bytes.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_find(
        &self,
        buckets: *mut VaryBucket,
        count: u64,
        arena: &Arena,
        hash: u64,
        primary: &[u8],
    ) -> Option<(u64, usize)> {
        let mask = count - 1;
        let mut index = hash & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let bucket = *buckets.add(index as usize);
            if bucket.offset == 0 {
                return None;
            }
            if bucket.hash == hash
                && bucket.primary_len as usize == primary.len()
                && Self::vary_block_matches(arena, bucket.offset, primary)
            {
                return Some((bucket.offset, bucket.len as usize));
            }
            index = (index + 1) & mask;
        }
        None
    }

    /// Whether the `Vary` block at `offset` starts with `primary`.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_block_matches(arena: &Arena, offset: u64, primary: &[u8]) -> bool {
        if !arena.valid(offset) || !arena.block_intact(offset) {
            return false;
        }
        let size = arena.block_size(offset);
        if size < BLOCK_HEADER + primary.len() as u64 {
            return false;
        }
        let bytes = std::slice::from_raw_parts(arena.raw(offset + BLOCK_HEADER), primary.len());
        bytes == primary
    }

    /// Copy one `Vary` block's field-list bytes out of the mapping, to be decoded after the lock
    /// is released.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and `offset` names a block in `arena`.
    unsafe fn vary_copy(
        &self,
        arena: &Arena,
        offset: u64,
        primary_len: usize,
        fields_len: usize,
    ) -> Option<Vec<u8>> {
        if !arena.valid(offset) || !arena.block_intact(offset) {
            return None;
        }
        let start = BLOCK_HEADER as usize + primary_len;
        let end = start.checked_add(fields_len)?;
        if end as u64 + 8 > arena.block_size(offset) {
            return None;
        }
        let bytes = std::slice::from_raw_parts(arena.raw(offset).add(start), fields_len);
        Some(bytes.to_vec())
    }

    /// Record removals and one addition in the `Vary` index.
    ///
    /// Mirrors the local store's `adjust_vary`: decrements happen before the addition so replacing
    /// a URL's last entry with a fresh one cannot momentarily drop the record, and a record whose
    /// count reaches zero is pruned so the index can hold no more records than live entries.
    pub(crate) fn adjust_vary(
        &self,
        removed: &[Vec<u8>],
        added: Option<(&crate::key::PrimaryKey, Vec<String>)>,
    ) {
        if removed.is_empty() && added.is_none() {
            return;
        }
        for primary in removed {
            let hash = Self::hash(primary);
            let shard = self.region.shard(self.shard_of(hash));
            // SAFETY: process-shared mutex; a dead owner's shard is repaired first.
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                continue;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            unsafe { self.vary_decrement(shard, hash, primary) };
            drop(guard);
        }
        if let Some((primary, fields)) = added {
            let key = primary.as_bytes();
            let hash = Self::hash(key);
            let shard = self.region.shard(self.shard_of(hash));
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                return;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            unsafe { self.vary_increment(shard, hash, key, &fields) };
            drop(guard);
        }
    }

    /// Decrement the `Vary` record for `primary`, pruning it at zero.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_decrement(&self, shard: *mut ShardHeader, hash: u64, primary: &[u8]) {
        let (buckets, count) = self.vary_buckets(shard);
        let arena = self.vary_arena(shard);
        let mask = count - 1;
        let mut index = hash & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let bucket = buckets.add(index as usize);
            let entry = *bucket;
            if entry.offset == 0 {
                return;
            }
            if entry.hash == hash
                && entry.primary_len as usize == primary.len()
                && Self::vary_block_matches(&arena, entry.offset, primary)
            {
                if entry.entries > 1 {
                    (*bucket).entries = entry.entries - 1;
                    return;
                }
                *bucket = empty_vary_bucket();
                self.vary_shift(buckets, count, index);
                arena.free(entry.offset, &(*shard).vary_free_head);
                (*shard).vary_entries.fetch_sub(1, Ordering::Relaxed);
                return;
            }
            index = (index + 1) & mask;
        }
    }

    /// Close the probing gap behind a removed `Vary` bucket.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and `hole` is now empty.
    unsafe fn vary_shift(&self, buckets: *mut VaryBucket, count: u64, hole: u64) {
        let mask = count - 1;
        let mut hole = hole;
        let mut cursor = (hole + 1) & mask;
        let mut probes = 0;
        while probes < count {
            probes += 1;
            let entry = *buckets.add(cursor as usize);
            if entry.offset == 0 {
                return;
            }
            let home = entry.hash & mask;
            let to_hole = hole.wrapping_sub(home) & mask;
            let to_cursor = cursor.wrapping_sub(home) & mask;
            if to_hole < to_cursor {
                *buckets.add(hole as usize) = entry;
                *buckets.add(cursor as usize) = empty_vary_bucket();
                hole = cursor;
            }
            cursor = (cursor + 1) & mask;
        }
    }

    /// Record one entry stored under `(primary, fields)`.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn vary_increment(
        &self,
        shard: *mut ShardHeader,
        hash: u64,
        primary: &[u8],
        fields: &[String],
    ) {
        let (buckets, count) = self.vary_buckets(shard);
        let arena = self.vary_arena(shard);
        let encoded = encode_fields(fields);
        let mask = count - 1;
        let mut index = hash & mask;
        let mut probes = 0;
        let mut empty = None;
        while probes < count {
            probes += 1;
            let bucket = buckets.add(index as usize);
            let entry = *bucket;
            if entry.offset == 0 {
                empty = Some(index);
                break;
            }
            if entry.hash == hash
                && entry.primary_len as usize == primary.len()
                && Self::vary_block_matches(&arena, entry.offset, primary)
            {
                // Existing record: rewrite the field list in place when it is the same length, else
                // allocate a new block and free the old one.
                let start = BLOCK_HEADER as usize + primary.len();
                if entry.len as usize == encoded.len()
                    && start + encoded.len() + 8 <= arena.block_size(entry.offset) as usize
                {
                    std::ptr::copy_nonoverlapping(
                        encoded.as_ptr(),
                        arena.raw(entry.offset).add(start),
                        encoded.len(),
                    );
                    (*bucket).entries = entry.entries.saturating_add(1);
                    return;
                }
                let size = primary.len() + encoded.len();
                match arena.alloc(&(*shard).vary_bump, &(*shard).vary_free_head, size as u64) {
                    Some(offset) => {
                        self.write_vary_block(&arena, offset, primary, &encoded);
                        (*bucket).offset = offset;
                        (*bucket).len = encoded.len() as u32;
                        (*bucket).entries = entry.entries.saturating_add(1);
                        arena.free(entry.offset, &(*shard).vary_free_head);
                    }
                    None => {
                        // No room for the new list: keep the old one and its count. A lookup under
                        // the old list misses, which is a revalidation, never a wrong answer.
                        (*bucket).entries = entry.entries.saturating_add(1);
                    }
                }
                return;
            }
            index = (index + 1) & mask;
        }
        let Some(index) = empty else {
            return;
        };
        let size = primary.len() + encoded.len();
        let Some(offset) = arena.alloc(&(*shard).vary_bump, &(*shard).vary_free_head, size as u64)
        else {
            return;
        };
        self.write_vary_block(&arena, offset, primary, &encoded);
        *buckets.add(index as usize) = VaryBucket {
            hash,
            offset,
            len: encoded.len() as u32,
            primary_len: primary.len() as u32,
            entries: 1,
            _pad: 0,
        };
        (*shard).vary_entries.fetch_add(1, Ordering::Relaxed);
    }

    /// Write one `Vary` block's payload.
    ///
    /// # Safety
    ///
    /// `offset` is a block allocated in `arena` with room for `primary.len() + fields.len()` bytes.
    unsafe fn write_vary_block(&self, arena: &Arena, offset: u64, primary: &[u8], fields: &[u8]) {
        let payload = arena.raw(offset + BLOCK_HEADER);
        std::ptr::copy_nonoverlapping(primary.as_ptr(), payload, primary.len());
        std::ptr::copy_nonoverlapping(fields.as_ptr(), payload.add(primary.len()), fields.len());
    }

    // --- repair after a dead lock owner -------------------------------------------------------

    /// Repair a shard whose lock was recovered from a dead owner.
    ///
    /// The bucket table is rebuilt from the blocks that are still intact (a duplicate key keeps the
    /// first), the arena's free list is rebuilt from the block chain with every unreferenced block
    /// handed back, and the shard's byte and entry totals are recomputed from the survivors. A
    /// worker killed mid-insert therefore loses at most the entry it was writing.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and the shard's contents may be inconsistent.
    unsafe fn repair(&self, shard: *mut ShardHeader) {
        self.repair_entry(shard);
        self.repair_vary(shard);
    }

    /// # Safety
    ///
    /// As [`SharedStore::repair`].
    unsafe fn repair_entry(&self, shard: *mut ShardHeader) {
        let arena = self.entry_arena(shard);
        let (buckets, count) = self.buckets(shard);
        let mut survivors: Vec<(u64, u64)> = Vec::new();
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for slot in 0..count as usize {
            let bucket = *buckets.add(slot);
            if bucket.offset == 0 {
                continue;
            }
            if let Some((meta, _, _)) = self.entry_at(&arena, bucket.offset) {
                if meta.hash == bucket.hash && meta.accounted > 0 && seen.insert(bucket.offset) {
                    survivors.push((bucket.hash, bucket.offset));
                }
            }
        }
        // Clear every slot, not just up to the first empty one: a crash can have left a gap in a
        // probe chain, and a rebuild that stopped at the gap would drop entries behind it.
        for slot in 0..count as usize {
            *buckets.add(slot) = empty_bucket();
        }
        for (hash, offset) in survivors {
            let _ = self.bucket_insert_new(buckets, count, hash, offset);
        }
        let allocated = arena.rebuild(&(*shard).entry_bump, &(*shard).entry_free_head);
        let live: std::collections::HashSet<u64> = (0..count as usize)
            .map(|slot| (*buckets.add(slot)).offset)
            .filter(|offset| *offset != 0)
            .collect();
        let mut bytes = 0u64;
        let mut entries = 0u64;
        for offset in allocated {
            if live.contains(&offset) {
                if let Some((meta, _, _)) = self.entry_at(&arena, offset) {
                    bytes = bytes.saturating_add(meta.accounted);
                    entries += 1;
                }
            } else {
                arena.free(offset, &(*shard).entry_free_head);
            }
        }
        let old_bytes = (*shard).bytes.swap(bytes, Ordering::Relaxed);
        let old_entries = (*shard).entries.swap(entries, Ordering::Relaxed);
        // Keep the region's totals in step with the shard's, since the repair may have dropped a
        // half-written entry the totals were already charged for.
        let counters = self.counters();
        if old_bytes >= bytes {
            counters
                .used_bytes
                .fetch_sub(old_bytes - bytes, Ordering::Relaxed);
        } else {
            counters
                .used_bytes
                .fetch_add(bytes - old_bytes, Ordering::Relaxed);
        }
        if old_entries >= entries {
            counters
                .entries
                .fetch_sub(old_entries - entries, Ordering::Relaxed);
        } else {
            counters
                .entries
                .fetch_add(entries - old_entries, Ordering::Relaxed);
        }
    }

    /// # Safety
    ///
    /// As [`SharedStore::repair`].
    unsafe fn repair_vary(&self, shard: *mut ShardHeader) {
        let arena = self.vary_arena(shard);
        let (buckets, count) = self.vary_buckets(shard);
        let mut survivors: Vec<VaryBucket> = Vec::new();
        for slot in 0..count as usize {
            let bucket = *buckets.add(slot);
            if bucket.offset == 0 {
                continue;
            }
            if arena.valid(bucket.offset)
                && arena.block_intact(bucket.offset)
                && bucket.primary_len as u64 + BLOCK_HEADER + 8 <= arena.block_size(bucket.offset)
            {
                survivors.push(bucket);
            }
        }
        for slot in 0..count as usize {
            *buckets.add(slot) = empty_vary_bucket();
        }
        let mask = count - 1;
        let mut kept = 0u64;
        for bucket in survivors {
            let mut index = bucket.hash & mask;
            let mut probes = 0;
            while probes < count {
                probes += 1;
                let slot = buckets.add(index as usize);
                if (*slot).offset == 0 {
                    *slot = bucket;
                    kept += 1;
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        let allocated = arena.rebuild(&(*shard).vary_bump, &(*shard).vary_free_head);
        let live: std::collections::HashSet<u64> = (0..count as usize)
            .map(|slot| (*buckets.add(slot)).offset)
            .filter(|offset| *offset != 0)
            .collect();
        for offset in allocated {
            if !live.contains(&offset) {
                arena.free(offset, &(*shard).vary_free_head);
            }
        }
        (*shard).vary_entries.store(kept, Ordering::Relaxed);
    }

    // --- purge records ------------------------------------------------------------------------

    /// Write one purge record under the purge lock, never lowering an epoch for one selector.
    fn record_purge(&self, selector: &crate::key::UrlSelector, epoch: u64, forget_after: i128) {
        let mut encoded = [0u8; SELECTOR_MAX];
        let Some(len) = encode_selector(selector, &mut encoded) else {
            // A selector too long to record. The sweep below still removes what it names and the
            // counter still advances; only the per-URL tombstone is missing.
            return;
        };
        let ptr = self.region.purge_lock();
        // SAFETY: an initialised process-shared mutex; the guard unlocks on drop.
        let Some((_guard, _recovered)) = (unsafe { lock_mutex(ptr) }) else {
            return;
        };
        let (slots, count) = self.region.purge_slots();
        let mut free_slot: Option<usize> = None;
        let mut replace: Option<(usize, u64)> = None;
        for slot in 0..count as usize {
            // SAFETY: the purge lock is held and the table is plain data inside the mapping.
            unsafe {
                let record = slots.add(slot);
                if (*record).present == 0 {
                    if free_slot.is_none() {
                        free_slot = Some(slot);
                    }
                    continue;
                }
                let existing = decode_selector(std::slice::from_raw_parts(
                    (*record).bytes.as_ptr(),
                    (*record).len as usize,
                ));
                let Some(existing) = existing else {
                    if free_slot.is_none() {
                        free_slot = Some(slot);
                    }
                    continue;
                };
                if existing == *selector {
                    if epoch > (*record).epoch {
                        std::ptr::copy_nonoverlapping(
                            encoded.as_ptr(),
                            (*record).bytes.as_mut_ptr(),
                            len,
                        );
                        (*record).len = len as u32;
                        (*record).epoch = epoch;
                        (*record).forget_after = to_stored(forget_after);
                    }
                    return;
                }
                if replace.is_none_or(|(_, oldest)| (*record).epoch < oldest) {
                    replace = Some((slot, (*record).epoch));
                }
            }
        }
        let Some(slot) = free_slot.or_else(|| replace.map(|(slot, _)| slot)) else {
            return;
        };
        // SAFETY: `slot` is inside the purge table and the purge lock is held.
        unsafe {
            let record = slots.add(slot);
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), (*record).bytes.as_mut_ptr(), len);
            (*record).len = len as u32;
            (*record).epoch = epoch;
            (*record).forget_after = to_stored(forget_after);
            (*record).present = 1;
        }
        self.counters().purged_len.fetch_add(1, Ordering::Relaxed);
    }

    /// The newest epoch of a purge record naming `url` exactly, or a prefix ban covering it.
    ///
    /// The two forms the local store keeps apart (`purged_since` and `purged_under`) are one scan
    /// here because a shared record set is small and every record is decoded once.
    pub(crate) fn purge_epoch_for(
        &self,
        url: &UrlParts,
        now_mono: i128,
        prefix: bool,
    ) -> Option<u64> {
        if self.counters().purged_len.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let (slots, count) = self.region.purge_slots();
        let mut best: Option<u64> = None;
        for slot in 0..count as usize {
            // SAFETY: `present` is read first and the record is plain data; a torn `forget_after`
            // read can only make the record count or not count, never be dereferenced.
            unsafe {
                let record = slots.add(slot);
                if (*record).present == 0 || (*record).forget_after as i128 <= now_mono {
                    continue;
                }
                let Some(selector) = decode_selector(std::slice::from_raw_parts(
                    (*record).bytes.as_ptr(),
                    ((*record).len as usize).min(SELECTOR_MAX),
                )) else {
                    continue;
                };
                let matched = if prefix {
                    url.matches(&selector) || prefix_matches(&selector, url)
                } else {
                    url.matches(&selector)
                };
                if matched {
                    let epoch = (*record).epoch;
                    best = Some(best.map_or(epoch, |current| current.max(epoch)));
                }
            }
        }
        best
    }

    /// What [`Store::purged_since`] asks: the newest epoch of a record naming `url` exactly.
    ///
    /// `now_mono` is the caller's `now` on the monotonic scale ([`monotonic_at`]).
    pub(crate) fn purged_since_for(&self, url: &UrlParts, now_mono: i128) -> Option<u64> {
        self.purge_epoch_for(url, now_mono, false)
    }

    fn tracked_purges(&self) -> usize {
        let (slots, count) = self.region.purge_slots();
        let mut live = 0usize;
        for slot in 0..count as usize {
            // SAFETY: `present` is plain data; a race can only make this diagnostic off by one.
            if unsafe { (*slots.add(slot)).present } != 0 {
                live += 1;
            }
        }
        live
    }

    fn forget_after(clock: &Clock) -> i128 {
        clock.mono + crate::store::PURGE_RECORD_RETENTION.as_nanos() as i128
    }

    // --- lookups ------------------------------------------------------------------------------

    pub(crate) fn lookup_key(&self, key: &[u8], url: &UrlParts, now: Instant) -> crate::Lookup {
        let now_mono = Clock::now().at(now);
        let hash = Self::hash(key);
        let index = self.shard_of(hash);
        let shard = self.region.shard(index);
        // SAFETY: process-shared mutex; guard unlocks on drop; a dead owner's shard is repaired.
        let Some((guard, recovered)) =
            (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
        else {
            self.stats().misses.fetch_add(1, Ordering::Relaxed);
            return crate::Lookup::Miss;
        };
        if recovered {
            unsafe { self.repair(shard) };
        }
        let arena = unsafe { self.entry_arena(shard) };
        let (buckets, count) = unsafe { self.buckets(shard) };
        let found = unsafe { self.bucket_find(buckets, count, &arena, hash, key) };
        let Some((bucket_index, offset)) = found else {
            drop(guard);
            self.stats().misses.fetch_add(1, Ordering::Relaxed);
            return crate::Lookup::Miss;
        };
        // SAFETY: the shard lock is held and `offset` came from the index.
        let facts = unsafe {
            self.entry_at(&arena, offset)
                .map(|(meta, _, payload)| (*meta, payload.as_ptr(), payload.len()))
        };
        let Some((meta, payload_ptr, payload_len)) = facts else {
            // A bucket naming an unreadable block: drop it and report a miss.
            unsafe {
                self.bucket_remove(buckets, count, bucket_index);
                arena.free(offset, &(*shard).entry_free_head);
            }
            drop(guard);
            self.stats().misses.fetch_add(1, Ordering::Relaxed);
            return crate::Lookup::Miss;
        };
        if meta.dead_at as i128 <= now_mono {
            let accounted = meta.accounted;
            // SAFETY: the block is intact and `payload` names the file (disk) or the blob (memory).
            let doomed =
                unsafe { self.doomed_name(std::slice::from_raw_parts(payload_ptr, payload_len)) };
            unsafe {
                // SAFETY: the block is intact; free it and close the bucket.
                self.bucket_remove(buckets, count, bucket_index);
                arena.free(offset, &(*shard).entry_free_head);
                (*shard).bytes.fetch_sub(accounted, Ordering::Relaxed);
                (*shard).entries.fetch_sub(1, Ordering::Relaxed);
                drop(guard);
                self.counters()
                    .used_bytes
                    .fetch_sub(accounted, Ordering::Relaxed);
                self.counters().entries.fetch_sub(1, Ordering::Relaxed);
            }
            if let Some(path) = doomed {
                let _ = std::fs::remove_file(path);
            }
            self.stats().evicted_expired.fetch_add(1, Ordering::Relaxed);
            let removed_primary = vec![Self::primary_prefix(key).to_vec()];
            self.adjust_vary(&removed_primary, None);
            return crate::Lookup::Miss;
        }
        // A decoded entry this worker already holds needs neither the copy out of the mapping nor
        // the decode: the memo is keyed by the block's region-wide sequence, so it names this block
        // and not an older one that stood at the same offset. The stale flag is part of the key
        // because a soft purge sets it in place.
        let memoized = self.memo_get(meta.sequence, meta.stale != 0);
        // For the memory driver the hit copies the blob out while the lock is held — one memcpy,
        // and the only work the critical section does on a hit besides the recency stamp. For the
        // disk driver only the small meta and the file name are copied under the lock; the file is
        // mapped outside it, so the critical section is constant-size however large the body is.
        let payload = memoized.is_none().then(|| {
            // SAFETY: the shard lock is held and the block was intact a moment ago.
            bytes::Bytes::copy_from_slice(unsafe {
                std::slice::from_raw_parts(payload_ptr, payload_len)
            })
        });
        // Stamp recency: the write is one store under the lock already held, and the shard's tick
        // moves only on a write, so a burst of hits on an already-stamped entry changes nothing.
        // SAFETY: the shard lock is held and the block is intact.
        unsafe {
            let tick = (*shard).tick.load(Ordering::Relaxed);
            if meta.last_used < tick {
                let meta_ptr = arena.raw(offset + BLOCK_HEADER) as *mut EntryMeta;
                (*meta_ptr).last_used = tick;
            }
        }
        drop(guard);
        let entry = match memoized {
            Some(entry) => entry,
            None => {
                let built = payload
                    .as_ref()
                    .and_then(|payload| self.build_payload_entry(&meta, payload, now));
                let Some(entry) = built else {
                    // An undecodable blob or an unreadable file: drop the entry and report a miss.
                    //
                    // The decode/map happened outside the lock, so the entry may have been removed
                    // or replaced by another worker in between. Re-find it under the lock and only
                    // take the accounting out when *this* worker removed it, so the totals are not
                    // decremented twice.
                    let accounted = meta.accounted;
                    let sequence = meta.sequence;
                    let mut removed = false;
                    let mut doomed: Option<std::path::PathBuf> = None;
                    // SAFETY: process-shared mutex; guard unlocks on drop.
                    if let Some((guard, recovered)) =
                        unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) }
                    {
                        if recovered {
                            unsafe { self.repair(shard) };
                        }
                        // SAFETY: the shard lock is held; re-find the bucket.
                        unsafe {
                            if let Some((bucket_index, offset)) =
                                self.bucket_find(buckets, count, &arena, hash, key)
                            {
                                if let Some((m, _, payload)) = self.entry_at(&arena, offset) {
                                    if m.accounted == accounted
                                        && m.hash == hash
                                        && m.sequence == sequence
                                    {
                                        doomed = self.doomed_name(payload);
                                        self.bucket_remove(buckets, count, bucket_index);
                                        arena.free(offset, &(*shard).entry_free_head);
                                        (*shard).bytes.fetch_sub(accounted, Ordering::Relaxed);
                                        (*shard).entries.fetch_sub(1, Ordering::Relaxed);
                                        removed = true;
                                    }
                                }
                            }
                        }
                        drop(guard);
                    }
                    if let Some(path) = doomed {
                        let _ = std::fs::remove_file(path);
                    }
                    if removed {
                        self.counters()
                            .used_bytes
                            .fetch_sub(accounted, Ordering::Relaxed);
                        self.counters().entries.fetch_sub(1, Ordering::Relaxed);
                        let removed_primary = vec![Self::primary_prefix(key).to_vec()];
                        self.adjust_vary(&removed_primary, None);
                    }
                    self.stats().misses.fetch_add(1, Ordering::Relaxed);
                    return crate::Lookup::Miss;
                };
                let entry = Arc::new(entry);
                self.memo_insert(meta.sequence, meta.stale != 0, Arc::clone(&entry));
                entry
            }
        };
        // The purge check: a record naming this URL (from a purge or ban any worker ran), and — for
        // a fleet-wide epoch — the global counter, the coarse catch for a fill that raced a purge.
        // Read outside the shard lock: the purge table is plain data whose records are written
        // whole and never freed, so a torn read can only make a record count or not count.
        let purged = self.purge_epoch_for(url, now_mono, true).max(
            self.plan
                .shared_epoch
                .then(|| self.invalidation())
                .filter(|epoch| *epoch > 0),
        );
        if let Some(epoch) = purged {
            if entry.epoch < epoch {
                // **Served as stale, not refused**, and a clone rather than a mutation: the memo
                // holds the entry other hits read, so a purge must not zero its lifetime in place.
                let mut stale = (*entry).clone();
                stale.lifetime = Duration::ZERO;
                stale.timing.purged_at = Some(now);
                self.stats().revalidations.fetch_add(1, Ordering::Relaxed);
                return crate::Lookup::Hit(Arc::new(stale));
            }
        }
        self.stats().hits.fetch_add(1, Ordering::Relaxed);
        crate::Lookup::Hit(entry)
    }

    /// The path a removal must unlink for this block's payload, or `None` for a memory pool.
    ///
    /// # Safety
    ///
    /// `payload` must be a slice of the block currently named by a bucket; the returned path is
    /// resolved immediately into a `PathBuf`, so the caller may unlink it after the shard lock is
    /// released.
    unsafe fn doomed_name(&self, payload: &[u8]) -> Option<std::path::PathBuf> {
        self.is_disk().then(|| self.file_path(payload)).flatten()
    }

    /// Build an [`Entry`] from a block's payload: decode the inline blob for a memory pool, or map
    /// the cache file for a disk pool.
    ///
    /// `payload` is the `Bytes` copied out under the shard lock, so the decode or map happens after
    /// the lock is released.
    fn build_payload_entry(
        &self,
        meta: &EntryMeta,
        payload: &bytes::Bytes,
        now: Instant,
    ) -> Option<Entry> {
        if self.is_disk() {
            self.build_disk_entry(meta, payload, now)
        } else {
            self.build_entry(meta, payload, now)
        }
    }

    /// Map the cache file a disk block names and build its [`Entry`], or `None` when the file is
    /// missing, corrupt, from another policy, or past its last servable instant.
    ///
    /// The body is a zero-copy slice of the file's mapping: the page cache serves every worker that
    /// maps the same inode, which is what makes the shared-index layout as fast on a hit as a
    /// per-worker disk store.
    fn build_disk_entry(
        &self,
        meta: &EntryMeta,
        name: &bytes::Bytes,
        now: Instant,
    ) -> Option<Entry> {
        let path = self.file_path(name)?;
        let (header, body, _mapping) =
            match crate::disk::map_hit(&path, self.plan.fingerprint, SystemTime::now()) {
                Ok(mapped) => mapped,
                Err(crate::disk::ReadMiss::Invalid) => {
                    self.counters().disk_corrupt.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                Err(crate::disk::ReadMiss::Missing) => return None,
                Err(crate::disk::ReadMiss::Expired) => {
                    // The file is past every window, so the index entry is dropped by the caller and
                    // nothing else will name the file; remove it now.
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
            };
        let stored_wall = header.stored_wall;
        let age_offset = SystemTime::now()
            .duration_since(stored_wall)
            .unwrap_or(Duration::ZERO);
        let lifetime = if meta.stale != 0 {
            Duration::ZERO
        } else {
            header.lifetime
        };
        let purged_at = (meta.stale != 0).then(|| purge_instant(now, meta.expires_at));
        Some(Entry {
            response: crate::value::StoredResponse {
                status: header.status,
                headers: header.headers,
                body,
            },
            timing: crate::freshness::EntryTiming {
                stored_at: now,
                stored_wall,
                date: header.date,
                age_offset,
                purged_at,
            },
            metadata: header.metadata,
            lifetime,
            tags: header.tags,
            epoch: header.epoch,
        })
    }

    /// Decode one stored blob into an [`Entry`], or `None` when it is unreadable.
    ///
    /// The clock fields are reconstructed the way a disk hit does: `stored_at` is this process's
    /// `now`, and `age_offset` carries whatever wall-clock time the entry had already spent in the
    /// cache, so `Age` and freshness survive crossing a process boundary without an `Instant` that
    /// cannot be written into shared memory.
    fn build_entry(&self, meta: &EntryMeta, blob: &bytes::Bytes, now: Instant) -> Option<Entry> {
        let decoded = crate::disk::decode_blob(blob, self.plan.fingerprint)?;
        // The body is a slice of the bytes copied out of the mapping: one copy in total per hit,
        // made under the shard lock rather than two (one under it, one after).
        let body = blob.slice(decoded.body_offset..decoded.body_offset + decoded.body_len);
        let stored_wall = decoded.stored_wall;
        let age_offset = SystemTime::now()
            .duration_since(stored_wall)
            .unwrap_or(Duration::ZERO);
        // A soft purge zeroes the lifetime, which the request path already treats as "stale, serve
        // while one refreshes"; the stale window is kept, exactly as `Store::mark_stale` keeps it.
        let lifetime = if meta.stale != 0 {
            Duration::ZERO
        } else {
            decoded.lifetime
        };
        let purged_at = (meta.stale != 0).then(|| purge_instant(now, meta.expires_at));
        Some(Entry {
            response: crate::value::StoredResponse {
                status: decoded.status,
                headers: decoded.headers,
                body,
            },
            timing: crate::freshness::EntryTiming {
                stored_at: now,
                stored_wall,
                date: decoded.date,
                age_offset,
                purged_at,
            },
            metadata: decoded.metadata,
            lifetime,
            tags: decoded.tags,
            epoch: decoded.epoch,
        })
    }

    pub(crate) fn peek(&self, key: &[u8], now: Instant) -> Option<Arc<Entry>> {
        let now_mono = Clock::now().at(now);
        let hash = Self::hash(key);
        let shard = self.region.shard(self.shard_of(hash));
        // SAFETY: process-shared mutex.
        let (guard, recovered) = unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) }?;
        if recovered {
            unsafe { self.repair(shard) };
        }
        let arena = unsafe { self.entry_arena(shard) };
        let (buckets, count) = unsafe { self.buckets(shard) };
        let found = unsafe { self.bucket_find(buckets, count, &arena, hash, key) };
        // Copy out under the lock as a hit does, and decode (or map, for a disk pool) after
        // releasing it.
        let copied = found.and_then(|(_, offset)| unsafe {
            let (meta, _, payload) = self.entry_at(&arena, offset)?;
            if meta.dead_at as i128 <= now_mono {
                return None;
            }
            Some((*meta, bytes::Bytes::copy_from_slice(payload)))
        });
        drop(guard);
        let (meta, payload) = copied?;
        if let Some(entry) = self.memo_get(meta.sequence, meta.stale != 0) {
            return Some(entry);
        }
        self.build_payload_entry(&meta, &payload, now).map(|entry| {
            let entry = Arc::new(entry);
            self.memo_insert(meta.sequence, meta.stale != 0, Arc::clone(&entry));
            entry
        })
    }

    // --- insert -------------------------------------------------------------------------------

    pub(crate) fn insert_at_generation(
        &self,
        key: &crate::key::VariantKey,
        mut entry: Entry,
        now: Instant,
        seen: u64,
    ) -> Result<Option<crate::Eviction>, crate::Refusal> {
        if self.invalidation() != seen {
            self.stats()
                .refused_invalidated
                .fetch_add(1, Ordering::Relaxed);
            return Err(crate::Refusal::Invalidated);
        }
        if entry.epoch == UNSTAMPED {
            entry.epoch = seen;
        }
        let estimated = entry.counted_bytes();
        if estimated > self.plan.max_object_bytes.as_usize() {
            self.stats()
                .refused_too_large
                .fetch_add(1, Ordering::Relaxed);
            return Err(crate::Refusal::TooLarge);
        }
        let clock = Clock::now();
        let now_mono = clock.at(now);
        let stale_window = entry
            .metadata
            .stale_while_revalidate
            .unwrap_or_default()
            .max(entry.metadata.stale_if_error.unwrap_or_default());
        let expires_at = to_stored(clock.at(now + entry.lifetime));
        // The last servable instant is the lifetime plus the longest stale window, exactly as the
        // local store's `dead_at` is.
        let dead_at = to_stored(
            now_mono + entry.lifetime.as_nanos() as i128 + stale_window.as_nanos() as i128,
        );
        let key_bytes = key.as_bytes();
        let hash = Self::hash(key_bytes);
        let index = self.shard_of(hash);
        let share = self.share_of(index);
        let shard = self.region.shard(index);

        // **For a disk pool the file is written before any shard lock is taken.** A disk write can
        // block; holding a shard lock through it would stall every lookup on that shard for the
        // duration of a filesystem call. The generation is checked again under the lock, and a
        // superseded write is simply removed.
        let mut written_file: Option<std::path::PathBuf> = None;
        let counted;
        let payload_len;
        let payload_source: Vec<u8>;
        if self.is_disk() {
            let Some(root) = self.root.as_deref() else {
                self.stats()
                    .refused_eviction_budget
                    .fetch_add(1, Ordering::Relaxed);
                return Err(crate::Refusal::EvictionBudget);
            };
            let plan = match crate::disk::plan_write(root, key_bytes) {
                Ok(plan) => plan,
                Err(err) => {
                    self.counters()
                        .disk_write_failures
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(pool = %self.plan.name, %err, "could not prepare a cache file");
                    self.stats()
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(crate::Refusal::EvictionBudget);
                }
            };
            let header = encode_header(&entry, key, self.plan.fingerprint);
            let written = match crate::disk::write_entry(&plan, &header, &entry.response.body) {
                Ok(len) => len,
                Err(err) => {
                    self.counters()
                        .disk_write_failures
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(pool = %self.plan.name, path = %plan.final_path.display(), %err, "could not write a cache file");
                    self.stats()
                        .refused_eviction_budget
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(crate::Refusal::EvictionBudget);
                }
            };
            if written as usize > self.plan.max_object_bytes.as_usize() {
                let _ = std::fs::remove_file(&plan.final_path);
                self.stats()
                    .refused_too_large
                    .fetch_add(1, Ordering::Relaxed);
                return Err(crate::Refusal::TooLarge);
            }
            let Some(relative) = crate::disk::relative_path(&plan, root) else {
                let _ = std::fs::remove_file(&plan.final_path);
                self.counters()
                    .disk_write_failures
                    .fetch_add(1, Ordering::Relaxed);
                self.stats()
                    .refused_eviction_budget
                    .fetch_add(1, Ordering::Relaxed);
                return Err(crate::Refusal::EvictionBudget);
            };
            let Some(name) = relative.to_str().map(str::as_bytes).map(<[u8]>::to_vec) else {
                let _ = std::fs::remove_file(&plan.final_path);
                self.counters()
                    .disk_write_failures
                    .fetch_add(1, Ordering::Relaxed);
                self.stats()
                    .refused_eviction_budget
                    .fetch_add(1, Ordering::Relaxed);
                return Err(crate::Refusal::EvictionBudget);
            };
            counted = written;
            payload_len = name.len();
            payload_source = name;
            written_file = Some(plan.final_path);
        } else {
            let header = encode_header(&entry, key, self.plan.fingerprint);
            let mut blob = Vec::with_capacity(header.len() + entry.response.body.len());
            blob.extend_from_slice(&header);
            blob.extend_from_slice(&entry.response.body);
            counted = estimated as u64;
            payload_len = blob.len();
            payload_source = blob;
        }

        // SAFETY: process-shared mutex; guard unlocks on drop; a dead owner's shard is repaired.
        let Some((guard, recovered)) =
            (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
        else {
            if let Some(path) = written_file {
                let _ = std::fs::remove_file(path);
            }
            self.stats()
                .refused_eviction_budget
                .fetch_add(1, Ordering::Relaxed);
            return Err(crate::Refusal::EvictionBudget);
        };
        if recovered {
            unsafe { self.repair(shard) };
        }
        if self.invalidation() != seen {
            drop(guard);
            if let Some(path) = written_file {
                let _ = std::fs::remove_file(path);
            }
            self.stats()
                .refused_invalidated
                .fetch_add(1, Ordering::Relaxed);
            return Err(crate::Refusal::Invalidated);
        }
        let arena = unsafe { self.entry_arena(shard) };
        let (buckets, count) = unsafe { self.buckets(shard) };
        let mut removed_primaries: Vec<Vec<u8>> = Vec::new();
        let mut doomed: DoomedFiles = Vec::new();

        // Replacing: the entry already stored under this key goes first.
        if let Some((bucket_index, old_offset)) =
            unsafe { self.bucket_find(buckets, count, &arena, hash, key_bytes) }
        {
            // SAFETY: the shard lock is held and the bucket names a live block.
            unsafe {
                self.remove_entry(
                    shard,
                    &arena,
                    (buckets, count),
                    bucket_index,
                    old_offset,
                    &mut removed_primaries,
                    &mut doomed,
                );
            }
            self.stats().replaced.fetch_add(1, Ordering::Relaxed);
        }

        let payload =
            std::mem::size_of::<EntryMeta>() as u64 + key_bytes.len() as u64 + payload_len as u64;
        let mut last_eviction: Option<crate::Eviction> = None;
        let mut evicted = 0usize;

        // The order is the local store's: refuse a too-large object (done above), sweep expired
        // entries, then evict by the pool's policy within the budget. The loop runs until the
        // accounted bound has room *and* the allocator can place the block.
        let offset = loop {
            // SAFETY: the shard lock is held and `shard` points inside the live mapping.
            let bytes = unsafe { (*shard).bytes.load(Ordering::Relaxed) };
            let fits_bound = bytes + counted <= share;
            if fits_bound {
                if let Some(offset) =
                    unsafe { arena.alloc(&(*shard).entry_bump, &(*shard).entry_free_head, payload) }
                {
                    break Some(offset);
                }
            }
            if evicted >= crate::store::EVICTION_BUDGET {
                break None;
            }
            // Sweep every entry past its last servable instant before evicting a live one.
            let expired = unsafe { self.find_expired(buckets, count, &arena, now_mono) };
            if let Some((bucket_index, victim)) = expired {
                // SAFETY: the shard lock is held; the block named has expired.
                unsafe {
                    self.remove_entry(
                        shard,
                        &arena,
                        (buckets, count),
                        bucket_index,
                        victim,
                        &mut removed_primaries,
                        &mut doomed,
                    );
                }
                self.stats().evicted_expired.fetch_add(1, Ordering::Relaxed);
                last_eviction = Some(crate::Eviction::Expired);
                evicted += 1;
                continue;
            }
            let victim = unsafe { self.victim(buckets, count, &arena) };
            let Some((bucket_index, victim)) = victim else {
                break None;
            };
            // SAFETY: the shard lock is held; the bucket names a live block.
            unsafe {
                self.remove_entry(
                    shard,
                    &arena,
                    (buckets, count),
                    bucket_index,
                    victim,
                    &mut removed_primaries,
                    &mut doomed,
                );
            }
            let reason = match self.plan.eviction {
                volucer_core::config::CacheEviction::Lru => {
                    self.stats().evicted_lru.fetch_add(1, Ordering::Relaxed);
                    crate::Eviction::LeastRecentlyUsed
                }
                volucer_core::config::CacheEviction::TtlFirst => {
                    self.stats()
                        .evicted_ttl_first
                        .fetch_add(1, Ordering::Relaxed);
                    crate::Eviction::SoonestToExpire
                }
            };
            last_eviction = Some(reason);
            evicted += 1;
        };
        let Some(offset) = offset else {
            drop(guard);
            if let Some(path) = written_file {
                let _ = std::fs::remove_file(path);
            }
            for path in doomed {
                let _ = std::fs::remove_file(path);
            }
            self.stats()
                .refused_eviction_budget
                .fetch_add(1, Ordering::Relaxed);
            self.adjust_vary(&removed_primaries, None);
            return Err(crate::Refusal::EvictionBudget);
        };
        // SAFETY: the shard lock is held and `shard` points inside the live mapping.
        let tick = unsafe { (*shard).tick.fetch_add(1, Ordering::Relaxed) + 1 };
        // The region-wide sequence this block is known by; a reader's memo compares it so a block
        // that later reuses these bytes cannot be served a memo of its predecessor.
        let sequence = self.counters().sequence.fetch_add(1, Ordering::Relaxed) + 1;
        // SAFETY: `offset` is a fresh block with room for the record, the key and the payload.
        unsafe {
            let meta_ptr = arena.raw(offset + BLOCK_HEADER) as *mut EntryMeta;
            std::ptr::write(
                meta_ptr,
                EntryMeta {
                    hash,
                    key_len: key_bytes.len() as u64,
                    blob_len: payload_len as u64,
                    accounted: counted,
                    epoch: entry.epoch,
                    expires_at,
                    dead_at,
                    last_used: tick,
                    stale: 0,
                    sequence,
                },
            );
            let key_at = arena.raw(offset + BLOCK_HEADER + std::mem::size_of::<EntryMeta>() as u64);
            std::ptr::copy_nonoverlapping(key_bytes.as_ptr(), key_at, key_bytes.len());
            let payload_at = key_at.add(key_bytes.len());
            std::ptr::copy_nonoverlapping(
                payload_source.as_ptr(),
                payload_at,
                payload_source.len(),
            );
        }
        let inserted = unsafe { self.bucket_insert_new(buckets, count, hash, offset) };
        if !inserted {
            unsafe {
                arena.free(offset, &(*shard).entry_free_head);
            }
            drop(guard);
            if let Some(path) = written_file {
                let _ = std::fs::remove_file(path);
            }
            for path in doomed {
                let _ = std::fs::remove_file(path);
            }
            self.stats()
                .refused_eviction_budget
                .fetch_add(1, Ordering::Relaxed);
            self.adjust_vary(&removed_primaries, None);
            return Err(crate::Refusal::EvictionBudget);
        }
        // SAFETY: the shard lock is held and `shard` points inside the live mapping.
        unsafe {
            (*shard).bytes.fetch_add(counted, Ordering::Relaxed);
            (*shard).entries.fetch_add(1, Ordering::Relaxed);
        }
        self.counters()
            .used_bytes
            .fetch_add(counted, Ordering::Relaxed);
        self.counters().entries.fetch_add(1, Ordering::Relaxed);
        self.stats().inserts.fetch_add(1, Ordering::Relaxed);
        let vary = entry.metadata.vary.clone();
        let primary = key.primary().clone();
        drop(guard);
        for path in doomed {
            let _ = std::fs::remove_file(path);
        }
        self.adjust_vary(&removed_primaries, Some((&primary, vary)));
        Ok(last_eviction)
    }

    /// Remove one entry from a shard's index and arena, keeping the shard's and region's totals in
    /// step and recording the primary key the entry belonged to.
    ///
    /// For a disk pool the cache file is pushed to `doomed`, not unlinked here: unlinking under the
    /// shard lock would stall every other worker for a filesystem call, and unlinking after the
    /// lock is released is safe because a mapping another worker still holds keeps the inode alive.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock and `bucket_index` names `offset`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn remove_entry(
        &self,
        shard: *mut ShardHeader,
        arena: &Arena,
        buckets: (*mut Bucket, u64),
        bucket_index: u64,
        offset: u64,
        removed_primaries: &mut Vec<Vec<u8>>,
        doomed: &mut DoomedFiles,
    ) {
        let (buckets, count) = buckets;
        let accounted = if let Some((meta, stored_key, payload)) = self.entry_at(arena, offset) {
            removed_primaries.push(Self::primary_prefix(stored_key).to_vec());
            if let Some(path) = self.doomed_name(payload) {
                doomed.push(path);
            }
            meta.accounted
        } else {
            0
        };
        self.bucket_remove(buckets, count, bucket_index);
        arena.free(offset, &(*shard).entry_free_head);
        (*shard).bytes.fetch_sub(accounted, Ordering::Relaxed);
        (*shard).entries.fetch_sub(1, Ordering::Relaxed);
        self.counters()
            .used_bytes
            .fetch_sub(accounted, Ordering::Relaxed);
        self.counters().entries.fetch_sub(1, Ordering::Relaxed);
    }

    /// The first entry in this shard past its last servable instant.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn find_expired(
        &self,
        buckets: *mut Bucket,
        count: u64,
        arena: &Arena,
        now_mono: i128,
    ) -> Option<(u64, u64)> {
        for slot in 0..count as usize {
            let bucket = *buckets.add(slot);
            if bucket.offset == 0 {
                continue;
            }
            if let Some((meta, _, _)) = self.entry_at(arena, bucket.offset) {
                if meta.dead_at as i128 <= now_mono {
                    return Some((slot as u64, bucket.offset));
                }
            }
        }
        None
    }

    /// The next victim by the pool's eviction policy: the oldest recency stamp, or the soonest
    /// expiry.
    ///
    /// # Safety
    ///
    /// The caller holds the shard lock.
    unsafe fn victim(&self, buckets: *mut Bucket, count: u64, arena: &Arena) -> Option<(u64, u64)> {
        let mut best: Option<(u64, u64, u64)> = None;
        for slot in 0..count as usize {
            let bucket = *buckets.add(slot);
            if bucket.offset == 0 {
                continue;
            }
            let Some((meta, _, _)) = self.entry_at(arena, bucket.offset) else {
                continue;
            };
            let key = match self.plan.eviction {
                volucer_core::config::CacheEviction::Lru => meta.last_used,
                volucer_core::config::CacheEviction::TtlFirst => meta.expires_at,
            };
            if best.is_none_or(|(_, _, best_key)| key < best_key) {
                best = Some((slot as u64, bucket.offset, key));
            }
        }
        best.map(|(slot, offset, _)| (slot, offset))
    }

    // --- counters -----------------------------------------------------------------------------

    pub(crate) fn stats_ref(&self) -> &PoolStats {
        // SAFETY: the stats block lives in the mapping this store's region owns, and every field is
        // an atomic, so the reference stays valid and race-free for the store's lifetime.
        unsafe { &*self.region.stats() }
    }

    pub(crate) fn count_miss(&self) {
        self.stats().misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_outcome(&self, outcome: crate::metrics::Result) {
        use crate::metrics::Result;
        let stats = self.stats();
        let counter = match outcome {
            Result::Hit => &stats.served,
            Result::Miss => &stats.missed,
            Result::Stale => &stats.stale_while_revalidate,
            Result::StaleIfError => &stats.stale_if_error,
            Result::Revalidated => &stats.revalidations,
            Result::Bypass => &stats.bypassed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_stale(&self, cause: crate::freshness::StaleCause) {
        match cause {
            crate::freshness::StaleCause::WhileRevalidate => {
                self.count_outcome(crate::metrics::Result::Stale)
            }
            crate::freshness::StaleCause::IfError => {
                self.count_outcome(crate::metrics::Result::StaleIfError)
            }
        }
    }

    pub(crate) fn count_collapse(&self, waited: crate::collapse::Waited) {
        match waited {
            crate::collapse::Waited::Joined => {
                self.stats().collapsed.fetch_add(1, Ordering::Relaxed);
            }
            crate::collapse::Waited::TimedOut => {
                self.stats()
                    .collapse_timeouts
                    .fetch_add(1, Ordering::Relaxed);
            }
            crate::collapse::Waited::NotFilling => {}
        }
    }

    // --- sweeps: purge, ban, stale ------------------------------------------------------------

    /// Walk every entry of every shard, applying `decide` to each: keep it, remove it, or mark it
    /// stale. The one traversal every purge, ban and stale mark is built on.
    ///
    /// For a disk pool the facts (the decoded header a selector is compared against) come from the
    /// cache file; a purge is rare and the header is in the page cache, so the read happens inline
    /// and the file is unlinked after the shard lock is released.
    fn sweep<F>(&self, mut decide: F) -> usize
    where
        F: FnMut(&EntryFacts) -> SweepAction,
    {
        let clock = Clock::now();
        let mut changed = 0usize;
        let mut removed_primaries: Vec<Vec<u8>> = Vec::new();
        let mut doomed: DoomedFiles = Vec::new();
        for index in 0..self.shards {
            let shard = self.region.shard(index);
            // SAFETY: process-shared mutex; a dead owner's shard is repaired.
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                continue;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            let arena = unsafe { self.entry_arena(shard) };
            let (buckets, count) = unsafe { self.buckets(shard) };
            let mut slot = 0u64;
            while slot < count {
                let bucket = unsafe { *buckets.add(slot as usize) };
                if bucket.offset == 0 {
                    slot += 1;
                    continue;
                }
                // SAFETY: the shard lock is held and the offset came from the bucket table.
                let facts = unsafe {
                    self.entry_at(&arena, bucket.offset)
                        .and_then(|(_, stored_key, payload)| {
                            if self.is_disk() {
                                let path = self.file_path(payload)?;
                                let (header, _body, _mapping) = match crate::disk::map_hit(
                                    &path,
                                    self.plan.fingerprint,
                                    SystemTime::now(),
                                ) {
                                    Ok(mapped) => mapped,
                                    Err(crate::disk::ReadMiss::Invalid) => {
                                        self.counters()
                                            .disk_corrupt
                                            .fetch_add(1, Ordering::Relaxed);
                                        return None;
                                    }
                                    Err(crate::disk::ReadMiss::Missing)
                                    | Err(crate::disk::ReadMiss::Expired) => return None,
                                };
                                Some(EntryFacts {
                                    primary_bytes: Self::primary_prefix(stored_key).to_vec(),
                                    primary: header.key.primary().clone(),
                                    metadata: header.metadata,
                                })
                            } else {
                                let decoded =
                                    crate::disk::decode_blob(payload, self.plan.fingerprint)?;
                                Some(EntryFacts {
                                    primary_bytes: Self::primary_prefix(stored_key).to_vec(),
                                    primary: decoded.key.primary().clone(),
                                    metadata: decoded.metadata.clone(),
                                })
                            }
                        })
                };
                let Some(facts) = facts else {
                    // An entry that cannot be decoded is removed: nothing can be served from it.
                    unsafe {
                        self.remove_entry(
                            shard,
                            &arena,
                            (buckets, count),
                            slot,
                            bucket.offset,
                            &mut removed_primaries,
                            &mut doomed,
                        );
                    }
                    changed += 1;
                    continue;
                };
                match decide(&facts) {
                    SweepAction::Keep => slot += 1,
                    SweepAction::Remove => {
                        unsafe {
                            self.remove_entry(
                                shard,
                                &arena,
                                (buckets, count),
                                slot,
                                bucket.offset,
                                &mut removed_primaries,
                                &mut doomed,
                            );
                        }
                        changed += 1;
                        // The removal shifted entries behind the gap, so this slot is re-examined.
                        continue;
                    }
                    SweepAction::MarkStale => {
                        let stale = facts
                            .metadata
                            .stale_while_revalidate
                            .unwrap_or_default()
                            .max(facts.metadata.stale_if_error.unwrap_or_default());
                        // SAFETY: the shard lock is held and the block is intact.
                        let marked = unsafe {
                            let meta_ptr =
                                arena.raw(bucket.offset + BLOCK_HEADER) as *mut EntryMeta;
                            if (*meta_ptr).stale == 0 {
                                (*meta_ptr).stale = 1;
                                (*meta_ptr).expires_at = to_stored(clock.mono);
                                (*meta_ptr).dead_at =
                                    to_stored(clock.mono + stale.as_nanos() as i128);
                                true
                            } else {
                                false
                            }
                        };
                        if marked {
                            changed += 1;
                        }
                        slot += 1;
                    }
                }
            }
            drop(guard);
        }
        for path in doomed {
            let _ = std::fs::remove_file(path);
        }
        if !removed_primaries.is_empty() {
            self.adjust_vary(&removed_primaries, None);
        }
        changed
    }

    pub(crate) fn purge_primary(&self, primary: &crate::key::PrimaryKey) -> usize {
        let epoch = self.advance_invalidation();
        let selector = crate::key::UrlSelector {
            scheme: Some(primary.url().scheme.clone()).filter(|scheme| !scheme.is_empty()),
            host: Some(primary.url().host.clone()).filter(|host| !host.is_empty()),
            path: primary.url().path.clone(),
            query: Some(primary.url().query.clone()),
        };
        let clock = Clock::now();
        self.record_purge(&selector, epoch, Self::forget_after(&clock));
        self.journal(JournalRecord::HardUrl(selector, epoch));
        self.sweep(|facts| {
            if facts.primary_bytes == primary.as_bytes() {
                SweepAction::Remove
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn purge_matching(&self, selector: &crate::key::UrlSelector) -> usize {
        let epoch = self.advance_invalidation();
        let clock = Clock::now();
        self.record_purge(selector, epoch, Self::forget_after(&clock));
        self.journal(JournalRecord::HardUrl(selector.clone(), epoch));
        self.sweep(|facts| {
            if facts.primary.url().matches(selector) {
                SweepAction::Remove
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn expire_primary(&self, primary: &crate::key::PrimaryKey) -> usize {
        let epoch = self.advance_invalidation();
        let selector = crate::key::UrlSelector {
            scheme: Some(primary.url().scheme.clone()).filter(|scheme| !scheme.is_empty()),
            host: Some(primary.url().host.clone()).filter(|host| !host.is_empty()),
            path: primary.url().path.clone(),
            query: Some(primary.url().query.clone()),
        };
        let clock = Clock::now();
        self.record_purge(&selector, epoch, Self::forget_after(&clock));
        self.journal(JournalRecord::SoftUrl(selector, epoch));
        self.sweep(|facts| {
            if facts.primary_bytes == primary.as_bytes() {
                SweepAction::MarkStale
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn expire_matching(&self, selector: &crate::key::UrlSelector) -> usize {
        let epoch = self.advance_invalidation();
        let clock = Clock::now();
        self.record_purge(selector, epoch, Self::forget_after(&clock));
        self.journal(JournalRecord::SoftUrl(selector.clone(), epoch));
        self.sweep(|facts| {
            if facts.primary.url().matches(selector) {
                SweepAction::MarkStale
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn mark_all_stale(&self) -> usize {
        let epoch = self.advance_invalidation();
        let clock = Clock::now();
        self.record_purge(
            &crate::key::UrlSelector {
                scheme: None,
                host: None,
                path: "/".to_string(),
                query: None,
            },
            epoch,
            Self::forget_after(&clock),
        );
        self.journal(JournalRecord::StaleAll(epoch));
        self.sweep(|_| SweepAction::MarkStale)
    }

    pub(crate) fn ban_tags<S: AsRef<str>>(&self, tags: &[S]) -> usize {
        if tags.is_empty() {
            return 0;
        }
        let epoch = self.advance_invalidation();
        // The record that catches a fill which was already at the origin when the ban landed: a tag
        // cannot be named by a URL selector, so the root-path prefix record stands in, exactly as a
        // roll's record does. Every path starts with `/`, so it covers every entry.
        let clock = Clock::now();
        self.record_purge(
            &crate::key::UrlSelector {
                scheme: None,
                host: None,
                path: "/".to_string(),
                query: None,
            },
            epoch,
            Self::forget_after(&clock),
        );
        self.journal(JournalRecord::HardTags(
            tags.iter().map(|tag| tag.as_ref().to_string()).collect(),
            epoch,
        ));
        self.sweep(|facts| {
            if facts.metadata.matches_any_tag(tags) {
                SweepAction::Remove
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn ban_prefixes<S: AsRef<str>>(&self, prefixes: &[S]) -> usize {
        if prefixes.is_empty() {
            return 0;
        }
        let epoch = self.advance_invalidation();
        let clock = Clock::now();
        let forget_after = Self::forget_after(&clock);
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
            self.journal(JournalRecord::HardPrefix(
                prefix.as_ref().to_string(),
                epoch,
            ));
        }
        self.sweep(|facts| {
            if prefixes
                .iter()
                .any(|prefix| facts.primary.url().path.starts_with(prefix.as_ref()))
            {
                SweepAction::Remove
            } else {
                SweepAction::Keep
            }
        })
    }

    pub(crate) fn clear(&self) -> usize {
        self.advance_invalidation();
        let epoch = self.invalidation();
        // Take the purge lock to empty the table, so a concurrent `record_purge` cannot lose its
        // slot to the store below or leave a half-cleared record behind.
        let ptr = self.region.purge_lock();
        // SAFETY: an initialised process-shared mutex; the guard unlocks on drop.
        if let Some((_guard, _recovered)) = unsafe { lock_mutex(ptr) } {
            let (slots, count) = self.region.purge_slots();
            for slot in 0..count as usize {
                // SAFETY: the purge lock is held and the table is plain data.
                unsafe { (*slots.add(slot)).present = 0 };
            }
            self.counters().purged_len.store(0, Ordering::Relaxed);
        }
        self.journal(JournalRecord::Clear(epoch));
        let mut removed = 0usize;
        let mut doomed: DoomedFiles = Vec::new();
        for index in 0..self.shards {
            let shard = self.region.shard(index);
            // SAFETY: process-shared mutex; a dead owner's shard is repaired.
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                continue;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            // SAFETY: the shard lock is held and `shard` points inside the live mapping.
            removed += unsafe { (*shard).entries.load(Ordering::Relaxed) as usize };
            let (buckets, bucket_count) = unsafe { self.buckets(shard) };
            let arena = unsafe { self.entry_arena(shard) };
            for slot in 0..bucket_count as usize {
                // SAFETY: inside this shard's bucket table, under its lock. A disk entry's file is
                // collected so it can be unlinked after the lock is released.
                unsafe {
                    let bucket = *buckets.add(slot);
                    if bucket.offset != 0 {
                        if let Some((_, _, payload)) = self.entry_at(&arena, bucket.offset) {
                            if let Some(path) = self.doomed_name(payload) {
                                doomed.push(path);
                            }
                        }
                    }
                    *buckets.add(slot) = empty_bucket();
                }
            }
            let (vary_buckets, vary_count) = unsafe { self.vary_buckets(shard) };
            for slot in 0..vary_count as usize {
                // SAFETY: inside this shard's `Vary` bucket table, under its lock.
                unsafe { *vary_buckets.add(slot) = empty_vary_bucket() };
            }
            // SAFETY: the shard lock is held and every field is an atomic inside the mapping.
            unsafe {
                (*shard).bytes.store(0, Ordering::Relaxed);
                (*shard).entries.store(0, Ordering::Relaxed);
                (*shard).tick.store(0, Ordering::Relaxed);
                (*shard).entry_free_head.store(0, Ordering::Relaxed);
                (*shard).entry_bump.store(ARENA_START, Ordering::Relaxed);
                (*shard).vary_free_head.store(0, Ordering::Relaxed);
                (*shard).vary_bump.store(ARENA_START, Ordering::Relaxed);
                (*shard).vary_entries.store(0, Ordering::Relaxed);
            }
            drop(guard);
        }
        for path in doomed {
            let _ = std::fs::remove_file(path);
        }
        self.counters().used_bytes.store(0, Ordering::Relaxed);
        self.counters().entries.store(0, Ordering::Relaxed);
        self.memo_clear();
        removed
    }

    // --- diagnostics --------------------------------------------------------------------------

    pub(crate) fn recount(&self) -> crate::Recount {
        let mut entries = 0usize;
        let mut bytes = 0usize;
        for index in 0..self.shards {
            let shard = self.region.shard(index);
            // SAFETY: process-shared mutex; a dead owner's shard is repaired.
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                continue;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            let arena = unsafe { self.entry_arena(shard) };
            let (buckets, count) = unsafe { self.buckets(shard) };
            for slot in 0..count as usize {
                let bucket = unsafe { *buckets.add(slot) };
                if bucket.offset == 0 {
                    continue;
                }
                if let Some((meta, _, _)) = unsafe { self.entry_at(&arena, bucket.offset) } {
                    entries += 1;
                    bytes += meta.accounted as usize;
                }
            }
            drop(guard);
        }
        crate::Recount { entries, bytes }
    }

    pub(crate) fn tracked_urls(&self) -> usize {
        let mut total = 0usize;
        for index in 0..self.shards {
            // SAFETY: the shard header lives inside the mapping and the field is an atomic.
            total += unsafe {
                (*self.region.shard(index))
                    .vary_entries
                    .load(Ordering::Relaxed) as usize
            };
        }
        total
    }

    pub(crate) fn tracked_purges_public(&self) -> usize {
        self.tracked_purges()
    }

    // --- startup scan for a shared disk pool --------------------------------------------------

    /// Walk the pool's directory and admit every servable cache file into the region.
    ///
    /// Called by the supervisor right after it creates the region and before it forks: the region is
    /// private to this process then, so there is no lock contention and no scan-versus-purge race —
    /// every worker inherits a warm index. The journal is replayed here ([`crate::disk::read_journal`])
    /// and compacted down to its floor epoch afterwards.
    ///
    /// Returns how many files were admitted. Files that are corrupt or from another policy are
    /// deleted; files a purge record names are deleted; entries a clear predates are deleted; files
    /// past their last servable instant are deleted. A file that does not fit its shard's share is
    /// left on disk (a later restart may admit it) and not admitted.
    pub(crate) fn scan_disk(&self) -> usize {
        let Some(root) = self.root.clone() else {
            return 0;
        };
        let clock = Clock::now();
        let (records, epoch_floor, clear_floor) = crate::disk::read_journal(&root);
        let mut paths = Vec::new();
        crate::disk::collect_files(&root, &mut paths);
        let mut admitted = 0usize;
        // The lowest epoch of any file that will still be on disk after the scan. Purge records at
        // or below it cannot match any remaining file and are dropped from the journal; records
        // above it are kept so a soft purge or a failed delete survives the next restart.
        let mut oldest_remaining: Option<u64> = None;
        let mut note = |epoch: u64| {
            oldest_remaining = Some(oldest_remaining.map_or(epoch, |known| known.min(epoch)));
        };
        for path in paths {
            let Ok(relative) = path.strip_prefix(&root) else {
                continue;
            };
            let Some(name) = relative.to_str() else {
                continue;
            };
            let scanned = match crate::disk::scan_file(&path, self.plan.fingerprint) {
                Ok(scanned) => scanned,
                Err(crate::disk::LoadError::Invalid) => {
                    self.counters().disk_corrupt.fetch_add(1, Ordering::Relaxed);
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                Err(crate::disk::LoadError::Expired) => {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                Err(crate::disk::LoadError::Io) => continue,
            };
            let header = scanned.header;
            let epoch = header.epoch;
            let now_wall = SystemTime::now();
            let age_offset = now_wall
                .duration_since(header.stored_wall)
                .unwrap_or(Duration::ZERO);
            let stale_window = header
                .metadata
                .stale_while_revalidate
                .unwrap_or_default()
                .max(header.metadata.stale_if_error.unwrap_or_default());
            // The entry the journal's decision is made about: a throwaway with no body, because
            // `journal_decision` reads only the stamp, the tags and the URL.
            let probe = Entry {
                response: crate::value::StoredResponse {
                    status: header.status,
                    headers: Vec::new(),
                    body: bytes::Bytes::new(),
                },
                timing: crate::freshness::EntryTiming {
                    stored_at: Instant::now(),
                    stored_wall: header.stored_wall,
                    date: header.date,
                    age_offset,
                    purged_at: None,
                },
                metadata: header.metadata.clone(),
                lifetime: header.lifetime,
                tags: header.tags.clone(),
                epoch: header.epoch,
            };
            let stale_marked = match crate::disk::journal_decision(
                &records,
                clear_floor,
                &probe,
                header.key.primary().url(),
            ) {
                crate::disk::JournalDecision::Keep => false,
                crate::disk::JournalDecision::Stale => {
                    if stale_window.is_zero() {
                        let _ = std::fs::remove_file(&path);
                        if path.exists() {
                            note(epoch);
                        }
                        continue;
                    }
                    true
                }
                crate::disk::JournalDecision::Drop => {
                    let _ = std::fs::remove_file(&path);
                    if path.exists() {
                        note(epoch);
                    }
                    continue;
                }
            };
            let life = header.lifetime.as_nanos() as i128 - age_offset.as_nanos() as i128;
            let (expires_at, dead_at) = if stale_marked {
                // A soft purge zeroes the lifetime: the entry is servable only while one request
                // refreshes it, so its servable window is the stale window from now.
                (
                    to_stored(clock.mono),
                    to_stored(clock.mono + stale_window.as_nanos() as i128),
                )
            } else {
                (
                    to_stored(clock.mono + life),
                    to_stored(clock.mono + life + stale_window.as_nanos() as i128),
                )
            };
            if dead_at as i128 <= clock.mono {
                let _ = std::fs::remove_file(&path);
                if path.exists() {
                    note(epoch);
                }
                continue;
            }
            let key_bytes = header.key.as_bytes().to_vec();
            let hash = Self::hash(&key_bytes);
            let index = self.shard_of(hash);
            let share = self.share_of(index);
            let accounted = scanned.file_len as u64;
            let payload_len = name.len() as u64;
            let payload =
                std::mem::size_of::<EntryMeta>() as u64 + key_bytes.len() as u64 + payload_len;
            let shard = self.region.shard(index);
            // SAFETY: process-shared mutex; the region is private to this process during the scan.
            let Some((guard, recovered)) =
                (unsafe { lock_mutex(std::ptr::addr_of_mut!((*shard).lock)) })
            else {
                note(epoch);
                continue;
            };
            if recovered {
                unsafe { self.repair(shard) };
            }
            let arena = unsafe { self.entry_arena(shard) };
            let (buckets, count) = unsafe { self.buckets(shard) };
            let existing = unsafe { self.bucket_find(buckets, count, &arena, hash, &key_bytes) };
            if let Some((bucket_index, offset)) = existing {
                // A newer file for the same key wins; a tie keeps the one already admitted. The
                // wall-clock store time is in the file header, not in the block, so the admitted
                // block's file is read (the directory is private during the scan).
                // SAFETY: the bucket named a live block under the lock.
                let admitted_wall = unsafe { self.admitted_wall(&arena, offset) };
                match admitted_wall {
                    Some(wall) if wall >= header.stored_wall => {
                        // The index keeps the newer file; this older copy is a leftover from a
                        // replacement that was killed before it could unlink it.
                        drop(guard);
                        if wall > header.stored_wall {
                            let _ = std::fs::remove_file(&path);
                        }
                        if path.exists() {
                            note(epoch);
                        }
                        continue;
                    }
                    _ => {
                        let mut removed_primaries = Vec::new();
                        let mut doomed = Vec::new();
                        // SAFETY: the shard lock is held and the bucket names a live block.
                        unsafe {
                            self.remove_entry(
                                shard,
                                &arena,
                                (buckets, count),
                                bucket_index,
                                offset,
                                &mut removed_primaries,
                                &mut doomed,
                            );
                        }
                        for old in doomed {
                            // The older file is replaced by the one being admitted under a new
                            // name; remove it unless it is the file being admitted (impossible,
                            // names are unique, but a same-name rescan must not delete it).
                            if old != path {
                                let _ = std::fs::remove_file(old);
                            }
                        }
                    }
                }
            }
            let bytes = unsafe { (*shard).bytes.load(Ordering::Relaxed) };
            if bytes + accounted > share {
                drop(guard);
                note(epoch);
                continue;
            }
            let Some(offset) =
                (unsafe { arena.alloc(&(*shard).entry_bump, &(*shard).entry_free_head, payload) })
            else {
                drop(guard);
                note(epoch);
                continue;
            };
            if !unsafe { self.bucket_insert_new(buckets, count, hash, offset) } {
                unsafe {
                    arena.free(offset, &(*shard).entry_free_head);
                }
                drop(guard);
                note(epoch);
                continue;
            }
            let tick = unsafe { (*shard).tick.fetch_add(1, Ordering::Relaxed) + 1 };
            let sequence = self.counters().sequence.fetch_add(1, Ordering::Relaxed) + 1;
            // SAFETY: `offset` is a fresh block with room for the record, key and file name.
            unsafe {
                let meta_ptr = arena.raw(offset + BLOCK_HEADER) as *mut EntryMeta;
                std::ptr::write(
                    meta_ptr,
                    EntryMeta {
                        hash,
                        key_len: key_bytes.len() as u64,
                        blob_len: payload_len,
                        accounted,
                        epoch: header.epoch,
                        expires_at,
                        dead_at,
                        last_used: tick,
                        stale: u64::from(stale_marked),
                        sequence,
                    },
                );
                let key_at =
                    arena.raw(offset + BLOCK_HEADER + std::mem::size_of::<EntryMeta>() as u64);
                std::ptr::copy_nonoverlapping(key_bytes.as_ptr(), key_at, key_bytes.len());
                let payload_at = key_at.add(key_bytes.len());
                std::ptr::copy_nonoverlapping(name.as_ptr(), payload_at, name.len());
                (*shard).bytes.fetch_add(accounted, Ordering::Relaxed);
                (*shard).entries.fetch_add(1, Ordering::Relaxed);
            }
            let vary = header.metadata.vary.clone();
            let primary = header.key.primary().clone();
            drop(guard);
            self.counters().disk_loaded.fetch_add(1, Ordering::Relaxed);
            self.counters()
                .used_bytes
                .fetch_add(accounted, Ordering::Relaxed);
            self.counters().entries.fetch_add(1, Ordering::Relaxed);
            self.adjust_vary(&[], Some((&primary, vary)));
            admitted += 1;
            note(epoch);
        }
        if crate::disk::compact_journal_at(&root, epoch_floor, oldest_remaining).is_err() {
            self.counters()
                .disk_write_failures
                .fetch_add(1, Ordering::Relaxed);
        }
        admitted
    }

    /// The wall-clock store time of the entry already admitted for a bucket, read from its file's
    /// header while the shard lock is held.
    ///
    /// # Safety
    ///
    /// `offset` names a live block in `arena` under the shard lock.
    unsafe fn admitted_wall(&self, arena: &Arena, offset: u64) -> Option<SystemTime> {
        let (_, _, payload) = self.entry_at(arena, offset)?;
        let path = self.file_path(payload)?;
        let (header, _body, _mapping) =
            crate::disk::map_hit(&path, self.plan.fingerprint, SystemTime::now()).ok()?;
        Some(header.stored_wall)
    }
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// What a sweep decided about one entry.
enum SweepAction {
    Keep,
    Remove,
    MarkStale,
}

/// What a purge, ban or stale mark needs to know about one stored entry.
struct EntryFacts {
    primary_bytes: Vec<u8>,
    primary: crate::key::PrimaryKey,
    metadata: crate::value::CachingMetadata,
}

/// Encode a `Vary` field list as `name\nname`. Header field names cannot contain a newline, so the
/// encoding needs no escaping and cannot collide.
fn encode_fields(fields: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(field.as_bytes());
        if out.len() >= VARY_FIELDS_MAX {
            break;
        }
    }
    out
}

fn decode_fields(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes
        .split(|byte| *byte == b'\n')
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Encode a selector as four NUL-separated parts. A selector cannot contain a NUL, so the encoding
/// loses nothing; an absent part is empty, and the path is always present and non-empty.
fn encode_selector(selector: &crate::key::UrlSelector, out: &mut [u8]) -> Option<usize> {
    let parts = [
        selector.scheme.as_deref().unwrap_or(""),
        selector.host.as_deref().unwrap_or(""),
        selector.path.as_str(),
        selector.query.as_deref().unwrap_or(""),
    ];
    let mut len = 0usize;
    for (index, part) in parts.iter().enumerate() {
        if part.as_bytes().contains(&0) {
            return None;
        }
        if index > 0 {
            if len >= out.len() {
                return None;
            }
            out[len] = 0;
            len += 1;
        }
        let bytes = part.as_bytes();
        let end = len.checked_add(bytes.len())?;
        if end > out.len() {
            return None;
        }
        out[len..end].copy_from_slice(bytes);
        len = end;
    }
    Some(len)
}

fn decode_selector(bytes: &[u8]) -> Option<crate::key::UrlSelector> {
    let mut parts = bytes.split(|byte| *byte == 0);
    let scheme = parts.next()?;
    let host = parts.next()?;
    let path = parts.next()?;
    let query = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some(crate::key::UrlSelector {
        scheme: (!scheme.is_empty()).then(|| String::from_utf8_lossy(scheme).into_owned()),
        host: (!host.is_empty()).then(|| String::from_utf8_lossy(host).into_owned()),
        path: String::from_utf8_lossy(path).into_owned(),
        query: (!query.is_empty()).then(|| String::from_utf8_lossy(query).into_owned()),
    })
}

/// Whether a selector recorded for a ban names a prefix of `url`'s path.
///
/// The prefix form, kept separate from [`UrlSelector::matches`](crate::key::UrlSelector::matches)
/// exactly as the local store keeps `purged_since` and `purged_under` apart: `/products/` as a
/// purge names a path that happens to end in a slash, and as a ban names a subtree.
fn prefix_matches(selector: &crate::key::UrlSelector, url: &UrlParts) -> bool {
    url.path.starts_with(&selector.path)
        && selector
            .scheme
            .as_deref()
            .is_none_or(|scheme| scheme == url.scheme)
        && selector.host.as_deref().is_none_or(|host| host == url.host)
        && selector
            .query
            .as_deref()
            .is_none_or(|query| query == url.query)
}

/// Unused import guard: `UNIX_EPOCH` is referenced by tests only.
#[allow(dead_code)]
fn _unix_epoch() -> SystemTime {
    UNIX_EPOCH
}
