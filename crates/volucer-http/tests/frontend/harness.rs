//! The fixtures every section of the HTTP front-end suite builds on.
//!
//! Split out of a single six-thousand-line `frontend.rs`, which had grown to the point where a
//! failure in the static layer and a failure in the rate limiter scrolled past each other. The cut
//! is along the seams the file already documented with its own banners; nothing here is new, and no
//! assertion changed. `main.rs` says what the sections are.
//!
//! # Why the harness is one module
//!
//! Because the sections share more than they don't. `Server`, `Exchange`, the raw-socket `exchange`,
//! `Origin` and the site-table builders are used by every section, and a `common` split by *shape*
//! would have produced modules that each import from the other two. What did change is visibility:
//! these items are `pub(crate)` now, because a sibling module in the same test binary is a different
//! module in Rust's sense even though both are one `cargo test`.
//!
//! # The origin fixture
//!
//! `serve_origin` carries the longest comment here and deserves it. Its `Connection: close` is not
//! decoration: the fixture answers one request per connection and then closes the socket, and an
//! `HTTP/1.1` answer that did not say so would be a promise `hyper`'s pool believes — which is
//! exactly the flake that comment records. Read it before changing a response line in this file.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::{BackendConfig, Config, ServerConfig, WorkerConfig};
use volucer_core::sites::Sites;
use volucer_fcgi::Routing;
use volucer_http::{HttpLimits, HttpListener};
use volucer_server::Dispatcher;

use std::net::TcpListener as OriginListener;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

/// Find `php` on `PATH`.
pub(crate) fn find_php() -> Option<PathBuf> {
    #[cfg(windows)]
    let names: &[&str] = &["php.exe", "php"];
    #[cfg(not(windows))]
    let names: &[&str] = &["php"];

    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The SDK the example worker lives in, which is now a repository of its own.
///
/// `VOLUCER_SDK_DIR` overrides it; otherwise the sibling layout is assumed.
pub(crate) fn sdk_dir() -> PathBuf {
    match std::env::var_os("VOLUCER_SDK_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
            .join("volucer-php-sdk"),
    }
}

/// The SDK's example worker, which is what the pool is pointed at.
pub(crate) fn example_worker() -> PathBuf {
    sdk_dir().join("example").join("worker.php")
}

/// Why this test cannot run here, if it cannot.
pub(crate) fn skip_reason() -> Option<String> {
    if find_php().is_none() {
        return Some("no php on PATH".to_string());
    }

    let script = example_worker();
    if !script.is_file() {
        return Some(format!(
            "the SDK example worker is not at {} — set VOLUCER_SDK_DIR to a \
             volucer-php-sdk checkout",
            script.display()
        ));
    }

    None
}

/// Report that this test cannot run here.
///
/// libtest hides the stderr of a passing test, so a skip is invisible in an
/// ordinary run. Set `VOLUCER_E2E=1` where a skip should be a failure.
pub(crate) fn report_skip(reason: String) {
    if skip_is_a_failure() {
        panic!("VOLUCER_E2E is set, so a skipped test is a failure: {reason}");
    }
    eprintln!("skipping: {reason}");
}

/// Whether `VOLUCER_E2E` asks for skips to be failures. `0` or empty means no.
pub(crate) fn skip_is_a_failure() -> bool {
    match std::env::var("VOLUCER_E2E") {
        Ok(value) => !value.is_empty() && value != "0",
        Err(_) => false,
    }
}

/// A configuration pointing a worker backend at the example worker.
///
/// Callers check `skip_reason()` first, so reaching the assertion below means
/// something asked for this config without one — which is a test bug, not an
/// environment fact, and has to fail loudly rather than skip.
pub(crate) fn worker_config(workers: u32) -> Config {
    let script = example_worker();
    assert!(
        script.is_file(),
        "the SDK example worker is missing at {} — set VOLUCER_SDK_DIR to a \
         volucer-php-sdk checkout",
        script.display()
    );

    Config {
        server: ServerConfig {
            http: Some("127.0.0.1:0".to_string()),
            default_backend: Some("app".to_string()),
            routes: Vec::new(),
            ..Default::default()
        },
        backends: [(
            "app".to_string(),
            BackendConfig::Worker(WorkerConfig {
                command: format!("php \"{}\"", script.display()),
                workers,
                memory_limit: None,
                max_requests: None,
                working_dir: None,
                request_timeout: None,
                idle_ping: None,
                env: Default::default(),
                checksum: Default::default(),
                services: Vec::new(),
                grpc_services: Vec::new(),
                grpc_serve_any: false,
                grpc_proto: Vec::new(),
                grpc_proto_services: Vec::new(),
                measure_wait: false,
                transport: Default::default(),
                socket: None,
                strip_headers: Vec::new(),
            }),
        )]
        .into_iter()
        .collect(),
        sites: BTreeMap::new(),
        ..volucer_core::config::Config::default()
    }
}

/// The routing a front controller implies.
pub(crate) fn front_controller_routing() -> Routing {
    Routing {
        document_root: Path::new(".").to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    }
}

/// A running HTTP server on a loopback port, shut down when dropped.
pub(crate) struct Server {
    pub(crate) address: String,
    pub(crate) shutdown: volucer_http::HttpShutdown,
    /// Replaces the listener's reloadable state, for the reload tests.
    pub(crate) reload: volucer_http::ReloadHandle,
    pub(crate) handle: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Start a listener whose requests are served by a real worker pool.
    ///
    /// The runtime is built here and moved onto the thread that runs it, because
    /// the listener can only be created inside a runtime. `#[tokio::test]` is not
    /// used anywhere: it would need the `macros` feature, and a test that builds
    /// its own runtime keeps the async boundary visible in the test as well as in
    /// the production code.
    pub(crate) fn with_workers(workers: u32) -> Option<Server> {
        if let Some(reason) = skip_reason() {
            report_skip(reason);
            return None;
        }
        let config = worker_config(workers);
        let routing = front_controller_routing();
        let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
            Ok(dispatcher) => dispatcher,
            Err(err) => {
                eprintln!("skipping: the worker pool could not start: {err}");
                return None;
            }
        };

        Server::start(
            dispatcher,
            routing,
            HttpLimits::default(),
            Default::default(),
        )
    }

    /// The same, with the worker transport named rather than defaulted.
    ///
    /// `socket` is what makes a spawned worker's connection *awaited*, and that is the only way to
    /// reach the awaited slot from a test on a platform whose default is `pipe`. See
    /// [`a_streamed_body_reaches_an_awaited_worker`].
    pub(crate) fn with_worker_transport(
        workers: u32,
        transport: volucer_core::config::WorkerTransport,
    ) -> Option<Server> {
        if let Some(reason) = skip_reason() {
            report_skip(reason);
            return None;
        }
        let mut config = worker_config(workers);
        if let Some(BackendConfig::Worker(worker)) = config.backends.get_mut("app") {
            worker.transport = transport;
        }
        let routing = front_controller_routing();
        let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
            Ok(dispatcher) => dispatcher,
            Err(err) => {
                eprintln!("skipping: the worker pool could not start: {err}");
                return None;
            }
        };

        Server::start(
            dispatcher,
            routing,
            HttpLimits::default(),
            Default::default(),
        )
    }

    /// Start a listener around an already-built dispatcher.
    pub(crate) fn start(
        dispatcher: Dispatcher,
        routing: Routing,
        limits: HttpLimits,
        statics: volucer_core::config::StaticConfig,
    ) -> Option<Server> {
        Server::start_sites(dispatcher, Arc::new(sites_for(&routing, statics)), limits)
    }

    /// Start a listener around an explicit site table, for tests that serve more than one.
    pub(crate) fn start_sites(
        dispatcher: Dispatcher,
        sites: Arc<Sites>,
        limits: HttpLimits,
    ) -> Option<Server> {
        let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
            volucer_http::SharedState::new((*sites).clone()),
        )));
        Server::start_with_handles(dispatcher, limits, handles)
    }

    /// Start a listener around handles a test has built, for the rate-limit tests.
    ///
    /// `bind_with_resolver` is the production path — `serve` builds its handles and passes them in
    /// — so a test that needs a limiter uses it rather than a side door that only tests can reach.
    pub(crate) fn start_with_handles(
        dispatcher: Dispatcher,
        limits: HttpLimits,
        handles: volucer_http::ReloadHandles,
    ) -> Option<Server> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a tokio runtime");

        let listener = runtime.block_on(HttpListener::bind_with_resolver(
            "127.0.0.1:0",
            Arc::new(dispatcher),
            handles,
            limits,
            volucer_http::ListenerSettings::default(),
        ));
        let listener = match listener {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("skipping: the HTTP listener could not bind: {err}");
                return None;
            }
        };

        let address = listener.local_addr().expect("bound address").to_string();
        let shutdown = listener.shutdown_handle();
        // Taken before the listener is moved onto its thread, because `run` consumes it.
        let reload = listener.reload_handle();

        let handle = std::thread::spawn(move || {
            let _guard = runtime.enter();
            if let Err(err) = runtime.block_on(listener.run()) {
                eprintln!("http listener stopped: {err}");
            }
        });

        Some(Server {
            address,
            shutdown,
            reload,
            handle: Some(handle),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        // Joining waits for the listener to leave its accept loop, which is what
        // guarantees the pool — and therefore every worker process — is dropped
        // before the test ends. Without the join the next test can race the
        // reaping, which is a flake rather than a failure.
        let _ = self.handle.take().map(|handle| handle.join());
    }
}

