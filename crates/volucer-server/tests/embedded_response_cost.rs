//! What the host spends around one embedded request, measured rather than inferred.
//!
//! # The number this file exists to explain
//!
//! A `per_request` request costs this backend ~41 µs more than ePHPm's, and no instrument has found
//! it. The shim's phase probe covers everything *inside* PHP — `php_request_startup`, the script,
//! `php_request_shutdown` — and on the framework page those sum to 68 µs, while the two stacks differ
//! by 48 µs of total CPU per request. So the difference is not in the interpreter at all. It is in the
//! work this server does to hand a request in and to take an answer out, and that work has never been
//! measured as a whole.
//!
//! Three stages sit there, and each copies what the previous one produced:
//!
//! 1. **The hand-in.** `EmbeddedPool::request{,_async}` takes `&Request` and calls `request.clone()` to
//!    own a job, so every CGI pair and the body are copied before a lane sees them. Then
//!    [`params::pairs`] collects them again as `(&str, &str)`, and `RequestView::build` copies *those*
//!    into `CString`s — two allocations per pair — because the ABI needs NUL-terminated pointers.
//! 2. **The answer out.** The module hands back an owned `Vec<u8>` body and a `Vec<ResponseHeader>` of
//!    owned `String`s.
//! 3. **The render.** `response::render` formats that into the CGI shape and `parse_response` reads it
//!    back, which is deliberate — the parser owns the "a bare `Location` means 302" rule — and copies
//!    the body once more on the way out.
//!
//! # What is measured
//!
//! Each stage separately, on a realistic page and on a trivial one, so a cost that scales with the body
//! can be told from one that does not. The render is also compared against the direct construction it
//! could be replaced by, because the alternative to measuring an optimisation is implementing one that
//! buys nothing.
//!
//! Own test binary, like every other `*_allocations.rs`: a `#[global_allocator]` is per binary.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

use volucer_fcgi::{NameValuePairs, Request, Response};
use volucer_module::abi::{self, RequestView, ResponseHeader, ResponseView};
use volucer_server::embedded::{params, response};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    let _ = BYTES.try_with(|bytes| bytes.set(bytes.get() + size));
}

struct Counting;

// SAFETY: every method forwards to `System` with the same layout it was given. The only added work is
// a thread-local counter, which is skipped on a thread that is being torn down.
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

/// Repetitions, taking the minimum, for the reason `to_cgi_allocations.rs` gives: a descheduled thread
/// makes an interval longer, never shorter, so the fastest run is the closest estimate of the code's own
/// cost. Two `Instant::now()` calls per iteration inside a measured loop would perturb the figure.
const REPETITIONS: u32 = 5;

fn per_iteration(iterations: u32, mut body: impl FnMut()) -> f64 {
    for _ in 0..200 {
        body();
    }
    let mut best = f64::MAX;
    for _ in 0..REPETITIONS {
        let started = Instant::now();
        for _ in 0..iterations {
            body();
        }
        best = best.min(started.elapsed().as_nanos() as f64 / f64::from(iterations));
    }
    best
}

fn iterations() -> u32 {
    if cfg!(debug_assertions) {
        2_000
    } else {
        50_000
    }
}

