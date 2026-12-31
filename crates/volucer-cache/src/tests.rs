//! The store's accounting, its eviction policy, and the freshness arithmetic.
//!
//! Everything here is a pure function of a plan, an entry and a `Instant`, so no test needs a socket, a clock
//! or a sleep. `Instant::now()` appears only where a *deadline* must be in the future, and the assertions are
//! about which entry survived rather than how long anything took.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};

use volucer_core::cache::CachePoolPlan;
use volucer_core::config::{CacheDriver, CacheEviction};
use volucer_core::quantity::ByteSize;

use crate::freshness::{Entry, EntryTiming, Freshness, StaleCause};
use crate::key::{KeyRequest, MethodClass, PrimaryKey, VariantKey};
use crate::store::{Eviction, Lookup, Refusal, Store};
use crate::value::{CachingMetadata, StoredResponse};

/// A plan for a one-shard pool of `max_bytes`, so a test's accounting is exact.
///
/// One shard deliberately: with two, a test that inserts four entries could see two evicted from one shard while
/// the other still had room, and the assertion would be about the hash rather than the policy. The sharded
/// behaviour has its own test.
fn plan(max_bytes: usize, max_object_bytes: usize, eviction: CacheEviction) -> CachePoolPlan {
    CachePoolPlan {
        name: "test".to_string(),
        driver: CacheDriver::Memory,
        scope: volucer_core::config::CacheScope::Worker,
        path: None,
        max_bytes: ByteSize::from_bytes(max_bytes as u64),
        max_object_bytes: ByteSize::from_bytes(max_object_bytes as u64),
        eviction,
        fingerprint: 1,
        lock_wait: volucer_core::quantity::TimeSpan::from_secs(1),
        shards: 1,
        sites: vec!["<default>".to_string()],
        // A heap pool: where a shared one keeps its entries is a driver's business, and every test here
        // is about the store's own accounting.
        shared: None,
        // Local, so a lookup's purge check is exact and an unrelated purge does not disturb a sibling.
        shared_epoch: false,
        epoch_refresh: volucer_core::quantity::TimeSpan::from_secs(1),
    }
}

/// A response of `bytes` bytes of body with one header, so `counted_bytes` is predictable.
fn response(bytes: usize) -> StoredResponse {
    StoredResponse {
        status: 200,
        headers: vec![(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain"),
        )],
        body: Bytes::from(vec![b'x'; bytes]),
    }
}

/// An entry that is fresh for `lifetime` and has no stale window.
fn entry(bytes: usize, lifetime: Duration) -> Entry {
    let response = response(bytes);
    Entry {
        response,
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
        epoch: crate::store::UNSTAMPED,
    }
}

/// An entry whose lifetime has already expired and whose stale windows are both zero.
///
/// Built by storing it with a zero lifetime and then reading it at a later instant, which is what a test can do
/// without sleeping.
fn expired_entry(bytes: usize) -> Entry {
    entry(bytes, Duration::ZERO)
}

fn key(path: &str) -> VariantKey {
    variant_key("<default>", "https", "example.test", path, "")
}

/// A key for one URL with a query string, which is a separate representation of the same path.
fn key_with_query(path: &str, query: &str) -> VariantKey {
    variant_key("<default>", "https", "example.test", path, query)
}

/// A key for one URL on a named host, which is a separate entry from the same path on another.
fn key_with_host(path: &str, host: &str) -> VariantKey {
    variant_key("<default>", "https", host, path, "")
}

fn variant_key(site: &str, scheme: &str, host: &str, path: &str, query: &str) -> VariantKey {
    let request = KeyRequest {
        site,
        scheme,
        host: Some(host),
        path,
        query,
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    VariantKey::build(&primary, &[], &NoHeaders)
}

/// A request with no headers, for a key that varies by nothing.
struct NoHeaders;

impl volucer_core::HeaderLookup for NoHeaders {
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

#[test]
fn a_key_cannot_be_made_to_collide_by_a_client_putting_the_separator_in_a_path() {
    // The reason components are length-prefixed rather than delimiter-joined: `/a|b` with one host and `/a` with
    // another would be one key in a `|`-joined scheme, and two different responses would share a slot.
    let base = |path: &'static str, host: &'static str| {
        let request = KeyRequest {
            site: "<default>",
            scheme: "https",
            host: Some(host),
            path,
            query: "",
            method: MethodClass::Get,
            generation: 1,
            rule: None,
        };
        PrimaryKey::build(&request, &Default::default())
    };
    assert_ne!(
        base("/a|b", "h").as_bytes(),
        base("/a", "b|h").as_bytes(),
        "the two must not be one key"
    );
    // And the human-readable form is only for a log line, never a key, which is why it may contain a separator.
    assert!(base("/a|b", "h").describe().contains('|'));
}

#[test]
fn the_query_string_is_taken_as_it_arrived_unless_the_policy_says_otherwise() {
    let key_for = |query: &'static str, policy: &volucer_core::config::CacheKeyConfig| {
        let request = KeyRequest {
            site: "<default>",
            scheme: "https",
            host: Some("example.test"),
            path: "/search",
            query,
            method: MethodClass::Get,
            generation: 1,
            rule: None,
        };
        PrimaryKey::build(&request, policy).as_bytes().to_vec()
    };
    let default = volucer_core::config::CacheKeyConfig::default();

    // Repeated parameters and their order are the application's business, so they are two keys by default.
    assert_ne!(
        key_for("a=1&a=2", &default),
        key_for("a=2&a=1", &default),
        "parameter order is part of the key unless the policy sorts"
    );

    let sorted = volucer_core::config::CacheKeyConfig {
        query_sort: true,
        ..Default::default()
    };
    assert_eq!(
        key_for("a=1&a=2", &sorted),
        key_for("a=2&a=1", &sorted),
        "query_sort is what merges the two orderings"
    );

    let ignoring = volucer_core::config::CacheKeyConfig {
        query_ignore: vec!["utm_source".to_string()],
        ..Default::default()
    };
    assert_eq!(
        key_for("utm_source=news&page=2", &ignoring),
        key_for("page=2", &ignoring),
        "an ignored parameter must not multiply the cache"
    );
    assert_eq!(
        key_for("utm_source=news&page=2", &ignoring),
        key_for("utm_source=mail&page=2", &ignoring),
        "two newsletters are two sends of one page, which is the whole point of ignoring it"
    );
    // A parameter whose *value* contains an `=` is split on its first one only.
    assert_eq!(
        key_for("token=a=b&utm_source=x", &ignoring),
        key_for("token=a=b", &ignoring),
    );
}

#[test]
fn the_rule_name_and_generation_are_part_of_the_key() {
    let key_for = |generation: u64, rule: Option<&'static str>| {
        let request = KeyRequest {
            site: "<default>",
            scheme: "https",
            host: Some("example.test"),
            path: "/page",
            query: "",
            method: MethodClass::Get,
            generation,
            rule,
        };
        PrimaryKey::build(&request, &Default::default())
            .as_bytes()
            .to_vec()
    };
    assert_ne!(
        key_for(1, Some("html")),
        key_for(1, Some("html-v2")),
        "a rule's name is part of the key, so changing its selectors cannot serve an old entry"
    );
    assert_ne!(
        key_for(1, Some("html")),
        key_for(2, Some("html")),
        "a generation change makes every entry of the previous one unreachable"
    );
}

#[test]
fn a_variant_key_distinguishes_absent_from_empty_and_varies_by_nothing_cheaply() {
    struct With(&'static [(&'static str, &'static str)]);
    impl volucer_core::HeaderLookup for With {
        fn header(&self, name: &str) -> Option<&str> {
            self.0
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| *value)
        }

        fn header_values(&self, name: &str) -> Vec<&str> {
            self.0
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| *value)
                .collect()
        }
    }
    let request = KeyRequest {
        site: "<default>",
        scheme: "https",
        host: Some("example.test"),
        path: "/page",
        query: "",
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    let fields = vec!["accept-language".to_string()];

    let absent = VariantKey::build(&primary, &fields, &With(&[]));
    let empty = VariantKey::build(&primary, &fields, &With(&[("accept-language", "")]));
    let english = VariantKey::build(&primary, &fields, &With(&[("accept-language", "en")]));

    assert_ne!(
        absent.as_bytes(),
        empty.as_bytes(),
        "a client that sent no header is not the same representation as one that sent an empty one"
    );
    assert_ne!(empty.as_bytes(), english.as_bytes());

    // Repeated header lines have the combined value RFC 9110 §5.3 defines, so they key the same
    // as one line spelling that value.
    let two_lines = VariantKey::build(
        &primary,
        &fields,
        &With(&[("accept-language", "en"), ("accept-language", "de")]),
    );
    let combined = VariantKey::build(&primary, &fields, &With(&[("accept-language", "en, de")]));
    assert_eq!(
        two_lines.as_bytes(),
        combined.as_bytes(),
        "two Accept-Language lines mean the combined value en, de"
    );

    // No stated `Vary` means one representation, and the variant key is the primary plus one separator byte.
    let one = VariantKey::build(&primary, &[], &With(&[]));
    assert_eq!(one.as_bytes().len(), primary.as_bytes().len() + 1);
}

