//! A real PHP worker behind the front-end: the end-to-end path.
//!
//! The tests that need `php` and the shipped SDK: a request reaches a worker process, the CGI
//! environment is what the application reads, bodies and headers survive the hop, and the pool
//! answers concurrently rather than a runtime-thread at a time. Everything here skips, with a
//! printed reason, on a machine without a worker — see `volucer_testkit` for why a skip is a
//! failure under `VOLUCER_E2E=1`.
//!
//! `server!` and `read_one_response` live here rather than in `harness` because both are
//! worker-backed: a `macro_rules!` is scoped to the module that defines it and has to appear before
//! its first use, and the only thing that reads two responses off one socket is the keep-alive
//! test.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use volucer_fcgi::Routing;
use volucer_http::HttpLimits;
use volucer_http::HttpStats;
use volucer_server::Dispatcher;

use crate::harness::*;

/// A `Server` for a test, or a printed reason why it cannot run.
macro_rules! server {
    ($workers:expr) => {
        match Server::with_workers($workers) {
            Some(server) => server,
            None => return,
        }
    };
}

#[test]
fn a_get_reaches_the_php_worker_and_comes_back() {
    let server = server!(2);

    let response = get(&server.address, "/health");

    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    assert!(
        body.contains("ok"),
        "the worker's body did not arrive: {body}"
    );
    // The body was produced by PHP, so Content-Length has to describe it.
    assert_eq!(
        response.header("content-length").expect("a content length"),
        response.body.len().to_string()
    );
}

#[test]
fn a_path_and_query_string_reach_php_intact() {
    let server = server!(2);

    let response = get(&server.address, "/echo?x=1&y=two%20words");

    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    // The example worker echoes the URI and the parsed query, so this asserts
    // that both REQUEST_URI and QUERY_STRING survived the translation.
    assert!(body.contains("/echo"), "{body}");
    assert!(body.contains("x=1"), "{body}");
}

