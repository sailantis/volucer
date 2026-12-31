//! An HTTP origin behind the front-end: the `upstream` backend kind.
//!
//! The request path an origin sees — the rewritten target, a body past the client cap, a stream
//! that arrives in pieces — plus the two things that need a real process on the far end: an origin
//! volucer itself supervises, and a gRPC call whose status travels in trailers.
//!
//! The origin fixture lives in `harness`; `serve_origin`'s comment explains why every answer it
//! writes says `Connection: close`.

use std::io::Read;
use std::io::Write;
use std::net::TcpListener as OriginListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::BackendConfig;
use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_http::HttpLimits;
use volucer_server::Dispatcher;

use crate::harness::*;

/// A listener whose one route to `origin` states `strip_prefix`, plus a second route that does not.
///
/// Two routes so the test can tell "the rewrite happened" from "every path was rewritten": a
/// deployment where every request loses its prefix would pass a single-route assertion.
fn strip_prefix_server(origin: &Origin) -> Option<Server> {
    let mut config = upstream_config(origin);
    config.server.routes = vec![
        volucer_core::config::RouteConfig {
            path_prefix: Some("/analytics".to_string()),
            backend: Some("node".to_string()),
            strip_prefix: true,
            ..Default::default()
        },
        volucer_core::config::RouteConfig {
            path_prefix: Some("/plain".to_string()),
            backend: Some("node".to_string()),
            ..Default::default()
        },
    ];
    let routing = front_controller_routing();
    let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the upstream backend could not be built: {err}");
            return None;
        }
    };
    // **The site table from *this* config, not from `sites_for`.** A site carries its own routes,
    // and the request path reads the site's table — so a fixture that built the sites from a second
    // configuration would route every request by that one and the route keys here would be inert.
    let sites = Arc::new(Sites::from_config(&config, &routing.document_root));
    Server::start_sites(dispatcher, sites, HttpLimits::default())
}

#[test]
fn a_route_strips_its_own_prefix_before_the_origin_sees_the_path() {
    let origin = Origin::start(OriginBehaviour::EchoTarget);
    let Some(server) = strip_prefix_server(&origin) else {
        return;
    };

    // The rewrite: the origin routes on the target, so this is exactly what it would dispatch on.
    let rewritten = get(&server.address, "/analytics/api/send?x=1");
    assert_eq!(rewritten.status, 200, "{rewritten:?}");
    assert_eq!(
        String::from_utf8_lossy(&rewritten.body),
        "/api/send?x=1",
        "the origin must be asked for the path without the prefix, query intact"
    );

    // The prefix alone becomes `/`, never the empty string — an origin cannot route `""`.
    let root = get(&server.address, "/analytics");
    assert_eq!(root.status, 200, "{root:?}");
    assert_eq!(String::from_utf8_lossy(&root.body), "/");

    // **The control**: the neighbouring route states no `strip_prefix`, so its path is untouched.
    // Without this a proxy that rewrote every path would pass the assertions above.
    let untouched = get(&server.address, "/plain/api/send");
    assert_eq!(
        String::from_utf8_lossy(&untouched.body),
        "/plain/api/send",
        "a route without the key must forward the client's path verbatim"
    );
}