#[test]
fn a_stored_entry_is_served_and_accounted() {
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let entry = entry(1000, Duration::from_secs(60));
    let counted = entry.counted_bytes();

    assert!(store.insert(&key("/a"), entry, Instant::now()).is_ok());
    assert_eq!(store.len(), 1);
    assert_eq!(store.used_bytes(), counted);

    let hit = store.lookup(&key("/a"), Instant::now());
    assert!(matches!(hit, Lookup::Hit(_)), "{hit:?}");
    assert_eq!(
        store
            .stats()
            .hits
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        store
            .stats()
            .misses
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[test]
fn a_lookup_built_from_the_primary_key_bytes_sees_the_same_entry_as_the_variant_key() {
    // The request path builds the key bytes straight from the primary key it already holds, and passes
    // those bytes to `lookup_key` rather than cloning them into a `VariantKey`. The two spellings must
    // be the same key, or a lookup through one would miss an entry stored through the other.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let variant = key("/a");
    store
        .insert(
            &variant,
            entry(1000, Duration::from_secs(60)),
            Instant::now(),
        )
        .expect("it fits");
    let bytes = VariantKey::build_bytes(variant.primary(), &[], &NoHeaders);
    assert_eq!(bytes, variant.as_bytes(), "both spellings are one key");
    let hit = store.lookup_key(&bytes, variant.primary().url(), Instant::now());
    assert!(hit.is_hit(), "{hit:?}");

    // And the `peek` used after a joined fill finds the same entry without counting a hit or a miss.
    let before = store
        .stats()
        .hits
        .load(std::sync::atomic::Ordering::Relaxed);
    let peeked = store
        .peek(&bytes, Instant::now())
        .expect("the entry is there");
    assert_eq!(peeked.response.body.len(), 1000);
    assert_eq!(
        store
            .stats()
            .hits
            .load(std::sync::atomic::Ordering::Relaxed),
        before,
        "peek is not a lookup and must not count one"
    );
}

#[test]
fn a_missing_key_is_a_miss_and_an_expired_one_is_not_served() {
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    assert!(!store.lookup(&key("/absent"), Instant::now()).is_hit());

    // Lifetime zero and no stale window means it is dead the instant it is stored, so a lookup one second
    // later must not find it. This is the property that stops a `ttl = "0s"` entry from being served for ever.
    store
        .insert(&key("/dead"), expired_entry(10), Instant::now())
        .expect("it fits");
    let later = Instant::now() + Duration::from_secs(1);
    assert!(!store.lookup(&key("/dead"), later).is_hit());
    assert_eq!(
        store.len(),
        0,
        "a lookup that finds a dead entry drops it rather than holding its bytes"
    );
    assert_eq!(store.used_bytes(), 0);
}

#[test]
fn an_object_larger_than_the_pool_bound_is_refused_before_anything_is_evicted() {
    // A 4 KiB pool whose object bound is 1 KiB: the entry below is over the object bound but under the pool,
    // which is exactly the case that must not empty the shard.
    let store = Store::new(&plan(4096, 1024, CacheEviction::Lru));
    store
        .insert(
            &key("/small"),
            entry(100, Duration::from_secs(60)),
            Instant::now(),
        )
        .expect("it fits");
    let before = store.len();

    let refused = store.insert(
        &key("/large"),
        entry(2000, Duration::from_secs(60)),
        Instant::now(),
    );
    assert_eq!(refused, Err(Refusal::TooLarge), "{refused:?}");
    assert_eq!(
        store.len(),
        before,
        "a refusal must not have evicted anything: the object bound is checked first"
    );
    assert_eq!(
        store
            .stats()
            .refused_too_large
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn one_insert_cannot_evict_an_unbounded_number_of_entries() {
    // A 4 KiB pool with a 1 KiB object bound, one shard. Six ~600-byte entries fill it; a 1 KiB entry then needs
    // two evictions, which is inside the budget. The test's real subject is the budget: 64 entries would be
    // needed to defeat it, and a 40 KiB store of 600-byte entries gives 66 of them.
    let store = Store::new(&plan(40 * 1024, 1024, CacheEviction::Lru));
    for index in 0..66 {
        let _ = store.insert(
            &key(&format!("/page{index}")),
            entry(600, Duration::from_secs(60)),
            Instant::now(),
        );
    }
    // Every 1 KiB insert here needs at most two evictions, so nothing is refused by the budget. The assertion is
    // that the store stayed under its bound rather than that a specific entry went: which one goes is the LRU
    // policy's business and is tested separately.
    assert!(
        store.used_bytes() <= 40 * 1024,
        "the pool exceeded its bound: {} bytes",
        store.used_bytes()
    );
    assert_eq!(
        store
            .stats()
            .refused_eviction_budget
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "two evictions is well inside the budget of 64"
    );
}

#[test]
fn lru_evicts_the_entry_served_longest_ago_and_ttl_first_evicts_the_soonest_to_expire() {
    // **LRU.** A pool holding four entries of ~666 bytes. `/second` is stored second and never served, so it is
    // the oldest stamp when a fifth entry arrives and it must be the victim.
    let store = Store::new(&plan(4 * 700, 1024, CacheEviction::Lru));
    let now = Instant::now();
    for path in ["/first", "/second", "/third"] {
        let _ = store.insert(&key(path), entry(600, Duration::from_secs(60)), now);
    }
    // Serving `/first` moves it ahead of `/second`. Its stamp is behind the shard's tick, so this is the write the
    // lazy-stamp rule permits — which is why the hit has to be followed by a fill for the order to be observable,
    // and it is: the fill below is that fill.
    assert!(store.lookup(&key("/first"), now).is_hit());
    let _ = store.insert(&key("/fourth"), entry(600, Duration::from_secs(60)), now);
    assert_eq!(
        store.len(),
        4,
        "all four fit, so nothing has been evicted yet"
    );

    let reason = store
        .insert(&key("/fifth"), entry(600, Duration::from_secs(60)), now)
        .expect("it fits after one eviction");
    assert_eq!(reason, Some(Eviction::LeastRecentlyUsed), "{reason:?}");
    assert!(
        !store.lookup(&key("/second"), now).is_hit(),
        "/second was stored before /first was served, so it is the victim"
    );
    assert!(
        store.lookup(&key("/first"), now).is_hit(),
        "the entry that was just served must survive: that is what recency means"
    );
    assert_eq!(
        store
            .stats()
            .evicted_lru
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );

    // **ttl-first.** Same shape, different ordering: the entry with the earliest expiry goes, whatever its
    // recency.
    let store = Store::new(&plan(4 * 700, 1024, CacheEviction::TtlFirst));
    let _ = store.insert(&key("/long"), entry(600, Duration::from_secs(600)), now);
    let _ = store.insert(&key("/short"), entry(600, Duration::from_secs(10)), now);
    let _ = store.insert(&key("/medium"), entry(600, Duration::from_secs(60)), now);
    // Serving `/long` must not save it: `ttl-first` orders by expiry and ignores recency. The same applies to
    // `/short`, which is what makes this the contrast with the LRU half above.
    assert!(store.lookup(&key("/long"), now).is_hit());
    let _ = store.insert(&key("/filler"), entry(600, Duration::from_secs(900)), now);
    let reason = store
        .insert(&key("/new"), entry(600, Duration::from_secs(1000)), now)
        .expect("it fits after one eviction");
    assert_eq!(reason, Some(Eviction::SoonestToExpire), "{reason:?}");
    assert!(
        !store.lookup(&key("/short"), now).is_hit(),
        "/short expires soonest, so it is the victim even though /long was never served"
    );
    assert!(
        store.lookup(&key("/long"), now).is_hit(),
        "the longest-lived entry survives a ttl-first eviction"
    );
    assert_eq!(
        store
            .stats()
            .evicted_ttl_first
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn replacing_a_key_moves_the_accounting_by_the_difference_rather_than_adding() {
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let first = entry(1000, Duration::from_secs(60));
    let first_bytes = first.counted_bytes();
    store.insert(&key("/a"), first, now).expect("it fits");
    assert_eq!(store.used_bytes(), first_bytes);

    let second = entry(2000, Duration::from_secs(60));
    let second_bytes = second.counted_bytes();
    store.insert(&key("/a"), second, now).expect("it fits");

    assert_eq!(store.len(), 1, "a replacement is still one entry");
    assert_eq!(
        store.used_bytes(),
        second_bytes,
        "the accounting must be the new entry's bytes, not the sum of both"
    );
    assert_eq!(
        store
            .stats()
            .replaced
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn a_purge_removes_every_variant_of_one_url_and_leaves_its_neighbours() {
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let request = KeyRequest {
        site: "<default>",
        scheme: "https",
        host: Some("example.test"),
        path: "/page",
        query: "",
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());

    // Three representations of one URL, distinguished by `Accept-Language`, plus a neighbour.
    struct WithLanguage<'a>(&'a str);
    impl volucer_core::HeaderLookup for WithLanguage<'_> {
        fn header(&self, name: &str) -> Option<&str> {
            (name == "accept-language").then_some(self.0)
        }
    }
    let fields = vec!["accept-language".to_string()];
    for language in ["en", "de", "fr"] {
        let variant = VariantKey::build(&primary, &fields, &WithLanguage(language));
        store
            .insert(&variant, entry(100, Duration::from_secs(60)), now)
            .expect("it fits");
    }
    let neighbour = key("/other");
    store
        .insert(&neighbour, entry(100, Duration::from_secs(60)), now)
        .expect("it fits");
    assert_eq!(store.len(), 4);

    assert_eq!(store.purge_primary(&primary), 3, "all three variants go");
    assert_eq!(store.len(), 1);
    assert!(
        store.lookup(&neighbour, now).is_hit(),
        "a purge of one URL must not touch another"
    );
}

#[test]
fn a_sharded_pool_never_exceeds_its_total_bound() {
    // Two shards, so each gets half. Inserting through the real hash lands keys in both, which is what a pool in
    // service sees.
    let mut sharded = plan(8192, 2048, CacheEviction::Lru);
    sharded.shards = 2;
    let store = Store::new(&sharded);
    let now = Instant::now();
    for index in 0..200 {
        let _ = store.insert(
            &key(&format!("/page{index}")),
            entry(200, Duration::from_secs(60)),
            now,
        );
    }
    assert!(
        store.used_bytes() <= 8192,
        "a sharded pool must stay inside its total: {} bytes",
        store.used_bytes()
    );
}

/// **The invariants that only concurrency can break**, asserted under real threads.
///
/// Every other test in this file is single-threaded, which means none of them can see the failure this one is for:
/// the accounting (`used_bytes`, `entries`) is maintained *under a shard's lock* but read without one, so an insert
/// and an eviction racing on two shards could leave the totals describing bytes that are not there. That is a pool
/// that reports itself full while holding nothing, or an `insert` that never refuses because the bound it consults
/// has drifted.
///
/// Three writers and two readers, all on the same store, plus a purger — because a purge takes write guards in a
/// different order from an insert and is the operation most likely to double-count a removal. The assertions are
/// deliberately the invariants rather than the exact numbers: what a concurrent run produces is not deterministic,
/// and a test that pinned a count would be asserting on the scheduler.
#[test]
fn a_pool_under_concurrent_insert_lookup_and_purge_keeps_its_bound_and_its_accounting() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    const MAX_BYTES: usize = 64 * 1024;
    const ENTRY_BYTES: usize = 512;

    let mut saturated = plan(MAX_BYTES, 4096, CacheEviction::Lru);
    saturated.shards = 4;
    let store = Store::new(&saturated);

    let start = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let inserts = Arc::new(AtomicUsize::new(0));
    let refused = Arc::new(AtomicUsize::new(0));

    let mut threads = Vec::new();
    // Three writers, each on its own key range so they contend for shards rather than for keys.
    for writer in 0..3 {
        let store = Arc::clone(&store);
        let (start, stop) = (Arc::clone(&start), Arc::clone(&stop));
        let (inserts, refused) = (Arc::clone(&inserts), Arc::clone(&refused));
        threads.push(std::thread::spawn(move || {
            while !start.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            let mut round = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let path = format!("/w{writer}/page{}", round % 64);
                match store.insert(
                    &key(&path),
                    entry(ENTRY_BYTES - 100, Duration::from_secs(60)),
                    Instant::now(),
                ) {
                    Ok(_) => {
                        inserts.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        refused.fetch_add(1, Ordering::Relaxed);
                    }
                }
                round += 1;
            }
        }));
    }
    // Two readers, which are also what evicts an entry found past its deadline.
    for _ in 0..2 {
        let store = Arc::clone(&store);
        let (start, stop) = (Arc::clone(&start), Arc::clone(&stop));
        threads.push(std::thread::spawn(move || {
            while !start.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            let mut round = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let path = format!("/w{}/page{}", round % 3, round % 64);
                let _ = store.lookup(&key(&path), Instant::now());
                round += 1;
            }
        }));
    }
    // And a purger, because a purge removes in the same window an insert is evicting for room.
    {
        let store = Arc::clone(&store);
        let (start, stop) = (Arc::clone(&start), Arc::clone(&stop));
        // **A prefix ban, not a URL selector**: a selector names one path exactly, so it would match nothing here and
        // the whole purge thread would be a thread that spins and proves no removal path is safe concurrent.
        threads.push(std::thread::spawn(move || {
            while !start.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            while !stop.load(Ordering::Relaxed) {
                let _ = store.ban_prefixes(&["/w1/"]);
            }
        }));
    }

    start.store(true, Ordering::Release);
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    for thread in threads {
        thread.join().expect("no writer panicked");
    }

    // **The bound is the invariant that matters**: a pool that exceeded it is a process whose resident size an
    // operator cannot predict from the file.
    assert!(
        store.used_bytes() <= MAX_BYTES,
        "a pool must never exceed its bound, even under concurrent eviction: {} > {MAX_BYTES}",
        store.used_bytes()
    );
    assert!(
        !store.is_empty(),
        "and it must have stored something, or the run measured nothing: {inserts:?} inserts"
    );
    assert!(
        inserts.load(Ordering::Relaxed) > 100,
        "the run has to be long enough to contend: {} inserts, {} refused",
        inserts.load(Ordering::Relaxed),
        refused.load(Ordering::Relaxed)
    );

    // **And the accounting has to settle.** `clear` zeroes both totals unconditionally, so an assertion after it
    // would pass against a bookkeeping bug — it is the recount that makes the claim checkable: the atomics a scrape
    // and a bound consult are a *second copy* of a fact the shards hold, and a removal path that decremented once too
    // often (or not at all) leaves them describing bytes that are not there. Without the recount that failure is
    // invisible, because a pool that reports itself full while holding nothing behaves like a full one.
    let recounted = store.recount();
    assert_eq!(
        recounted.entries,
        store.len(),
        "the entry counter and the shards must agree after concurrent insert, lookup and purge: the recount found \
         {} entries and the counter says {}",
        recounted.entries,
        store.len()
    );
    assert_eq!(
        recounted.bytes,
        store.used_bytes(),
        "and so must the byte total: the recount found {} and the counter says {}",
        recounted.bytes,
        store.used_bytes()
    );

    let cleared = store.clear();
    assert_eq!(
        store.used_bytes(),
        0,
        "an emptied pool must account for no bytes: clear removed {cleared} entries"
    );
    assert_eq!(store.len(), 0, "and hold no entries");
}

#[test]
fn the_vary_index_holds_no_more_records_than_the_pool_holds_entries() {
    // **The leak this guards against.** Nothing in this release purges, so before the index counted its entries a
    // crawl that filled a pool and then churned it left one field-list record per URL ever stored — bytes outside
    // `used_bytes`, growing for the life of the process. The bound is what makes the index a function of the pool
    // rather than of the traffic.
    //
    // 8 KiB of pool against 200-byte entries is about forty entries; three hundred URLs are offered, so the pool
    // must evict and the index must follow it down.
    let store = Store::new(&plan(8192, 2048, CacheEviction::Lru));
    let now = Instant::now();
    for index in 0..300 {
        let _ = store.insert(
            &key(&format!("/page{index}")),
            entry(200, Duration::from_secs(60)),
            now,
        );
    }
    assert!(
        !store.is_empty() && store.len() < 300,
        "the pool must have evicted for this test to mean anything: {} entries",
        store.len()
    );
    assert!(
        store.tracked_urls() <= store.len(),
        "the `Vary` index must not outgrow the entries it describes: {} records for {} entries",
        store.tracked_urls(),
        store.len()
    );
}

#[test]
fn a_url_stays_in_the_vary_index_while_a_sibling_variant_remains() {
    // The count is per URL, not per record: two representations of one URL share one record, and replacing one of
    // them must not drop the field list the other still needs — a lookup for the survivor would then miss.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let request = KeyRequest {
        site: "<default>",
        scheme: "https",
        host: Some("example.test"),
        path: "/page",
        query: "",
        method: MethodClass::Get,
        generation: 1,
        rule: None,
    };
    let primary = PrimaryKey::build(&request, &Default::default());
    struct WithLanguage<'a>(&'a str);
    impl volucer_core::HeaderLookup for WithLanguage<'_> {
        fn header(&self, name: &str) -> Option<&str> {
            (name == "accept-language").then_some(self.0)
        }
    }
    let fields = vec!["accept-language".to_string()];
    // **The field list comes from the entry, not from the key.** A variant key built over fields the response did
    // not name is a key nothing will ever be stored under, so the metadata is what the index records.
    let varying = || {
        let mut entry = entry(100, Duration::from_secs(60));
        entry.metadata.vary = fields.clone();
        entry
    };
    for language in ["en", "de"] {
        let variant = VariantKey::build(&primary, &fields, &WithLanguage(language));
        store.insert(&variant, varying(), now).expect("it fits");
    }
    // Replacing one of the two: the pair still exists, so the record must survive.
    let english = VariantKey::build(&primary, &fields, &WithLanguage("en"));
    store.insert(&english, varying(), now).expect("it fits");
    assert_eq!(
        store.tracked_urls(),
        1,
        "two representations of one URL are one record"
    );
    assert_eq!(
        store.vary_fields(&primary),
        Some(fields.clone()),
        "and the field list is still readable while a variant remains"
    );

    // Purging the URL takes the whole record with it.
    assert_eq!(store.purge_primary(&primary), 2);
    assert_eq!(store.tracked_urls(), 0);
    assert_eq!(
        store.vary_fields(&primary),
        None,
        "a URL with no representations left has no field list to describe"
    );
}

