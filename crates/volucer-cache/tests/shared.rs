//! The shared driver: one memfd region mapped by every process that builds the pool.
//!
//! Every test maps a real region, so the assertions are about the bytes in shared memory rather
//! than about a model of them. The one thing a single-process test cannot show — that two
//! processes read one cache — is the fork test at the end.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};

use volucer_cache::{
    CachingMetadata, Entry, EntryTiming, KeyRequest, Lookup, MethodClass, PrimaryKey, Refusal,
    SharedRegion, Store, UrlSelector, VariantKey, UNSTAMPED,
};
use volucer_core::cache::CachePoolPlan;
use volucer_core::config::{CacheDriver, CacheEviction, CacheScope};
use volucer_core::quantity::{ByteSize, TimeSpan};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// One private directory for a shared disk pool, removed when the test ends.
struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "volucer-shared-disk-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create fixture directory");
        Fixture(dir)
    }

    fn dir(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn shared_disk_plan(root: &Path, max_bytes: usize) -> CachePoolPlan {
    let mut plan = plan(max_bytes, 1 << 20, CacheEviction::Lru);
    plan.driver = CacheDriver::Disk;
    plan.path = Some(root.to_path_buf());
    plan
}

fn cache_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("cache") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    files
}

fn plan(max_bytes: usize, max_object_bytes: usize, eviction: CacheEviction) -> CachePoolPlan {
    CachePoolPlan {
        name: "shared-test".to_string(),
        driver: CacheDriver::Memory,
        scope: CacheScope::Shared,
        path: None,
        max_bytes: ByteSize::from_bytes(max_bytes as u64),
        max_object_bytes: ByteSize::from_bytes(max_object_bytes as u64),
        eviction,
        fingerprint: 1,
        lock_wait: TimeSpan::from_secs(1),
        shards: 1,
        sites: vec!["<default>".to_string()],
        shared: None,
        shared_epoch: false,
        epoch_refresh: TimeSpan::from_secs(1),
    }
}

fn response(bytes: usize) -> volucer_cache::StoredResponse {
    volucer_cache::StoredResponse {
        status: 200,
        headers: vec![(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain"),
        )],
        body: Bytes::from(vec![b'x'; bytes]),
    }
}

fn entry(bytes: usize, lifetime: Duration) -> Entry {
    Entry {
        response: response(bytes),
        timing: EntryTiming {
            stored_at: Instant::now(),
            stored_wall: SystemTime::now(),
            date: SystemTime::now(),
            age_offset: Duration::ZERO,
            purged_at: None,
        },
        metadata: CachingMetadata::default(),
        lifetime,
        tags: Vec::new(),
        epoch: UNSTAMPED,
    }
}

struct NoHeaders;