/// **An HTTP/2 request names its site in `:authority`, and the origin must still see a `Host`.**
///
/// HTTP/1.1 sends `Host`; HTTP/2 and HTTP/3 do not. Without a synthetic `Host` the origin receives
/// neither `Host` nor `X-Forwarded-Host`, so virtual-host routing and `preserve_host` both fail.
#[test]
fn an_http2_request_to_an_upstream_carries_the_authority_as_host() {
    use http_body_util::Empty;
    use hyper_util::rt::{TokioExecutor, TokioIo};

    let origin = Origin::start(OriginBehaviour::EchoHost);
    let Some(server) = upstream_server(&origin, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let body = runtime.block_on(async move {
        let stream = tokio::net::TcpStream::connect(&address)
            .await
            .expect("connect");
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .expect("an h2 handshake");
        tokio::spawn(connection);
        let request = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri("https://app.example.test/hello")
            .body(Empty::<bytes::Bytes>::new())
            .expect("a request");
        let response = sender.send_request(request).await.expect("a response");
        assert_eq!(response.status(), 200);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .expect("a body")
            .to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    });
    assert_eq!(body, "app.example.test|app.example.test");
}

/// **The body cap does not apply to an upstream, and the same body to a CGI backend is still a
/// 413.**
///
/// Both halves are needed. A cap that was merely *raised* would pass a "does a big body work" test
/// for every body under the default, so the limit is lowered in this test's own `HttpLimits` — as
/// the existing CGI 413 test does — and the same body is sent down both paths.
///
/// The CGI half is the contrast that makes the bypass a decision rather than a regression: the
/// environment has to carry `CONTENT_LENGTH` before PHP will read a byte, so `read_body` cannot
/// stream there, and the limit is what keeps an unauthenticated client from allocating at will.
#[test]
fn a_body_past_the_cap_streams_to_an_origin_and_is_still_a_413_for_cgi() {
    let origin = Origin::start(OriginBehaviour::EchoLength);
    let tiny = HttpLimits {
        max_body_bytes: 64,
        ..HttpLimits::default()
    };
    let Some(server) = upstream_server(&origin, tiny) else {
        return;
    };

    // 256 bytes against a 64-byte cap. The origin's answer is the length it read, so a truncated or
    // refused body is a smaller number rather than a different status — a stronger assertion than
    // "not 413".
    let payload = "x".repeat(256);
    let request = format!(
        "POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n{payload}",
        payload.len()
    );
    let response = exchange(&server.address, request.as_bytes());
    assert_eq!(
        response.status, 200,
        "an upstream must not refuse a body for a cap its own client never set: {response:?}"
    );
    assert_eq!(
        response.text(),
        "256",
        "the origin must have received every byte: {response:?}"
    );

    drop(server);

    // The same body against the CGI path, through the same lowered limit: still refused, and
    // refused *while being read* rather than by a backend.
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let Some(cgi_server) = Server::start(
        dispatcher,
        routing,
        tiny,
        volucer_core::config::StaticConfig::default(),
    ) else {
        return;
    };
    let refused = exchange(&cgi_server.address, request.as_bytes());
    assert_eq!(
        refused.status, 413,
        "the cap still guards the CGI path, which cannot stream: {refused:?}"
    );
}

/// **The response body arrives in pieces, not at the end.**
///
/// Asserted by *timing*, and nothing weaker would do: an origin that wrote two chunks and then
/// terminated would give a buffering proxy the same bytes and the same status. What a buffered
/// proxy cannot do is deliver the first chunk before the second exists — so this reads until the
/// first chunk arrives, checks the clock, and only then lets the origin finish.
///
/// The origin's pause is deliberately much larger than the assertion's margin: a flaky test here
/// would be read as "streaming broke", which is the one conclusion this must not produce by
/// accident.
#[test]
fn an_origin_that_answers_in_pieces_reaches_the_client_in_pieces() {
    let origin = Origin::start(OriginBehaviour::TwoChunks { pause_ms: 1500 });
    let Some(server) = upstream_server(&origin, HttpLimits::default()) else {
        return;
    };

    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    stream
        .write_all(b"GET /events HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n")
        .expect("write");

    let started = std::time::Instant::now();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    // Read until the first chunk has arrived, which is what "not buffered" means.
    while !String::from_utf8_lossy(&raw).contains("first") {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(err) => panic!("reading the first chunk failed: {err}"),
        }
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "the origin holds its second chunk for 1500 ms, so the first arriving this late means \
             the proxy waited for the whole body: {:?}",
            String::from_utf8_lossy(&raw)
        );
    }

    let first_chunk_at = started.elapsed();
    let head = String::from_utf8_lossy(&raw).into_owned();
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "the head must arrive before the body does: {head:?}"
    );
    assert!(
        !head.contains("second"),
        "the second chunk must not exist yet, or this test proves nothing: {head:?}"
    );

    // Then read the rest, which the origin writes after its pause.
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).expect("read the rest");
    let whole = format!("{head}{}", String::from_utf8_lossy(&rest));
    assert!(
        whole.contains("second"),
        "the rest must still arrive: {whole:?}"
    );
    // The timing assertion restated as the number it was: a buffered proxy would have delivered
    // both chunks together, at or after the pause.
    assert!(
        first_chunk_at < Duration::from_millis(1200),
        "the first chunk arrived at {first_chunk_at:?}, which is after the origin's pause"
    );
}