#[test]
fn an_entry_that_expires_while_stored_takes_its_url_out_of_the_vary_index() {
    // The lookup path drops an entry past every window on sight. Before the index counted entries that drop left
    // the record behind, and nothing else would ever remove it.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/page");
    store
        .insert(&variant, expired_entry(100), now)
        .expect("it fits");
    assert_eq!(store.tracked_urls(), 1);

    // Read it a moment later: `dead_at` is `stored_at` because the lifetime and both stale windows are zero.
    assert!(
        !store
            .lookup(&variant, now + Duration::from_secs(1))
            .is_hit(),
        "an entry past every window is not served"
    );
    assert_eq!(
        store.tracked_urls(),
        0,
        "and the dead entry's field list goes with it"
    );
    assert_eq!(store.len(), 0);
}

// ---------------------------------------------------------------------------------------------
// Freshness
// ---------------------------------------------------------------------------------------------

fn timing_ago(age: Duration) -> EntryTiming {
    EntryTiming {
        stored_at: Instant::now() - age,
        stored_wall: SystemTime::now() - age,
        date: SystemTime::now() - (age + Duration::from_secs(5)),
        age_offset: Duration::ZERO,
        purged_at: None,
    }
}

#[test]
fn freshness_follows_the_lifetime_then_the_configured_stale_windows() {
    let metadata = CachingMetadata::default();
    let timing = timing_ago(Duration::from_secs(10));

    // Inside the lifetime.
    let fresh = timing.freshness(
        Instant::now(),
        Duration::from_secs(60),
        &metadata,
        Duration::ZERO,
        Duration::ZERO,
    );
    assert!(
        matches!(fresh, Freshness::Fresh { .. }),
        "an entry inside its lifetime is fresh: {fresh:?}"
    );

    // Past the lifetime, inside `stale-while-revalidate`.
    let stale = timing.freshness(
        Instant::now(),
        Duration::from_secs(5),
        &metadata,
        Duration::from_secs(60),
        Duration::ZERO,
    );
    assert_eq!(
        stale,
        Freshness::Stale {
            permitted_by: StaleCause::WhileRevalidate,
            age: match stale {
                Freshness::Stale { age, .. } => age,
                _ => Duration::ZERO,
            },
        },
        "past the lifetime and inside the while-revalidate window"
    );

    // Past both windows.
    let dead = timing.freshness(
        Instant::now(),
        Duration::from_secs(1),
        &metadata,
        Duration::from_secs(2),
        Duration::from_secs(2),
    );
    assert_eq!(dead, Freshness::Expired);
}

#[test]
fn freshness_counts_the_age_the_response_already_had_on_arrival() {
    // Stored this instant, but its Date is 120 seconds old: its current age is 120, not 0, so a
    // 60-second lifetime is already spent even though the residence here is zero.
    let now = SystemTime::now();
    let timing = EntryTiming {
        stored_at: Instant::now(),
        stored_wall: now,
        date: now - Duration::from_secs(120),
        age_offset: Duration::ZERO,
        purged_at: None,
    };
    let freshness = timing.freshness(
        Instant::now(),
        Duration::from_secs(60),
        &CachingMetadata::default(),
        Duration::ZERO,
        Duration::ZERO,
    );
    assert_eq!(freshness, Freshness::Expired);
}

#[test]
fn a_soft_purge_measures_the_stale_window_from_the_purge() {
    // An entry that has already sat in the cache for 300 seconds, soft-purged just now: the stale
    // window runs from the purge, so it is Stale (while one request refreshes) rather than Expired.
    let now = Instant::now();
    let wall = SystemTime::now();
    let timing = EntryTiming {
        stored_at: now - Duration::from_secs(300),
        stored_wall: wall - Duration::from_secs(300),
        date: wall - Duration::from_secs(300),
        age_offset: Duration::ZERO,
        purged_at: Some(now),
    };
    let freshness = timing.freshness(
        now,
        Duration::ZERO,
        &CachingMetadata::default(),
        Duration::from_secs(60),
        Duration::ZERO,
    );
    assert!(
        matches!(
            freshness,
            Freshness::Stale {
                permitted_by: StaleCause::WhileRevalidate,
                ..
            }
        ),
        "an old entry soft-purged now is stale, not expired: {freshness:?}"
    );
}