/// One HTTP exchange, written and read over a raw socket.
#[derive(Debug)]
pub(crate) struct Exchange {
    pub(crate) status: u16,
    pub(crate) reason: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Exchange {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Send a raw request and read the whole response.
///
/// Raw bytes rather than an HTTP client library, deliberately: the front-end's
/// job is to be correct about framing, and a client that hides framing would hide
/// the bug. `Connection: close` is sent so the response ends at EOF and no
/// chunked decoding is needed.
pub(crate) fn exchange(address: &str, request: &[u8]) -> Exchange {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    stream.write_all(request).expect("write the request");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");

    parse(&raw)
}

/// A `GET` on a fresh connection.
pub(crate) fn get(address: &str, path: &str) -> Exchange {
    let request = format!("GET {path} HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n");
    exchange(address, request.as_bytes())
}

/// A `GET` naming the host, so a test can drive two sites through one listener.
pub(crate) fn get_as(address: &str, host: &str, path: &str) -> Exchange {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    exchange(address, request.as_bytes())
}

pub(crate) fn parse(raw: &[u8]) -> Exchange {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {:?}", String::from_utf8_lossy(raw)));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let _version = parts.next();
    let status = parts
        .next()
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {status_line:?}"));
    let reason = parts.next().unwrap_or_default().to_string();

    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();

    // **A chunked body is de-framed here, and it has to be.** `hyper` frames a relayed response with
    // `Transfer-Encoding: chunked` because its length is not known, so the raw bytes below the header
    // block carry chunk sizes and separators. A parser that skipped this would compare the chunk
    // framing against the expected body and report a size mismatch on a response that was correct.
    let chunked = headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("transfer-encoding") && value == "chunked");
    let body = if chunked { dechunk(&body) } else { body };

    Exchange {
        status,
        reason,
        headers,
        body,
    }
}

/// Remove chunk framing from a body, returning the bytes the client would actually receive.
///
/// Tolerates a truncated stream by returning what it decoded, which is what makes an assertion on
/// length meaningful: a relay that stopped early produces a *short* body here rather than a panic.
pub(crate) fn dechunk(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let Some(end) = rest.windows(2).position(|window| window == b"\r\n") else {
            return out;
        };
        let size = std::str::from_utf8(&rest[..end])
            .ok()
            .and_then(|line| usize::from_str_radix(line.trim(), 16).ok());
        let Some(size) = size else {
            return out;
        };
        let start = end + 2;
        if size == 0 {
            return out;
        }
        let Some(chunk) = rest.get(start..start + size) else {
            return out;
        };
        out.extend_from_slice(chunk);
        rest = rest.get(start + size + 2..).unwrap_or(&[]);
    }
}

/// A configuration whose backend starts no process, for tests that must not need
/// `php`. An `external` backend pointing at a loopback port nothing listens on.
pub(crate) fn unreachable_config() -> Config {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let socket = listener.local_addr().expect("address").to_string();
    drop(listener);

    Config {
        server: ServerConfig {
            http: Some("127.0.0.1:0".to_string()),
            default_backend: Some("fpm".to_string()),
            routes: Vec::new(),
            ..Default::default()
        },
        backends: [(
            "fpm".to_string(),
            BackendConfig::External(volucer_core::config::ExternalConfig {
                active: None,
                blue: None,
                green: None,
                socket,
                max_connections: None,
                request_timeout: None,
                reload: None,
                reload_timeout: None,
                services: Vec::new(),
                strip_headers: Vec::new(),
            }),
        )]
        .into_iter()
        .collect(),
        sites: BTreeMap::new(),
        ..volucer_core::config::Config::default()
    }
}

