//! The three WebSocket events, end to end: a real PHP worker in a real pool behind a real listener.
//!
//! # Why this is the only place the application side is proven
//!
//! `websocket_route` proves the handshake and the registry, and its own documentation says the pool
//! is the one thing it does not drive. So nothing there can tell an `open` from a `close`, and the
//! claim "the application is asked about all three events" was **false** for two of them until this
//! file existed: `dispatch_websocket_event` was called twice, both times with `Message`.
//!
//! # Why the journal is a file
//!
//! A worker's stdout *is* the protocol, so what the application saw cannot be read from there. The
//! fixture appends one line per event to `VOLUCER_EVENT_LOG`, and this suite reads the file after
//! the connection closes — which is the only point at which "a `close` was dispatched" is knowable
//! at all, because a `close` has no reply a client could observe.
//!
//! # Why it is skipped rather than ignored
//!
//! It needs PHP, the SDK checkout and its autoloader, exactly like `harness`'s worker tests, and it
//! reports a skip through the same gate so `VOLUCER_E2E=1` turns a missing environment into a
//! failure instead of a quiet pass.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::harness;

/// The fixture worker, which journals every event it is asked to serve.
fn fixture_worker() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("events.php")
}

/// Why this test cannot run here, if it cannot.
///
/// The SDK ships a checked-in `autoload.php`, so a bare checkout is enough to load it — CI checks the
/// repository out and never runs `composer install`. The check below is therefore for the checkout
/// *itself* being absent, which is a skip, rather than for a missing `vendor/` directory, which CI
/// would never produce.
fn skip_reason() -> Option<String> {
    if let Some(reason) = harness::skip_reason() {
        return Some(reason);
    }
    let autoload = harness::sdk_dir().join("autoload.php");
    if !autoload.is_file() {
        return Some(format!(
            "the SDK is not at {} — set VOLUCER_SDK_DIR to a checkout",
            autoload.display()
        ));
    }
    if !fixture_worker().is_file() {
        return Some(format!(
            "the fixture worker is not at {}",
            fixture_worker().display()
        ));
    }
    None
}

/// The journal path for one test, cleaned so a rerun cannot read a previous run's lines.
fn journal(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "volucer-ws-events-{}-{name}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

/// A listener whose endpoint on `/ws` is served by a pool of one fixture worker.
///
/// Built through `Config::from_toml` and `Dispatcher::from_config_with_connections`, the way `serve`
/// builds them, so the registry the listener reads is the one the namespace publishes into.
fn server(log: &Path) -> Option<harness::Server> {
    let root = std::env::temp_dir().join("volucer-ws-events");
    std::fs::create_dir_all(&root).ok()?;

    // The command is quoted and passed through the real splitter, and the journal path travels in
    // `[backends.app.env]` rather than in the test's own environment: a `set_var` here would race
    // every other test in this binary that starts a worker.
    //
    // **Every path is written with `{:?}`**, which is TOML's own escaping. A Windows path
    // interpolated raw into a basic string is `E:\Sailantis\...`, whose `\S` is not a legal TOML
    // escape — the configuration then fails to parse and this whole suite returns early, silently.
    let script = fixture_worker();
    // A Windows path inside a TOML **basic** string needs its backslashes escaped, and `command`
    // needs the path quoted again for the command splitter — so it is escaped here and wrapped in
    // literal quotes. `{:?}` alone cannot serve both: it escapes correctly but keeps its own quotes,
    // which produced `"php "E:\\...""`.
    let script_arg = script.to_string_lossy().replace('\\', "\\\\");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[backends.app]
kind = "worker"
command = "php \"{script_arg}\""
workers = 1
# The fixture is a stdio worker (`new Worker(STDIN, STDOUT, STDERR)`), and the platform default on
# Windows is the socket transport, which such a worker cannot serve. Named rather than defaulted so
# the test states which transport it is exercising.
transport = "pipe"

[backends.app.env]
VOLUCER_EVENT_LOG = {log:?}

[sites.ws]
hosts = ["example.test"]
document_root = {root:?}

[sites.ws.websockets]
path = "/ws"
backend = "app"
"#,
        root = root.to_string_lossy().as_ref(),
        log = log.to_string_lossy().as_ref(),
    );

    let config = match volucer_core::config::Config::from_toml(&text) {
        Ok(config) => config,
        Err(err) => panic!("the fixture configuration must parse: {err}\n{text}"),
    };
    if let Err(err) = config.validate() {
        panic!("the fixture configuration must validate: {err}");
    }
    let sites = Arc::new(volucer_core::Sites::from_config(
        &config,
        std::path::Path::new(&root),
    ));
    // The same endpoint table the listener will read, so a bound the registry enforces and a bound
    // the handshake checks are one number.
    let limits = config
        .sites
        .values()
        .find_map(|site| site.websockets.as_ref())
        .map(|websocket| websocket.registry_limits())
        .unwrap_or_default();
    let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(limits));

    let dispatcher = match volucer_server::Dispatcher::from_config_with_connections(
        &config,
        harness::front_controller_routing(),
        std::path::Path::new(""),
        Some(Arc::clone(&registry)),
    ) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            // **Through the gate, not a bare `eprintln`.** A pool that cannot start here is either a
            // missing environment (a skip) or a defect in this suite, and `VOLUCER_E2E=1` is what
            // tells the two apart — the same distinction `harness::report_skip` makes everywhere else.
            harness::report_skip(format!("the worker pool could not start: {err}"));
            return None;
        }
    };

    harness::Server::start_sites(dispatcher, sites, volucer_http::HttpLimits::default())
}