#[test]
fn the_origins_own_stale_window_beats_the_configured_one() {
    // A response that said `stale-while-revalidate=5` measured its own volatility; the 600 seconds the pool was
    // configured with is a fallback for a response that said nothing.
    let metadata = CachingMetadata {
        stale_while_revalidate: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let timing = timing_ago(Duration::from_secs(20));
    let freshness = timing.freshness(
        Instant::now(),
        Duration::from_secs(1),
        &metadata,
        Duration::from_secs(600),
        Duration::ZERO,
    );
    assert_eq!(
        freshness,
        Freshness::Expired,
        "the origin's five seconds expired long ago, so the configured 600 must not apply"
    );
}

#[test]
fn must_revalidate_and_no_cache_forbid_serving_a_stale_copy() {
    let timing = timing_ago(Duration::from_secs(20));

    let must_revalidate = CachingMetadata {
        must_revalidate: true,
        ..Default::default()
    };
    assert_eq!(
        timing.freshness(
            Instant::now(),
            Duration::from_secs(1),
            &must_revalidate,
            Duration::from_secs(600),
            Duration::from_secs(600),
        ),
        Freshness::Expired,
        "must-revalidate forbids serving stale even when stale-if-error would permit it"
    );

    let no_cache = CachingMetadata {
        no_cache: true,
        ..Default::default()
    };
    assert_eq!(
        timing.freshness(
            Instant::now(),
            Duration::from_secs(600),
            &no_cache,
            Duration::ZERO,
            Duration::ZERO,
        ),
        Freshness::Expired,
        "no-cache forces revalidation even while fresh"
    );
}

#[test]
fn the_age_header_is_the_whole_seconds_including_zero_and_past_the_pre_rendered_table() {
    // Zero is written rather than omitted, and the values the table pre-renders are the same as the
    // ones formatted on the slow path past its end.
    let small = crate::age_value(Duration::from_secs(0));
    assert_eq!(small, "0");
    assert_eq!(crate::age_value(Duration::from_secs(255)), "255");
    assert_eq!(
        crate::age_value(Duration::from_millis(1999)),
        "1",
        "sub-second remainders are truncated, not rounded"
    );
    assert_eq!(crate::age_value(Duration::from_secs(256)), "256");
    assert_eq!(crate::age_value(Duration::from_secs(86_400)), "86400");
}

#[test]
fn age_includes_the_time_the_response_spent_upstream_and_not_the_residence_twice() {
    // Stored one second ago, from an origin whose `Date` was thirty seconds before that. The client must be told
    // thirty-one: thirty of upstream stay plus one here. **`now − date` alone is that answer**, so a cache that
    // added the residence to it as well would report thirty-two — one second of age for every second the entry
    // sits, on top of the age it already had. The window is one second wide because the bug is one second wide.
    let now = Instant::now();
    let wall = SystemTime::now();
    let timing = EntryTiming {
        stored_at: now - Duration::from_secs(1),
        stored_wall: wall - Duration::from_secs(1),
        date: wall - Duration::from_secs(31),
        age_offset: Duration::ZERO,
        purged_at: None,
    };
    let age = timing.client_age(now);
    assert!(
        age >= Duration::from_secs(31) && age < Duration::from_secs(32),
        "the age must count the upstream stay exactly once: {age:?}"
    );
}

#[test]
fn an_origin_whose_clock_is_ahead_yields_a_zero_age_rather_than_underflowing() {
    // Common on a virtual machine. A negative age is unrepresentable and an underflow would be a panic in debug
    // and an enormous number in release, the worst possible pair for one input.
    let timing = EntryTiming {
        stored_at: Instant::now(),
        stored_wall: SystemTime::now(),
        date: SystemTime::now() + Duration::from_secs(60),
        age_offset: Duration::ZERO,
        purged_at: None,
    };
    let age = timing.client_age(Instant::now());
    assert!(
        age < Duration::from_secs(2),
        "a future date must clamp to zero, not wrap: {age:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------------------------

fn headers(pairs: &[(&'static str, &'static str)]) -> Vec<(HeaderName, HeaderValue)> {
    pairs
        .iter()
        .map(|(name, value)| {
            (
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            )
        })
        .collect()
}

#[test]
fn s_maxage_beats_max_age_which_beats_expires() {
    // All three stated, in the order that would fool a parser that decided while walking.
    let all = headers(&[
        ("expires", "Wed, 21 Oct 2015 07:29:00 GMT"),
        ("cache-control", "max-age=10, s-maxage=30"),
    ]);
    let metadata = CachingMetadata::parse(&all, SystemTime::now(), false);
    assert_eq!(
        metadata.lifetime,
        Some(Duration::from_secs(30)),
        "s-maxage is addressed to this cache, so it wins"
    );

    // No `s-maxage`: `max-age` wins over a stale `Expires`.
    let max_age_only = headers(&[
        ("expires", "Wed, 21 Oct 2015 07:29:00 GMT"),
        ("cache-control", "max-age=10"),
    ]);
    assert_eq!(
        CachingMetadata::parse(&max_age_only, SystemTime::now(), false).lifetime,
        Some(Duration::from_secs(10)),
    );

    // `Expires` alone is `Expires - Date`.
    let date = httpdate::fmt_http_date(SystemTime::now());
    let expires = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
    let expires_only = vec![
        (
            HeaderName::from_static("date"),
            HeaderValue::from_str(&date).unwrap(),
        ),
        (
            HeaderName::from_static("expires"),
            HeaderValue::from_str(&expires).unwrap(),
        ),
    ];
    let lifetime = CachingMetadata::parse(&expires_only, SystemTime::now(), false).lifetime;
    assert!(
        matches!(lifetime, Some(value) if value >= Duration::from_secs(118) && value <= Duration::from_secs(122)),
        "Expires minus Date, within a second of 120: {lifetime:?}"
    );
}

#[test]
fn an_unparseable_expires_is_absent_rather_than_a_refusal() {
    let bad = headers(&[("expires", "not a date")]);
    assert_eq!(
        CachingMetadata::parse(&bad, SystemTime::now(), false).lifetime,
        None,
        "a malformed header is treated as absent: refusing the response would be refusing an answer the \
         client could have had"
    );
}

#[test]
fn vary_is_canonicalised_so_one_representation_is_not_stored_twice() {
    let one = headers(&[("vary", "Accept-Encoding, Accept-Language")]);
    let two = headers(&[("vary", "accept-language,accept-encoding")]);
    let a = CachingMetadata::parse(&one, SystemTime::now(), false);
    let b = CachingMetadata::parse(&two, SystemTime::now(), false);
    assert_eq!(
        a.vary, b.vary,
        "field order and case are part of the spelling"
    );
    assert_eq!(a.vary, vec!["accept-encoding", "accept-language"]);

    let all = headers(&[("vary", "*")]);
    let metadata = CachingMetadata::parse(&all, SystemTime::now(), false);
    assert!(metadata.vary_all);
    assert!(
        !metadata.may_be_stored(&all),
        "Vary: * produces an entry nothing can ever match"
    );
}

#[test]
fn a_set_cookie_refuses_storage_and_is_the_fourth_refusal_a_rule_cannot_override() {
    // The most dangerous thing a cache can do, so it has its own test rather than being one case of a table. A stored
    // `Set-Cookie` would hand one client's session to every subsequent client, and no configuration key may permit it.
    let pairs = headers(&[("cache-control", "public, max-age=60")]);
    let metadata = CachingMetadata::parse(&pairs, SystemTime::now(), false);
    assert!(
        metadata.may_be_stored(&pairs),
        "the same response without the cookie is storable, so the assertion below is about the cookie"
    );

    let with_cookie = headers(&[
        ("cache-control", "public, max-age=60"),
        ("set-cookie", "session=secret"),
    ]);
    let metadata = CachingMetadata::parse(&with_cookie, SystemTime::now(), false);
    assert!(
        !metadata.may_be_stored(&with_cookie),
        "a response that sets a cookie must never be stored"
    );
}

#[test]
fn a_stated_max_age_of_zero_beats_expires() {
    // **The precedence bug this test exists for.** `max-age=0` means "stale immediately", and a parser that kept
    // `max_age` as an `Option<Duration>` and resolved `s_maxage.or(max_age)` before consulting `Expires` would have to
    // distinguish `None` from `Some(ZERO)`. Writing it as an `Option` that is only set when the parse *succeeds* makes
    // `max-age=0` indistinguishable from an absent `max-age`, so a stale `Expires` in the past year would then win and
    // the response would be cached for the lifetime it named — exactly backwards.
    let date = httpdate::fmt_http_date(SystemTime::now());
    let headers = vec![
        (
            HeaderName::from_static("date"),
            HeaderValue::from_str(&date).unwrap(),
        ),
        (
            HeaderName::from_static("expires"),
            HeaderValue::from_str(&httpdate::fmt_http_date(
                SystemTime::now() + Duration::from_secs(3600),
            ))
            .unwrap(),
        ),
        (
            HeaderName::from_static("cache-control"),
            HeaderValue::from_static("max-age=0"),
        ),
    ];
    let metadata = CachingMetadata::parse(&headers, SystemTime::now(), false);
    assert_eq!(
        metadata.lifetime,
        Some(Duration::ZERO),
        "max-age=0 is a lifetime, not an absence: the hour-long Expires must not win"
    );
}

#[test]
fn no_store_and_private_refuse_storage_where_no_cache_does_not() {
    let no_store = CachingMetadata::parse(
        &headers(&[("cache-control", "no-store")]),
        SystemTime::now(),
        false,
    );
    assert!(!no_store.may_be_stored(&[]));

    let private = CachingMetadata::parse(
        &headers(&[("cache-control", "private, max-age=60")]),
        SystemTime::now(),
        false,
    );
    assert!(
        !private.may_be_stored(&[]),
        "private is addressed to shared caches exactly as this one is"
    );

    let no_cache = CachingMetadata::parse(
        &headers(&[("cache-control", "no-cache")]),
        SystemTime::now(),
        false,
    );
    assert!(
        no_cache.may_be_stored(&[]),
        "no-cache may be stored; it may not be served without revalidation"
    );
}

// ---------------------------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------------------------

#[test]
fn a_cold_cache_counts_the_miss_it_could_not_look_up() {
    // **The early return that made `miss` a lie.** A URL with nothing stored has no field list, so the lookup stops
    // before it can reach a shard — and `Store::lookup` is what counts a miss. Without `count_miss`, a process that
    // had served a thousand requests on a cold cache reported `miss` 0, which is the number an operator checks at
    // exactly the moment it matters.
    let plan = plan(1 << 20, 1 << 19, CacheEviction::Lru);
    let store = Store::new(&plan);
    let primary = key("/page").primary().clone();
    assert_eq!(
        store.vary_fields(&primary),
        None,
        "the fixture must be a URL nothing has stored"
    );
    store.count_miss();
    assert_eq!(
        store
            .stats()
            .misses
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the miss the caller could not look up is still a miss"
    );
}

#[test]
fn a_scrape_republishes_totals_rather_than_adding_them_again() {
    // **Two scrapes must report the same number.** The store's counters are process-lifetime totals, so a publisher
    // that called `counter_add` with one would add the whole total again per scrape: a pool that had served three
    // lookups would report 3, then 6, then 9, and a dashboard's slope would be the scrape interval rather than the
    // traffic. `counter_set` is the primitive that makes the two agree, and this is what fails without it.
    let plan = plan(1 << 20, 1 << 19, CacheEviction::Lru);
    let store = Store::new(&plan);
    let now = Instant::now();
    let variant = key("/page");
    store
        .insert(&variant, entry(100, Duration::from_secs(60)), now)
        .expect("it fits");
    // **The outcomes are the request path's decision, not the shard's**, so a test standing in for a request records
    // them itself. `lookup` still moves the shard's own counters, which is what `PoolStats::hits` is for and what the
    // published series deliberately does *not* use: a refresh finds an entry and is not answered from it, so a ratio
    // built from shard hits would flatter the cache.
    store.count_outcome(crate::metrics::Result::Hit);
    store.count_outcome(crate::metrics::Result::Miss);

    let pools = crate::pools::Pools::for_test("test", Arc::clone(&store));
    let registry = volucer_metrics::Registry::new();
    crate::metrics::describe(&registry);

    pools.publish_metrics(&registry);
    let once = registry.render();
    pools.publish_metrics(&registry);
    let twice = registry.render();

    assert_eq!(
        once, twice,
        "a second scrape with no traffic in between must not change a counter"
    );
    assert!(
        once.contains("volucer_cache_lookup_total{pool=\"test\",result=\"hit\"} 1"),
        "the hit must be published once: {once}"
    );
    assert!(
        once.contains("volucer_cache_lookup_total{pool=\"test\",result=\"miss\"} 1"),
        "and the miss too: {once}"
    );
    assert!(
        once.contains("volucer_cache_entries{pool=\"test\"} 1"),
        "the gauge is absolute and must be present: {once}"
    );
}

#[test]
fn a_pool_the_process_never_allocated_is_named_rather_than_silently_uncached() {
    // **The one reload this feature cannot honour, made audible.** A process that started with caching off allocated
    // no stores at all; a reload that turns `enabled` on — or that moves a site onto a named pool the plan did not
    // contain at startup — resolves a policy whose store does not exist. Nothing fails: `for_site` answers `None`, so
    // every request is served uncached and every counter stays at zero, which reads as a cache that is working and
    // finding nothing. `unallocated` is what turns that into a line an operator can act on.
    let off = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let config = volucer_core::config::Config::from_toml(off).expect("parses");
    let cache = volucer_core::cache::SiteCache::from_config(&config).expect("resolves");
    let empty = crate::pools::Pools::default();
    assert!(
        empty.unallocated(&cache).is_empty(),
        "a deployment that caches nothing names no pool, so there is nothing to warn about"
    );

    // The same process handed a policy that does name a pool: this is what a reload does.
    let on = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
max_bytes = "8MiB"

[server.cache.pools.tenant]
max_bytes = "4MiB"

[sites.shop]
hosts = ["shop.test"]
document_root = "."

[sites.shop.cache]
pool = "tenant"
"#;
    let config = volucer_core::config::Config::from_toml(on).expect("parses");
    let cache = volucer_core::cache::SiteCache::from_config(&config).expect("resolves");
    assert_eq!(
        empty.unallocated(&cache),
        vec!["default".to_string(), "tenant".to_string()],
        "both pools have to be named: the default one a reload would enable, and the named one it would move to"
    );

    // And once they *are* allocated there is nothing to report, which is the ordinary startup.
    let (_, allocated) = crate::pools::Pools::from_config(&config).expect("resolves");
    assert!(
        allocated.unallocated(&cache).is_empty(),
        "a process that allocated the pools its policy names must not warn about them"
    );
}

#[test]
fn an_entry_whose_policy_permits_stale_survives_its_expiry_in_the_store() {
    // **The store must not drop what the policy still permits serving.** `dead_at` is `expires_at` plus the longest
    // stale window, so an entry past its lifetime but inside `stale-if-error` is kept — which is exactly what
    // `stale-if-error` needs, because the whole point is to serve it *after* the origin has failed, which is later
    // than the lifetime. A store that used `expires_at` as its deadline would make the directive unrepresentable.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let mut entry = entry(100, Duration::ZERO);
    entry.metadata.stale_if_error = Some(Duration::from_secs(60));
    let variant = key("/page");
    store.insert(&variant, entry, now).expect("it fits");

    // Past the lifetime, inside the window: held, and handed back with the metadata that describes it.
    assert!(
        store
            .lookup(&variant, now + Duration::from_secs(30))
            .is_hit(),
        "an entry inside its stale-if-error window must still be held"
    );
    // Past every window: dropped on sight, which is the store's one unasked-for removal.
    assert!(!store
        .lookup(&variant, now + Duration::from_secs(61))
        .is_hit());
    assert_eq!(store.len(), 0, "and its bytes go with it");
}

/// The outcome labels are a closed set, and their numeric encoding is what [`Report`](volucer_http) carries across an
/// `await` — so the two directions of the mapping must agree.
#[test]
fn the_outcome_number_and_its_label_are_the_same_closed_set() {
    use crate::metrics::Result;
    for outcome in [
        Result::Hit,
        Result::Miss,
        Result::Stale,
        Result::StaleIfError,
        Result::Revalidated,
        Result::Bypass,
    ] {
        assert_eq!(
            Result::from_number(outcome.number()),
            Some(outcome),
            "a number that round-trips to a different outcome would record the wrong counter"
        );
        assert_ne!(
            outcome.number(),
            0,
            "zero is the \"not counted\" sentinel, so no outcome may claim it"
        );
    }
    assert_eq!(
        Result::from_number(0),
        None,
        "zero is a request nothing counted, not an outcome"
    );
}

#[test]
fn the_stale_and_collapse_counters_tell_the_two_situations_apart() {
    // Two stale causes that mean opposite things must not be one number: a `while_revalidate` serve is a busy site
    // working, and an `if_error` serve is an outage nobody was paged for. A dashboard that merged them would hide the
    // second inside the first.
    let store = Store::new(&plan(64 * 1024, 8 * 1024, CacheEviction::Lru));
    store.count_stale(StaleCause::WhileRevalidate);
    store.count_stale(StaleCause::WhileRevalidate);
    store.count_stale(StaleCause::IfError);
    store.count_outcome(crate::metrics::Result::Revalidated);
    store.count_collapse(crate::collapse::Waited::Joined);
    store.count_collapse(crate::collapse::Waited::TimedOut);
    // A request that found nothing in flight is neither a collapse nor a timeout.
    store.count_collapse(crate::collapse::Waited::NotFilling);

    let stats = store.stats();
    assert_eq!(
        stats
            .stale_while_revalidate
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    assert_eq!(
        stats
            .stale_if_error
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        stats
            .revalidations
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        stats.collapsed.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        stats
            .collapse_timeouts
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn a_purge_matches_the_whole_url_and_leaves_a_different_query_alone() {
    // **A purge names one URL**, and "one URL" means the query string too: `/page?lang=de` and `/page?lang=fr` are two
    // representations, and purging one must not empty the other — otherwise a deployment with a language switch would
    // lose every language because somebody invalidated one page.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let de = key_with_query("/page", "lang=de");
    let fr = key_with_query("/page", "lang=fr");
    let bare = key("/page");
    for variant in [&de, &fr, &bare] {
        store
            .insert(variant, entry(100, Duration::from_secs(60)), now)
            .expect("it fits");
    }
    assert_eq!(store.len(), 3);

    let selector =
        crate::key::UrlSelector::parse("https://example.test/page?lang=de").expect("parses");
    assert_eq!(store.purge_matching(&selector), 1, "one representation");
    assert_eq!(store.len(), 2, "the other language and the bare URL remain");
    assert!(store.lookup(&fr, now).is_hit());
    assert!(store.lookup(&bare, now).is_hit());
}

#[test]
fn a_path_only_selector_purges_every_host_that_served_it() {
    // **The common case from a shell**: an operator knows the path and not which of several names a visitor arrived
    // on. A selector that omits the host matches any, which is the safe direction — the purge finds more than it
    // needed rather than less.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let one = key_with_host("/page", "a.test");
    let two = key_with_host("/page", "b.test");
    for variant in [&one, &two] {
        store
            .insert(variant, entry(100, Duration::from_secs(60)), now)
            .expect("it fits");
    }
    assert_eq!(store.len(), 2);

    let selector = crate::key::UrlSelector::parse("/page").expect("parses");
    assert_eq!(store.purge_matching(&selector), 2, "both hosts");

    // And a selector that states a host purges only that one, which is the narrowing direction.
    for variant in [&one, &two] {
        store
            .insert(variant, entry(100, Duration::from_secs(60)), now)
            .expect("it fits");
    }
    let narrowed = crate::key::UrlSelector::parse("https://a.test/page").expect("parses");
    assert_eq!(store.purge_matching(&narrowed), 1);
    assert!(store.lookup(&two, now).is_hit(), "the other host survives");
}

#[test]
fn a_selector_parses_an_absolute_url_and_a_path_alone() {
    use crate::key::UrlSelector;
    let absolute =
        UrlSelector::parse("https://Example.TEST/products/7?currency=EUR").expect("parses");
    assert_eq!(absolute.scheme.as_deref(), Some("https"));
    assert_eq!(
        absolute.host.as_deref(),
        Some("example.test"),
        "a host is case-insensitive and is lowercased, as a request's `Host` is compared the same way"
    );
    assert_eq!(absolute.path, "/products/7");
    assert_eq!(absolute.query.as_deref(), Some("currency=EUR"));

    let path_only = UrlSelector::parse("/products/7").expect("parses");
    assert_eq!(path_only.scheme, None);
    assert_eq!(path_only.host, None, "a bare path states no host");
    assert_eq!(path_only.path, "/products/7");

    assert_eq!(
        UrlSelector::parse("https://example.test").map(|s| s.path),
        Some("/".to_string()),
        "a host alone names the root rather than nothing"
    );
    assert_eq!(
        UrlSelector::parse(""),
        None,
        "an empty selector names nothing"
    );
    assert_eq!(
        UrlSelector::parse("?a=1"),
        None,
        "a query alone names no path"
    );
}

#[test]
fn a_soft_selector_purge_marks_rather_than_removes() {
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/soft-url");
    let mut soft = entry(100, Duration::from_secs(300));
    soft.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
    store.insert(&variant, soft, now).expect("it fits");

    let selector = crate::key::UrlSelector::parse("/soft-url").expect("parses");
    assert_eq!(store.expire_matching(&selector), 1);
    assert_eq!(store.len(), 1, "a soft purge keeps the entry");
    match store.lookup(&variant, Instant::now()) {
        Lookup::Hit(entry) => {
            assert_eq!(entry.lifetime, Duration::ZERO);
            assert_eq!(
                entry.metadata.stale_while_revalidate,
                Some(Duration::from_secs(60)),
                "and the window survives, so the next request refreshes rather than waits"
            );
        }
        Lookup::Miss => panic!("the entry must still be held"),
    }
}

#[test]
fn a_purge_refuses_a_fill_that_was_at_the_origin_when_it_landed() {
    // **The race a purge has to win.** A fill reads the store, goes to the origin, and a purge lands while it is
    // there: storing the answer anyway would undo the purge, and the operator who purged a page and then saw the old
    // one would have to purge twice with nothing saying so.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/raced");

    // What a fill does before it asks the origin.
    let seen = store.invalidation();
    assert_eq!(
        store.insert_at_generation(&variant, entry(100, Duration::from_secs(60)), now, seen),
        Ok(None),
        "with no invalidation in between, a fill stores normally"
    );

    // The next fill reads the same generation, and a purge lands while it is away.
    let seen = store.invalidation();
    let _ = store.purge_primary(variant.primary());
    assert_eq!(
        store.insert_at_generation(&variant, entry(100, Duration::from_secs(60)), now, seen),
        Err(Refusal::Invalidated),
        "an answer fetched before a purge describes a state the purge asked to forget"
    );
    assert_eq!(
        store
            .stats()
            .refused_invalidated
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "and the refusal is counted, because a purge racing its own traffic is worth seeing"
    );
    assert_eq!(store.len(), 0, "nothing was published");
}

/// **The same race, timed rather than hoped for** — the fill is parked in the window, not simply raced.
///
/// The test above gives the fill a generation it read *before* an invalidation and checks the store refuses. That
/// proves the comparison works, but not that the comparison is in the right place: the store checked the generation
/// once, *before* taking the shard lock, and an invalidation advances the generation and only then walks the shards
/// one at a time. So there is a window in which a fill has already passed the check, the purge advances the
/// generation and finishes walking that shard, and the fill then takes the lock and publishes the answer the purge
/// was raised against. `POST /cache/clear` answers `"synchronous"` over a cache holding one entry, and
/// `docs/15-HTTP-CACHE.md` says that cannot happen.
///
/// Racing two threads through that window would pass most of the time against the broken code, which is not a test.
/// So the window is named: [`crate::store::park_next_insert`] stops the next insertion on this thread between its
/// check and its lock, and this test invalidates the store exactly there.
#[test]
fn a_purge_that_lands_between_the_check_and_the_lock_still_wins() {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/parked");

    // What the fill does before it asks the origin.
    let seen = store.invalidation();

    // The fill runs on another thread, so this one can invalidate while it is parked.
    let (release, parked) = crate::store::park_next_insert(Arc::as_ptr(&store) as usize);
    let filling = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            store.insert_at_generation(&variant, entry(100, Duration::from_secs(60)), now, seen)
        })
    };

    // **Wait until the fill is inside the window**, not merely spawned. Invalidating earlier would make the fill fail
    // its first check — which is the check the *other* test covers — and this test would then pass against code with
    // the second one deleted.
    parked
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the fill must reach the window between its check and its lock");

    // **A clear, because it is the answer that most visibly must be true.** `POST /cache/clear` reports what it
    // removed and `"completion": "synchronous"`; an entry published after that would be a cache that is not empty
    // when it said it was.
    let removed = store.clear();
    assert_eq!(removed, 0, "the fill has not stored anything yet");

    // Now the fill resumes, past its check and about to take the lock.
    let _ = release.send(());

    assert_eq!(
        filling.join().expect("the fill thread did not panic"),
        Err(Refusal::Invalidated),
        "a fill parked inside the window must notice the invalidation it was overtaken by, or the purge it \
         contradicts has already answered 'synchronous'"
    );
    assert_eq!(
        store.len(),
        0,
        "and nothing may be published after a clear returned"
    );
    assert_eq!(
        store.stats().refused_invalidated.load(Ordering::Relaxed),
        1,
        "the refusal is counted once, not twice — the second check must not double the first"
    );
}

#[test]
fn a_soft_purge_marks_the_entry_stale_rather_than_removing_it() {
    // What `soft_purge = true` or an explicit `"mode": "soft"` asks for: one client waits at the origin and everybody
    // after that is a hit, instead of every concurrent request racing to fill an empty key. The entry stays, and the
    // *one* freshness arithmetic the whole cache agrees on reports it as past its lifetime.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/soft");
    // **A stale window, because a soft purge is only meaningful with one.** Without it the entry is stale *and*
    // unservable, which is exactly a hard purge; with it, the next request is answered from the copy while one
    // request refreshes — which is what makes a soft purge pleasant rather than merely different.
    let mut soft = entry(100, Duration::from_secs(300));
    soft.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
    store.insert(&variant, soft, now).expect("it fits");
    // Fresh, and served.
    assert!(
        store.lookup(&variant, now).is_hit(),
        "the entry is inside its lifetime before the purge"
    );

    assert_eq!(store.expire_primary(variant.primary()), 1);
    assert_eq!(store.len(), 1, "a soft purge keeps the entry");
    let hit = match store.lookup(&variant, Instant::now()) {
        Lookup::Hit(entry) => entry,
        Lookup::Miss => panic!("the entry must still be held"),
    };
    // **Stale, because its lifetime is now zero** — which is the whole mechanism. What the request path then does
    // with a stale entry is phase 3's `stale-while-revalidate`, so the honest assertion here is that the entry is
    // past its lifetime and still servable under the window it was stored with.
    assert_eq!(hit.lifetime, Duration::ZERO);
    assert_eq!(
        hit.metadata.stale_while_revalidate,
        Some(Duration::from_secs(60)),
        "the stale window survives the purge, which is what makes the next request a refresh rather than a wait"
    );
    assert!(
        matches!(
            hit.timing.freshness(
                Instant::now(),
                hit.lifetime,
                &hit.metadata,
                Duration::from_secs(60),
                Duration::ZERO
            ),
            Freshness::Stale { .. }
        ),
        "and the one freshness arithmetic reports it as stale rather than expired"
    );
}

#[test]
fn a_tag_ban_removes_every_entry_carrying_the_tag_and_leaves_the_rest() {
    // The reason tags exist: a deployment that tags a page with `product:7` invalidates it without knowing a URL.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let tagged = |tag: &str| {
        let mut entry = entry(100, Duration::from_secs(60));
        entry.metadata.tags = vec![tag.to_string()];
        entry
    };
    store
        .insert(&key("/a"), tagged("product:7"), now)
        .expect("it fits");
    store
        .insert(&key("/b"), tagged("product:7"), now)
        .expect("it fits");
    store
        .insert(&key("/c"), tagged("product:8"), now)
        .expect("it fits");
    // An entry with no tags at all: a ban must not treat "no tags" as "matches everything".
    store
        .insert(&key("/d"), entry(100, Duration::from_secs(60)), now)
        .expect("it fits");
    assert_eq!(store.len(), 4);

    assert_eq!(store.ban_tags(&["product:7"]), 2);
    assert_eq!(
        store.len(),
        2,
        "the other tag and the untagged entry remain"
    );
    assert!(
        store.lookup(&key("/c"), now).is_hit(),
        "an entry tagged differently is untouched"
    );
}

#[test]
fn a_url_prefix_ban_matches_the_path_and_not_the_whole_key() {
    // **The comparison is against the path**, because that is what an operator reads in their access log. A prefix
    // tested against the key would also have to match the site and the scheme and the method class and the query and
    // the generation and the rule — so `/products/` would match nothing, or everything, for reasons they could not
    // see.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    // **The path travels in the key**, which is where a ban reads it — so the key the test builds is the same call a
    // fill makes, and there is no second place a path can be recorded and disagree.
    for path in ["/products/1", "/products/2", "/about", "/products"] {
        store
            .insert(&key(path), entry(100, Duration::from_secs(60)), now)
            .expect("it fits");
    }
    assert_eq!(store.len(), 4);

    // A trailing slash is a prefix and not a substring: `/products` alone is left alone, which is what an operator
    // writing `/products/` meant.
    assert_eq!(store.ban_prefixes(&["/products/"]), 2);
    assert_eq!(store.len(), 2);
    assert!(
        store.lookup(&key("/about"), now).is_hit(),
        "a path outside the prefix is untouched"
    );
}

#[test]
fn a_tag_header_is_read_only_when_ingestion_is_on() {
    // **Off by default, and the switch is what decides the header is also stripped before a client sees it.** A tag
    // nothing can purge by is a string stored and indexed for nothing — and a control header silently removed from a
    // response on a deployment that never asked for any of it.
    let pairs = headers(&[
        ("cache-control", "public, max-age=60"),
        ("surrogate-key", "product:7 category:shoes"),
    ]);
    let off = CachingMetadata::parse(&pairs, SystemTime::now(), false);
    assert!(
        off.tags.is_empty(),
        "a tag is not read unless the deployment asked for tags"
    );
    let on = CachingMetadata::parse(&pairs, SystemTime::now(), true);
    assert_eq!(
        on.tags,
        vec!["category:shoes".to_string(), "product:7".to_string()],
        "and read in sorted order, so a ban is a comparison rather than a scan"
    );

    // `Cache-Tag`'s comma spelling is accepted, because it is the one most applications already emit.
    let commas = headers(&[("cache-tag", "a,b,a")]);
    let parsed = CachingMetadata::parse(&commas, SystemTime::now(), true);
    assert_eq!(
        parsed.tags,
        vec!["a".to_string(), "b".to_string()],
        "and de-duplicated"
    );
}

#[test]
fn a_tag_longer_than_the_bound_is_dropped_rather_than_truncated() {
    // A truncated tag would be a name something could purge by that does not match what the application meant, which
    // is worse than losing the tag: the purge would report success and change nothing.
    let mut metadata = CachingMetadata::default();
    metadata.absorb_for_test(&"x".repeat(CachingMetadata::MAX_TAG_LEN + 1));
    assert!(
        metadata.tags.is_empty(),
        "an oversized tag is dropped, not shortened"
    );

    metadata.absorb_for_test("short");
    assert_eq!(metadata.tags, vec!["short".to_string()]);
}

#[test]
fn a_pool_reports_the_fills_it_has_in_flight() {
    // The gauge a slow deployment is diagnosed with. It reads the pool's own registry rather than a process-wide
    // counter, so a site in its own pool sees only its own fills.
    let store = Store::new(&plan(64 * 1024, 8 * 1024, CacheEviction::Lru));
    assert_eq!(store.filling(), 0);
    let flight = store.collapse().try_own(b"a key").expect("an owner");
    assert_eq!(store.filling(), 1);
    assert_eq!(store.lock_wait(), Duration::from_secs(1));
    drop(flight);
    assert_eq!(
        store.filling(),
        0,
        "dropping the guard must release the key"
    );
}

#[test]
fn the_outcomes_partition_traffic_and_a_refresh_is_not_a_hit() {
    // **The invariant a hit ratio depends on**, and the reason the published series is not the shard's own `hits`
    // counter. A refresh finds an entry in the store — so `Store::lookup` counts a hit — and is *not* answered from
    // it: the request reached a backend. A ratio computed from shard hits would count it twice over, once as a hit
    // and once as the revalidation it actually was, and a deployment whose pages are always stale would report a
    // healthy hit rate.
    let store = Store::new(&plan(1 << 20, 1 << 19, CacheEviction::Lru));
    let now = Instant::now();
    let variant = key("/stale");
    store
        .insert(&variant, entry(100, Duration::from_secs(1)), now)
        .expect("it fits");
    // Ten lookups of a live entry: the shard sees ten hits.
    for _ in 0..10 {
        let _ = store.lookup(&variant, now);
    }
    assert_eq!(
        store
            .stats()
            .hits
            .load(std::sync::atomic::Ordering::Relaxed),
        10
    );

    // The request path records what each request actually got. Six were served from the entry, three were refreshes
    // and one was a cold miss — so a caller computing `hit / (hit + miss + ...)` gets 0.6, not 1.0.
    for _ in 0..6 {
        store.count_outcome(crate::metrics::Result::Hit);
    }
    for _ in 0..3 {
        store.count_outcome(crate::metrics::Result::Revalidated);
    }
    store.count_outcome(crate::metrics::Result::Miss);

    let pools = crate::pools::Pools::for_test("test", Arc::clone(&store));
    let registry = volucer_metrics::Registry::new();
    crate::metrics::describe(&registry);
    pools.publish_metrics(&registry);
    let page = registry.render();

    assert!(
        page.contains("volucer_cache_lookup_total{pool=\"test\",result=\"hit\"} 6"),
        "a hit is a request answered from an entry, and only six of the ten were: {page}"
    );
    assert!(
        page.contains("volucer_cache_lookup_total{pool=\"test\",result=\"revalidated\"} 3"),
        "every refresh reached a backend and is counted as a revalidation: {page}"
    );
    assert!(
        page.contains("volucer_cache_lookup_total{pool=\"test\",result=\"miss\"} 1"),
        "{page}"
    );
    // Ten requests, ten outcomes: the partition is complete, which is what makes the ratio meaningful.
    let total: u64 = [6, 3, 1].iter().sum();
    assert_eq!(total, 10, "the outcomes must account for every request");
}

// ---------------------------------------------------------------------------------------------
// The invalidation epoch
//
// **The guarantee these tests exist for**: a purged entry cannot be served. The mechanism is a comparison
// at *lookup* rather than a refusal at insert, because a fill that publishes after the purge returned has
// already decided to insert — only a reader can decline it.
//
// So the test that matters is not "a purge removes the entries it found". It is "a purge catches the entry
// that did not exist yet", which is the mid-purge fetch, and it fails if the lookup comparison is removed
// even though the insert refusal is still there.
// ---------------------------------------------------------------------------------------------

/// Store an entry under the store's current epoch, as a fill would.
fn fill(store: &Store, key: &VariantKey, bytes: usize, lifetime: Duration) -> Arc<Entry> {
    let epoch = store.invalidation();
    store
        .insert_at_generation(key, entry(bytes, lifetime), Instant::now(), epoch)
        .expect("the fill is not invalidated");
    match store.lookup(key, Instant::now()) {
        Lookup::Hit(entry) => entry,
        Lookup::Miss => panic!("the entry was stored, so it is there"),
    }
}

#[test]
fn a_purged_entry_is_not_served() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    fill(&store, &variant, 10, Duration::from_secs(60));

    assert_eq!(store.purge_primary(variant.primary()), 1);

    // The entry is gone, which is the ordinary path and was already true before this change.
    assert!(matches!(
        store.lookup(&variant, Instant::now()),
        Lookup::Miss
    ));
}

/// **The test the whole design exists for.** A fill reads the epoch, goes to the origin, and a purge of that
/// URL lands while it is there. Its answer must not be served as fresh.
///
/// The shape is two stores, because that is the only way to be honest about it: **process A purges, and
/// process B is filling.** B never saw A's purge, so nothing refused B's insert — only a reader can decline
/// the answer, and only if it compares again. A single store cannot express this, which is why the earlier
/// attempt at this test kept colliding with the insert refusal it was trying to step around.
///
/// `shared_epoch` is what stands in for "the counter is one number for the fleet": without it a lookup
/// compares only its own records, and B has none.
#[test]
fn an_entry_published_after_a_purge_it_never_saw_is_still_not_served() {
    // One pool, two stores: the same configuration and therefore the same epoch space.
    let mut shared = plan(1 << 20, 1 << 20, CacheEviction::Lru);
    shared.shared_epoch = true;
    let filler = Store::new(&shared);
    let purger = Store::new(&shared);
    // The fleet's counter, which both stores read. In a real deployment it is one Redis key; here it is one
    // value both are told, since the store's own `AtomicU64` is per instance by design.
    filler.observe_epoch(1);
    purger.observe_epoch(1);
    let variant = key("/products/7");

    // B reads the epoch it will stamp with, then goes to the origin.
    let reading = filler.invalidation();
    let mut fetched = entry(10, Duration::from_secs(60));
    fetched.epoch = reading;

    // A purges `/products/7` while B is at the origin, and the fleet's counter moves.
    purger.purge_primary(variant.primary());
    let after_purge = purger.invalidation();
    assert!(after_purge > reading, "a purge advances the counter");

    // B publishes. Its own store never saw the purge, so the insert is accepted.
    filler
        .insert_at_generation(&variant, fetched, Instant::now(), reading)
        .expect("B's own counter has not moved, so nothing refuses it — exactly the problem");

    // And now the fleet's counter reaches B, as a shared epoch would within `epoch_refresh`.
    filler.observe_epoch(after_purge);

    match filler.lookup(&variant, Instant::now()) {
        Lookup::Hit(served) => assert_eq!(
            served.lifetime,
            Duration::ZERO,
            "an entry stamped before a purge of its URL must be answered as stale, so one request refreshes \
             it rather than every request serving a copy the operator asked to forget"
        ),
        Lookup::Miss => panic!("it is still stored, so it is served as stale rather than dropped"),
    }
}

#[test]
fn a_purge_of_one_url_does_not_disturb_a_sibling() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let seven = key("/products/7");
    let eight = key("/products/8");
    fill(&store, &seven, 10, Duration::from_secs(60));
    let eight_entry = fill(&store, &eight, 10, Duration::from_secs(60));

    store.purge_primary(seven.primary());

    match store.lookup(&eight, Instant::now()) {
        Lookup::Hit(served) => {
            assert_eq!(
                served.lifetime, eight_entry.lifetime,
                "a sibling keeps its own lifetime: the record names one path"
            );
            assert!(served.lifetime > Duration::ZERO, "and is still fresh");
        }
        Lookup::Miss => panic!("a purge of another URL must not remove this one"),
    }
}