/// The single default site a test's routing and static settings describe.
///
/// The listener takes a [`Sites`] table because that is what `serve` builds, and a test
/// exercising the same path should build one the same way rather than through a side door.
pub(crate) fn sites_for(routing: &Routing, statics: volucer_core::config::StaticConfig) -> Sites {
    let config = volucer_core::config::Config::from_toml(&toml_for(routing, &statics))
        .expect("the test's own configuration parses");
    config
        .validate()
        .expect("the test's own configuration validates");
    Sites::from_config(&config, &routing.document_root)
}

pub(crate) fn toml_for(routing: &Routing, statics: &volucer_core::config::StaticConfig) -> String {
    let root = routing.document_root.to_string_lossy();
    // Everything lives on `[server]` — the default site — except "files only", which the
    // global `front_controller` cannot spell: it reserves the empty value, because TOML
    // cannot tell `""` from an absent key. A site may say `false`, so the one case that
    // needs it is expressed as a site naming the host these tests send.
    let files_only = match routing.front_controller.as_deref() {
        Some(path) => format!("front_controller = {path:?}\n"),
        None => String::new(),
    };
    let site = match routing.front_controller {
        Some(_) => String::new(),
        None => format!(
            "\n[sites.test]\nhosts = [\"example.test\", \"localhost\"]\n\
             document_root = {root:?}\nfront_controller = false\n"
        ),
    };
    // The extension lists, when a test set any. Written as a table header rather than an inline
    // table, because TOML is **closed in the text that writes** an inline table: a
    // `static_files = { … }` cannot be extended by a later `[server.static_files.extensions]`
    // header, which the parser reports as "cannot extend value of type inline table".
    let lists = |name: &str, list: &Option<Vec<String>>| match list {
        Some(values) => format!(
            "{name} = [{}]\n",
            values
                .iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => String::new(),
    };
    let extensions = format!(
        "{}{}{}",
        lists("deny", &statics.extensions.deny),
        lists("skip", &statics.extensions.skip),
        lists("only", &statics.extensions.only),
    );
    let extensions = if extensions.is_empty() {
        String::new()
    } else {
        format!("\n[server.static_files.extensions]\n{extensions}")
    };
    let mime_types = if statics.mime_types.is_empty() {
        String::new()
    } else {
        let entries: String = statics
            .mime_types
            .iter()
            .map(|(extension, value)| format!("{extension:?} = {value:?}\n"))
            .collect();
        format!("\n[server.static_files.mime_types]\n{entries}")
    };
    let index_files = statics
        .index_files
        .iter()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let text = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root:?}\n{files_only}\
         \n[server.static_files]\nenabled = {enabled}\nprecompressed = {precompressed}\n\
         directory_index = {directory_index}\nindex_files = [{index_files}]\n\
         directory_listing = {directory_listing}\n\
         directory_listing_format = {directory_listing_format:?}\n{extensions}{mime_types}{site}",
        enabled = statics.enabled,
        precompressed = statics.precompressed,
        directory_index = statics.directory_index,
        directory_listing = statics.directory_listing,
        directory_listing_format = statics.directory_listing_format.as_str(),
    );
    text
}

/// The static configuration a test wants, with serving switched on.
pub(crate) fn static_config() -> volucer_core::config::StaticConfig {
    volucer_core::config::StaticConfig {
        enabled: true,
        ..Default::default()
    }
}

/// How a test origin answers every request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OriginBehaviour {
    /// Sleep before answering, so concurrent requests can be told from ones served a thread at a
    /// time.
    SlowAnswer { pause_ms: u64 },
    /// Write one chunk, sleep, write another, then a terminator. Proves the proxy did not buffer:
    /// a buffered one cannot deliver the first chunk before the second exists.
    TwoChunks { pause_ms: u64 },
    /// Read the whole request body and answer with its length. Proves the body was not truncated.
    EchoLength,
    /// Answer with the `traceparent` the request carried, or `-` when it carried none. The one
    /// fixture that can tell "the proxy forwarded the client's header" from "the proxy wrote its
    /// own", which is the whole of `[server].trace_context`.
    EchoTraceparent,
    /// Answer with the call plane's two headers, as `address|token`, or `-|-` when neither was
    /// written. The origin-side half of `[rpc]`: a FastCGI application reads a CGI param and an HTTP
    /// origin reads a header, and only a fixture on this side can prove the second.
    EchoCallPlane,
    /// Answer with the request target the origin was asked for, verbatim. The one fixture that can
    /// tell a rewritten path from an untouched one, which is the whole of a route's `strip_prefix`.
    EchoTarget,
    /// Answer with `Host` and `X-Forwarded-Host` as `host|forwarded`, or `-` when absent. The
    /// fixture for HTTP/2/3 requests, whose name travels in `:authority` rather than a `Host` header.
    EchoHost,
    /// Answer with a `Content-Length` and a highly compressible body of exactly that size.
    ///
    /// The shape an origin is in when it can be compressed at all: it measured itself, so this
    /// server may hold the body without breaking a promise about streaming.
    Measured { length: usize },
    /// Answer with the same bytes, chunked, so no length exists.
    ///
    /// The contrast that makes the compression test a test of the *shape*: the body is identical and
    /// compresses just as well, so an implementation that compressed it would pass a weaker test
    /// that only checked the bytes shrank.
    Unmeasured,
}

/// A test origin: a stdlib listener that answers every request the same way.
pub(crate) struct Origin {
    pub(crate) address: String,
    pub(crate) seen: Arc<AtomicUsize>,
    pub(crate) stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Origin {
    pub(crate) fn start(behaviour: OriginBehaviour) -> Origin {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let seen = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let counted = Arc::clone(&seen);
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            // Polling rather than blocking, so the thread ends when the test does instead of
            // holding the process open. 5 ms is invisible to these assertions.
            while !stopped.load(AtomicOrdering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // One thread per connection. **Not an optimisation** — an accept loop that
                        // served each connection inline would serialise the *origin*, and the test
                        // that measures whether volucer serialises would then be measuring this
                        // fixture instead. That is exactly what it did first: five 400 ms requests
                        // took 2000 ms, which looked like a stalled front-end and was a
                        // single-threaded origin.
                        let counted = Arc::clone(&counted);
                        std::thread::spawn(move || serve_origin(stream, behaviour, &counted));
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
            seen,
            stop,
        }
    }

    pub(crate) fn request_count(&self) -> usize {
        self.seen.load(AtomicOrdering::Relaxed)
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, AtomicOrdering::Relaxed);
    }
}