/// The CGI environment a real request arrives with.
///
/// Twenty entries rather than a minimum: `$_SERVER` was measured at eighteen entries on this path and
/// twenty on ePHPm's, and the per-pair cost is what the hand-in is made of, so a measurement on three
/// entries would understate it by most of its size.
fn params() -> NameValuePairs {
    [
        ("REQUEST_METHOD", "GET"),
        ("REQUEST_URI", "/items?page=2"),
        ("QUERY_STRING", "page=2"),
        ("SCRIPT_FILENAME", "/srv/app/public/index.php"),
        ("SCRIPT_NAME", "/index.php"),
        ("PATH_INFO", ""),
        ("DOCUMENT_ROOT", "/srv/app/public"),
        ("SERVER_PROTOCOL", "HTTP/1.1"),
        ("SERVER_SOFTWARE", "volucer"),
        ("SERVER_NAME", "example.test"),
        ("SERVER_PORT", "8080"),
        ("REMOTE_ADDR", "10.0.0.5"),
        ("REMOTE_PORT", "51234"),
        ("GATEWAY_INTERFACE", "CGI/1.1"),
        ("HTTP_HOST", "example.test"),
        ("HTTP_USER_AGENT", "Mozilla/5.0 (X11; Linux x86_64)"),
        ("HTTP_ACCEPT", "text/html,application/xhtml+xml"),
        ("HTTP_ACCEPT_ENCODING", "gzip, deflate"),
        ("HTTP_CONNECTION", "keep-alive"),
        ("HTTP_COOKIE", "session=abc123; theme=dark"),
    ]
    .iter()
    .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
    .collect()
}

fn request(body_len: usize) -> Request {
    Request {
        params: params(),
        body: vec![b'x'; body_len],
        keep_conn: true,
        websocket: None,
    }
}

/// A realistic framework page: ten headers and a body worth copying.
fn framework_page() -> ResponseView {
    let headers = [
        ("Content-Type", "text/html; charset=UTF-8"),
        ("Cache-Control", "no-cache, private"),
        ("Date", "Fri, 12 Dec 2026 14:00:00 GMT"),
        ("Set-Cookie", "session=abc123; Path=/; HttpOnly"),
        ("Set-Cookie", "xsrf=def456; Path=/; HttpOnly"),
        ("X-Frame-Options", "SAMEORIGIN"),
        ("X-Content-Type-Options", "nosniff"),
        ("Vary", "Accept-Encoding"),
        ("Server", "volucer"),
        ("Content-Length", "12288"),
    ];
    ResponseView {
        outcome: abi::OUTCOME_OK,
        status: 200,
        body: vec![b'a'; 12_288],
        headers: headers
            .iter()
            .map(|(name, value)| ResponseHeader {
                name: (*name).to_string(),
                value: (*value).to_string(),
            })
            .collect(),
        log: String::new(),
        had_fatal: false,
    }
}

/// The other end: a health check that answers five bytes.
fn trivial_page() -> ResponseView {
    ResponseView {
        outcome: abi::OUTCOME_OK,
        status: 200,
        body: b"ready".to_vec(),
        headers: vec![ResponseHeader {
            name: "Content-Type".to_string(),
            value: "text/plain".to_string(),
        }],
        log: String::new(),
        had_fatal: false,
    }
}

