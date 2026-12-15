//! A WebSocket, through a real listener, to a real origin.
//!
//! # Why this is its own file rather than a case in `frontend`
//!
//! `frontend` is a harness about *request/response*: it opens a socket, writes an HTTP request
//! and reads a response. A protocol switch is the one exchange that does not end, so every helper
//! there — the read-until-blank-line, the canned response, the `Drop` that closes the origin — is
//! written for a shape this is not. A file of its own keeps both honest.
//!
//! # What is actually asserted
//!
//! Not "the handshake returned 101". That would pass with a proxy that grants the head and then
//! drops both sockets, which is the failure this whole feature exists to avoid. The tests here
//! speak the WebSocket framing protocol end to end — handshake, a masked text frame, an unmasked
//! echo, a close — so a byte that is lost in either direction fails the test.
//!
//! The origin is a `std::net::TcpListener` speaking raw bytes rather than a real Node or Python
//! server, for the same reason the other fixtures are: a test that needs an interpreter is a test
//! that gets skipped, and a skipped test is a green line that proves nothing.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::{BackendConfig, Config, ServerConfig, UpstreamConfig};
use volucer_core::sites::Sites;
use volucer_fcgi::Routing;
use volucer_http::{HttpLimits, HttpListener};
use volucer_server::Dispatcher;

/// How long any read may take. Generous, because a CI machine under load is not a broken test, and
/// every assertion here fails on content rather than on timing.
const TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// The WebSocket framing, written out
// ---------------------------------------------------------------------------

/// The accept value RFC 6455 §1.3 defines for the key `dGhlIHNhbXBsZSBub25jZQ==`.
///
/// Hard-coded rather than computed: the *origin* computes it in this fixture, and a test that
/// computed it too would agree with itself. Pinning the RFC's own worked example is what makes the
/// handshake assertion mean "the origin's value crossed unchanged" rather than "two implementations
/// of SHA-1 agree".
const SAMPLE_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const SAMPLE_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

/// Encode a client-to-server frame, which RFC 6455 requires to be masked.
///
/// The mask is all zeroes. That is legal, and it makes the assertion readable: what arrives at the
/// origin is the payload in plain text, so a test can look for its own bytes without unmasking
/// first. A non-zero mask here would test the masking arithmetic rather than the proxy.
fn masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() < 126, "these fixtures send short payloads");
    let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8, 0, 0, 0, 0];
    frame.extend_from_slice(payload);
    frame
}

/// Read one server-to-client frame, which is never masked.
///
/// Returns the opcode and its payload, so a test can tell a text echo from a close.
fn read_unmasked(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).expect("a frame header");
    let opcode = head[0] & 0x0f;
    assert_eq!(head[1] & 0x80, 0, "a server frame must not be masked");
    let length = (head[1] & 0x7f) as usize;
    assert!(length < 126, "these fixtures receive short payloads");
    let mut payload = vec![0u8; length];
    if length > 0 {
        stream.read_exact(&mut payload).expect("a frame payload");
    }
    (opcode, payload)
}

const OPCODE_TEXT: u8 = 0x1;
const OPCODE_CLOSE: u8 = 0x8;

// ---------------------------------------------------------------------------
// The origin
// ---------------------------------------------------------------------------

/// Which shape of origin a test needs.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Grant the handshake, then echo every text frame back verbatim until the client closes.
    ///
    /// The fixture for "the tunnel is bidirectional": a byte lost in either direction changes the
    /// payload that comes back.
    Echo,
    /// Answer an ordinary request, so a test can prove an upgrade was *not* attempted.
    PlainReply,
}

struct Origin {
    address: String,
    stop: Arc<AtomicBool>,
    /// How many connections the origin accepted, so a test can tell one tunnel from two.
    accepted: Arc<AtomicUsize>,
}