/// Read a request, and optionally its body, without knowing the length in advance.
pub(crate) fn read_request(stream: &mut TcpStream, want_body: bool) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
        let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        if !want_body {
            break;
        }
        let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
        let expected = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if raw.len() >= head_end + 4 + expected {
            return raw;
        }
    }
    raw
}

/// The body of a request read off the socket, headers excluded.
pub(crate) fn request_body(raw: &[u8]) -> &[u8] {
    match raw.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(at) => &raw[at + 4..],
        None => &[],
    }
}

/// A configuration whose only backend is an upstream pointed at `origin`.
pub(crate) fn upstream_config(origin: &Origin) -> Config {
    Config {
        server: ServerConfig {
            http: Some("127.0.0.1:0".to_string()),
            default_backend: Some("node".to_string()),
            routes: Vec::new(),
            ..Default::default()
        },
        backends: [(
            "node".to_string(),
            BackendConfig::Upstream(Box::new(volucer_core::config::UpstreamConfig::new(
                format!("http://{}", origin.address),
            ))),
        )]
        .into_iter()
        .collect(),
        sites: BTreeMap::new(),
        ..volucer_core::config::Config::default()
    }
}

/// A listener serving `origin`, with the given limits.
pub(crate) fn upstream_server(origin: &Origin, limits: HttpLimits) -> Option<Server> {
    let config = upstream_config(origin);
    let routing = front_controller_routing();
    let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the upstream backend could not be built: {err}");
            return None;
        }
    };
    Server::start(
        dispatcher,
        routing,
        limits,
        volucer_core::config::StaticConfig::default(),
    )
}

/// A listener in front of `origin` whose default site compresses with `min_length = 0`.
///
/// The threshold is lowered rather than the bodies grown: `min_length` is what would otherwise
/// refuse these fixtures on size, and it is not what is under test.
pub(crate) fn compressing_server(origin: &Origin, limits: HttpLimits) -> Option<Server> {
    let mut config = upstream_config(origin);
    config.server.compression = Some(volucer_core::config::CompressionSetting {
        enabled: true,
        encodings: vec!["gzip".to_string()],
        min: Some(volucer_core::ByteSize::from_bytes(0)),
        level: 1,
    });
    let routing = front_controller_routing();
    let dispatcher = match Dispatcher::from_config(&config, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the upstream backend could not be built: {err}");
            return None;
        }
    };
    // **The site table from *this* config.** Compression is resolved per site, so a listener built
    // from a second configuration would have the server-level table with no site, and the request
    // path reads the site — which is how a fixture that "enabled compression" changes nothing.
    let sites = Arc::new(Sites::from_config(&config, &routing.document_root));
    Server::start_sites(dispatcher, sites, limits)
}

/// Gunzip a body a test read off the socket.
///
/// The response's own framing is what `exchange` parses, so this only has to undo the encoding —
/// and undoing it is the assertion that the bytes are a valid gzip stream rather than something a
/// client would reject.
pub(crate) fn gunzip(body: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut out)
        .expect("the body must be a valid gzip stream");
    out
}
// ---------------------------------------------------------------------------
// A supervised origin: the origin's *process* is volucer's.
//
// The seam pattern applies here in its original form: every layer of
// this — the config, the supervisor, the readiness gate, the client — was tested on its own, and
// none of those tests could see that the dispatcher was building a `Supervisor` at all. So this one
// goes through the entry point a *deployment* uses: a `Config` built from TOML, a `Dispatcher`, a
// `Server`, and an HTTP request that reaches the process volucer started.
// ---------------------------------------------------------------------------

/// Send a raw request and return the bytes, without parsing them.
///
/// `exchange` parses into an `Exchange`, which cannot represent a trailer section — it stops at the
/// header terminator. The gRPC mapping is *about* the trailer section, so this test reads the raw
/// bytes instead, which is also how a gRPC client sees them.
pub(crate) fn exchange_raw(address: &str, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    stream.write_all(request).expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    raw
}

/// Send a gRPC-shaped POST and return whatever came back, or nothing on the fixture's timeout.
///
/// Deliberately not asserting on the answer: the fixture is not an HTTP/2 server, so a completed call
/// is not the point. A client that fails here is still a client that sent the preface.
pub(crate) fn post_grpc(address: &str, path: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(address) else {
        return String::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    // A one-message gRPC body: compression flag 0, length 5, then five bytes. The framing is what
    // makes this a *gRPC* request rather than an HTTP one with an unusual content type, and it is
    // deliberately never parsed by anything here.
    let body = [0u8, 0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o'];
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: origin\r\nContent-Type: application/grpc+proto\r\n\
         TE: trailers\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();

    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    while let Ok(read) = stream.read(&mut chunk) {
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&raw).into_owned()
}

/// An origin that records the first bytes it is sent and answers with an empty SETTINGS frame.
///
/// `crates/volucer-upstream/tests/h2c.rs` has a fixture of the same shape for the client-level
/// question; this one is deliberately its own, because that file asserts on a hand-written connector
/// and this one asserts on the *configured* one. Sharing a fixture between them would let a change to
/// the connector make both pass for the same wrong reason.
pub(crate) struct ProtocolOrigin {
    pub(crate) address: String,
    pub(crate) first_bytes: std::sync::mpsc::Receiver<Vec<u8>>,
    pub(crate) stop: Arc<std::sync::atomic::AtomicBool>,
}

impl ProtocolOrigin {
    pub(crate) fn spawn() -> ProtocolOrigin {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking accept so this thread ends with the test");
        let address = listener.local_addr().expect("an address").to_string();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, first_bytes) = std::sync::mpsc::channel();

        let watching = Arc::clone(&stop);
        std::thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buffer = [0u8; 64];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        // One connection is enough; a second would be the pool's, and the first is
                        // the one that carries the preface.
                        let _ = sender.send(buffer[..read].to_vec());
                        // An empty SETTINGS frame, so an h2 client sees a server rather than a reset.
                        let _ = stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
                        let _ = stream.flush();
                        break;
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if watching.load(AtomicOrdering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });

        ProtocolOrigin {
            address,
            first_bytes,
            stop,
        }
    }

    pub(crate) fn first_bytes(&self) -> Vec<u8> {
        self.first_bytes
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default()
    }
}