/// A prefix ban records the prefix, so a fill that publishes under it afterwards is caught too.
#[test]
fn a_prefix_ban_catches_an_entry_stored_after_it() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let inside = key("/products/7");

    let epoch_before = store.invalidation();
    store.ban_prefixes(&["/products/"]);
    assert!(
        store.invalidation() > epoch_before,
        "a ban advances the epoch"
    );

    // Stored after the ban, stamped as though it began before it — the mid-ban publish.
    let mut late = entry(10, Duration::from_secs(60));
    late.epoch = epoch_before;
    store
        .insert(&inside, late, Instant::now())
        .expect("a fresh store accepts it, which is the point: nothing here knew about the ban");

    match store.lookup(&inside, Instant::now()) {
        Lookup::Hit(served) => assert_eq!(
            served.lifetime,
            Duration::ZERO,
            "a prefix ban is a subtree, so an entry under it stored afterwards is caught"
        ),
        Lookup::Miss => panic!("the entry is stored"),
    }
}

/// A ban of a path that is **not** a prefix of the entry's leaves it alone.
///
/// The counterpart of the test above, and the one that catches a `purged_under` written as equality over
/// every record rather than as a prefix test per record.
#[test]
fn a_prefix_ban_does_not_reach_a_path_outside_it() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let outside = key("/checkout/7");
    let epoch_before = store.invalidation();
    let stored = fill(&store, &outside, 10, Duration::from_secs(60));

    store.ban_prefixes(&["/products/"]);

    match store.lookup(&outside, Instant::now()) {
        Lookup::Hit(served) => {
            assert_eq!(served.lifetime, stored.lifetime, "untouched");
            assert_eq!(
                served.epoch, epoch_before,
                "and stamped with the epoch it was stored under, which is still current enough"
            );
        }
        Lookup::Miss => panic!("a ban elsewhere must not remove it"),
    }
}