/// A slow origin is served concurrently, with more requests in flight than the runtime has threads.
///
/// The `spawn_blocking` boundary's failure mode is a **stall**, not a wrong answer — the module doc
/// says so — so a single-request test passes while the server is serialised behind one call.
///
/// **The thread count is the point, and a falsification is what found that out.** This test's first
/// version sent five requests against a two-thread runtime and *passed* when the upstream path was
/// wrapped in `spawn_blocking`: that pool is not a single slot, so the mistake is not "takes N times
/// as long" but "the runtime has no thread left to drive the other connections". `Server::start_sites`
/// builds a **two-thread** runtime, so ten requests is five times over-subscribed, and a path that
/// parks a runtime thread cannot satisfy them.
///
/// The origin sleeps 400 ms per request. Ten concurrently finish in about 400 ms; serviced a
/// runtime-thread at a time they take whole multiples of that.
#[test]
fn a_slow_origin_is_served_concurrently_rather_than_thread_at_a_time() {
    let origin = Origin::start(OriginBehaviour::SlowAnswer { pause_ms: 400 });
    let Some(server) = upstream_server(&origin, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();

    // Deliberately far above the two-thread runtime `Server::start_sites` builds.
    const CONCURRENCY: usize = 10;

    let started = std::time::Instant::now();
    let workers: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let address = address.clone();
            std::thread::spawn(move || get(&address, "/slow"))
        })
        .collect();
    let answers: Vec<_> = workers
        .into_iter()
        .map(|w| w.join().expect("join"))
        .collect();
    let elapsed = started.elapsed();

    for answer in &answers {
        assert_eq!(answer.status, 200, "{answer:?}");
        assert_eq!(answer.text(), "slow!");
    }
    assert_eq!(
        origin.request_count(),
        CONCURRENCY,
        "every request must have reached the origin"
    );

    // Ten 400 ms requests in parallel take about 400 ms; serviced a runtime-thread at a time they
    // take 2000 ms or more. The bound sits between the two with room on both sides, because this is
    // a smoke test for a stall rather than a benchmark.
    assert!(
        elapsed < Duration::from_millis(1600),
        "{CONCURRENCY} concurrent requests to an origin that sleeps 400 ms each took {elapsed:?}, \
         which is the shape of a front-end that parks a runtime thread per request (about 2000 ms) \
         rather than one that awaits (about 400 ms)"
    );
}

// ---------------------------------------------------------------------------
// Compression of an origin's answer: only what the origin measured.
//
// The CGI path has buffered its body by the time `from_cgi` runs, so compression there is a
// choice about CPU. Here it is a choice about *memory*, which is why the shape decides: a
// measured body can be held, and a streamed one cannot. Both halves are asserted together —
// a test that only checked "the text got smaller" would pass against an implementation that
// buffered an SSE feed.
// ---------------------------------------------------------------------------

/// **A measured answer is compressed, and the client can read it back.**
///
/// The round trip is the assertion rather than the header: `Content-Encoding: gzip` beside the
/// original bytes would be a response every browser rejects, and a header-only check cannot tell
/// the two apart. The length is recomputed too, because a compressed body under the origin's
/// `Content-Length` desynchronises the connection.
#[test]
fn an_origin_that_declares_a_length_is_compressed_and_round_trips() {
    let origin = Origin::start(OriginBehaviour::Measured { length: 8192 });
    let Some(server) = compressing_server(&origin, HttpLimits::default()) else {
        return;
    };

    let answer = exchange(
        &server.address,
        b"GET /page HTTP/1.1\r\nHost: example.test\r\nAccept-Encoding: gzip\r\nConnection: \
          close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        answer.header("content-encoding"),
        Some("gzip"),
        "a measured body with compression enabled must be compressed: {answer:?}"
    );
    assert!(
        answer
            .header("vary")
            .is_some_and(|value| value.eq_ignore_ascii_case("accept-encoding")),
        "a cache must be told the answer depends on the encoding: {answer:?}"
    );
    assert!(
        answer.body.len() < 8192,
        "the body must actually be smaller than the origin's 8192 bytes: {}",
        answer.body.len()
    );
    let expected = "volucer ".repeat(8192 / 8 + 1);
    assert_eq!(
        answer.header("content-length"),
        Some(answer.body.len().to_string().as_str()),
        "the declared length must be the compressed one, not the origin's: {answer:?}"
    );
    assert_eq!(
        gunzip(&answer.body),
        expected.as_bytes()[..8192].to_vec(),
        "the compressed bytes must decode to exactly what the origin sent"
    );
}