impl Drop for ProtocolOrigin {
    fn drop(&mut self) {
        self.stop.store(true, AtomicOrdering::Relaxed);
    }
}

/// Find a `python` on `PATH` that actually runs, for the one test whose origin is not a fixture.
///
/// **`is_file()` is not enough, and the failure it lets through is specific to Windows:** there,
/// `python3.exe` is commonly a Microsoft Store App Execution Alias — a real file that exits `9009`
/// without running an interpreter. A guard that asks only whether the name exists passes, and the
/// test then fails one layer deeper with a `StartupExited` that reads like a volucer bug. So the
/// check is that it runs, which is the property the test needs and the only one a file's existence
/// cannot fake.
pub(crate) fn find_python() -> Option<PathBuf> {
    #[cfg(windows)]
    let names: &[&str] = &["python3.exe", "python.exe", "python3", "python"];
    #[cfg(not(windows))]
    let names: &[&str] = &["python3", "python"];

    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if !candidate.is_file() {
                continue;
            }
            let runs = std::process::Command::new(&candidate)
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if runs {
                return Some(candidate);
            }
        }
    }
    None
}

// ------------------------------------------------------------ rate limiting
//
// The limiter is shared with the FastCGI front-end, so these tests are about the *HTTP* half: that
// a limited request is refused before any work is done, that the answer is a 429 with a
// `Retry-After` a client can act on, and that a gRPC call gets the trailer a gRPC client can read
// instead. A test that only asserted the 429 would pass against a limiter that ran after the static
// layer and buffered a body first, which is the mistake this placement exists to avoid.

/// A supervised-origin command that binds the port, answers one request and keeps running.
///
/// **Not `python -m http.server`, which loses a race with the readiness probe.** `HTTPServer` binds
/// and *then* calls `socket.getfqdn(host)` before `server_activate()` reaches `listen()`
/// (`socketserver.TCPServer.__init__` -> `server_bind()` -> `server_activate()`). On macOS that
/// lookup goes through mDNSResponder and takes seconds, so for that window the port is bound but
/// refusing connections: every `connect()` in the readiness loop fails for the whole 20 s budget and
/// the supervisor reports `StartupTimeout` for an origin that was about to be ready. It is
/// macOS-only and intermittent, which is how it read: one red run in four, only on the runner with
/// a slow resolver.
///
/// `crates/volucer-server/src/upstream_pool.rs` hit this first and replaced its fixture; this is the
/// same fix where the failure actually surfaced. The script below does exactly what the readiness
/// probe needs and nothing else: bind, `listen`, accept, answer one request, close. There is no
/// `http.server`, so there is no name lookup, and the window between `bind` and `listen` is one
/// statement rather than a DNS round trip.
///
/// It is written to a file beside `served.txt` rather than passed as `-c`, because that argument
/// would have to survive three layers of quoting at once — TOML's literal string, `split_command`'s
/// quote grouping, and Python's own source. As a file, the command is a program and one quoted path.
///
/// The script locates `served.txt` through `__file__` rather than having the path interpolated into
/// its source: a Windows path would need its backslashes escaped in the Python string literal and
/// again in the TOML, and that doubling is where a fixture like this usually breaks.
pub(crate) fn answering_origin(interpreter: &Path, port: u16, root: &Path) -> String {
    let script = format!(
        concat!(
            "import os, socket, time\n",
            "here = os.path.dirname(os.path.abspath(__file__))\n",
            "s = socket.socket()\n",
            "s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n",
            "s.bind(('127.0.0.1', {port}))\n",
            "s.listen(8)\n",
            // The readiness probe connects and closes without sending, so a connection that ends
            // before a request line arrives is not the request: close it and keep waiting.
            "while True:\n",
            "    c, _ = s.accept()\n",
            "    if not c.recv(1024):\n",
            "        c.close()\n",
            "        continue\n",
            "    body = open(os.path.join(here, 'served.txt'), 'rb').read()\n",
            "    c.sendall(b'HTTP/1.1 200 OK\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n' % len(body) + body)\n",
            "    c.close()\n",
            // The listening socket must stay bound after answering, or assertion (3) would be
            // satisfied by the fixture exiting rather than by shutdown killing it.
            "    break\n",
            "time.sleep(60)\n",
        ),
        port = port
    );
    std::fs::write(root.join("origin.py"), script).expect("write the origin fixture");

    // Double quotes around the path, which is `split_command`'s grouping rather than a shell's. The
    // config literal around it is single-quoted, so the path must not itself contain one; a
    // temporary directory never does.
    format!(
        "{} \"{}\"",
        interpreter.display(),
        root.join("origin.py").display()
    )
}

/// The port a config-only origin will use, chosen as free first.
pub(crate) fn free_origin_port() -> u16 {
    let listener = OriginListener::bind("127.0.0.1:0").expect("bind a probe port");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    port
}

/// A one-shot FastCGI backend that answers with exactly `response` for its first request.
///
/// A real listener rather than a mock: the header has to be found in a real `STDOUT` payload, which
/// is what `sendfile_header` parses, and a test that handed the parser a `Vec` it built itself would
/// pass against a parser that could not read a real response.
pub(crate) fn one_shot_fastcgi_backend(response: &'static str) -> String {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        // Read until the request's `STDIN` terminator; the payload's content does not matter, only
        // that the records arrive, and a read of a fixed size is enough for one small request.
        let mut scratch = [0u8; 4096];
        let _ = stream.read(&mut scratch);
        let mut wire = Vec::new();
        volucer_fcgi::record::append_records(
            &mut wire,
            volucer_fcgi::RecordType::Stdout,
            1,
            response.as_bytes(),
            true,
        );
        wire.extend_from_slice(
            &volucer_fcgi::Header::new(volucer_fcgi::RecordType::EndRequest, 1, 8).encode(),
        );
        wire.extend_from_slice(
            &volucer_fcgi::EndRequest {
                app_status: 0,
                protocol_status: volucer_fcgi::ProtocolStatus::RequestComplete,
            }
            .encode(),
        );
        let _ = stream.write_all(&wire);
        let _ = stream.flush();
        // Held open long enough for the client to read, then closed.
        std::thread::sleep(Duration::from_millis(200));
    });
    address
}

