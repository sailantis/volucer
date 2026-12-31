//! The disk driver: write, map, reload after a restart, and invalidation that survives one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};

use volucer_cache::{
    CachingMetadata, Entry, EntryTiming, KeyRequest, MethodClass, PrimaryKey, Store, UrlSelector,
    VariantKey, UNSTAMPED,
};
use volucer_core::cache::CachePoolPlan;
use volucer_core::config::{CacheDriver, CacheEviction};
use volucer_core::quantity::{ByteSize, TimeSpan};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "volucer-disk-{name}-{}-{}",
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

fn plan(fingerprint: u64, max_bytes: usize) -> CachePoolPlan {
    CachePoolPlan {
        name: "test".to_string(),
        driver: CacheDriver::Disk,
        scope: volucer_core::config::CacheScope::Worker,
        path: Some(PathBuf::from("cache")),
        max_bytes: ByteSize::from_bytes(max_bytes as u64),
        max_object_bytes: ByteSize::from_bytes(1 << 20),
        eviction: CacheEviction::Lru,
        fingerprint,
        lock_wait: TimeSpan::from_secs(1),
        shards: 1,
        sites: vec!["<default>".to_string()],
        shared: None,
        shared_epoch: false,
        epoch_refresh: TimeSpan::from_secs(1),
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
        rule: Some("html"),
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    VariantKey::build(&primary, &[], &NoHeaders)
}

fn entry(body: &[u8], lifetime: Duration) -> Entry {
    let now = std::time::SystemTime::now();
    Entry {
        response: volucer_cache::StoredResponse {
            status: 200,
            headers: vec![
                (
                    HeaderName::from_static("content-type"),
                    HeaderValue::from_static("text/plain"),
                ),
                (
                    HeaderName::from_static("etag"),
                    HeaderValue::from_static("\"v1\""),
                ),
            ],
            body: Bytes::copy_from_slice(body),
        },
        timing: EntryTiming {
            stored_at: Instant::now(),
            stored_wall: now,
            date: now,
            age_offset: Duration::ZERO,
            purged_at: None,
        },
        metadata: CachingMetadata::default(),
        lifetime,
        tags: vec!["page".to_string()],
        epoch: UNSTAMPED,
    }
}

fn wait_loaded(store: &Store) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.report().disk_loading != Some(false) {
        assert!(Instant::now() < deadline, "background scan did not finish");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_disk_entry_is_mapped_and_served_from_its_file() {
    let fixture = Fixture::new("roundtrip");
    let store = Store::open_disk(&plan(7, 1 << 20), fixture.dir().join("cache"))
        .expect("opens the directory");
    wait_loaded(&store);
    let variant = key("/hello");
    store
        .insert(
            &variant,
            entry(b"hello world", Duration::from_secs(60)),
            Instant::now(),
        )
        .expect("stores the entry");
    assert_eq!(store.len(), 1);
    let hit = store.lookup(&variant, Instant::now());
    let body = match hit {
        volucer_cache::Lookup::Hit(entry) => entry,
        volucer_cache::Lookup::Miss => panic!("the entry just stored must hit"),
    };
    assert_eq!(&body.response.body[..], b"hello world");
    assert_eq!(body.response.header("etag"), Some("\"v1\""));
    assert_eq!(body.tags, vec!["page".to_string()]);

    // The file exists on disk and its accounted size is the file length.
    let mut files = Vec::new();
    collect_cache_files(fixture.dir(), &mut files);
    assert_eq!(files.len(), 1, "one file per variant");
    let len = std::fs::metadata(&files[0]).expect("stat").len() as usize;
    assert_eq!(store.used_bytes(), len);
    assert_eq!(store.recount().bytes, len);
}

#[test]
fn a_restart_loads_entries_from_disk_without_losing_their_age() {
    let fixture = Fixture::new("restart");
    let root = fixture.dir().join("cache");
    let variant = key("/page");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        let mut fresh = entry(b"persisted", Duration::from_secs(120));
        fresh.epoch = UNSTAMPED;
        store
            .insert(&variant, fresh, Instant::now())
            .expect("stores");
    }
    // The store's Drop marks files keep, so the next open finds the entry.
    let reopened = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens");
    wait_loaded(&reopened);
    let hit = match reopened.lookup(&variant, Instant::now()) {
        volucer_cache::Lookup::Hit(entry) => entry,
        volucer_cache::Lookup::Miss => panic!("the persisted entry must load on restart"),
    };
    assert_eq!(&hit.response.body[..], b"persisted");
    assert_eq!(hit.response.header("content-type"), Some("text/plain"));
    assert!(hit.timing.age_offset < Duration::from_secs(5));
    assert_eq!(reopened.report().disk_loaded, Some(1));
}

#[test]
fn a_policy_fingerprint_mismatch_discards_the_file() {
    let fixture = Fixture::new("fingerprint");
    let root = fixture.dir().join("cache");
    let variant = key("/page");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        store
            .insert(
                &variant,
                entry(b"old-policy", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores");
    }
    let reopened = Store::open_disk(&plan(8, 1 << 20), root.clone()).expect("reopens");
    wait_loaded(&reopened);
    assert!(
        matches!(
            reopened.lookup(&variant, Instant::now()),
            volucer_cache::Lookup::Miss
        ),
        "an entry stored under another policy must not be served"
    );
    let mut files = Vec::new();
    collect_cache_files(&root, &mut files);
    assert!(files.is_empty(), "the mismatched file is removed");
}

#[test]
fn a_hard_purge_survives_a_restart() {
    let fixture = Fixture::new("purge");
    let root = fixture.dir().join("cache");
    let kept = key("/keep");
    let purged = key("/drop");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        store
            .insert(
                &kept,
                entry(b"keep", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores");
        store
            .insert(
                &purged,
                entry(b"drop", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores");
        let selector = UrlSelector::parse("/drop").expect("selector");
        assert_eq!(store.purge_matching(&selector), 1);
    }
    let reopened = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("reopens");
    wait_loaded(&reopened);
    assert!(
        matches!(
            reopened.lookup(&kept, Instant::now()),
            volucer_cache::Lookup::Hit(_)
        ),
        "the sibling survives"
    );
    assert!(
        matches!(
            reopened.lookup(&purged, Instant::now()),
            volucer_cache::Lookup::Miss
        ),
        "the purged entry must not come back after a restart"
    );
    drop(reopened);
    // A second restart exercises the compacted journal: the purge record must not have been
    // dropped while its file was still on disk.
    let again = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens again");
    wait_loaded(&again);
    assert!(
        matches!(
            again.lookup(&purged, Instant::now()),
            volucer_cache::Lookup::Miss
        ),
        "the purged entry must not come back after a second restart"
    );
    assert!(
        matches!(
            again.lookup(&kept, Instant::now()),
            volucer_cache::Lookup::Hit(_)
        ),
        "the sibling survives a second restart"
    );
}

#[test]
fn a_soft_purge_survives_a_restart_and_marks_the_entry_stale() {
    let fixture = Fixture::new("soft-purge");
    let root = fixture.dir().join("cache");
    let variant = key("/soft");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        let mut e = entry(b"soft", Duration::from_secs(120));
        e.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
        store.insert(&variant, e, Instant::now()).expect("stores");
        let selector = UrlSelector::parse("/soft").expect("selector");
        assert_eq!(store.expire_matching(&selector), 1);
    }
    let reopened = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("reopens");
    wait_loaded(&reopened);
    let hit = match reopened.lookup(&variant, Instant::now()) {
        volucer_cache::Lookup::Hit(entry) => entry,
        volucer_cache::Lookup::Miss => panic!("the soft-purged entry should remain loaded"),
    };
    assert!(
        hit.lifetime.is_zero(),
        "a soft purge must be remembered across a restart, or the entry becomes fresh again"
    );
    assert_eq!(&hit.response.body[..], b"soft");
    drop(reopened);
    // The file still carries its original header, so the journal record is what keeps it stale
    // across the second restart after the first scan compacted the journal.
    let again = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens again");
    wait_loaded(&again);
    let hit = match again.lookup(&variant, Instant::now()) {
        volucer_cache::Lookup::Hit(entry) => entry,
        volucer_cache::Lookup::Miss => {
            panic!("the soft-purged entry must survive a second restart")
        }
    };
    assert!(
        hit.lifetime.is_zero(),
        "a soft purge must be remembered across a second restart"
    );
}

#[test]
fn a_clear_leaves_nothing_for_a_restart() {
    let fixture = Fixture::new("clear");
    let root = fixture.dir().join("cache");
    let variant = key("/one");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        store
            .insert(
                &variant,
                entry(b"one", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores");
        let _ = store.clear();
    }
    let reopened = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens");
    wait_loaded(&reopened);
    assert!(reopened.is_empty(), "a clear must survive a restart");
    assert!(
        reopened.invalidation() >= 1,
        "the epoch resumes from the journal rather than from zero"
    );
}

#[test]
fn a_purge_record_does_not_drop_an_entry_written_later_under_the_same_epoch() {
    let fixture = Fixture::new("purge-order");
    let root = fixture.dir().join("cache");
    let sibling = key("/sibling");
    let purged = key("/purged");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        store
            .insert(
                &sibling,
                entry(b"sibling", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores sibling");
        store
            .insert(
                &purged,
                entry(b"purged", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores purged");
        let selector = UrlSelector::parse("/purged").expect("selector");
        assert_eq!(store.purge_matching(&selector), 1);
        // A fill that began after the purge is stamped with the same epoch and must survive.
        store
            .insert(
                &key("/after"),
                entry(b"after", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores after");
    }
    let reopened = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens");
    wait_loaded(&reopened);
    assert!(matches!(
        reopened.lookup(&sibling, Instant::now()),
        volucer_cache::Lookup::Hit(_)
    ));
    assert!(matches!(
        reopened.lookup(&key("/after"), Instant::now()),
        volucer_cache::Lookup::Hit(_)
    ));
    assert!(matches!(
        reopened.lookup(&purged, Instant::now()),
        volucer_cache::Lookup::Miss
    ));
}

#[test]
fn one_process_holds_the_directory_lock_exclusively() {
    let fixture = Fixture::new("lock");
    let root = fixture.dir().join("cache");
    let first = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("first process");
    wait_loaded(&first);
    let second = Store::open_disk(&plan(7, 1 << 20), root);
    assert!(
        second.is_err(),
        "a second store on the same directory must be refused while the first is open"
    );
}

#[test]
fn a_corrupt_file_is_removed_rather_than_served() {
    let fixture = Fixture::new("corrupt");
    let root = fixture.dir().join("cache");
    {
        let store = Store::open_disk(&plan(7, 1 << 20), root.clone()).expect("opens");
        wait_loaded(&store);
        store
            .insert(
                &key("/bad"),
                entry(b"bad", Duration::from_secs(120)),
                Instant::now(),
            )
            .expect("stores");
    }
    let mut files = Vec::new();
    collect_cache_files(&root, &mut files);
    let file = files.first().expect("one file");
    let mut bytes = std::fs::read(file).expect("read");
    // Corrupt the checksummed header, not the raw body, so the parser rejects it rather than
    // silently serving altered bytes.
    bytes[20] ^= 0xff;
    std::fs::write(file, &bytes).expect("write");
    let reopened = Store::open_disk(&plan(7, 1 << 20), root).expect("reopens");
    wait_loaded(&reopened);
    assert!(reopened.is_empty(), "a corrupt file is not served");
    assert_eq!(reopened.report().disk_corrupt, Some(1));
}

fn collect_cache_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_cache_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("cache") {
            out.push(path);
        }
    }
}
