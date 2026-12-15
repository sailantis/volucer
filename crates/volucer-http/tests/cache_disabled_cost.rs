//! What a request costs a deployment that **does not** cache, measured rather than assumed.
//!
//! The plan's first completion gate is "disabled mode has a measured, negligible request-path cost", and it is the
//! gate that decides whether this feature is safe to ship at all: every existing deployment gets this code on
//! upgrade, and one whose `[server.cache]` table is absent must not pay for a feature it did not ask for. "Negligible"
//! is only a claim if something counts, so this counts.
//!
//! # What is measured, and why at this seam
//!
//! The disabled path is two questions and no work:
//!
//! 1. **which site's entries** — `Pools::for_site`, which is a `BTreeMap` lookup and answers `None` for a process that
//!    allocated no store;
//! 2. **may this request be cached** — `ResolvedSiteCache::decide`, which tests one `bool` and returns `Disabled`.
//!
//! Everything after those two is guarded by their answer, so measuring them measures the whole cost: a lookup that
//! returned `Decision::uncached` from there never builds a key, never touches a shard, and never reaches a producer
//! through any cache-specific branch. That is why the assertion is **zero allocations**, not "few": an allocation per
//! request here would be a heap round-trip on every request of every deployment that never turned the feature on,
//! which is the sort of regression that is invisible in a benchmark and obvious in a profile nobody runs.
//!
//! # Why the bypass case is here too
//!
//! A deployment *with* a cache still has requests it must not touch — a `POST`, a request carrying `Cookie` — and
//! those are refusals after the same two questions. A refusal that allocated would be a per-request cost paid by
//! exactly the traffic a cache exists to keep out of, so both are asserted together.
//!
//! Own test binary, like every other `allocations.rs`: a `#[global_allocator]` is per binary.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

use volucer_core::cache::{CacheDecision, CacheRequest, SiteCache};
use volucer_core::clientip::HeaderLookup;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    let _ = BYTES.try_with(|bytes| bytes.set(bytes.get() + size));
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `body` and report the allocations it made: `(count, bytes)`.
fn allocations(body: impl FnOnce()) -> (usize, usize) {
    let _ = ALLOCATIONS.try_with(|count| count.set(0));
    let _ = BYTES.try_with(|bytes| bytes.set(0));
    body();
    (ALLOCATIONS.with(Cell::get), BYTES.with(Cell::get))
}

/// A header lookup with nothing in it.
struct NoHeaders;

impl HeaderLookup for NoHeaders {
    fn header(&self, _name: &str) -> Option<&str> {
        None
    }
}

/// A `GET` on a path, which is the shape a cache is *for* — so it is the hardest case to be free.
fn get<'a>(path: &'a str, headers: &'a NoHeaders) -> CacheRequest<'a> {
    CacheRequest {
        method: "GET",
        path,
        host: Some("example.test"),
        headers,
    }
}

/// Resolve a configuration into the pair the request path consults, exactly as `serve` does.
///
/// The production resolver, not a fixture built for the test: a measurement taken against a hand-assembled policy
/// would say nothing about what a deployment runs.
fn resolve(text: &str) -> (SiteCache, std::sync::Arc<volucer_cache::Pools>) {
    let config = volucer_core::config::Config::from_toml(text).expect("the file parses");
    config.validate().expect("the file validates");
    volucer_cache::Pools::from_config(&config).expect("the cache resolves")
}

/// **A deployment that never wrote `[server.cache]` pays nothing but two question.**
///
/// This is the upgrade case, and the numbers have to be exactly zero rather than small: a cache that allocated on
/// every request of a deployment that did not enable it would be a cost taken on behalf of nobody.
#[test]
fn a_request_on_a_site_with_no_cache_allocates_nothing() {
    let (cache, pools) = resolve(
        r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[backends.app]
kind = "worker"
command = "php worker.php"
"#,
    );
    assert!(
        pools.is_empty(),
        "the fixture has to be a deployment that really allocated no cache, or this measures nothing"
    );

    let site = volucer_core::config::DEFAULT_SITE_KEY;
    let policy = cache.for_site(site).expect("the default site resolves");
    let headers = NoHeaders;

    // **Warmed first, and that matters.** `for_site` is a `BTreeMap` lookup and `decide` is a `bool` test, so there
    // is nothing to warm — but a first call that did allocate once (a `OnceLock`, a lazily built table) would make the
    // measurement depend on which iteration it landed in. One untimed call puts that ahead of the count.
    let _ = policy.decide(&get("/", &headers));

    let (count, bytes) = allocations(|| {
        // A path that a rule *would* match in a caching deployment, so the disabled answer is not being helped by a
        // request shape no rule covers.
        std::hint::black_box(pools.for_site(site));
        let decision = policy.decide(&get("/products/7?page=2", &headers));
        std::hint::black_box(&decision);
        assert_eq!(
            decision,
            CacheDecision::Disabled,
            "the fixture must be a deployment whose cache is off"
        );
    });

    assert_eq!(
        count, 0,
        "a request on a deployment that does not cache must not allocate at all; it made {count} \
         allocations totalling {bytes} bytes"
    );
}