#[test]
fn a_post_body_reaches_the_application_byte_for_byte() {
    let server = server!(2);

    let payload = "abcdefghij-a-marker-string";
    let request = format!(
        "POST /echo HTTP/1.1\r\nHost: example.test\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let response = exchange(&server.address, request.as_bytes());

    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    assert!(
        body.contains(&format!("payload: {payload}")),
        "the body did not arrive intact: {body}"
    );
    // The application's own count must agree with what PHP read.
    assert!(
        body.contains(&format!("body: {} bytes", payload.len())),
        "the declared length and the received body disagree: {body}"
    );
}

/// A body with no declared length, to a worker whose connection is **awaited**.
///
/// Two things have to be true at once for this to be a meaningful test, and neither was covered
/// before: the worker must advertise `stream_request_body` (so the front-end opens a pump rather
/// than buffering), and its slot must hold an `Awaited` exchange (so the pump's pull closure is
/// called from inside a runtime rather than from an exchange thread).
///
/// `socket` is the transport that makes the second true for a *spawned* worker, and it is the
/// default only on Windows — so before this test existed, the awaited streamed path was exercised
/// on exactly one platform, and a `pipe` platform had no coverage of it at all.
///
/// The body is sent chunked, which is what selects the streaming path: a declared `Content-Length`
/// takes the buffered route and would pass even if streaming were broken.
#[test]
fn a_streamed_body_reaches_an_awaited_worker() {
    let Some(server) =
        Server::with_worker_transport(2, volucer_core::config::WorkerTransport::Socket)
    else {
        return;
    };

    let payload = "abcdefghij-a-marker-string";
    let request = format!(
        "POST /echo HTTP/1.1\r\nHost: example.test\r\nContent-Type: text/plain\r\n\
         Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
         {:x}\r\n{payload}\r\n0\r\n\r\n",
        payload.len()
    );
    let response = exchange(&server.address, request.as_bytes());

    // A `502` here is the whole failure mode this guards: the pump's closure called
    // `blocking_recv` from inside a runtime, panicked, and the request was answered as a bad
    // gateway instead of reaching PHP.
    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    assert!(
        body.contains(&format!("payload: {payload}")),
        "the streamed body did not arrive intact: {body}"
    );
    assert!(
        body.contains(&format!("body: {} bytes", payload.len())),
        "the streamed body's length disagreed with what PHP read: {body}"
    );
}

/// A large response from a *worker* arrives whole.
///
/// This is the counterpart to `a_streamed_body_reaches_an_awaited_worker`, and it exists because the
/// fix for a bodyless request changed which dispatch function a `GET` takes: the hop-less path uses
/// `dispatch_to_relayed_async`, which relays a response past `max_stream_bytes`, where the blocking
/// path it used to take returned a buffered one. A regression there would truncate or fail a large
/// download rather than slow anything down, so it is asserted end to end against a real worker.
///
/// `/big` is 800 KB of repeated text — well past any plausible chunk size, so a length/flag
/// disagreement anywhere in the relay would show up as a short or malformed body rather than as a
/// silent pass.
#[test]
fn a_large_response_from_a_worker_arrives_whole() {
    let server = server!(2);

    let response = get(&server.address, "/big");

    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(
        response.body.len(),
        800_000,
        "the relayed response was not the size the application sent"
    );
    assert!(
        response.body.iter().all(|byte| *byte == b'a'
            || *byte == b'b'
            || *byte == b'c'
            || *byte == b'd'
            || *byte == b'e'
            || *byte == b'f'
            || *byte == b'g'
            || *byte == b'h'),
        "the relayed response contains bytes the application never wrote"
    );
}

#[test]
fn request_headers_become_the_cgi_environment() {
    let server = server!(2);

    let request = "GET /headers HTTP/1.1\r\nHost: example.test\r\nX-Marker: a-value\r\nConnection: close\r\n\r\n";
    let response = exchange(&server.address, request.as_bytes());

    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    // `X-Marker` is only visible to PHP as `HTTP_X_MARKER`, so finding it proves
    // the header made the round trip through the CGI environment.
    assert!(body.contains("a-value"), "{body}");
}

#[test]
fn an_application_error_is_a_500_and_the_worker_survives() {
    let server = server!(2);

    // The example worker's `/boom` route throws, and the SDK turns an uncaught
    // throwable into a 500 while keeping the worker alive — which is the property
    // that gives worker mode its value.
    let response = get(&server.address, "/boom");

    assert_eq!(response.status, 500, "{response:?}");
    let body = response.text();
    assert!(body.contains("Internal Server Error"), "{body}");

    // And the same worker must still serve the next request: a failing request is
    // not a failing process.
    let after = get(&server.address, "/health");
    assert_eq!(after.status, 200, "{after:?}");
}

#[test]
fn a_missing_script_is_a_404_without_troubling_the_backend() {
    // No front controller, so only a real file can be served. Two things make this
    // a 404 rather than a gateway error: the routing layer resolves the path
    // before dispatch, and the backend here is deliberately unreachable, so a
    // backend failure could not be mistaken for it.
    let routing = Routing {
        document_root: Path::new("a-directory-that-does-not-exist").to_path_buf(),
        front_controller: None,
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");

    let Some(server) = Server::start(
        dispatcher,
        routing,
        HttpLimits::default(),
        Default::default(),
    ) else {
        return;
    };
    let response = get(&server.address, "/nothing.php");

    assert_eq!(response.status, 404, "{response:?}");
    assert_eq!(response.reason, "Not Found");
    assert!(response.text().contains("not found"), "{}", response.text());
}

/// **A refused connection must not spend the slot it was refused.**
///
/// The accept loop increments the connection counter and then compares it against the ceiling. The
/// refusal path used to `continue` without undoing that increment, so every connection turned away
/// leaked one slot for the life of the process and the listener could never recover: once `active`
/// had passed the ceiling by the number of connections ever refused, *every* subsequent accept was
/// refused too, including the ones the refusals had themselves freed room for.
///
/// Measured on a deployment under a concurrency sweep: `active=1276805` against a ceiling of 512,
/// serving zero requests, on a server that had been healthy a minute earlier. One burst retired the
/// listener permanently, and nothing about it was recoverable at runtime.
///
/// The assertion is on the listener *recovering*, not on the counter, because recovery is the
/// contract an operator cares about — and because a counter could be made to read correctly while
/// the accept loop still refused.
///
/// **The burst has to be concurrent**, and this test was wrong the first time because it was not: a
/// serial sequence never has more than one connection open, so it never reaches the ceiling and
/// never takes the refusal path at all. It passed against the leaking code for that reason alone.
/// Here `BURST` sockets are held open together against a ceiling of 2, so `BURST - 2` of them are
/// genuinely refused.
#[test]
fn a_refused_connection_gives_its_slot_back() {
    const CEILING: usize = 2;
    const BURST: usize = 24;

    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let limits = HttpLimits {
        max_connections: CEILING,
        ..HttpLimits::default()
    };

    let Some(server) = Server::start(dispatcher, routing, limits, Default::default()) else {
        return;
    };

    // Every socket is opened and *held*, with no request written. An admitted connection waits on
    // its first request, so the admitted ones stay open and the ceiling is genuinely reached — which
    // is what makes the rest take the refusal path.
    let held: Vec<TcpStream> = (0..BURST)
        .filter_map(|_| TcpStream::connect(&server.address).ok())
        .collect();
    assert_eq!(
        held.len(),
        BURST,
        "the listener must be reachable to test its ceiling"
    );

    // Long enough for the accept loop to have handled all of them: it takes one per `accept`, and a
    // refusal is immediate, so this only has to cover scheduling.
    std::thread::sleep(Duration::from_millis(500));
    drop(held);

    // The last admitted connection's task must finish before the slots are free again. A connection
    // that is dropped by the client is noticed at the next read, so give the listener a moment
    // rather than racing it.
    std::thread::sleep(Duration::from_millis(300));

    // The bug's signature: a request that should be admitted is refused instead. With the leak this
    // is a connect that is accepted and then dropped with no response at all, which `exchange`
    // reports as a panic on "no header terminator".
    let response = get(&server.address, "/");

    // The backend is unreachable on purpose, so the only acceptable outcome is the front-end's own
    // 502. A 502 proves the connection was admitted, dispatched and answered; the status itself is
    // the unreachable backend's, not the listener's.
    assert!(
        response.status == 502,
        "the listener did not recover after its refusals: {} {}",
        response.status,
        response.reason
    );
}

/// **`max_connections = 0` means no ceiling, and the listener has to agree.**
///
/// `[server] max_connections` documents `0` as unlimited, `--startup` prints "(no ceiling)" for it,
/// and `config/tests/endpoints.rs` asserts the value reads through as `0`. The accept loop then
/// compared `active > 0`, which is true for every connection, so the one setting that promises to
/// admit everybody admitted nobody — the exact opposite, and only on the deployments that had turned
/// the limit off.
///
/// Asserted through the listener rather than on the parsed value, because the parsed value was
/// already right; it was the comparison that disagreed with it.
#[test]
fn a_zero_ceiling_admits_connections() {
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let limits = HttpLimits {
        max_connections: 0,
        ..HttpLimits::default()
    };

    let Some(server) = Server::start(dispatcher, routing, limits, Default::default()) else {
        return;
    };

    // More connections than the *default* ceiling would allow would also be a fine test, but a
    // handful is enough: with the broken comparison the very first one is refused.
    let held: Vec<TcpStream> = (0..8)
        .filter_map(|_| TcpStream::connect(&server.address).ok())
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    drop(held);

    let response = get(&server.address, "/");
    assert!(
        response.status == 502,
        "a zero ceiling refused a connection: {} {}",
        response.status,
        response.reason
    );
}

/// **A refusal storm is a few log lines, not one per refused connection.**
///
/// A listener held at its `max_connections` ceiling by a client pool that keeps every connection
/// open refuses continuously, and logging each refusal is both a disk-fill vector and the moment
/// the process can least afford the work. Measured on this box: 600 keep-alive clients against the
/// default 512 ceiling wrote **1,722,771 warning lines / 143 MB in twelve seconds**, while the same
/// cell under the ceiling wrote 902 bytes.
///
/// Asserted on the *decision*, not on captured log output, because the property that matters is how
/// often the accept loop chooses to narrate — and because a million simulated refusals are
/// deterministic while a million real ones are a slow test.
///
/// Both halves are pinned: the count has to stay small, and the per-connection record
/// ([`HttpStats::rejected`]) has to stay exact, because that is what the metric and the shutdown
/// line read.
#[test]
fn a_refusal_storm_is_reported_in_a_handful_of_lines() {
    use std::sync::atomic::Ordering;

    let stats = HttpStats::default();
    let mut logged = 0usize;

    // A million refusals, which is roughly half a second at the rate this was measured at.
    for _ in 0..1_000_000u64 {
        stats.rejected.fetch_add(1, Ordering::Relaxed);
        if stats.should_report_rejection() {
            logged += 1;
        }
    }

    assert!(
        logged <= 32,
        "a million refusals produced {logged} log lines; this is the flood the watermark exists to stop"
    );
    assert!(
        logged >= 2,
        "the storm has to be reported as it grows, not only once — got {logged}"
    );
    assert_eq!(
        stats.rejected.load(Ordering::Relaxed),
        1_000_000,
        "the exact count must survive the log rate limiting; it is the exported metric"
    );
}

/// **A storm that has ended is reported again the next time one starts.**
///
/// The hysteresis has to be one-sided: a listener sitting *at* its ceiling admits and refuses
/// alternately (a slot frees, the next accept is admitted, the one after is refused), so clearing
/// the watermark on any admission would re-enable per-connection logging and reproduce the flood.
/// It clears only once the listener is comfortably under the ceiling.
#[test]
fn a_second_storm_is_reported_and_one_at_the_ceiling_is_not_closed() {
    use std::sync::atomic::Ordering;

    const LIMIT: usize = 512;
    let stats = HttpStats::default();

    // First storm: one refusal, reported, and the watermark is set.
    stats.rejected.fetch_add(1, Ordering::Relaxed);
    assert!(
        stats.should_report_rejection(),
        "the first refusal is always logged"
    );
    assert_eq!(stats.rejections_reported.load(Ordering::Relaxed), 1);

    // Sitting at the ceiling: an admission at 512 against a limit of 512 must NOT clear it.
    // Asserted on the watermark rather than on the next decision, because the *next* refusal is
    // legitimately logged anyway — 1 -> 2 is a doubling of the running total — so a
    // decision-based assertion passes whether or not the storm was closed, and proves nothing.
    stats.close_rejection_storm(LIMIT, LIMIT);
    assert_eq!(
        stats.rejections_reported.load(Ordering::Relaxed),
        1,
        "a listener at its ceiling must not treat an alternating admit/refuse as the storm ending"
    );

    // Comfortably under it: the storm is over and the watermark is released.
    stats.close_rejection_storm(LIMIT / 2, LIMIT);
    assert_eq!(
        stats.rejections_reported.load(Ordering::Relaxed),
        0,
        "half the ceiling is where the storm counts as over"
    );

    // …so the next refusal is reported at once rather than waiting for a doubling.
    stats.rejected.fetch_add(1, Ordering::Relaxed);
    assert!(
        stats.should_report_rejection(),
        "the first refusal after a storm ended has to be logged immediately"
    );
}

#[test]
fn an_unreachable_backend_is_a_502() {
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");

    let Some(server) = Server::start(
        dispatcher,
        routing,
        HttpLimits::default(),
        Default::default(),
    ) else {
        return;
    };

    // The path routes to the front controller, so the failure is the backend being
    // unreachable rather than the script being missing.
    let response = get(&server.address, "/health");

    assert_eq!(response.status, 502, "{response:?}");
    assert_eq!(response.reason, "Bad Gateway");
}

#[test]
fn an_oversized_body_is_refused_with_a_413() {
    let config = unreachable_config();
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&config, routing.clone()).expect("a dispatcher");

    // A tiny limit, so the refusal is observable without sending megabytes.
    let limits = HttpLimits {
        max_body_bytes: 64,
        ..HttpLimits::default()
    };
    let Some(server) = Server::start(dispatcher, routing, limits, Default::default()) else {
        return;
    };

    let payload = "x".repeat(256);
    let request = format!(
        "POST /echo HTTP/1.1\r\nHost: example.test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let response = exchange(&server.address, request.as_bytes());

    // The limit is enforced while the body is read, so this is refused before any
    // backend is reached — which is why an unreachable backend does not turn it
    // into a 502.
    assert_eq!(response.status, 413, "{response:?}");
}

#[test]
fn concurrent_requests_are_served_in_parallel() {
    let server = server!(4);

    // Four workers means four slots, so four simultaneous requests can all be in
    // flight at once. If the front-end serialised them behind a single blocking
    // call, the total time would be roughly the sum of the parts. The assertion is
    // deliberately loose — a smoke test for the boundary, not a benchmark.
    let started = std::time::Instant::now();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let address = server.address.clone();
        handles.push(std::thread::spawn(move || get(&address, "/health")));
    }
    let responses: Vec<Exchange> = handles
        .into_iter()
        .map(|handle| handle.join().expect("a client thread"))
        .collect();

    for response in &responses {
        assert_eq!(response.status, 200, "a concurrent request failed");
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "four parallel requests took {:?}",
        started.elapsed()
    );
}

#[test]
fn an_upgrade_h2c_offer_is_answered_in_http_1_1() {
    // Pinned as a *decision* rather than as a limitation. `hyper-util`'s `auto::Builder` only
    // honours an `Upgrade` through `serve_connection_with_upgrades`; `listener/connection.rs` calls plain
    // `serve_connection`, and the choice is deliberate: prior knowledge is what a real reverse
    // proxy uses for h2c, and a browser-facing listener gets HTTP/2 over ALPN instead.
    //
    // The gap was pre-existing and unrecorded. A test is what makes it a decision, because a
    // `hyper` upgrade that started honouring the offer would otherwise change this silently.
    let server = server!(2);

    let request = concat!(
        "GET /health HTTP/1.1\r\n",
        "Host: example.test\r\n",
        "Connection: Upgrade, HTTP2-Settings\r\n",
        "Upgrade: h2c\r\n",
        "HTTP2-Settings: AAMAAABkAAQAAP__\r\n",
        "Connection: close\r\n",
        "\r\n",
    );
    let response = exchange(&server.address, request.as_bytes());

    assert_eq!(response.status, 200, "{response:?}");
    // The half that matters: no `101` and no upgrade accepted. A `101` would mean the offer was
    // taken, and the response would then be HTTP/2 rather than the HTTP/1.1 every other test in
    // this file assumes.
    assert_ne!(
        response.status, 101,
        "an Upgrade: h2c offer must not be accepted: {response:?}"
    );
    assert!(
        response.header("upgrade").is_none(),
        "no upgrade header may be returned: {response:?}"
    );
}

#[test]
fn http_1_1_keep_alive_serves_two_requests_on_one_connection() {
    let server = server!(2);

    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");

    // The first request asks for keep-alive, so the server must answer it and then
    // stay open for the second.
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .expect("write the first request");
    stream.flush().expect("flush");

    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    assert_eq!(read_one_response(&mut reader), 200);

    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n")
        .expect("write the second request");
    stream.flush().expect("flush");

    assert_eq!(
        read_one_response(&mut reader),
        200,
        "the second request on a kept-alive connection"
    );
}

/// Read one HTTP response, leaving the stream positioned after it.
///
/// A `Content-Length` response is read exactly, so a second request can follow on
/// the same connection — which is the point of the test that uses this.
fn read_one_response(reader: &mut BufReader<TcpStream>) -> u16 {
    let mut line = String::new();
    reader.read_line(&mut line).expect("a status line");
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {line:?}"));

    let mut length: Option<usize> = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("a header line");
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok();
            }
        }
    }

    let length = length.expect("a content-length on a keep-alive response");
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).expect("the body");

    status
}

// --------------------------------------------------------- static content
//
// The static layer needs no PHP at all, which is most of the point: these tests
// start a listener over an *unreachable* backend, so a request answered correctly
// can only have been answered by the file server. A request for a path that names
// no file must still reach the backend, and that is what the 502s below prove.