/// A backend that answers with `body` as a stream, and never declares a length.
///
/// A real listener, for the reason `one_shot_fastcgi_backend` gives: the response has to travel the
/// whole path — records in, split at the head, relayed through a channel, framed by `hyper` — and a
/// test that short-circuited any of those would not be testing the feature.
pub(crate) fn streaming_fastcgi_backend(
    head: &'static str,
    body: &'static [u8],
    chunk: usize,
) -> String {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut scratch = [0u8; 4096];
        let _ = stream.read(&mut scratch);

        let mut wire = Vec::new();
        // The head and the first fragment together, which is the shape `php-cgi` produces when a
        // response is smaller than one of its 8 KiB flushes.
        volucer_fcgi::record::append_records(
            &mut wire,
            volucer_fcgi::RecordType::Stdout,
            1,
            head.as_bytes(),
            false,
        );
        for piece in body.chunks(chunk) {
            volucer_fcgi::record::append_records(
                &mut wire,
                volucer_fcgi::RecordType::Stdout,
                1,
                piece,
                false,
            );
        }
        volucer_fcgi::record::append_records(
            &mut wire,
            volucer_fcgi::RecordType::Stdout,
            1,
            &[],
            true,
        );
        wire.extend_from_slice(
            &volucer_fcgi::Header::new(volucer_fcgi::RecordType::EndRequest, 1, 8).encode(),
        );
        wire.extend_from_slice(
            &volucer_fcgi::EndRequest {
                app_status: 0,
                protocol_status: volucer_fcgi::ProtocolStatus::RequestComplete,
            }
            .encode(),
        );
        let _ = stream.write_all(&wire);
        let _ = stream.flush();
        std::thread::sleep(Duration::from_millis(300));
    });
    address
}

/// A `traceparent` whose fields are recognisable: trace `aaaa…`, span `1111…`.
pub(crate) const CLIENT_TRACE: &str = "00-aaaaaaaabbbbbbbbccccccccdddddddd-1111111111111111-01";

/// The configuration value as the behaviour enum, mirroring `volucer`'s own conversion.
///
/// Duplicated here deliberately: the conversion in `main` is private to the binary, and a test that
/// reached into it would be testing the binary's plumbing rather than the front-end's behaviour.
/// The mirror is exhaustive, so a new variant fails to compile here rather than being silently
/// mapped to a default.
pub(crate) fn propagation_of(
    mode: volucer_core::config::PropagationMode,
) -> volucer_observe::TracePropagation {
    use volucer_core::config::PropagationMode as From;
    use volucer_observe::TracePropagation as To;
    match mode {
        From::Ignore => To::Ignore,
        From::Extract => To::Extract,
        From::Inject => To::Inject,
        From::Propagate => To::Propagate,
    }
}

/// One `GET` carrying a `traceparent`, answered by an origin that echoes what it received.
pub(crate) fn get_with_trace(address: &str, traceparent: &str) -> String {
    let request = format!(
        "GET / HTTP/1.1\r\nHost: example.test\r\ntraceparent: {traceparent}\r\nConnection: close\r\n\r\n"
    );
    let answer = exchange(address, request.as_bytes());
    assert_eq!(answer.status, 200, "{answer:?}");
    answer.text().trim().to_string()
}

/// A listener whose only backend is an origin that echoes the `traceparent` it received.
///
/// The `Origin` is returned beside the server because dropping it stops its thread, and a stopped
/// origin answers nothing — which would make every assertion below pass by comparing against a
/// connection error rather than against a header.
pub(crate) fn trace_server(trace_context: &str) -> Option<(Server, Origin)> {
    trace_server_with(trace_context, volucer_observe::Sampler::default())
}

/// The same listener, with an explicit sampling policy.
///
/// A second builder rather than a third argument on the first, because almost every test above
/// wants the default and a call site that passes it every time is noise that hides the two tests
/// which actually vary it.
pub(crate) fn trace_server_with(
    trace_context: &str,
    sampler: volucer_observe::Sampler,
) -> Option<(Server, Origin)> {
    let origin = Origin::start(OriginBehaviour::EchoTraceparent);
    let text = format!(
        r#"
[server]
default_backend = "origin"
http = "127.0.0.1:0"
trace_context = "{trace_context}"

[backends.origin]
kind = "upstream"
origin = "http://{}"
"#,
        origin.address
    );
    let config = Config::from_toml(&text).expect("the test's configuration parses");
    config
        .validate()
        .expect("a legal trace_context value validates");
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("an upstream backend starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_observability(std::sync::Arc::new(
        volucer_observe::Observability::disabled()
            .with_propagation(propagation_of(config.server.trace_context))
            .with_sampling(sampler),
    ));
    let server = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)?;
    Some((server, origin))
}

/// A server in front of a streaming fixture, with a threshold of `threshold` bytes.
pub(crate) fn streaming_server(
    head: &'static str,
    body: &'static [u8],
    chunk: usize,
    threshold: usize,
) -> Option<Server> {
    let socket = streaming_fastcgi_backend(head, body, chunk);
    let mut config = unreachable_config();
    config.backends.insert(
        "fpm".to_string(),
        BackendConfig::External(volucer_core::config::ExternalConfig {
            active: None,
            blue: None,
            green: None,
            socket,
            max_connections: None,
            request_timeout: None,
            reload: None,
            reload_timeout: None,
            services: Vec::new(),
            strip_headers: Vec::new(),
        }),
    );
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )));
    let limits = HttpLimits {
        max_stream_bytes: threshold,
        ..HttpLimits::default()
    };
    Server::start_with_handles(dispatcher, limits, handles)
}

/// A server whose only backend is a one-shot FastCGI fixture, with an optional allow-list.
pub(crate) fn sendfile_server(
    response: &'static str,
    roots: Option<Vec<PathBuf>>,
) -> Option<Server> {
    sendfile_server_with_statics(response, roots, static_config())
}

/// [`sendfile_server`] with an explicit static layer, for tests that configure MIME types.
pub(crate) fn sendfile_server_with_statics(
    response: &'static str,
    roots: Option<Vec<PathBuf>>,
    statics: volucer_core::config::StaticConfig,
) -> Option<Server> {
    let socket = one_shot_fastcgi_backend(response);
    let mut config = unreachable_config();
    config.backends.insert(
        "fpm".to_string(),
        BackendConfig::External(volucer_core::config::ExternalConfig {
            active: None,
            blue: None,
            green: None,
            socket,
            max_connections: None,
            request_timeout: None,
            reload: None,
            reload_timeout: None,
            services: Vec::new(),
            strip_headers: Vec::new(),
        }),
    );

    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, statics));
    let policy = roots.map(|roots| {
        volucer_core::SendfilePolicy::new(
            Some(&volucer_core::SendfileConfig { roots }),
            &std::env::temp_dir(),
        )
        .expect("the test's roots resolve")
        .expect("a stated table builds a policy")
    });
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_resolved_sendfile(policy);

    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