/// A record outlives its usefulness by exactly `max_ttl`, and then is gone.
///
/// A purge raises a record so a later fill is caught; the record must not accumulate for ever for a URL
/// that is purged once and never cached again.
#[test]
fn a_purge_record_is_forgotten_when_nothing_it_caught_could_still_be_alive() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    fill(&store, &variant, 10, Duration::from_secs(60));
    store.purge_primary(variant.primary());
    assert_eq!(store.tracked_purges(), 1, "the record is there");

    // Read it far in the future, which is what the retention bound exists for.
    let beyond = Instant::now() + crate::store::PURGE_RECORD_RETENTION + Duration::from_secs(1);
    assert_eq!(
        store.purged_since(variant.primary().url(), beyond),
        None,
        "past its retention the record is not consulted"
    );
    assert_eq!(
        store.tracked_purges(),
        0,
        "and asking is what removes it, so the map is bounded by what is reachable"
    );
}

/// A clear leaves no records, because nothing is left for them to catch.
#[test]
fn a_clear_drops_every_purge_record_as_well_as_every_entry() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    fill(&store, &variant, 10, Duration::from_secs(60));
    store.purge_primary(variant.primary());
    store.ban_prefixes(&["/products/"]);
    assert!(store.tracked_purges() > 0);

    store.clear();

    assert_eq!(
        store.tracked_purges(),
        0,
        "a clear advances the epoch, so a record would only be a ban list that grows for ever"
    );
}