/// The request a browser sends, with RFC 6455 §1.3's own key.
fn handshake_request() -> Vec<u8> {
    b"GET /ws HTTP/1.1\r\n\
      Host: example.test\r\n\
      Upgrade: websocket\r\n\
      Connection: Upgrade\r\n\
      Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
      Sec-WebSocket-Version: 13\r\n\
      \r\n"
        .to_vec()
}

/// Send the handshake and read the response head, leaving the socket open.
fn handshake(address: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("a read timeout");
    stream.write_all(&handshake_request()).expect("write");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => raw.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("read: {err}"),
        }
    }
    let head = String::from_utf8_lossy(&raw).into_owned();
    (stream, head)
}

/// One client-to-server frame, masked as RFC 6455 requires.
///
/// The mask is all zeroes, which is legal and makes the payload readable on the origin's side without
/// testing the masking arithmetic in every assertion.
fn masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 8);
    frame.push(0x80 | opcode);
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    }
    frame.extend_from_slice(&[0, 0, 0, 0]);
    frame.extend_from_slice(payload);
    frame
}

/// Read one server-to-client frame, which is never masked.
fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).expect("a frame header");
    let opcode = header[0] & 0x0f;
    let len = match header[1] & 0x7f {
        126 => {
            let mut wide = [0u8; 2];
            stream.read_exact(&mut wide).expect("a 16-bit length");
            u16::from_be_bytes(wide) as usize
        }
        length => length as usize,
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("a frame payload");
    (opcode, payload)
}

/// Read the journal until `want` lines have been written, or the deadline passes.
///
/// Polled rather than read once, because the `close` is dispatched **after** the socket closes and
/// the worker writes its line after that — so a test that read immediately would race the very thing
/// it is asserting. Returning what arrived rather than panicking keeps the assertion in the test
/// where the failure can name what was expected.
fn wait_for_lines(path: &Path, want: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        if lines.len() >= want || Instant::now() >= deadline {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_application_is_asked_about_open_message_and_close() {
    if let Some(reason) = skip_reason() {
        harness::report_skip(reason);
        return;
    }
    let log = journal("all-three");
    let Some(server) = server(&log) else {
        return;
    };
    let (mut stream, head) = handshake(&server.address);
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "the endpoint must grant the handshake: {head}"
    );

    // **`Open` first, and its reply is a frame.** This is the assertion that fails if the event is
    // never dispatched: the greeting is the only thing on the wire between the `101` and the first
    // message, so a client that receives nothing here is a client whose `open` handler never ran.
    let (opcode, greeting) = read_frame(&mut stream);
    assert_eq!(opcode, 0x1, "a greeting is a text frame");
    assert!(
        String::from_utf8_lossy(&greeting).starts_with("hello "),
        "the `open` handler's reply must reach the client: {:?}",
        String::from_utf8_lossy(&greeting)
    );

    // A message, and its echo. The reply proves the frame loop still runs after `Open` took a worker.
    stream
        .write_all(&masked(0x1, b"ping"))
        .expect("write a message");
    stream.flush().expect("flush");
    let (opcode, echoed) = read_frame(&mut stream);
    assert_eq!(opcode, 0x1);
    assert_eq!(String::from_utf8_lossy(&echoed), "echo: ping");

    // A close frame from the client, answered with the peer's own code per RFC 6455 §5.5.1.
    stream
        .write_all(&masked(0x8, &1000u16.to_be_bytes()))
        .expect("write a close");
    stream.flush().expect("flush");
    let (opcode, _) = read_frame(&mut stream);
    assert_eq!(opcode, 0x8, "a close must be answered with a close");
    drop(stream);

    // **`Close` is knowable only here.** It has no reply, so the journal is the whole evidence: the
    // application was told the connection ended, and the line names the same connection as the
    // greeting did.
    let lines = wait_for_lines(&log, 3);
    let kinds: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(
        kinds,
        vec!["open", "message", "close"],
        "every event must reach the application, in order: {lines:?}"
    );
    // The greeting's own number, so the `close` is for *this* connection rather than for a phantom.
    let ids: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.split(' ').nth(1))
        .collect();
    assert!(
        ids.iter().all(|id| *id == ids[0]),
        "one connection's three events must share one id: {lines:?}"
    );
    assert!(
        lines[1].ends_with("ping"),
        "the message's payload must reach the handler: {lines:?}"
    );
}