/// An HTTP listener in front of an origin that echoes the call plane's headers.
///
/// **Two backends, and only one of them granted.** That is the shape the pair rule needs — `[rpc]`
/// with nothing granted is refused — and it is also what makes the assertions meaningful: the same
/// listener, the same deployment, and the difference between what the two origins receive is
/// attributable to the `services` list and nothing else.
pub(crate) fn call_plane_server(granted: bool) -> Option<(Server, Origin)> {
    let origin = Origin::start(OriginBehaviour::EchoCallPlane);
    let text = format!(
        r#"
[server]
default_backend = "{selected}"
http = "127.0.0.1:0"

[backends.granted]
kind = "upstream"
origin = "http://{origin}"
services = ["kv.cache"]

[backends.plain]
kind = "upstream"
origin = "http://{origin}"

[kv.cache]
driver = "memory"

[rpc]
listen = "127.0.0.1:6001"
"#,
        selected = if granted { "granted" } else { "plain" },
        origin = origin.address,
    );
    let config = Config::from_toml(&text).expect("the test's configuration parses");
    config
        .validate()
        .expect("a grant beside a listener validates");
    let routing = front_controller_routing();
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("an upstream backend starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )));
    let server = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)?;
    Some((server, origin))
}

/// A document root with the files a static test needs.
///
/// The directory used to be `volucer-http-static-{name}-{pid}`, so two callers that passed the same
/// `name` shared one directory — and this function begins by deleting it. `rate_limited_server` takes
/// a fixed `"rate-limit"` and is called by two tests, so under a parallel run one of them deleted the
/// root while the other was writing `assets/app.css` into it, and the loser failed with
/// `Os { code: 3, kind: NotFound }` on a write into a directory that had just been recreated without
/// its `assets/` subdirectory. The symptom pointed at the filesystem; the cause was a name.
///
/// `roots_named_the_same_are_still_separate` is what pins the fix, so this cannot regress the next
/// time somebody makes a helper take a fixed name.
pub(crate) fn static_root(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "volucer-http-static-{name}-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("assets")).expect("create the root");
    std::fs::write(root.join("index.html"), "<h1>home</h1>").expect("write index.html");
    std::fs::write(root.join("assets/app.css"), "body { margin: 0 }").expect("write app.css");
    // A directory needs an index for the trailing-slash redirect to mean
    // anything: without one there is nothing to serve at `/assets/`.
    std::fs::write(root.join("assets/index.html"), "<h1>assets</h1>").expect("write assets index");
    std::fs::write(root.join("assets/app.js"), "console.log(1)").expect("write app.js");
    std::fs::write(root.join("assets/app.js.br"), "brotli-bytes").expect("write app.js.br");
    std::fs::write(root.join("assets/logo.svg"), "<svg/>").expect("write logo.svg");
    std::fs::write(root.join(".env"), "SECRET=1").expect("write a dotfile");
    // A script, so a test can prove this layer refuses to hand one over. Its
    // contents are what a client would receive if that ever regressed.
    std::fs::write(root.join("index.php"), "<?php echo 'SECRET-SOURCE';")
        .expect("write a front controller");
    std::fs::write(root.join("big.bin"), vec![b'x'; 256 * 1024]).expect("write a binary file");
    root
}

/// A server that serves files from `root`, with a backend nothing can reach.
pub(crate) fn static_server(
    root: &Path,
    config: volucer_core::config::StaticConfig,
) -> Option<Server> {
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");

    Server::start(dispatcher, routing, HttpLimits::default(), config)
}

/// A policy from `(action, range)` pairs, which panics on a range that does not parse.
pub(crate) fn access_policy(
    rules: &[(volucer_core::Action, &str)],
    default: volucer_core::Action,
) -> volucer_core::AccessPolicy {
    volucer_core::AccessPolicy::new(rules.iter().copied(), default)
        .expect("the test's ranges parse")
}

/// A static-layer server behind an access policy.
pub(crate) fn access_controlled_server(policy: volucer_core::AccessPolicy) -> Option<Server> {
    let root = static_root("access-list");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_access(Arc::new(volucer_http::AccessCell::new(Some(policy))));

    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

/// Start a listener from a TOML document a test wrote, for fixtures whose shape is the subject.
///
/// The document root comes from the same place the dispatcher's routing does, so a test that states
/// its own `[server.routes]` still gets a listener that can reach them.
pub(crate) fn start_from_toml(text: &str) -> Option<Server> {
    let config = Config::from_toml(text).expect("the fixture parses");
    config.validate().expect("the fixture validates");
    let root = config
        .server
        .document_root
        .clone()
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let routing = Routing {
        document_root: root.clone(),
        front_controller: config.server.resolve_front_controller(None),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, &root));
    // The process-wide tables the fixture configured, wired the same way `volucer serve` wires
    // them: `[server.proxy]` and `[server.access]` are not part of the site snapshot, so a
    // start-from-TOML test that wrote one would otherwise silently run with the defaults.
    let client_ip = config
        .server
        .client_ip()
        .expect("the fixture's [server.proxy] parses");
    let access = config
        .server
        .access_policy()
        .expect("the fixture's [server.access] parses");
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_client_ip(Arc::new(client_ip))
    .with_access(Arc::new(volucer_http::AccessCell::new(access)));
    // The listener gets the limits the fixture configured, not the defaults: a test that writes
    // `[server] max_connections_per_ip` or `header_read_timeout` must be exercised by the listener
    // it is testing, the same mapping `volucer serve` uses.
    Server::start_with_handles(dispatcher, HttpLimits::from_server(&config.server), handles)
}

pub(crate) fn redirect_server(routes: &str) -> Option<Server> {
    let root = static_root("redirect-routes");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
{routes}
"#,
        root = root.to_string_lossy(),
    );
    let config = Config::from_toml(&text).expect("the fixture parses");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&config, routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, &root));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )));
    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

pub(crate) fn mounted_server(
    routes: &str,
    site_root: &std::path::Path,
    mount: &std::path::Path,
) -> Option<Server> {
    // `routes` carries `{mount}` as a placeholder, because the root has to be interpolated into a TOML
    // string and a Windows path is full of backslashes — `{:?}` on the path is what makes it a legal
    // TOML literal, and a second `format!` over the body would try to read its braces.
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {site_root:?}
static_files = {{ enabled = true }}
{routes}
"#,
        site_root = site_root.to_string_lossy(),
        routes = routes.replace("{mount}", &format!("{:?}", mount.to_string_lossy())),
    );
    let config = Config::from_toml(&text).expect("the fixture parses");
    let routing = Routing {
        document_root: site_root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, site_root));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )));
    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