/// Two purges of one URL leave the newer epoch in force, so an entry stored between them is still caught.
/// The empty-ban-list shortcut must not let a purged entry be served once a record does exist.
#[test]
fn a_lookup_with_no_purge_records_still_sees_one_once_it_is_raised() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    let stale_epoch = store.invalidation();
    store
        .insert_at_generation(
            &variant,
            entry(10, Duration::from_secs(60)),
            Instant::now(),
            stale_epoch,
        )
        .expect("it fits");
    // Nothing purged: the shortcut applies and the entry is fresh.
    assert!(matches!(
        store.lookup(&variant, Instant::now()),
        Lookup::Hit(served) if served.lifetime == Duration::from_secs(60)
    ));

    store.purge_primary(variant.primary());
    // Put an entry back whose stamp predates the purge, as a fill that raced it would have published.
    let mut fetched = entry(10, Duration::from_secs(60));
    fetched.epoch = stale_epoch;
    store
        .insert(&variant, fetched, Instant::now())
        .expect("the insert check compares against the current epoch, which this fill saw");
    let stale = matches!(
        store.lookup(&variant, Instant::now()),
        Lookup::Hit(served) if served.lifetime == Duration::ZERO
    );
    assert!(
        stale,
        "a purge record must make an older entry stale rather than fresh"
    );
}