/// **An answer with no declared length is passed through byte for byte.**
///
/// The body is identical to the one above, so an implementation that compressed every body it could
/// read would pass a "did it shrink" test and fail this one. That is the point: a chunked export is
/// a stream, and reading it whole to save bytes converts a working download into an out-of-memory.
#[test]
fn an_origin_that_declares_no_length_is_never_buffered_to_compress_it() {
    let origin = Origin::start(OriginBehaviour::Unmeasured);
    let Some(server) = compressing_server(&origin, HttpLimits::default()) else {
        return;
    };

    let answer = exchange(
        &server.address,
        b"GET /export HTTP/1.1\r\nHost: example.test\r\nAccept-Encoding: gzip\r\nConnection: \
          close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        answer.header("content-encoding"),
        None,
        "an unmeasured body must not be compressed, so no encoding may be claimed: {answer:?}"
    );
    assert_eq!(
        answer.text(),
        "volucer ".repeat(64),
        "and the origin's bytes must arrive unchanged"
    );
}

/// **A measured body larger than the budget is passed through unread.**
///
/// The budget is the deployment's answer to "how large a response will you hold", and it applies to
/// an origin's answer exactly as it applies to a CGI relay. The same fixture as the first test, so
/// the only difference is the limit — which is what makes the assertion about the budget rather than
/// about the body.
#[test]
fn a_measured_body_past_the_budget_is_not_buffered_to_compress_it() {
    let origin = Origin::start(OriginBehaviour::Measured { length: 8192 });
    let small = HttpLimits {
        max_stream_bytes: 1024,
        ..HttpLimits::default()
    };
    let Some(server) = compressing_server(&origin, small) else {
        return;
    };

    let answer = exchange(
        &server.address,
        b"GET /big HTTP/1.1\r\nHost: example.test\r\nAccept-Encoding: gzip\r\nConnection: \
          close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        answer.header("content-encoding"),
        None,
        "8192 bytes against a 1024-byte budget must not be buffered: {answer:?}"
    );
    assert_eq!(answer.body.len(), 8192, "and arrives whole, uncompressed");
}

/// **A client that sent no `Accept-Encoding` is charged nothing and told nothing.**
///
/// The trap the CGI path's own comment names: the compression decision is per request, so a
/// deployment with it enabled must cost a client that cannot read the result exactly what it cost
/// before the feature existed — no `Content-Encoding`, no `Vary` claim it will not honour.
#[test]
fn an_origin_is_not_compressed_for_a_client_that_did_not_ask() {
    let origin = Origin::start(OriginBehaviour::Measured { length: 8192 });
    let Some(server) = compressing_server(&origin, HttpLimits::default()) else {
        return;
    };

    let answer = exchange(
        &server.address,
        b"GET /page HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        answer.header("content-encoding"),
        None,
        "a client that sent no Accept-Encoding must receive the origin's bytes: {answer:?}"
    );
    assert_eq!(answer.body.len(), 8192);
}