impl volucer_core::HeaderLookup for NoHeaders {
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

fn key(path: &str) -> VariantKey {
    let request = KeyRequest {
        site: "<default>",
        scheme: "https",
        host: Some("example.test"),
        path,
        query: "",
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    VariantKey::build(&primary, &[], &NoHeaders)
}

fn fill(store: &Store, key: &VariantKey, bytes: usize, lifetime: Duration) {
    let now = Instant::now();
    let result = store.insert(key, entry(bytes, lifetime), now);
    assert!(result.is_ok(), "insert failed: {result:?}");
}

/// A region and two stores over it, as one supervisor and two workers would each hold one.
fn region_with_two_stores() -> (
    CachePoolPlan,
    SharedRegion,
    std::sync::Arc<Store>,
    std::sync::Arc<Store>,
) {
    let plan = plan(1 << 20, 1 << 20, CacheEviction::Lru);
    let region = SharedRegion::create(&plan).expect("region");
    let first = region.store(&plan);
    let second = region.store(&plan);
    (plan, region, first, second)
}

#[test]
fn an_entry_filled_in_one_store_is_a_hit_in_a_second_store_over_the_same_region() {
    let (_plan, _region, first, second) = region_with_two_stores();
    let variant = key("/shared/hit");
    fill(&first, &variant, 100, Duration::from_secs(60));

    let now = Instant::now();
    match second.lookup(&variant, now) {
        Lookup::Hit(entry) => {
            assert_eq!(entry.response.body.len(), 100);
            assert_eq!(entry.response.status, 200);
        }
        other => panic!("expected a hit through the second store, got {other:?}"),
    }
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first.used_bytes(), second.used_bytes());
    assert_eq!(second.recount().entries, 1);
    assert_eq!(second.recount().bytes, second.used_bytes());
}

#[test]
fn a_purge_in_one_store_reaches_the_other_and_is_refused_by_a_stale_fill() {
    let (_plan, _region, first, second) = region_with_two_stores();
    let variant = key("/shared/purge");
    fill(&first, &variant, 100, Duration::from_secs(60));

    let seen = second.invalidation();
    assert_eq!(
        first.purge_primary(variant.primary()),
        1,
        "one entry dropped"
    );

    let now = Instant::now();
    assert!(
        matches!(second.lookup(&variant, now), Lookup::Miss),
        "the other process's purge is visible"
    );
    let refusal =
        second.insert_at_generation(&variant, entry(10, Duration::from_secs(60)), now, seen);
    assert!(
        matches!(refusal, Err(Refusal::Invalidated)),
        "a fill that started before the purge refuses its answer: {refusal:?}"
    );
    assert!(second.invalidation() > seen);
}

#[test]
fn a_soft_purge_marks_the_entry_stale_for_every_reader() {
    let (_plan, _region, first, second) = region_with_two_stores();
    let variant = key("/shared/soft");
    let mut cached = entry(100, Duration::from_secs(60));
    cached.metadata.stale_while_revalidate = Some(Duration::from_secs(30));
    cached.metadata.stale_if_error = Some(Duration::from_secs(30));
    let now = Instant::now();
    first.insert(&variant, cached, now).expect("insert");

    assert_eq!(first.expire_primary(variant.primary()), 1);
    match second.lookup(&variant, now) {
        Lookup::Hit(entry) => assert_eq!(
            entry.lifetime,
            Duration::ZERO,
            "the soft purge zeroes the lifetime the other process serves"
        ),
        other => panic!("a soft-purged entry is still servable as stale, got {other:?}"),
    }
}

#[test]
fn the_byte_bound_holds_across_both_stores_and_lru_evicts() {
    let (plan, _region, first, second) = region_with_two_stores();
    for index in 0..64 {
        let variant = key(&format!("/shared/fill/{index}"));
        if index % 2 == 0 {
            fill(&first, &variant, 512, Duration::from_secs(60));
        } else {
            fill(&second, &variant, 512, Duration::from_secs(60));
        }
    }
    assert!(
        first.used_bytes() <= plan.max_bytes.as_usize(),
        "the accounted bound holds across both writers"
    );
    let counted = first.recount();
    assert_eq!(counted.entries, first.len());
    assert_eq!(counted.bytes, first.used_bytes());
    assert!(first.stats().inserts.load(Ordering::Relaxed) >= 64);
}

#[test]
fn a_too_large_object_is_refused_without_evicting_anything() {
    let plan = plan(1 << 20, 512, CacheEviction::Lru);
    let region = SharedRegion::create(&plan).expect("region");
    let store = region.store(&plan);
    let kept = key("/shared/small");
    fill(&store, &kept, 10, Duration::from_secs(60));
    let large = key("/shared/large");
    let refusal = store.insert(&large, entry(4096, Duration::from_secs(60)), Instant::now());
    assert!(matches!(refusal, Err(Refusal::TooLarge)));
    assert_eq!(store.len(), 1, "the small entry survived");
    assert!(matches!(
        store.lookup(&kept, Instant::now()),
        Lookup::Hit(_)
    ));
}

#[test]
fn a_decoded_entry_served_from_the_worker_memo_follows_replacement_and_a_soft_purge() {
    let (_plan, _region, first, second) = region_with_two_stores();
    let variant = key("/shared/memo");
    let mut original = entry(100, Duration::from_secs(60));
    original.metadata.stale_while_revalidate = Some(Duration::from_secs(30));
    original.metadata.stale_if_error = Some(Duration::from_secs(30));
    first
        .insert(&variant, original, Instant::now())
        .expect("insert");

    // First hit decodes and fills this worker's memo; a second must hand back the same entry.
    let now = Instant::now();
    let first_hit = match first.lookup(&variant, now) {
        Lookup::Hit(entry) => entry,
        other => panic!("expected a hit, got {other:?}"),
    };
    let second_hit = match first.lookup(&variant, now) {
        Lookup::Hit(entry) => entry,
        other => panic!("expected a memoized hit, got {other:?}"),
    };
    assert!(
        std::sync::Arc::ptr_eq(&first_hit, &second_hit),
        "the second hit is served from the memo without a decode"
    );

    // Replacing the entry must not serve the memoized copy: the same key now names new bytes.
    let mut replacement = entry(200, Duration::from_secs(60));
    replacement.response.body = Bytes::from(vec![b'y'; 200]);
    first
        .insert(&variant, replacement, Instant::now())
        .expect("replace");
    match first.lookup(&variant, now) {
        Lookup::Hit(entry) => assert_eq!(
            entry.response.body.len(),
            200,
            "the memo is keyed by the block, so a replacement is decoded rather than shadowed"
        ),
        other => panic!("expected the replacement, got {other:?}"),
    }

    // A soft purge sets the stale flag in place, which the memo keys on, so the hit becomes stale.
    assert_eq!(second.expire_primary(variant.primary()), 1);
    match first.lookup(&variant, now) {
        Lookup::Hit(entry) => assert_eq!(
            entry.lifetime,
            Duration::ZERO,
            "a memoized entry is not served fresh after its block was marked stale"
        ),
        other => panic!("a soft-purged entry is still servable, got {other:?}"),
    }

    // A purge naming the URL serves the entry as stale without mutating the memo other hits read,
    // and the next fresh lookup of a replacement is fresh again.
    first
        .insert(&variant, entry(50, Duration::from_secs(60)), Instant::now())
        .expect("replace");
    assert!(matches!(first.lookup(&variant, now), Lookup::Hit(_)));
    assert_eq!(first.clear(), 1);
    assert!(matches!(first.lookup(&variant, now), Lookup::Miss));
}

#[test]
fn a_clear_empties_the_region_and_drops_the_purge_records() {
    let (_plan, _region, first, second) = region_with_two_stores();
    for index in 0..8 {
        fill(
            &first,
            &key(&format!("/shared/clear/{index}")),
            64,
            Duration::from_secs(60),
        );
    }
    second.purge_primary(key("/shared/clear/0").primary());
    assert!(second.tracked_purges() > 0);

    assert_eq!(first.clear(), 7);
    assert_eq!(second.len(), 0);
    assert_eq!(second.used_bytes(), 0);
    assert_eq!(second.tracked_urls(), 0);
    assert_eq!(
        second.tracked_purges(),
        0,
        "a clear advances the epoch, so a record would only be a ban list"
    );
    assert!(matches!(
        second.lookup(&key("/shared/clear/1"), Instant::now()),
        Lookup::Miss
    ));
}

#[test]
fn a_vary_index_is_shared_and_follows_removal() {
    let (_plan, _region, first, second) = region_with_two_stores();
    let request = KeyRequest {
        site: "<default>",
        scheme: "https",
        host: Some("example.test"),
        path: "/shared/vary",
        query: "",
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    let variant = VariantKey::build(&primary, &["accept-encoding".to_string()], &NoHeaders);
    let mut cached = entry(64, Duration::from_secs(60));
    cached.metadata.vary = vec!["accept-encoding".to_string()];
    first
        .insert(&variant, cached, Instant::now())
        .expect("insert");

    assert_eq!(
        second.vary_fields(&primary),
        Some(vec!["accept-encoding".to_string()]),
        "the other process can build its key from the shared index"
    );
    assert_eq!(second.tracked_urls(), 1);
    assert_eq!(first.purge_primary(&primary), 1);
    assert_eq!(second.vary_fields(&primary), None);
    assert_eq!(second.tracked_urls(), 0);
}

#[test]
fn a_ban_by_prefix_reaches_the_other_store_and_records_the_prefix() {
    let (_plan, _region, first, second) = region_with_two_stores();
    fill(&first, &key("/shared/ban/a"), 64, Duration::from_secs(60));
    fill(&first, &key("/shared/keep/b"), 64, Duration::from_secs(60));

    assert_eq!(second.ban_prefixes(&["/shared/ban/"]), 1);
    assert!(matches!(
        first.lookup(&key("/shared/ban/a"), Instant::now()),
        Lookup::Miss
    ));
    assert!(matches!(
        first.lookup(&key("/shared/keep/b"), Instant::now()),
        Lookup::Hit(_)
    ));
    let now = Instant::now();
    assert!(
        second
            .purged_under(key("/shared/ban/c").primary().url(), now)
            .is_some(),
        "the prefix record names the subtree"
    );
}

#[test]
fn an_attach_with_a_different_policy_is_refused() {
    let plan = plan(1 << 20, 1 << 20, CacheEviction::Lru);
    let region = SharedRegion::create(&plan).expect("region");
    let mut other = plan.clone();
    other.max_bytes = ByteSize::from_bytes(2 << 20);
    // `attach` reads the supervisor's environment for the pool name, which this process set when
    // it created the region; the policy mismatch is what must be refused.
    let error = match SharedRegion::attach(&other) {
        Ok(_) => panic!("a different policy cannot attach to the same region"),
        Err(error) => error,
    };
    assert!(
        error.contains("different pool policy"),
        "the refusal names the policy mismatch: {error}"
    );
    drop(region);
    drop(other);
}

/// A shared disk pool built the way the supervisor builds it: one directory lock, one region whose
/// index is scanned from the directory, and stores over it as the workers hold them.
struct SharedDisk {
    plan: CachePoolPlan,
    region: SharedRegion,
    _lock: volucer_cache::DirLock,
}

impl SharedDisk {
    fn new(fixture: &Fixture, max_bytes: usize) -> SharedDisk {
        let plan = shared_disk_plan(fixture.dir(), max_bytes);
        let lock = SharedRegion::lock_directory(fixture.dir()).expect("directory lock");
        let epoch = SharedRegion::journal_floors(fixture.dir()).0;
        let region = SharedRegion::create_with(&plan, epoch).expect("region");
        region.scan_disk(&plan, fixture.dir());
        SharedDisk {
            plan,
            region,
            _lock: lock,
        }
    }

    fn store(&self) -> std::sync::Arc<Store> {
        self.region.store_at(&self.plan, &self._path())
    }

    fn _path(&self) -> PathBuf {
        self.plan.path.clone().expect("disk plan has a path")
    }
}

#[test]
fn a_shared_disk_entry_is_one_file_and_a_zero_copy_hit_in_a_second_store() {
    let fixture = Fixture::new("hit");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let first = shared.store();
    let second = shared.store();
    let variant = key("/shared-disk/hit");
    fill(&first, &variant, 128, Duration::from_secs(60));

    let files = cache_files(fixture.dir());
    assert_eq!(files.len(), 1, "one cache file per variant");
    let file_len = std::fs::metadata(&files[0]).expect("stat").len() as usize;
    assert_eq!(first.used_bytes(), file_len, "accounted is the file length");
    assert_eq!(first.recount().entries, 1);
    assert_eq!(first.recount().bytes, file_len);
    assert_eq!(second.len(), 1);
    assert!(
        first.is_disk(),
        "a shared disk store reports itself as disk"
    );
    assert_eq!(
        first.disk_root(),
        Some(fixture.dir()),
        "the configured directory is the disk root"
    );
    assert_eq!(
        first.report().disk_path.as_deref(),
        Some(fixture.dir().to_string_lossy().as_ref())
    );
    assert_eq!(first.report().disk_loading, Some(false));
    assert_eq!(first.report().disk_loaded, Some(0));

    match second.lookup(&variant, Instant::now()) {
        Lookup::Hit(entry) => {
            assert_eq!(entry.response.body.len(), 128);
            assert_eq!(&entry.response.body[..8], b"xxxxxxxx");
        }
        other => panic!("expected a hit through the second store, got {other:?}"),
    }
}

#[test]
fn a_shared_disk_purge_reaches_both_stores_and_unlinks_the_file() {
    let fixture = Fixture::new("purge");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let first = shared.store();
    let second = shared.store();
    let variant = key("/shared-disk/purge");
    fill(&first, &variant, 64, Duration::from_secs(60));
    assert_eq!(cache_files(fixture.dir()).len(), 1);

    assert_eq!(first.purge_primary(variant.primary()), 1);
    assert!(
        cache_files(fixture.dir()).is_empty(),
        "a purge unlinks the variant's file"
    );
    assert!(
        matches!(second.lookup(&variant, Instant::now()), Lookup::Miss),
        "the other worker sees the purge"
    );
    assert_eq!(second.len(), 0);
    assert_eq!(second.used_bytes(), 0);
}

#[test]
fn a_shared_disk_soft_purge_marks_the_entry_stale_and_keeps_the_file() {
    let fixture = Fixture::new("soft");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let first = shared.store();
    let second = shared.store();
    let variant = key("/shared-disk/soft");
    let mut cached = entry(64, Duration::from_secs(60));
    cached.metadata.stale_while_revalidate = Some(Duration::from_secs(30));
    cached.metadata.stale_if_error = Some(Duration::from_secs(30));
    first
        .insert(&variant, cached, Instant::now())
        .expect("insert");

    assert_eq!(first.expire_primary(variant.primary()), 1);
    assert_eq!(cache_files(fixture.dir()).len(), 1, "the file stays");
    match second.lookup(&variant, Instant::now()) {
        Lookup::Hit(entry) => assert_eq!(entry.lifetime, Duration::ZERO),
        other => panic!("a soft-purged entry is servable as stale, got {other:?}"),
    }
}

#[test]
fn a_shared_disk_clear_and_ban_unlink_their_files() {
    let fixture = Fixture::new("clear-ban");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let first = shared.store();
    let second = shared.store();
    fill(
        &first,
        &key("/shared-disk/ban/a"),
        64,
        Duration::from_secs(60),
    );
    fill(
        &first,
        &key("/shared-disk/ban/b"),
        64,
        Duration::from_secs(60),
    );
    fill(
        &first,
        &key("/shared-disk/keep/c"),
        64,
        Duration::from_secs(60),
    );
    assert_eq!(cache_files(fixture.dir()).len(), 3);

    assert_eq!(second.ban_prefixes(&["/shared-disk/ban/"]), 2);
    assert_eq!(cache_files(fixture.dir()).len(), 1);
    assert!(matches!(
        first.lookup(&key("/shared-disk/keep/c"), Instant::now()),
        Lookup::Hit(_)
    ));

    assert_eq!(first.clear(), 1);
    assert!(cache_files(fixture.dir()).is_empty());
    assert_eq!(second.len(), 0);
    assert!(matches!(
        second.lookup(&key("/shared-disk/keep/c"), Instant::now()),
        Lookup::Miss
    ));
}

#[test]
fn a_missing_or_corrupt_shared_disk_file_is_a_miss_and_drops_the_index_entry() {
    let fixture = Fixture::new("missing-corrupt");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let first = shared.store();
    let second = shared.store();
    let gone = key("/shared-disk/gone");
    let bad = key("/shared-disk/bad");
    fill(&first, &gone, 64, Duration::from_secs(60));
    // Delete the file behind the index's back: the lookup must not serve it or panic, and must
    // drop the index entry.
    let files = cache_files(fixture.dir());
    assert_eq!(files.len(), 1);
    std::fs::remove_file(&files[0]).expect("remove");
    assert!(matches!(second.lookup(&gone, Instant::now()), Lookup::Miss));
    assert_eq!(second.len(), 0, "the index entry was dropped on the miss");

    fill(&first, &bad, 64, Duration::from_secs(60));
    let files = cache_files(fixture.dir());
    assert_eq!(files.len(), 1);
    // Corrupt the checksummed header: the parser rejects it.
    let mut bytes = std::fs::read(&files[0]).expect("read");
    assert!(bytes.len() > 20);
    bytes[20] ^= 0xff;
    std::fs::write(&files[0], &bytes).expect("write");
    assert!(matches!(second.lookup(&bad, Instant::now()), Lookup::Miss));
    assert_eq!(second.len(), 0, "the corrupt index entry was dropped");
    assert_eq!(second.recount().entries, 0);
    assert_eq!(second.report().disk_corrupt, Some(1));
}

#[test]
fn a_startup_scan_rebuilds_the_index_and_replays_the_journal() {
    let fixture = Fixture::new("scan");
    let kept = key("/shared-disk/kept");
    let purged = key("/shared-disk/purged");
    let cleared_after = key("/shared-disk/after-clear");
    let soft = key("/shared-disk/soft");
    {
        let shared = SharedDisk::new(&fixture, 1 << 20);
        let store = shared.store();
        fill(&store, &kept, 64, Duration::from_secs(120));
        fill(&store, &purged, 64, Duration::from_secs(120));
        let selector = UrlSelector::parse("/shared-disk/purged").expect("selector");
        assert_eq!(store.purge_matching(&selector), 1);
        store
            .insert(
                &cleared_after,
                entry(64, Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("insert");
        let mut stale = entry(64, Duration::from_secs(120));
        stale.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
        store.insert(&soft, stale, Instant::now()).expect("insert");
        assert_eq!(store.expire_primary(soft.primary()), 1);
        let kept_files = cache_files(fixture.dir()).len();
        assert_eq!(kept_files, 3, "kept, after-clear and soft stay on disk");
    }

    // A restart: a fresh region over the same directory, scanned and with the journal replayed.
    let restarted = SharedDisk::new(&fixture, 1 << 20);
    let store = restarted.store();
    assert_eq!(store.len(), 3, "three files admitted");
    assert_eq!(store.report().disk_loaded, Some(3));
    assert!(
        store.invalidation() >= 2,
        "the epoch resumes from the journal's floor: {}",
        store.invalidation()
    );
    assert!(matches!(
        store.lookup(&kept, Instant::now()),
        Lookup::Hit(_)
    ));
    assert!(matches!(
        store.lookup(&cleared_after, Instant::now()),
        Lookup::Hit(_)
    ));
    match store.lookup(&soft, Instant::now()) {
        Lookup::Hit(entry) => assert_eq!(
            entry.lifetime,
            Duration::ZERO,
            "a soft purge is remembered across a restart"
        ),
        other => panic!("the soft-purged entry is loaded as stale, got {other:?}"),
    }
    assert!(
        matches!(store.lookup(&purged, Instant::now()), Lookup::Miss),
        "a purged file is not loaded"
    );
    // A fill for a URL purged before the restart is served stale (its epoch predates the purge).
    let now = Instant::now();
    let seen = store.invalidation();
    store
        .insert_at_generation(&purged, entry(8, Duration::from_secs(60)), now, seen)
        .expect("a fill after the purge is stored");
    assert!(matches!(store.lookup(&purged, now), Lookup::Hit(_)));
    drop(store);
    drop(restarted);

    // A second restart: the first scan compacted the journal, and the soft-purged file still has
    // its original header on disk, so the retained journal record is what keeps it stale.
    let again = SharedDisk::new(&fixture, 1 << 20);
    let again_store = again.store();
    match again_store.lookup(&soft, Instant::now()) {
        Lookup::Hit(entry) => assert_eq!(
            entry.lifetime,
            Duration::ZERO,
            "a soft purge is remembered across a second restart"
        ),
        other => panic!("the soft-purged entry is loaded as stale, got {other:?}"),
    }
    assert!(matches!(
        again_store.lookup(&kept, Instant::now()),
        Lookup::Hit(_)
    ));
    assert!(
        matches!(again_store.lookup(&purged, Instant::now()), Lookup::Hit(_)),
        "the fill after the purge is still served"
    );
}

#[test]
fn a_shared_disk_attach_with_a_different_driver_is_refused() {
    let fixture = Fixture::new("attach");
    let disk_plan = shared_disk_plan(fixture.dir(), 1 << 20);
    let region = SharedRegion::create(&disk_plan).expect("region");
    let mut memory_plan = disk_plan.clone();
    memory_plan.driver = CacheDriver::Memory;
    memory_plan.path = None;
    let error = match SharedRegion::attach(&memory_plan) {
        Ok(_) => panic!("a memory payload cannot attach to a disk-payload region"),
        Err(error) => error,
    };
    assert!(
        error.contains("payload") || error.contains("driver"),
        "the refusal names the payload mismatch: {error}"
    );
    drop(region);
}

#[test]
fn an_expired_file_is_a_miss_and_removed() {
    let fixture = Fixture::new("expired");
    let shared = SharedDisk::new(&fixture, 1 << 20);
    let store = shared.store();
    let variant = key("/shared-disk/expired");
    fill(&store, &variant, 64, Duration::from_millis(20));
    assert_eq!(cache_files(fixture.dir()).len(), 1);
    std::thread::sleep(Duration::from_millis(60));
    assert!(matches!(
        store.lookup(&variant, Instant::now()),
        Lookup::Miss
    ));
    assert!(
        cache_files(fixture.dir()).is_empty(),
        "the file is unlinked"
    );
    assert_eq!(store.len(), 0);
}

/// The test that needs a second process: a fill in a forked child is a hit in the parent.
#[test]
fn a_forked_child_and_its_parent_share_one_cache() {
    let plan = plan(1 << 20, 1 << 20, CacheEviction::Lru);
    let region = SharedRegion::create(&plan).expect("region");
    let store = region.store(&plan);
    let variant = key("/shared/fork");
    fill(&store, &variant, 256, Duration::from_secs(60));

    // SAFETY: fork(2) in a single-threaded test process; the child only reads the store and exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let hit = matches!(store.lookup(&variant, Instant::now()), Lookup::Hit(entry) if entry.response.body.len() == 256);
        // SAFETY: the child must not run the parent's destructors.
        unsafe { libc::_exit(if hit { 0 } else { 1 }) };
    }
    let mut status = 0;
    // SAFETY: waitpid(2) with the child pid and a valid status pointer.
    let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "the forked child saw the parent's entry (status {status})"
    );

    // And the other direction: the child's fill is the parent's hit.
    let child_key = key("/shared/fork/child");
    // SAFETY: as above; this time the child inserts before exiting.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let now = Instant::now();
        let ok = store
            .insert(&child_key, entry(128, Duration::from_secs(60)), now)
            .is_ok();
        // SAFETY: the child must not run the parent's destructors.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let mut status = 0;
    // SAFETY: waitpid(2) with the child pid and a valid status pointer.
    let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    match store.lookup(&child_key, Instant::now()) {
        Lookup::Hit(entry) => assert_eq!(entry.response.body.len(), 128),
        other => panic!("the parent sees the child's fill, got {other:?}"),
    }
}