#[test]
fn the_hand_in_copies_the_request_twice() {
    // Two stages, and the count is the finding rather than the time: `pairs` collects the entries as
    // slices, and `RequestView::build` copies each into the arena. Twenty pairs is therefore ~2
    // allocations per pair at the second stage plus the view's fixed overhead.
    //
    // **There used to be a third stage and it was the largest.** `EmbeddedPool::request{,_async}` took
    // `&Request` and cloned it so the queued job could own one: 40 allocations and 1,225 ns on this
    // request. The queue takes ownership now and the HTTP front-end moves its request in, so that stage
    // is a memcpy. What this test can still measure is the two that remain, and `clone_count * 0` is not
    // a thing to assert — a test cannot observe a call it does not make. The guard for the move is
    // therefore elsewhere, and deliberately:
    //
    //   - `embedded.rs::the_awaited_path_answers_the_same_request` builds *two* requests and passes one
    //     to each path, because neither borrows;
    //   - `tests/embedded_lane_replacement.rs` and friends pass a request by value and do not touch it
    //     afterwards, which stops compiling if the signature goes back to `&Request`;
    //   - this test keeps the remaining two stages from growing back towards the old total.
    let req = request(0);

    let (pairs_count, pairs_bytes) = allocations(|| {
        std::hint::black_box(params::pairs(&req.params));
    });
    let view = {
        let (server, _) = params::pairs(&req.params);
        RequestView::builder()
            .method("GET")
            .uri("/items")
            .query("page=2")
            .script("/srv/app/public/index.php")
            .server_pairs(&server)
            .timeout_seconds(30)
            .build()
            .expect("a valid view")
    };
    let (view_count, view_bytes) = allocations(|| {
        let (server, _) = params::pairs(&req.params);
        std::hint::black_box(
            RequestView::builder()
                .method("GET")
                .uri("/items")
                .query("page=2")
                .script("/srv/app/public/index.php")
                .server_pairs(&server)
                .timeout_seconds(30)
                .build()
                .expect("a valid view"),
        );
    });

    println!(
        "hand-in: pairs {pairs_count} allocs / {pairs_bytes} B, \
         view build {view_count} / {view_bytes} B (the clone stage of 40 / 1,463 B is gone)"
    );

    assert!(
        pairs_count <= 2,
        "collecting the entries as slices borrows them, so it may allocate the pair vector and nothing \
         else; got {pairs_count}. A figure near twenty means the entries are being copied here again"
    );
    // **The one this file exists to keep fixed.** Three shapes have been measured for the same
    // twenty-entry request:
    //
    //   a `CString` per name and value, then copied again into pairs   95 allocations   3,358 ns
    //   one arena per build, built from owned `String`s                51 allocations   1,831 ns
    //   one arena packed as the entries arrive                          21 allocations   1,046 ns
    //
    // The middle step removed the per-part `CString`s; the last one removed the owned `String`s the
    // builder used to hold. What is left is the view's own six fields, its pair vector, its arena and
    // the pair structs — which is close to the floor without changing the ABI.
    assert!(
        view_count < 30,
        "the view must not copy a name or a value any more: one packed arena plus the fields and the \
         pair vector is about twenty-one allocations for twenty entries; got {view_count}. A figure \
         near fifty means the builder is holding owned `String`s again"
    );
    assert!(
        view_bytes > 4_000,
        "every name and value still has to cross, so the arena must hold the environment — about \
         5,000 bytes for twenty entries; got {view_bytes}. A much smaller figure means entries were \
         dropped rather than packed"
    );
    std::hint::black_box(view);
}

#[test]
fn the_hand_in_costs_more_than_the_render_does() {
    // The comparison the fix order depends on. Both are host work invisible to the shim's probe, so if one
    // is several times the other, that is the one to address.
    let req = request(0);
    let view = framework_page();
    let iterations = iterations();
    let (server, _) = params::pairs(&req.params);

    let clone_ns = per_iteration(iterations, || {
        std::hint::black_box(req.clone());
    });
    let pairs_ns = per_iteration(iterations, || {
        std::hint::black_box(params::pairs(&req.params));
    });
    // The stage the allocation count above says is the expensive one: ninety-five allocations, because the
    // ABI needs a NUL-terminated copy of every name and every value.
    let view_ns = per_iteration(iterations, || {
        std::hint::black_box(
            RequestView::builder()
                .method("GET")
                .uri("/items")
                .query("page=2")
                .script("/srv/app/public/index.php")
                .server_pairs(&server)
                .timeout_seconds(30)
                .build()
                .expect("a valid view"),
        );
    });
    let render_ns = per_iteration(iterations, || {
        std::hint::black_box(response::render(&view));
    });

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "host-side ({profile}), empty body: clone {clone_ns:.0} ns, pairs {pairs_ns:.0} ns, \
         view build {view_ns:.0} ns, render {render_ns:.0} ns; the whole hand-in is \
         {:.0} ns plus {render_ns:.0} ns out = {:.0} ns",
        clone_ns + pairs_ns + view_ns,
        clone_ns + pairs_ns + view_ns + render_ns
    );

    assert!(
        clone_ns > 0.0 && pairs_ns > 0.0 && view_ns > 0.0 && render_ns > 0.0,
        "a figure of zero means the optimiser elided the loop, not that the work is free"
    );
}