/// **A configured `command` is started, waited for, reached and stopped.**
///
/// Four assertions, and each is a different way for supervision to be silently absent:
///
/// 1. the process is running and reached the *point of answering* before `Server::start` returned —
///    which is the readiness gate, and without it the first request is a 502;
/// 2. a request actually reaches it, so the supervisor did not merely spawn something unrelated to
///    the backend's origin;
/// 3. dropping the server stops it — the orphan hazard, and the one that is invisible until a
///    deploy leaves a `gunicorn` holding a socket;
/// 4. the origin's *own* output is forwarded (asserted by the log rather than here, because it is a
///    `tracing` concern; what is asserted here is that its pipes did not fill up and block it).
#[test]
fn a_configured_origin_command_is_started_waited_for_reached_and_stopped() {
    let Some(interpreter) = find_python() else {
        eprintln!("skipping: no python binary on PATH");
        return;
    };

    let port = free_origin_port();
    let root =
        std::env::temp_dir().join(format!("volucer-supervised-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the document root");
    std::fs::write(root.join("served.txt"), "from the supervised origin").expect("write a file");

    let text = format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
[backends.app]
kind = "upstream"
origin = "http://127.0.0.1:{port}"
command = '{}'
ready_timeout = "20s"
"#,
        answering_origin(&interpreter, port, &root)
    );
    let config = Config::from_toml(&text).expect("a supervised origin parses");
    let routing = front_controller_routing();
    // The readiness gate is inside `from_config`, so this returning at all is assertion (1): if the
    // supervisor did not wait, the first request below would race the interpreter's start.
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("the origin starts and answers before this returns");
    let Some(server) = Server::start(
        dispatcher,
        routing,
        HttpLimits::default(),
        volucer_core::config::StaticConfig::default(),
    ) else {
        panic!("the listener must start");
    };

    let address = server.address.clone();
    let answer = get(&address, "/served.txt");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(
        answer.text().contains("from the supervised origin"),
        "the request must be served by the process volucer started: {:?}",
        answer.text()
    );

    // Assertion (3): the process is gone after shutdown, not merely unreachable. The port is the
    // observable — nothing is left holding it — which is what a leaked `gunicorn` would do.
    drop(server);
    let mut bound = false;
    for _ in 0..40 {
        match OriginListener::bind(("127.0.0.1", port)) {
            Ok(_) => {
                bound = true;
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    assert!(
        bound,
        "the supervised origin was still holding port {port} after the server was dropped, so it \
         outlived the process that started it"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A configured `protocol = "h2c"` decides what the origin is actually spoken to in.**
///
/// The whole of the h2c mechanism is one line — a connector answering `Connected::negotiated_h2()` —
/// and `crates/volucer-upstream/tests/h2c.rs` already measured that hyper obeys it. What no unit test
/// in that crate could reach is whether the *configuration* ever gets there through a deployment's
/// entry point, which is the seam this suite exists for: `Config::from_toml` -> `Dispatcher` ->
/// `Server` -> a request.
///
/// Both halves are asserted against the same fixture and one config key, and the negative one is what
/// makes the positive one mean anything: a proxy that spoke h2 to every origin would pass a test that
/// only checked the h2c case, and would be broken for every ordinary HTTP origin in this tree.
///
/// The assertion is on the **first bytes on the wire**, not on a version field this server reports:
/// the question is what the origin was actually sent.
#[test]
fn a_configured_h2c_origin_is_spoken_to_in_http2_and_a_plain_one_is_not() {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    for (protocol, wants_h2) in [(Some("h2c"), true), (None, false)] {
        let origin = ProtocolOrigin::spawn();
        let protocol = protocol
            .map(|value| format!("protocol = {value:?}\n"))
            .unwrap_or_default();
        let text = format!(
            r#"
[server]
default_backend = "grpc"
http = "127.0.0.1:0"
[backends.grpc]
kind = "upstream"
origin = "http://{}"
{protocol}"#,
            origin.address
        );
        let config = Config::from_toml(&text).expect("a gRPC-shaped origin parses");
        let routing = front_controller_routing();
        let dispatcher =
            Dispatcher::from_config(&config, routing.clone()).expect("the client builds");
        let Some(server) = Server::start(
            dispatcher,
            routing,
            HttpLimits::default(),
            volucer_core::config::StaticConfig::default(),
        ) else {
            panic!("the listener must start");
        };

        // The call cannot complete — the fixture answers with a SETTINGS frame and nothing else —
        // because what is under test is what was *sent*. A gRPC-shaped POST, since that is the shape
        // the path exists for.
        let address = server.address.clone();
        let _ = post_grpc(&address, "/pkg.Service/Method");
        let sent = origin.first_bytes();

        if wants_h2 {
            assert!(
                sent.starts_with(PREFACE),
                "protocol = \"h2c\" must make the client send the HTTP/2 preface.\nexpected {:?}\n\
                 got      {:?}",
                String::from_utf8_lossy(PREFACE),
                String::from_utf8_lossy(&sent)
            );
        } else {
            assert!(
                sent.starts_with(b"POST /pkg.Service/Method HTTP/1.1"),
                "with no `protocol` key the origin must be spoken to in HTTP/1.1.\ngot {:?}",
                String::from_utf8_lossy(&sent)
            );
            assert!(!sent.starts_with(PREFACE), "and must not send the preface");
        }
    }
}

/// **A failed gRPC call is a `200` with the status in the trailers, not a `502`.**
///
/// The mapping that is the remaining half of a gRPC proxy, driven through the
/// deployment's entry point: a real listener, a real request, and a backend whose origin is
/// deliberately not there.
///
/// Both halves in one test, and the contrast is the point. A plain HTTP request to the same dead
/// origin *must* still be a `502` — that is the status every proxy answers and every client and
/// operator expects. A gRPC request to it must be a `200`, because a gRPC client reads the outcome
/// from the trailer section and an HTTP error status is invisible to it: it would report
/// "unexpected status 502" and the failure volucer is trying to report would be lost.
///
/// The chunked framing is asserted rather than assumed, because there is nowhere else for the
/// trailers to travel: a `200` with `content-length` and no `Transfer-Encoding` is a reply a gRPC
/// client cannot read the status out of, and it would look like a successful call with no message.
#[test]
fn a_failed_grpc_call_is_a_200_with_the_status_in_the_trailers() {
    let origin = Origin::start(OriginBehaviour::EchoLength);
    // The port is taken and then released, so nothing is listening — an origin that cannot be
    // reached, which is the failure being mapped.
    let dead = {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind a probe port");
        let port = listener.local_addr().expect("an address").port();
        drop(listener);
        port
    };

    let mut config = upstream_config(&origin);
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get_mut("node") else {
        panic!("the backend is an upstream");
    };
    upstream.origin = format!("http://127.0.0.1:{dead}");

    let routing = front_controller_routing();
    let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the upstream backend could not be built: {err}");
            return;
        }
    };
    let Some(server) = Server::start(
        dispatcher,
        routing,
        HttpLimits::default(),
        volucer_core::config::StaticConfig::default(),
    ) else {
        panic!("the listener must start");
    };
    let address = server.address.clone();

    // A one-message gRPC body: compression flag 0, a big-endian length of 5, then five bytes. The
    // framing is what makes this a *gRPC* request rather than an HTTP one with an unusual content
    // type, and nothing here parses it — which is the whole of the claim.
    let call = "POST /pkg.Service/Method HTTP/1.1\r\nHost: example.test\r\n\
                Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: 5\r\n\
                Connection: close\r\n\r\n\x00\x00\x00\x00\x05";
    let raw = exchange_raw(&address, call.as_bytes());
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "a gRPC failure is HTTP 200, or the client cannot read the status.\nGot: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("transfer-encoding: chunked"),
        "the trailers need chunked framing to travel in, or the status has nowhere to go.\nGot: {text}"
    );
    // The trailer fields, read out of the chunked trailer section rather than out of the head:
    // `grpc-status` in a *header* is the mistake that makes a streamed gRPC reply unanswerable.
    //
    // The head is checked **line by line** rather than by searching it for the name, because a
    // legitimate `Trailer: grpc-status, grpc-message` declaration contains the name too — and a
    // naive `contains` would either pass for the wrong reason or, as the first version of this
    // did, fail for one. What must not appear is a header *field* named `grpc-status`.
    let (head, tail) = text.split_once("\r\n0\r\n").unwrap_or((&text, ""));
    assert!(
        !head
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("grpc-status:")),
        "the status must be a trailer, not a header — a header cannot be sent after a streamed \
         body, which is why gRPC puts it in the trailer section.\nGot: {text}"
    );
    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 14"),
        "UNAVAILABLE (14) is what an unreachable origin is, and it is the code the specification \
         lets a client retry.\nGot: {text}"
    );

    // The control: the same dead origin, the same server, a request that is *not* gRPC.
    let plain = get(&address, "/anything");
    assert_eq!(
        plain.status, 502,
        "an ordinary HTTP request to an unreachable origin is still a 502 — the gRPC mapping is a \
         different answer to a different protocol, not a change to this one: {plain:?}"
    );
    let _ = origin;
}