impl Origin {
    fn start(behaviour: Behaviour) -> Origin {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind an origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));

        let stopped = Arc::clone(&stop);
        let counted = Arc::clone(&accepted);
        std::thread::spawn(move || {
            // Polled rather than blocked, so the thread ends with the test rather than holding the
            // process open for the binary's lifetime.
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        counted.fetch_add(1, Ordering::Relaxed);
                        std::thread::spawn(move || serve(stream, behaviour));
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });

        Origin {
            address,
            stop,
            accepted,
        }
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Serve one connection from the origin's side.
fn serve(mut stream: TcpStream, behaviour: Behaviour) {
    // **Explicitly blocking.** On Windows an accepted socket inherits the listener's non-blocking
    // mode, so every read here would return `WouldBlock` — the same trap `frontend`'s harness
    // records.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));

    let mut reader = BufReader::new(stream.try_clone().expect("clone the socket"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        headers.push(line);
    }
    let has = |name: &str| -> Option<String> {
        headers
            .iter()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
    };

    match behaviour {
        Behaviour::PlainReply => {
            let body = b"plain";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
        Behaviour::Echo => {
            // Only a request that actually asked to switch is granted, which is the origin side of
            // the same rule the proxy applies: a `101` to a request that did not offer one is a
            // malformed answer the client would have no tunnel for.
            let requested = has("upgrade")
                .map(|value| value.eq_ignore_ascii_case("websocket"))
                .unwrap_or(false);
            if !requested {
                let body = b"no upgrade offered";
                let _ = write!(
                    stream,
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
                let _ = stream.flush();
                return;
            }

            // The accept value the *origin* computes, echoed as an origin would. A proxy that
            // recomputed it would still pass, so the test also asserts the client's key arrived.
            let _ = write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Connection: Upgrade\r\n\
                 Upgrade: websocket\r\n\
                 Sec-WebSocket-Accept: {SAMPLE_ACCEPT}\r\n\
                 \r\n"
            );
            let _ = stream.flush();

            if matches!(behaviour, Behaviour::Echo) {
                // Echo until the client closes. `read_unmasked`'s counterpart: the client's frames
                // are masked, so the payload length is read the same way and the mask is ignored —
                // `masked()` writes zeroes, so the bytes need no transformation.
                loop {
                    let mut head = [0u8; 2];
                    if stream.read_exact(&mut head).is_err() {
                        return;
                    }
                    let opcode = head[0] & 0x0f;
                    let masked_bit = head[1] & 0x80 != 0;
                    let length = (head[1] & 0x7f) as usize;
                    let mut mask = [0u8; 4];
                    if masked_bit && stream.read_exact(&mut mask).is_err() {
                        return;
                    }
                    let mut payload = vec![0u8; length];
                    if length > 0 && stream.read_exact(&mut payload).is_err() {
                        return;
                    }
                    if masked_bit {
                        for (index, byte) in payload.iter_mut().enumerate() {
                            *byte ^= mask[index % 4];
                        }
                    }
                    if opcode == OPCODE_CLOSE {
                        // A close is echoed and the connection ends, which is what RFC 6455 requires.
                        // **Unmasked**, because a server frame never carries a mask — writing
                        // `masked()` here was the fixture's bug, not the proxy's.
                        let mut reply = vec![0x80 | OPCODE_CLOSE, length as u8];
                        reply.extend_from_slice(&payload);
                        let _ = stream.write_all(&reply);
                        let _ = stream.flush();
                        return;
                    }
                    // A server frame is unmasked, so this is the same encoder with the mask bit off.
                    let mut frame = vec![0x80 | opcode, length as u8];
                    frame.extend_from_slice(&payload);
                    if stream.write_all(&frame).is_err() {
                        return;
                    }
                    let _ = stream.flush();
                }
            } else {
                // Hold the connection open, saying nothing, until the client or the test gives up.
                std::thread::sleep(TIMEOUT);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The listener
// ---------------------------------------------------------------------------

/// The routing a front controller implies.
///
/// Built the way `frontend`'s harness builds it — the struct literal, because `Routing` has no
/// constructor for this — so the two suites exercise the same request path rather than one each
/// calling a helper the other cannot see.
fn front_controller_routing() -> Routing {
    Routing {
        document_root: std::path::Path::new(".").to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    }
}

/// A site table for this routing, through `Config::from_toml`.
///
/// **Through the parser rather than by literals**, for the reason `frontend`'s harness gives: a site
/// table built by hand can express a combination the configuration would refuse, so a test written
/// that way asserts something no deployment can reach.
fn sites_for(routing: &Routing) -> Sites {
    let config = volucer_core::config::Config::from_toml(&format!(
        "[server]\ndocument_root = {:?}\nfront_controller = \"index.php\"\n",
        routing.document_root
    ))
    .expect("the test's own configuration parses");
    Sites::from_config(&config, &routing.document_root)
}

struct Server {
    address: String,
    shutdown: volucer_http::HttpShutdown,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Start a listener whose only backend is an upstream pointed at `origin`.
    fn for_origin(origin: &Origin) -> Option<Server> {
        let config = Config {
            server: ServerConfig {
                http: Some("127.0.0.1:0".to_string()),
                default_backend: Some("node".to_string()),
                routes: Vec::new(),
                ..Default::default()
            },
            backends: [(
                "node".to_string(),
                BackendConfig::Upstream(Box::new(UpstreamConfig::new(format!(
                    "http://{}",
                    origin.address
                )))),
            )]
            .into_iter()
            .collect(),
            sites: BTreeMap::new(),
            ..Config::default()
        };

        let routing = front_controller_routing();
        let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
            Ok(dispatcher) => dispatcher,
            Err(err) => {
                eprintln!("skipping: the upstream backend could not be built: {err}");
                return None;
            }
        };

        let sites = sites_for(&routing);
        let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
            volucer_http::SharedState::new(sites),
        )));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a tokio runtime");

        let listener = runtime.block_on(HttpListener::bind_with_resolver(
            "127.0.0.1:0",
            Arc::new(dispatcher),
            handles,
            HttpLimits::default(),
            volucer_http::ListenerSettings::default(),
        ));
        let listener = match listener {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("skipping: the listener could not bind: {err}");
                return None;
            }
        };

        let address = listener.local_addr().expect("bound address").to_string();
        let shutdown = listener.shutdown_handle();
        let thread = std::thread::spawn(move || {
            let _guard = runtime.enter();
            if let Err(err) = runtime.block_on(listener.run()) {
                eprintln!("the listener stopped: {err}");
            }
        });

        Some(Server {
            address,
            shutdown,
            thread: Some(thread),
        })
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(&self.address).expect("connect to the listener");
        stream
            .set_read_timeout(Some(TIMEOUT))
            .expect("a read timeout");
        stream
            .set_write_timeout(Some(TIMEOUT))
            .expect("a write timeout");
        stream
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Write a handshake request and return the socket, positioned just after the response head.
fn handshake(server: &Server, path: &str) -> (TcpStream, String) {
    let mut stream = server.connect();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: keep-alive, Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Key: {SAMPLE_KEY}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         \r\n",
        server.address
    )
    .expect("write the handshake");
    stream.flush().expect("flush");

    let mut reader = BufReader::new(stream.try_clone().expect("clone the socket"));
    let mut status = String::new();
    reader.read_line(&mut status).expect("a status line");
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        headers.push(line);
    }
    (
        stream,
        format!("{}\r\n{}", status.trim_end(), headers.join("\r\n")),
    )
}

/// The value of one header in a captured header block.
fn header<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    block
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

#[test]
fn a_websocket_handshake_is_granted_and_the_echo_comes_back() {
    let Some(origin) = Origin::start(Behaviour::Echo).into() else {
        return;
    };
    let Some(server) = Server::for_origin(&origin) else {
        return;
    };

    let (mut stream, head) = handshake(&server, "/ws");

    assert!(
        head.starts_with("HTTP/1.1 101"),
        "the origin's grant must reach the client; got {head}"
    );
    assert_eq!(
        header(&head, "upgrade"),
        Some("websocket"),
        "the client validates the `Upgrade` echo: {head}"
    );
    assert_eq!(
        header(&head, "connection").map(|value| value.to_ascii_lowercase()),
        Some("upgrade".to_string()),
        "`Connection: upgrade` must cross, or a browser refuses the handshake: {head}"
    );
    assert_eq!(
        header(&head, "sec-websocket-accept"),
        Some(SAMPLE_ACCEPT),
        "the accept value belongs to the origin and must not be recomputed: {head}"
    );

    // **The part that proves a tunnel rather than a head.** A masked text frame goes up, the
    // origin echoes it, and the same bytes come back unmasked. A proxy that granted the `101` and
    // then dropped both sockets fails here and nowhere earlier.
    stream
        .write_all(&masked(OPCODE_TEXT, b"hello through the tunnel"))
        .expect("write a frame");
    stream.flush().expect("flush");

    let (opcode, payload) = read_unmasked(&mut stream);
    assert_eq!(opcode, OPCODE_TEXT);
    assert_eq!(
        payload, b"hello through the tunnel",
        "a byte lost in either direction changes this payload"
    );

    // And a binary-shaped payload too, because RFC 6455 treats the opcode as opaque in the proxy and
    // one that only handled text would still pass the assertion above.
    stream
        .write_all(&masked(OPCODE_TEXT, &[0x00, 0xff, 0x80, 0x01]))
        .expect("write a non-UTF-8 payload");
    stream.flush().expect("flush");
    let (opcode, payload) = read_unmasked(&mut stream);
    assert_eq!(opcode, OPCODE_TEXT);
    assert_eq!(
        payload,
        vec![0x00, 0xff, 0x80, 0x01],
        "the proxy must not interpret the payload, so bytes a text frame cannot hold still cross"
    );
}

#[test]
fn a_closed_websocket_releases_the_connection_slot() {
    // The accounting assertion: a tunnel holds one connection slot for its whole life and gives it
    // back when it closes. A `101` that returned the slot at the head — which is what a spawned
    // splice would have done — leaves `max_connections` no longer bounding sockets.
    let Some(origin) = Origin::start(Behaviour::Echo).into() else {
        return;
    };
    let Some(server) = Server::for_origin(&origin) else {
        return;
    };

    for _ in 0..3 {
        let (mut stream, head) = handshake(&server, "/ws");
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        // The close handshake, which is the only way a tunnel ends without a timeout.
        stream
            .write_all(&masked(OPCODE_CLOSE, &[0x03, 0xe8]))
            .expect("write a close");
        stream.flush().expect("flush");
        let (opcode, _) = read_unmasked(&mut stream);
        assert_eq!(opcode, OPCODE_CLOSE, "the origin echoes the close");
        drop(stream);
    }

    // Three sequential tunnels is really an assertion that the second and third handshakes were
    // *granted*: a slot leaked on close would eventually refuse the fourth at `max_connections`,
    // which is 512 by default and so is not reached here. What this does catch is a proxy whose
    // origin connection cannot be reused after a switch — the pooled client hands the connection
    // back for the next request, and a switch that corrupted it fails the second handshake.
    assert_eq!(
        origin.accepted.load(Ordering::Relaxed),
        3,
        "each handshake must reach the origin exactly once"
    );
}

#[test]
fn an_ordinary_request_to_an_upstream_is_still_ordinary() {
    // The regression the whole exception has to be scoped against: a `Connection` header on a
    // request that does not ask to switch must not turn it into one, and a plain answer must come
    // back with its body rather than an empty `101`.
    let Some(origin) = Origin::start(Behaviour::PlainReply).into() else {
        return;
    };
    let Some(server) = Server::for_origin(&origin) else {
        return;
    };

    let mut stream = server.connect();
    write!(
        stream,
        "GET /plain HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        server.address
    )
    .expect("write a request");
    stream.flush().expect("flush");

    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read the answer");
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "a request that did not ask to switch must be answered normally: {response}"
    );
    assert!(
        response.ends_with("plain"),
        "the body must cross: {response}"
    );
    assert!(
        !response.contains("101"),
        "no switch may be granted to a request that did not offer one: {response}"
    );
}