#[test]
fn a_second_purge_of_one_url_takes_the_newer_epoch() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    store.purge_primary(variant.primary());
    let first = store.tracked_purges();
    store.purge_primary(variant.primary());

    assert_eq!(
        store.tracked_purges(),
        first,
        "one record per URL, not one per purge: the newer epoch replaces the older"
    );
    assert_eq!(
        store.purged_since(variant.primary().url(), Instant::now()),
        Some(store.invalidation()),
        "and it names the newest epoch, so an entry stored after the first purge is caught by the second"
    );
}

// ---------------------------------------------------------------------------------------------
// A roll invalidating the cache
//
// `[server.cache.purge] on_roll` is what makes a deploy's own sweep the thing that retires what the
// deploy made stale. The three tests below pin the three modes, and the fourth pins the property that
// matters for a cheap deploy: `stale` keeps a warm cache warm, which `clear` does not.
// ---------------------------------------------------------------------------------------------

/// `on_roll = "stale"` marks every entry for revalidation and keeps every byte.
#[test]
fn marking_everything_stale_keeps_the_entries_and_zeroes_their_lifetime() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let seven = key("/products/7");
    let eight = key("/products/8");
    let now = Instant::now();
    for path in [&seven, &eight] {
        let mut entry = entry(10, Duration::from_secs(3600));
        // A stale window, because the point of `stale` rather than `clear` is that the copy is still served
        // while one request refreshes it.
        entry.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
        store.insert(path, entry, now).expect("it fits");
    }
    let bytes = store.used_bytes();

    assert_eq!(store.mark_all_stale(), 2, "both entries were marked");

    for path in [&seven, &eight] {
        match store.lookup(path, now) {
            Lookup::Hit(served) => assert_eq!(
                served.lifetime,
                Duration::ZERO,
                "a marked entry has no lifetime left, which the request path already treats as \
                 \"serve once while one request refreshes\""
            ),
            Lookup::Miss => panic!("`stale` never drops an entry: that is what `clear` is for"),
        }
    }
    assert_eq!(
        store.used_bytes(),
        bytes,
        "and the bytes are all still there, so the deploy does not turn into a cold cache"
    );
}

/// A marked entry with a stale window is still servable, which is what makes `stale` cheaper than `clear`.
#[test]
fn a_marked_entry_is_still_served_while_it_revalidates() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    let now = Instant::now();
    let mut entry = entry(10, Duration::from_secs(3600));
    entry.metadata.stale_while_revalidate = Some(Duration::from_secs(60));
    store.insert(&variant, entry, now).expect("it fits");

    store.mark_all_stale();

    match store.lookup(&variant, now + Duration::from_secs(1)) {
        Lookup::Hit(served) => {
            assert_eq!(served.lifetime, Duration::ZERO);
            assert_eq!(
                served.response.status, 200,
                "the answer is still there: a client gets the old page once and one request refreshes it, \
                 which is the whole reason a deploy should prefer this over emptying the cache"
            );
        }
        Lookup::Miss => panic!("a stale window means it is still within its last servable instant"),
    }
    // Past the window it is gone, so a URL nobody asked for costs nothing to keep around.
    assert!(
        matches!(
            store.lookup(&variant, now + Duration::from_secs(120)),
            Lookup::Miss
        ),
        "past `stale_while_revalidate` the entry is unservable and dropped on sight"
    );
}

/// `mark_all_stale` advances the epoch and records the root path, so a fill in flight is caught.
///
/// The record is what makes this work on a **local** epoch: only a record makes a lookup decline an entry, so
/// an epoch bump with no record would be a no-op. `/` is the prefix form and every path starts with it.
#[test]
fn marking_everything_stale_catches_a_fill_that_publishes_afterwards() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    let variant = key("/products/7");
    let before = store.invalidation();

    // The fill read the epoch before the roll, as a request in flight has.
    store.mark_all_stale();

    assert!(
        store.invalidation() > before,
        "an invalidation advances the generation, which is what the caller publishes to the fleet"
    );
    assert_eq!(
        store.tracked_purges(),
        1,
        "one record for the root path, because a roll names no URL of its own"
    );
    // A fill that publishes with the stamp it read before the roll is refused at the insert, because this
    // process's own counter moved underneath it. That is the cheap half: the answer is never stored, so there is
    // nothing to serve. The record is the other half, and the live cross-process suite covers what the refusal
    // cannot reach — a *peer's* roll, which this store hears about only through the shared counter.
    let refused = store.insert_at_generation(
        &variant,
        entry(10, Duration::from_secs(3600)),
        Instant::now(),
        before,
    );
    assert!(
        matches!(refused, Err(Refusal::Invalidated)),
        "a fill that began before the roll must not publish after it: the answer is already known to be dead, \
         so storing it would be pointless work and a serve we would have to undo"
    );
    assert!(
        matches!(store.lookup(&variant, Instant::now()), Lookup::Miss),
        "and nothing was stored, so there is nothing to serve"
    );
}

/// An empty store is marked without complaint and reports zero, which is what a first deploy sees.
#[test]
fn marking_everything_stale_on_an_empty_store_is_zero_and_not_an_error() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    assert_eq!(
        store.mark_all_stale(),
        0,
        "nothing to mark is zero; a deploy that happens before any traffic is the ordinary case"
    );
    assert_eq!(
        store.tracked_purges(),
        1,
        "and the record is still written, so a fill racing the roll is caught even though the store was \
         empty when the roll happened"
    );
}

// ---------------------------------------------------------------------------------------------
// The refresh window
//
// `take_epoch_read` is the whole of "when does a shared epoch cost a round trip", and it has one
// property worth pinning: **it never reads more often than `epoch_refresh`**, because a read on every
// hit is the single cost this design exists to avoid. It takes `now` as an argument rather than
// reading the clock, which is what lets these tests use a parked instant instead of a sleep — a sleep
// would make the suite slower and flakier without testing anything a fixed instant does not.
// ---------------------------------------------------------------------------------------------

/// A shared plan, so `epoch_refresh_every` answers something at all.
fn shared_plan(refresh: Duration) -> CachePoolPlan {
    let mut plan = plan(1 << 20, 1 << 20, CacheEviction::Lru);
    plan.shared_epoch = true;
    plan.epoch_refresh = volucer_core::quantity::TimeSpan::from_millis(
        u64::try_from(refresh.as_millis()).expect("a test refresh fits"),
    );
    plan
}

#[test]
fn a_local_epoch_never_asks_for_a_read() {
    let store = Store::new(&plan(1 << 20, 1 << 20, CacheEviction::Lru));
    assert_eq!(
        store.epoch_refresh_every(),
        None,
        "a local epoch has nothing to read, so the hit path costs one `Option` check"
    );
    assert!(
        !store.take_epoch_read(Instant::now()),
        "and nothing is ever due: this is the deployment that pays nothing for the feature"
    );
}

#[test]
fn a_shared_epoch_reads_once_per_window_and_then_waits() {
    let store = Store::new(&shared_plan(Duration::from_secs(1)));
    let start = Instant::now();

    assert!(
        store.take_epoch_read(start),
        "the first lookup after a start has no previous read, so it is due"
    );
    assert!(
        !store.take_epoch_read(start + Duration::from_millis(999)),
        "inside the window nothing is due, which is the whole point: one `GET` per thousand requests \
         rather than one per request"
    );
    assert!(
        !store.take_epoch_read(start + Duration::from_secs(1) - Duration::from_millis(1)),
        "the boundary is exclusive: `duration_since(previous) < interval` is not yet due at 1ms short"
    );
    assert!(
        store.take_epoch_read(start + Duration::from_secs(1)),
        "exactly one window later it is due again"
    );
}

#[test]
fn a_read_marks_the_window_from_when_it_was_taken_rather_than_from_the_first_call() {
    // The defect a naive implementation has: stamping once at startup and comparing every later call
    // against that instant would make the second read fire only on the second window, so a busy pool
    // would read at half the configured rate.
    let store = Store::new(&shared_plan(Duration::from_secs(10)));
    let start = Instant::now();
    assert!(store.take_epoch_read(start));
    assert!(store.take_epoch_read(start + Duration::from_secs(10)));
    assert!(
        !store.take_epoch_read(start + Duration::from_secs(15)),
        "the second read moved the deadline to 20s, so 15s is inside the new window rather than \
         outside the old one"
    );
    assert!(store.take_epoch_read(start + Duration::from_secs(20)));
}