/// **A gRPC call reaches a PHP worker and its outcome comes back in the trailers.**
///
/// Tier B, driven through the deployment's own entry point — `Config::from_toml` -> `Dispatcher` ->
/// `Server` -> a real PHP worker process. Every part of this is a thing that can be absent while the
/// layers below it are correct, which is why it is one test rather than four:
///
/// 1. the `grpc_services` allow-list is read from the file and admits the call, so a granted service
///    reaches a worker at all;
/// 2. the body crosses the CGI environment, the worker protocol and back **unframed and unparsed** —
///    the server carries gRPC's bytes without decoding them, which is the whole claim;
/// 3. the application's `grpc-status` header becomes a **trailer**, not a header, and the reply is an
///    HTTP 200 — the construction half a gRPC proxy needs, now carrying a real application's answer;
/// 4. **an HTTP route on the same worker still works.** The two protocols share one pool, so a change
///    that made every request gRPC would pass 1–3 and break the ordinary case.
///
/// The negative case is in the same test for the reason the h2c test's is: a server that delivered
/// every call to every worker would pass the positive half and ignore the allow-list entirely.
#[test]
fn a_grpc_call_reaches_a_php_worker_and_its_status_comes_back_in_the_trailers() {
    if let Some(reason) = skip_reason() {
        report_skip(reason);
        return;
    }

    // One config, through `from_toml`, so the allow-list is read by the same code a deployment's file
    // is read by. The `example` worker serves both protocols; see its own comments.
    let script = example_worker();
    let text = format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
[backends.app]
kind = "worker"
command = 'php "{}"'
workers = 2
grpc_services = ["greeter.Greeter"]
"#,
        script.display()
    );
    let config = Config::from_toml(&text).expect("a worker serving both protocols parses");
    config.validate().expect("a legal service name validates");
    let routing = front_controller_routing();

    // The allow-list, asserted on the configuration the test is about to serve. A grant that admitted
    // everything would pass every assertion below about the granted service.
    assert!(config.serves_grpc("app", "/greeter.Greeter/SayHello"));
    assert!(
        !config.serves_grpc("app", "/other.Service/SayHello"),
        "a service that is not listed must not be admitted"
    );

    let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the worker pool could not start: {err}");
            return;
        }
    };
    let Some(server) = Server::start(
        dispatcher,
        routing,
        HttpLimits::default(),
        volucer_core::config::StaticConfig::default(),
    ) else {
        panic!("the listener must start");
    };
    let address = server.address.clone();

    // A one-message gRPC body: compression flag 0, a big-endian length of 5, then five bytes. Nothing
    // anywhere in volucer parses this, and that is the point — the assertion below is that the bytes
    // come back, not that they mean anything.
    let body = b"\x00\x00\x00\x00\x05hello";
    let call = format!(
        "POST /greeter.Greeter/SayHello HTTP/1.1\r\nHost: example.test\r\n\
         Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut raw = call.into_bytes();
    raw.extend_from_slice(body);

    let raw = exchange_raw(&address, &raw);
    let answer = String::from_utf8_lossy(&raw).into_owned();

    assert!(
        answer.starts_with("HTTP/1.1 200 OK"),
        "a gRPC reply is an HTTP 200, whatever the outcome.\nGot: {answer}"
    );
    assert!(
        answer
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "the trailers need chunked framing to travel in.\nGot: {answer}"
    );
    // The head is checked **line by line**, because a legitimate `Trailer: grpc-status, grpc-message`
    // declaration contains the name too — a `contains` on the head would either pass for the wrong
    // reason or, as an earlier version of the tier A test did, fail for one.
    let (head, tail) = answer.split_once("\r\n0\r\n").unwrap_or((&answer, ""));
    assert!(
        !head
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("grpc-status:")),
        "the status must be a trailer, not a header.\nGot: {answer}"
    );

    // The application answered `SayHello` with a framed message, and it arrived whole. The framing is
    // the *application's*; this asserts the bytes rather than a decoded message, because decoding one
    // would need the schema the server deliberately does not have.
    //
    // Searched for in the response's **raw bytes**, and that is not fastidiousness: the message framing
    // is `00 00 00 22`, which is not valid UTF-8, so a `String::from_utf8_lossy` rendering of it has
    // already replaced the very bytes this asserts on. (This test found that the hard way: the first
    // version hexed the lossy string and could never have passed.)
    let payload = b"hello from volucer's gRPC handler\n";
    // gRPC's inner framing, which is the whole of what makes this schema-independent: one compression
    // flag byte, then a big-endian `u32` length, then that many bytes.
    let mut framed = vec![0u8];
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
    let prefix = hex(&framed);
    assert!(
        hex(&raw).contains(&prefix),
        "the application's framing must arrive byte for byte — one compression flag, a big-endian \
         length of {}.\nExpected the hex {prefix}\nGot: {answer}",
        payload.len()
    );
    assert!(
        answer.contains("hello from volucer's gRPC handler"),
        "and so must the message itself.\nGot: {answer}"
    );

    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 0"),
        "the application's own status has to be in the trailer section.\nGot: {answer}"
    );

    // The **method the application was asked for**, and the reason this is asserted from the other
    // direction: a worker that could not tell which method it was serving would answer `SayHello`'s
    // reply to every call, and the status would still be `0`.
    let unknown = format!(
        "POST /greeter.Greeter/Nope HTTP/1.1\r\nHost: example.test\r\n\
         Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut raw = unknown.into_bytes();
    raw.extend_from_slice(body);
    let answer = String::from_utf8_lossy(&exchange_raw(&address, &raw)).into_owned();
    let (_, tail) = answer.split_once("\r\n0\r\n").unwrap_or((&answer, ""));
    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 12"),
        "a method the application does not implement is UNIMPLEMENTED (12), which a client treats as \
         final rather than retrying.\nGot: {answer}"
    );

    // A service **not** in `grpc_services` never reaches a worker: the server answers it itself. Both
    // halves of the difference in one test, because "the server refused" and "the application
    // refused" produce the same status and only the reason in the log tells them apart.
    let refused = format!(
        "POST /other.Service/SayHello HTTP/1.1\r\nHost: example.test\r\n\
         Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut raw = refused.into_bytes();
    raw.extend_from_slice(body);
    let answer = String::from_utf8_lossy(&exchange_raw(&address, &raw)).into_owned();
    assert!(
        answer.starts_with("HTTP/1.1 200 OK"),
        "a refused call is still a 200.\nGot: {answer}"
    );
    let (_, tail) = answer.split_once("\r\n0\r\n").unwrap_or((&answer, ""));
    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 12"),
        "an ungranted service is UNIMPLEMENTED, and it is the *server* that says so.\nGot: {answer}"
    );
    assert!(
        !answer.contains("hello from volucer"),
        "and the application must not have been asked: the reply must carry no message.\nGot: {answer}"
    );

    // **The ordinary case, on the same worker.** A change that made every request gRPC — the plausible
    // bug, since the branch is one `is_grpc` call — would pass everything above and break this.
    let plain = get(&address, "/health");
    assert_eq!(
        plain.status, 200,
        "an HTTP route on the same worker pool still answers as HTTP: {plain:?}"
    );
    assert!(
        plain.text().contains("ok"),
        "and with the application's own body: {:?}",
        plain.text()
    );
}