/// Serve one request according to the behaviour, then close.
///
/// # Every answer says `Connection: close`, and that is load-bearing
///
/// This fixture serves one request per connection and then shuts the socket down. On its own that
/// is a perfectly ordinary origin. What makes it a *flake* is saying it in HTTP/1.1 without saying
/// so: an `HTTP/1.1` answer with a valid length and no `Connection` header is a promise to keep the
/// connection open for the next request (RFC 9112 §9.6), and `hyper`'s pool believes it — the
/// connection goes back on the idle list, and a later request checks it out and writes into a
/// socket the peer has already closed. The write fails as `SendRequest`, which is not the
/// `Canceled`/unstarted case the pool retries, so it surfaces as `UpstreamError::Unreachable` and a
/// `502` on a request the origin never saw.
///
/// Whether it fires depends on whether the fixture's `FIN` crosses the loopback before the next
/// checkout, which is why it is rare under light load and reproducible in a loop: the pool's
/// `is_open()` is its own local state, not a read of the peer.
/// `a_ratio_writes_the_flag_its_decision_reached` was the test that found it because it sends
/// twenty-four requests through one client, which is an order of magnitude more reuse
/// opportunities than anything else here.
///
/// The header is the honest signal rather than a workaround, and a real deployment reaches the same
/// place: an origin that closes after each answer says `Connection: close`, and the
/// `idle_timeout_ms = 0` escape hatch exists for one that closes without saying so. What this
/// fixture must not do is claim persistence it does not provide — a server that believed it would
/// be right, and the test would be measuring the fixture's lie.
///
/// `Connection: close` on a chunked answer is the one that looks redundant, and is not: the chunked
/// framing is what `TwoChunks` and `Unmeasured` assert, and dropping the length header does not
/// make the message self-delimiting on a connection that stays open. So the close token travels
/// beside the chunked framing rather than instead of a length.
pub(crate) fn serve_origin(
    mut stream: TcpStream,
    behaviour: OriginBehaviour,
    seen: &Arc<AtomicUsize>,
) {
    // **Explicitly blocking, because the listener is not.** On Windows an accepted socket inherits
    // the listener's non-blocking mode, so every read and write here would return `WouldBlock` —
    // which surfaced as a partial response and, one layer up, as "client error (SendRequest)" from
    // the proxy. On Unix accepted sockets are already blocking, so this is a no-op there and the
    // reason it is stated rather than assumed.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    seen.fetch_add(1, AtomicOrdering::Relaxed);

    match behaviour {
        OriginBehaviour::SlowAnswer { pause_ms } => {
            let _ = read_request(&mut stream, false);
            std::thread::sleep(Duration::from_millis(pause_ms));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nslow!",
            );
            let _ = stream.flush();
        }
        OriginBehaviour::TwoChunks { pause_ms } => {
            let _ = read_request(&mut stream, false);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: \
                  chunked\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.write_all(b"6\r\nfirst\n\r\n");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(pause_ms));
            let _ = stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n");
            let _ = stream.flush();
        }
        OriginBehaviour::EchoLength => {
            let raw = read_request(&mut stream, true);
            // The *body*, not everything read off the socket: reporting the head's length too would
            // be a number the test cannot predict, which is also how a fixture bug hides a real
            // truncation.
            let body = request_body(&raw);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        OriginBehaviour::EchoTraceparent => {
            let raw = read_request(&mut stream, false);
            let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            // The *last* `traceparent` line, not the first: a proxy that appended beside the
            // client's header would put its own after it, and reading the first would then report
            // the client's while the origin actually saw both. Asserting on the last is stricter
            // and is what the replacement rule promises.
            let traceparent = head
                .lines()
                .filter_map(|line| line.strip_prefix("traceparent:"))
                .map(|value| value.trim().to_string())
                .next_back()
                .unwrap_or_else(|| "-".to_string());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{traceparent}",
                traceparent.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        OriginBehaviour::EchoCallPlane => {
            let raw = read_request(&mut stream, false);
            let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            // The *last* of each, for the same reason the traceparent fixture reads the last: a
            // proxy that appended beside a client's header would leave both, and this reports what
            // an origin reading the map would resolve to.
            let value_of = |name: &str| {
                head.lines()
                    .filter_map(|line| line.strip_prefix(name))
                    .map(|value| value.trim().to_string())
                    .next_back()
                    .unwrap_or_else(|| "-".to_string())
            };
            let body = format!(
                "{}|{}",
                value_of("x-volucer-rpc:"),
                value_of("x-volucer-rpc-token:")
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        OriginBehaviour::EchoTarget => {
            let raw = read_request(&mut stream, false);
            let head = String::from_utf8_lossy(&raw);
            // The request line's target, verbatim: `GET /api/send HTTP/1.1` gives `/api/send`. This
            // is what the origin routes on, so it is the assertion `strip_prefix` needs.
            let body = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("-")
                .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        OriginBehaviour::EchoHost => {
            let raw = read_request(&mut stream, false);
            let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            let last = |name: &str| {
                head.lines()
                    .filter_map(|line| line.strip_prefix(name))
                    .map(|value| value.trim().to_string())
                    .next_back()
                    .unwrap_or_else(|| "-".to_string())
            };
            let body = format!("{}|{}", last("host:"), last("x-forwarded-host:"));
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        OriginBehaviour::Measured { length } => {
            let _ = read_request(&mut stream, false);
            let body = "volucer ".repeat(length / 8 + 1);
            let body = &body.as_bytes()[..length];
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: \
                 {length}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
        OriginBehaviour::Unmeasured => {
            let _ = read_request(&mut stream, false);
            // One chunk, but framed as chunked: the length exists on the wire and not in the head,
            // which is the difference between a measurable answer and a stream.
            let body = "volucer ".repeat(64);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: \
                  chunked\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.write_all(format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len()).as_bytes());
            let _ = stream.flush();
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// A policy of `burst` requests, refilling slowly enough that a test cannot outlast it.
pub(crate) fn slow_limit(burst: u32) -> volucer_core::RateLimitPolicy {
    volucer_core::RateLimitPolicy::new(
        volucer_core::KeyMode::Ip,
        None,
        1,
        Duration::from_secs(3600),
        Some(burst),
        None,
    )
    .expect("the test's policy is valid")
}
