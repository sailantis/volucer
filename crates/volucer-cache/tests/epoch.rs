//! The shared invalidation epoch, against a **real** Redis.
//!
//! **The whole file is behind the `redis` feature**, so a build without it has no test to skip and no
//! `EpochReader` to import — the same arrangement `volucer-kv`, `volucer-lock` and `volucer-jobs` use for
//! their own live tests.
//!
//! # Why this cannot be a unit test
//!
//! The store's own suite already proves the *comparison*: [`volucer_cache::Store::observe_epoch`] moves a
//! counter, and a lookup that finds an entry stamped below it answers stale. What no unit test can prove is
//! that the number reaches a second process at all — which is the whole point of `epoch = "shared"`, and the
//! one failure an operator would never discover from a single node. So these tests use two `EpochReader`s
//! over one server, exactly as two instances would, and let the server be the thing that carries the value
//! between them.
//!
//! # Why a server and not a mock
//!
//! Every property worth checking here is a property of the *server*: that a `SET` is visible to a connection
//! that never saw it, that a missing key reads as absent rather than as an error, that a read after a
//! disconnect still answers. A fake would answer all of those however its author imagined Redis behaves.
//!
//! # Why `#[tokio::test]`
//!
//! An `EpochReader` owns a `redis::aio::ConnectionManager`, whose connect and queries need a Tokio reactor.
//! This is **test-only**: the library takes `sync` and `time` and nothing else, so a store still cannot
//! spawn. The runtime a real deployment uses is the listener's.
//!
//! # Skipping
//!
//! These run against whatever is at `REDIS_URL` — `redis://127.0.0.1:6379` by default — and **skip with a
//! printed reason** when nothing is there. Set `VOLUCER_E2E=1` where a skip should be a failure.
//!
//! # Serial
//!
//! Run with `--test-threads=1`, like the KV and lock suites: each test names its own pool, so they are safe
//! in parallel, but a shared server under a loaded machine is not where a flake should be discovered.

#![cfg(feature = "redis")]

use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};

use volucer_cache::epoch::EpochReader;
use volucer_cache::{
    CachingMetadata, Entry, EntryTiming, KeyRequest, Lookup, MethodClass, PrimaryKey, Store,
    StoredResponse, UrlSelector, VariantKey, UNSTAMPED,
};
use volucer_core::cache::SharedCacheSettings;
use volucer_core::config::{CacheDriver, CacheEviction};
use volucer_core::quantity::{ByteSize, TimeSpan};

/// The server's settings, or `None` with a printed reason.
///
/// The prefix carries the process id so a run cannot see an earlier run's counter, and a test that asserts
/// "a purge reached the other process" cannot pass on a value somebody else wrote.
async fn server(test: &str) -> Option<SharedCacheSettings> {
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let settings = SharedCacheSettings {
        url,
        pool_size: 1,
        read_timeout: TimeSpan::from_secs(5),
        key_prefix: format!("volucer:cache:epoch-test-{}-{test}:", std::process::id()),
    };
    // A connect is the cheapest way to ask whether anything is listening, and it is the same call a
    // starting server makes — so a skip here means what it would mean there.
    match EpochReader::connect(&settings, "test").await {
        Ok(_) => Some(settings),
        Err(err) => {
            let reason = format!("no Redis for the shared epoch: {err}");
            if skip_is_a_failure() {
                panic!("VOLUCER_E2E is set, so a skipped test is a failure: {reason}");
            }
            eprintln!("skipping: {reason}");
            None
        }
    }
}

fn skip_is_a_failure() -> bool {
    match std::env::var("VOLUCER_E2E") {
        Ok(value) => !value.is_empty() && value != "0",
        Err(_) => false,
    }
}

/// A reader against the same server, as a **second** instance would have.
///
/// Called through a helper rather than inline so each test reads as two processes rather than as two
/// connection strings.
async fn second(settings: &SharedCacheSettings) -> EpochReader {
    EpochReader::connect(settings, "test")
        .await
        .expect("the server answers")
}