/// **A refusal after the decision allocates nothing either.**
///
/// A deployment that *does* cache still refuses most of its traffic: a `POST`, a request with a `Cookie`, a path in
/// its bypass table. Those are the requests a cache is meant to keep away from itself, so a refusal that allocated
/// would charge exactly the traffic the feature exists to avoid.
#[test]
fn a_refused_request_allocates_nothing_however_the_refusal_is_reached() {
    let (cache, _pools) = resolve(
        r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[backends.app]
kind = "worker"
command = "php worker.php"

[server.cache]
enabled = true
max_bytes = "8MiB"

[server.cache.bypass]
paths = ["/admin/*"]
"#,
    );
    let policy = cache
        .for_site(volucer_core::config::DEFAULT_SITE_KEY)
        .expect("the default site resolves");
    let headers = NoHeaders;

    // A `POST`: the method test is the first thing `decide` does, so this is the cheapest refusal there is.
    let post = CacheRequest {
        method: "POST",
        path: "/products/7",
        host: Some("example.test"),
        headers: &headers,
    };
    assert!(
        !matches!(policy.decide(&post), CacheDecision::Cache(_)),
        "a POST must not be cacheable"
    );

    // A bypassed path: the same answer, reached by walking the path table instead.
    assert!(
        !matches!(
            policy.decide(&get("/admin/users", &headers)),
            CacheDecision::Cache(_)
        ),
        "a bypassed path must not be cacheable"
    );

    let (count, bytes) = allocations(|| {
        std::hint::black_box(policy.decide(&post));
        std::hint::black_box(policy.decide(&get("/admin/users", &headers)));
    });
    assert_eq!(
        count, 0,
        "a refused request must not allocate; the two refusals made {count} allocations totalling {bytes} bytes"
    );
}

/// The cost in time, printed for the record and bounded loosely so a real regression is caught.
///
/// A bound of nanoseconds rather than zero, because a `bool` test and a map lookup are not free — the claim is that
/// they are **noise against a request**, not that they do not happen. The existing measurements in this crate put a
/// whole `GET /items` at hundreds of microseconds, so a per-request cache decision in the low nanoseconds is four
/// orders of magnitude below what anybody can observe.
///
/// Only asserted in a release build: an unoptimised build does not inline `decide`, and a debug-mode figure would say
/// more about `rustc -O0` than about this code.
#[test]
fn the_disabled_path_costs_nanoseconds_not_microseconds() {
    let (cache, pools) = resolve(
        r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[backends.app]
kind = "worker"
command = "php worker.php"
"#,
    );
    let site = volucer_core::config::DEFAULT_SITE_KEY;
    let policy = cache.for_site(site).expect("the default site resolves");
    let headers = NoHeaders;

    const ROUNDS: u32 = 200_000;
    // Warmed, for the reason the allocation test explains.
    let _ = policy.decide(&get("/", &headers));

    let started = Instant::now();
    for _ in 0..ROUNDS {
        let store = std::hint::black_box(pools.for_site(std::hint::black_box(site)));
        let decision = std::hint::black_box(
            policy.decide(&get(std::hint::black_box("/products/7?page=2"), &headers)),
        );
        std::hint::black_box((store, decision));
    }
    let elapsed = started.elapsed();
    let per_request = elapsed.as_nanos() as f64 / f64::from(ROUNDS);

    // Printed either way, so the number is in the log whether or not the assertion runs.
    println!(
        "the disabled cache path costs {per_request:.1} ns per request ({ROUNDS} rounds in {elapsed:?})"
    );

    if !cfg!(debug_assertions) {
        assert!(
            per_request < 200.0,
            "the disabled path measured {per_request:.1} ns per request. It is a map lookup and a bool test; \
             anything above a couple of hundred nanoseconds means the disabled path started doing work"
        );
    }
}
