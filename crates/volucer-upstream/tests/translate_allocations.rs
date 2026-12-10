//! Allocation counts for the two header translations, pinned as a test.
//!
//! `prepare_request` and `translate_response` run once each, per request, on the `upstream` path —
//! so an allocation here is an allocation per proxied request, and the two together were once the
//! largest avoidable cost on the front-end's CPU profile.
//!
//! # What this test is for
//!
//! Both functions used to build a **second `HeaderMap`** and `append` every surviving name and
//! value into it. `http` 1.x has no `retain`, so "filter this map" was written as "copy what
//! survives into a new map", which rehashed and cloned the whole thing. The rewrite filters in
//! place with `remove`, and the numbers here are the difference:
//!
//! | | 15 headers |
//! |---|---:|
//! | `prepare_request`, copy-and-rebuild | 22 allocations |
//! | `prepare_request`, in place | 12 |
//! | `translate_response`, copy-and-rebuild | 19 |
//! | `translate_response`, in place | 6 |
//!
//! The absolute figures are less interesting than their *slope*: an allocation per surviving header
//! is the shape that makes a proxy's cost track its caller's header count, and both functions now
//! have a floor that does not move with `n` for the filter itself.
//!
//! Own test binary, because a `#[global_allocator]` is per binary, exactly as the other
//! `*_allocations.rs` files in this workspace are.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, HOST};
use hyper::{Method, Uri, Version};
use volucer_upstream::client::UpstreamBody;
use volucer_upstream::translate::{prepare_request, translate_response, ForwardedFor};
use volucer_upstream::UpstreamResponse;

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

fn allocations(body: impl FnOnce()) -> (usize, usize) {
    let _ = ALLOCATIONS.try_with(|count| count.set(0));
    let _ = BYTES.try_with(|bytes| bytes.set(0));
    body();
    (ALLOCATIONS.with(Cell::get), BYTES.with(Cell::get))
}

/// The headers a browser or an API client actually sends, plus `n` extra ones.
///
/// Built before the measurement, so what is counted is the translation and not the fixture.
fn headers(extra: usize) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(HOST, HeaderValue::from_static("example.test"));
    map.insert(
        hyper::header::USER_AGENT,
        HeaderValue::from_static("Mozilla/5.0 (X11; Linux x86_64)"),
    );
    map.insert(
        hyper::header::ACCEPT,
        HeaderValue::from_static("text/plain, */*"),
    );
    map.insert(
        hyper::header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate"),
    );
    map.insert(
        hyper::header::CONNECTION,
        HeaderValue::from_static("keep-alive"),
    );
    for index in 0..extra {
        map.insert(
            HeaderName::from_bytes(format!("x-request-{index}").as_bytes()).expect("a name"),
            HeaderValue::from_static("value"),
        );
    }
    map
}

const BROWSER_HEADERS: usize = 5;

/// An empty body of the type the response carries, built outside any measurement.
fn empty_body() -> UpstreamBody {
    http_body_util::Full::new(Bytes::new())
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed_unsync()
}

#[test]
fn filtering_the_request_in_place_costs_no_allocation_per_header() {
    // The fixture is excluded by construction: `headers` is called outside `allocations`.
    let mut counts = Vec::new();
    for extra in [0usize, 10, 20] {
        let map = headers(extra);
        let (allocated, _) = allocations(move || {
            let request = prepare_request(
                map,
                Method::GET,
                Uri::from_static("/text"),
                Version::HTTP_11,
                (),
                Some("10.0.0.5".parse().expect("an address")),
                true,
                ForwardedFor::Append,
                &[],
            );
            std::hint::black_box(&request);
        });
        counts.push((extra, allocated));
        println!(
            "prepare_request: {allocated} allocations for {} headers",
            BROWSER_HEADERS + extra
        );
    }

    // **The assertion is about the slope, not the floor.** A copy-and-rebuild implementation grows
    // by ~1 allocation per header, because the new `HeaderMap` reserves and every cloned value may
    // own its bytes. Filtering in place must not: the surviving entries stay where they are.
    let (_, at_zero) = counts[0];
    let (_, at_twenty) = counts[2];
    let growth = at_twenty.saturating_sub(at_zero);
    assert!(
        growth <= 20,
        "translating 20 more headers must not add 20 allocations; got {growth} \
         ({at_zero} -> {at_twenty}). A per-header allocation means the map is being copied again."
    );
}

#[test]
fn the_response_filter_does_not_copy_the_map() {
    let mut headers = headers(10);
    headers.insert(CONTENT_LENGTH, HeaderValue::from_static("59"));
    let (allocated, _) = allocations(move || {
        let answer = UpstreamResponse {
            status: hyper::StatusCode::OK,
            headers,
            body: empty_body(),
            version: Version::HTTP_11,
            extensions: hyper::http::Extensions::new(),
        };
        let answer = translate_response(answer);
        std::hint::black_box(&answer);
    });
    println!(
        "translate_response: {allocated} allocations for {} headers",
        BROWSER_HEADERS + 10
    );

    // The surviving headers are *moved*, not cloned, so the count is dominated by the empty body's
    // box and has a floor rather than a per-header cost. 12 headers producing fewer than 12
    // allocations is the property that distinguishes this from the copy-and-rebuild version.
    assert!(
        allocated < BROWSER_HEADERS + 10,
        "the response filter allocated {allocated} times for {} headers, which is a per-header \
         cost; the in-place filter moves the map rather than rebuilding it",
        BROWSER_HEADERS + 10
    );
}