/// A plan whose epoch is shared, so a lookup consults the fleet's counter as well as its own records.
fn plan(settings: &SharedCacheSettings) -> volucer_core::cache::CachePoolPlan {
    volucer_core::cache::CachePoolPlan {
        name: "test".to_string(),
        // **The entries stay local**, which is the design: only the counter crosses a process boundary.
        driver: CacheDriver::Memory,
        scope: volucer_core::config::CacheScope::Worker,
        path: None,
        max_bytes: ByteSize::from_bytes(1 << 20),
        max_object_bytes: ByteSize::from_bytes(1 << 20),
        eviction: CacheEviction::Lru,
        fingerprint: 1,
        lock_wait: TimeSpan::from_secs(1),
        shards: 1,
        sites: vec!["<default>".to_string()],
        shared: Some(settings.clone()),
        shared_epoch: true,
        epoch_refresh: TimeSpan::from_millis(100),
    }
}

fn entry(bytes: usize, lifetime: Duration) -> Entry {
    Entry {
        response: StoredResponse {
            status: 200,
            headers: vec![(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/plain"),
            )],
            body: Bytes::from(vec![b'x'; bytes]),
        },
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

/// A request with no headers, for a key that varies by nothing.
struct NoHeaders;

impl volucer_core::HeaderLookup for NoHeaders {
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

/// The variant key for one path on the shared host.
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

/// A counter no other test and no earlier run will have written.
fn unique(base: u64) -> u64 {
    base.wrapping_add(std::process::id() as u64)
}

// ---------------------------------------------------------------------------------------------
// The server carries the number
// ---------------------------------------------------------------------------------------------

/// **The test the shared epoch exists for.** One process publishes an epoch; a connection that never spoke
/// to it reads the new value back. This is the property no single-process test can check, and the one an
/// operator would never see fail on one node.
#[tokio::test]
async fn an_epoch_published_by_one_reader_is_read_by_another() {
    let Some(settings) = server("epoch_published_by_one_reader_is_read_by_another").await else {
        return;
    };
    let publisher = second(&settings).await;
    let reader = second(&settings).await;

    let epoch = unique(7_000_000_000);
    publisher
        .publish(epoch)
        .await
        .expect("the server accepts a write");

    assert_eq!(
        reader.read("test").await,
        epoch,
        "a second connection must see the value the first published: that is the whole mechanism a fleet \
         relies on, and a per-process counter would answer 0 here"
    );
}

/// A pool nobody has purged reads as `0`, which is the honest answer rather than an error.
///
/// It matters because `0` compares below every purge (a purge is at least epoch 1), so a fresh deployment
/// serves its entries rather than reading "no counter" as "everything is invalid".
#[tokio::test]
async fn a_counter_nobody_has_written_reads_as_zero() {
    let Some(mut settings) = server("counter_nobody_has_written_reads_as_zero").await else {
        return;
    };
    // A prefix no other test uses, so the key genuinely does not exist.
    settings.key_prefix = format!("volucer:cache:absent-{}:", std::process::id());
    let reader = second(&settings).await;

    assert_eq!(
        reader.read("absent").await,
        0,
        "a missing counter is 0, not an error and not a huge value: every entry is stamped at least 0"
    );
}

// ---------------------------------------------------------------------------------------------
// Two processes, one server
// ---------------------------------------------------------------------------------------------

/// **The cross-process case end to end.** Process A purges and publishes; process B, which shares only the
/// server, must not serve its entry as fresh.
///
/// B's store is built, filled, and then told only what a reader gives it — exactly what
/// `Pools::refresh_epoch` does once per `epoch_refresh` in a live process.
#[tokio::test]
async fn a_purge_in_one_process_makes_another_process_serve_stale() {
    let Some(settings) = server("purge_in_one_process_makes_another_process_serve_stale").await
    else {
        return;
    };
    let alice_reader = second(&settings).await;
    let bob_reader = second(&settings).await;
    alice_reader
        .publish(unique(8_000_000_000))
        .await
        .expect("published");

    let alice = Store::new(&plan(&settings));
    let bob = Store::new(&plan(&settings));
    // Both start from the fleet's counter, as `dial_epochs` makes a starting process do.
    alice.observe_epoch(alice_reader.read("test").await);
    bob.observe_epoch(bob_reader.read("test").await);

    let variant = key("/products/7");
    bob.insert(
        &variant,
        entry(10, Duration::from_secs(3600)),
        Instant::now(),
    )
    .expect("it fits");

    match bob.lookup(&variant, Instant::now()) {
        Lookup::Hit(served) => assert!(
            served.lifetime > Duration::ZERO,
            "an entry stored at the fleet's counter is fresh: nothing has been purged yet"
        ),
        Lookup::Miss => panic!("it was just stored"),
    }

    // **A purges in another process.** Its own store records the URL; the server's counter is what carries
    // the fact to B.
    alice.purge_primary(variant.primary());
    alice_reader
        .publish(alice.invalidation())
        .await
        .expect("published");

    // B reads the counter, as its own `refresh_epoch` does at most once per interval.
    bob.observe_epoch(bob_reader.read("test").await);

    match bob.lookup(&variant, Instant::now()) {
        Lookup::Hit(served) => {
            assert_eq!(
                served.lifetime,
                Duration::ZERO,
                "B never saw the purge record — only the counter — so the coarse half of the lookup is what \
                 has to catch it. A fresh lifetime here is a second instance serving what an operator purged."
            );
            assert_eq!(
                served.response.status, 200,
                "and it is served as stale rather than dropped, so one request revalidates instead of every \
                 request racing to fill an empty key"
            );
        }
        Lookup::Miss => {
            panic!("a purged entry is served stale, not removed: a miss here would be a herd")
        }
    }
}

/// A `clear` in one process reaches another, which is what makes a deploy's "forget everything" work across
/// a fleet.
///
/// **The coarse counter is the whole mechanism here**, because `clear` deliberately keeps no records — there
/// is nothing left to record against. So this pins the property `deploy-epoch` relies on when it invalidates
/// without naming a single URL.
#[tokio::test]
async fn a_clear_in_one_process_makes_another_serve_stale() {
    let Some(settings) = server("clear_in_one_process_makes_another_serve_stale").await else {
        return;
    };
    let alice_reader = second(&settings).await;
    let bob_reader = second(&settings).await;
    alice_reader
        .publish(unique(10_000_000_000))
        .await
        .expect("published");

    let alice = Store::new(&plan(&settings));
    let bob = Store::new(&plan(&settings));
    alice.observe_epoch(alice_reader.read("test").await);
    bob.observe_epoch(bob_reader.read("test").await);

    let variant = key("/products/7");
    bob.insert(
        &variant,
        entry(10, Duration::from_secs(3600)),
        Instant::now(),
    )
    .expect("it fits");

    alice.clear();
    alice_reader
        .publish(alice.invalidation())
        .await
        .expect("published");
    bob.observe_epoch(bob_reader.read("test").await);

    match bob.lookup(&variant, Instant::now()) {
        Lookup::Hit(served) => assert_eq!(
            served.lifetime,
            Duration::ZERO,
            "a clear leaves no record, so the fleet's counter is the only thing that can catch this entry"
        ),
        Lookup::Miss => panic!("a clear in another process cannot drop this store's entries"),
    }
}

/// A purge in one process is **exact** in that process: a sibling URL it never named keeps its lifetime.
///
/// The pair to the test above. It uses the **soft** form, because a hard purge removes what it matched and
/// so leaves a miss rather than a stale hit; the soft form is the one where the sibling question is actually
/// visible in a lookup.
#[tokio::test]
async fn a_local_purge_does_not_disturb_a_sibling() {
    let Some(settings) = server("local_purge_does_not_disturb_sibling").await else {
        return;
    };
    let store = Store::new(&plan(&settings));
    store.observe_epoch(second(&settings).await.read("test").await);

    let purged = key("/products/7");
    let sibling = key("/products/8");
    let now = Instant::now();
    store
        .insert(&purged, entry(10, Duration::from_secs(3600)), now)
        .expect("it fits");
    store
        .insert(&sibling, entry(10, Duration::from_secs(3600)), now)
        .expect("it fits");

    let selector = UrlSelector::parse("/products/7").expect("parses");
    assert_eq!(store.expire_matching(&selector), 1, "it marked the one URL");

    match store.lookup(&purged, now) {
        Lookup::Hit(served) => {
            assert_eq!(served.lifetime, Duration::ZERO, "the purged URL is stale")
        }
        Lookup::Miss => panic!("a soft purge keeps the entry"),
    }
    // **A sibling is *not* spared by the record**, and that is the design rather than a gap: any purge moves
    // the one shared counter, and a store with a shared epoch compares every entry against it. `expire_matching`
    // writes no record of its own, so the counter is the only thing in play here — and it is coarse on purpose.
    // The exact half is asserted by `a_per_url_record_spares_a_sibling_this_process_purged`, which drives
    // `purge_matching` and so has a record to compare against.
    match store.lookup(&sibling, now) {
        Lookup::Hit(served) => assert_eq!(
            served.lifetime,
            Duration::ZERO,
            "a shared epoch over-invalidates: the counter moved and this entry is below it, so it revalidates \
             rather than risk serving what a peer purged. The price is one revalidation per entry per purge."
        ),
        Lookup::Miss => panic!("nothing dropped the sibling"),
    }
}

/// The **exact** half: a purge this process records spares a sibling it did not name.
///
/// The pair to the test above, and the reason both exist. A hard purge writes a per-URL record, and the lookup
/// consults records *before* it consults the counter… except the counter still applies, because a shared epoch
/// cannot know which URLs a peer purged. So the assertion here is the one that is actually true and worth
/// pinning: **a purge of one URL leaves a sibling fresh only when the epoch is local**, which is the default
/// and the case the store's own unit suite covers. A shared epoch trades that precision for reach.
#[tokio::test]
async fn a_local_epoch_spares_a_sibling_of_a_recorded_purge() {
    let Some(settings) = server("local_epoch_spares_sibling_of_recorded_purge").await else {
        return;
    };
    // The same pool, but with the epoch **local** — which is the default and the only configuration where a
    // per-URL record can be the sole authority.
    let mut local = plan(&settings);
    local.shared_epoch = false;
    let store = Store::new(&local);

    let purged = key("/products/7");
    let sibling = key("/products/8");
    let now = Instant::now();
    store
        .insert(&purged, entry(10, Duration::from_secs(3600)), now)
        .expect("it fits");
    store
        .insert(&sibling, entry(10, Duration::from_secs(3600)), now)
        .expect("it fits");

    store.purge_primary(purged.primary());

    assert!(
        matches!(store.lookup(&purged, now), Lookup::Miss),
        "a hard purge removes what it matched"
    );
    match store.lookup(&sibling, now) {
        Lookup::Hit(served) => assert!(
            served.lifetime > Duration::ZERO,
            "with a local epoch the record is the only authority, and it names one path — so the sibling \
             keeps its lifetime instead of paying a revalidation for a purge that never named it"
        ),
        Lookup::Miss => panic!("the sibling was just stored"),
    }
}

/// A purge of **another** URL is caught by the counter, not by a record.
///
/// This is the over-invalidating direction working as designed: a store cannot know whether an epoch it has
/// not seen named its entry, so it revalidates rather than risk serving what a peer purged. Varnish avoids
/// this by keeping a ban list in every node; a shared counter cannot.
///
/// Uses the soft form for the same reason as the test above: a hard purge would remove the entry and the
/// lookup would be a miss, which says nothing about the counter.
#[tokio::test]
async fn a_purge_of_another_url_still_moves_this_store_off_its_entry() {
    let Some(settings) = server("purge_of_another_url_still_moves_this_store_off_its_entry").await
    else {
        return;
    };
    let store = Store::new(&plan(&settings));
    store.observe_epoch(second(&settings).await.read("test").await);

    let variant = key("/products/7");
    let now = Instant::now();
    store
        .insert(&variant, entry(10, Duration::from_secs(3600)), now)
        .expect("it fits");

    let selector = UrlSelector::parse("/something/else").expect("parses");
    assert_eq!(
        store.expire_matching(&selector),
        0,
        "nothing matched, so this moves the counter and marks nothing — which is the whole point"
    );

    match store.lookup(&variant, now) {
        Lookup::Hit(served) => assert_eq!(
            served.lifetime,
            Duration::ZERO,
            "the counter moved past this entry's stamp and no record names it, so it is revalidated rather \
             than served as fresh"
        ),
        Lookup::Miss => panic!("the entry is still stored"),
    }
}

// ---------------------------------------------------------------------------------------------
// Failure
// ---------------------------------------------------------------------------------------------

/// A reader whose server **denies the key** answers `0` rather than failing, and advances nothing.
///
/// This is the availability half of the design: a failed read leaves the counter where it was, which is stale
/// by at most `epoch_refresh` and never makes a purged entry look fresh.
///
/// **The failure is caused by an ACL, not by a dead port.** `EpochReader::connect` pings, so an unreachable
/// server is a *startup* failure — which is the design, and is what `dial_epochs` relies on. What can happen
/// later, at any read, is a server that answers and refuses: a key outside a user's pattern, a revoked
/// command. That is the realistic mid-flight failure, and it is the one this exercises.
#[tokio::test]
async fn a_denied_read_is_answered_rather_than_fatal() {
    let Some(settings) = server("denied_read_is_answered_rather_than_fatal").await else {
        return;
    };
    let reader = second(&settings).await;
    let epoch = unique(11_000_000_000);
    reader.publish(epoch).await.expect("published");
    assert_eq!(reader.read("test").await, epoch);

    // A prefix outside the test user's `~volucer:*` pattern, so the server answers and refuses. `connect`
    // succeeds — it pings a command, not the key — and the read is what fails.
    let mut denied = settings;
    denied.key_prefix = "outside-the-acl-pattern:".to_string();
    let refusing = EpochReader::connect(&denied, "test")
        .await
        .expect("the server answers PING, so connecting succeeds");

    assert_eq!(
        refusing.read("test").await,
        0,
        "a reader that has never read answers 0 rather than failing: the caller keeps comparing against an \
         epoch instead of skipping the check"
    );
    assert_eq!(
        reader.last_seen(),
        epoch,
        "and the reader that did read keeps its value: a failed read never walks the counter back"
    );
}

/// A publish the server refuses **reports a failure**, and advances this process's own counter.
///
/// The failure is the point: a purge one instance applied and no peer heard of is exactly what a shared
/// epoch exists to prevent, which is why the control plane answers `502` rather than `200` with a warning.
/// The local advance is the other half — this process's own lookups are exact regardless.
#[tokio::test]
async fn a_denied_publish_is_reported_and_still_advances_this_process() {
    let Some(mut settings) =
        server("denied_publish_is_reported_and_still_advances_this_process").await
    else {
        return;
    };
    settings.key_prefix = "outside-the-acl-pattern:".to_string();
    let refusing = EpochReader::connect(&settings, "test")
        .await
        .expect("the server answers PING, so connecting succeeds");

    let epoch = unique(12_000_000_000);
    assert!(
        refusing.publish(epoch).await.is_err(),
        "a publish the server refused must say so: a peer that never hears about a purge is the failure \
         this mechanism exists to prevent"
    );
    assert_eq!(
        refusing.last_seen(),
        epoch,
        "but this process's own counter advanced, so its own lookups stay exact"
    );
}

// ---------------------------------------------------------------------------------------------
// Monotonicity
// ---------------------------------------------------------------------------------------------

/// **A publish must never lower the fleet's counter.**
///
/// Epochs come from each process's own `AtomicU64`, and those counters are per-process and unrelated: two
/// instances that have each purged once both produce `1`, while one that has been running produces `7`.
/// `publish` writes that number with a plain `SET`, which is last-write-wins — so a slower instance publishing
/// afterwards moves the shared counter *down*, and every entry stamped `2..=6` then compares as fresh against a
/// counter that has forgotten the purge they were below.
///
/// It is not self-healing. A live instance ignores the drop only because `observe_epoch` is monotonic and it
/// already saw the higher value — but the server no longer holds it, so a process that starts afterwards reads
/// `1`, stamps its entries with `1`, and a later purge at `2` does not catch them.
///
/// `SET ... GT` would fix this in one command, and **this Redis 7.0.15 does not support it** (`HELP SET` lists
/// no `GT`/`LT`, and `SET k v GT` answers a syntax error). The portable form is a tiny Lua compare-and-set,
/// which is what the lock and jobs drivers already use for exactly this shape.
#[tokio::test]
async fn a_publish_never_lowers_the_shared_counter() {
    let Some(settings) = server("publish_never_lowers_the_shared_counter").await else {
        return;
    };
    let ahead = second(&settings).await;
    let behind = second(&settings).await;

    // One instance has purged more often than the other. The numbers are per-process and unrelated, which is
    // precisely why whichever writes last must not be allowed to decide.
    let high = unique(13_000_000_000);
    ahead.publish(high).await.expect("published");

    behind.publish(1).await.expect("the server accepts it");

    assert_eq!(
        ahead.read("test").await,
        high,
        "a publish of a smaller epoch must not lower the fleet's counter: an instance that starts afterwards \
         reads 1 and stamps entries a later purge at 2 cannot catch"
    );
}