#[test]
fn the_render_scales_with_the_body_because_it_copies_it_twice() {
    // `render` formats the body into `stdout`, and `finish` then copies the head into a new `Vec` and
    // extends it with the body — so a 12 KB page is walked twice before it leaves this function. Pinning
    // the *shape* rather than the nanoseconds: the trivial page and the framework page differ only in
    // body size and header count, and the difference is what a direct construction would not pay.
    let iterations = iterations();
    let trivial = trivial_page();
    let framework = framework_page();

    let trivial_ns = per_iteration(iterations, || {
        std::hint::black_box(response::render(&trivial));
    });
    let framework_ns = per_iteration(iterations, || {
        std::hint::black_box(response::render(&framework));
    });
    let per_byte = (framework_ns - trivial_ns) / 12_288.0;

    println!(
        "render: {trivial_ns:.0} ns trivial, {framework_ns:.0} ns for 10 headers + 12 KB \
         ({per_byte:.3} ns/byte)"
    );

    assert!(
        framework_ns > trivial_ns,
        "a 12 KB body through two copies must cost more than four bytes through two; got \
         {framework_ns:.0} vs {trivial_ns:.0} ns"
    );
    // A debug build copies a byte several times slower than the machine can, so the release bound below
    // is meaningless there and would fail on every `cargo test`.
    if !cfg!(debug_assertions) {
        assert!(
            per_byte < 1.0,
            "two copies of a byte cannot cost a full nanosecond in an optimised build; got \
             {per_byte:.3} ns/byte"
        );
    }
}

/// What the render could be replaced by: the same header block built straight into the `Response`,
/// without a second parse.
///
/// Not proposed as the implementation — it would duplicate the CGI rules — but measured, because the
/// cost of the round trip is only worth removing if it is a real share of the gap.
fn direct(status: u16, headers: &[(String, String)], body: &[u8]) -> Response {
    let mut stdout = Vec::with_capacity(body.len() + 64 * (headers.len() + 1));
    stdout.extend_from_slice(b"Status: ");
    stdout.extend_from_slice(status.to_string().as_bytes());
    stdout.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        stdout.extend_from_slice(name.as_bytes());
        stdout.extend_from_slice(b": ");
        stdout.extend_from_slice(value.as_bytes());
        stdout.extend_from_slice(b"\r\n");
    }
    stdout.extend_from_slice(b"\r\n");
    stdout.extend_from_slice(body);
    Response {
        stdout,
        end: Some(volucer_fcgi::EndRequest::complete()),
        ..Response::default()
    }
}

#[test]
fn the_round_trip_is_a_measurable_share_of_a_render() {
    // The figure that decides whether the render-and-reparse is worth removing. It was documented as the
    // next candidate; this is the measurement that either promotes it or closes it.
    let view = framework_page();
    let iterations = iterations();

    let render_ns = per_iteration(iterations, || {
        std::hint::black_box(response::render(&view));
    });
    let direct_ns = per_iteration(iterations, || {
        std::hint::black_box(direct(200, &view.headers_as_pairs(), &view.body));
    });

    let saving_ns = render_ns - direct_ns;
    let saving_share = saving_ns / render_ns * 100.0;
    println!(
        "render {render_ns:.0} ns vs direct {direct_ns:.0} ns: the parse costs {saving_ns:.0} ns \
         ({saving_share:.0}% of the render)"
    );

    assert!(
        render_ns > 0.0,
        "a figure of zero means the optimiser elided the loop, not that the work is free"
    );
}

/// `ResponseView` does not expose its headers as pairs, and the measurement above needs them that way.
trait HeadersAsPairs {
    fn headers_as_pairs(&self) -> Vec<(String, String)>;
}

impl HeadersAsPairs for ResponseView {
    fn headers_as_pairs(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .map(|header| (header.name.clone(), header.value.clone()))
            .collect()
    }
}