/// **A reload widens a gRPC grant, with no restart.**
///
/// The property the reloadable-grants change exists for, and the reason it is a socket test rather
/// than a unit one: the grant was captured into a worker pool's spec at startup, so this is only
/// demonstrable by showing that a *running* listener, on the *same* connection, admits a service it
/// refused a moment earlier.
///
/// Driven through the real PHP fixture, which serves both protocols — so the second half of the
/// assertion is that the call now *reaches the application*, not merely that the status changed. A
/// grant that widened without the worker being asked would produce the same `UNIMPLEMENTED` from a
/// different place, and only the message in the body tells them apart.
#[test]
fn a_reload_widens_a_grpc_grant_on_a_running_listener() {
    if let Some(reason) = skip_reason() {
        report_skip(reason);
        return;
    }

    let script = example_worker();
    let config_for = |services: &str| {
        format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
[backends.app]
kind = "worker"
command = 'php "{}"'
workers = 1
grpc_services = [{services}]
"#,
            script.display()
        )
    };

    let before = Config::from_toml(&config_for(r#""greeter.Greeter""#)).expect("the first file");
    before.validate().expect("a legal service name validates");
    let after = Config::from_toml(&config_for(r#""greeter.Greeter", "other.Service""#))
        .expect("the second file");
    after.validate().expect("a legal service name validates");

    let routing = front_controller_routing();
    let document_root = routing.document_root.clone();
    let sites = Arc::new(sites_for(
        &routing,
        volucer_core::config::StaticConfig::default(),
    ));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_grpc_grants(Arc::new(before.grpc_grants_all()));

    let dispatcher = match Dispatcher::from_config(&before, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the worker pool could not start: {err}");
            return;
        }
    };
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        panic!("the listener must start");
    };
    let address = server.address.clone();

    // One call helper: `true` when the reply carries a message, which means a worker was asked.
    let reached_a_worker = |path: &str| -> (String, bool) {
        let body = b"\x00\x00\x00\x00\x05hello";
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: example.test\r\n\
             Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        let mut raw = head.into_bytes();
        raw.extend_from_slice(body);
        let answer = String::from_utf8_lossy(&exchange_raw(&address, &raw)).into_owned();
        let asked = answer.contains("hello from volucer's gRPC handler");
        (answer, asked)
    };

    let (answer, asked) = reached_a_worker("/other.Service/SayHello");
    assert!(
        !asked,
        "the service is not granted yet, so no worker may be asked.\nGot: {answer}"
    );
    let (_, tail) = answer.split_once("\r\n0\r\n").unwrap_or((&answer, ""));
    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 12"),
        "an ungranted service is UNIMPLEMENTED before the reload.\nGot: {answer}"
    );

    // The reload, through the same handle a `SIGHUP` reaches.
    let _ = server.reload.apply(
        Sites::from_config(&after, &document_root),
        Arc::new(after.grpc_grants_all()),
        std::collections::BTreeMap::new(),
    );

    let (answer, asked) = reached_a_worker("/other.Service/SayHello");
    assert!(
        asked,
        "after the reload the call must reach the application, which answers it — this is the \
         difference between a widened grant and a widened *refusal*.\nGot: {answer}"
    );

    drop(server);
}
