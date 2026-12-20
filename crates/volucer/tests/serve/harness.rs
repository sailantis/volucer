//! The fixtures the `serve` smoke suite builds on: the binary, the ports, the client.
//!
//! Split out of a single 5,765-line `serve.rs`, which had grown into twelve unrelated subjects
//! sharing one file — see `main.rs` for the list. Nothing here is new: the items moved verbatim
//! and only became `pub(crate)`, because a sibling module in one test binary is a different module
//! in Rust's sense.
//!
//! # The macros live here and are not exported
//!
//! `require_binary!` and its siblings are `macro_rules!`, which are scoped to one module and are
//! *not* reached by `use crate::harness::*`. Every section therefore declares them itself, from
//! this one definition, with `#[macro_use]`. That is the reason this module is declared with
//! `#[macro_use] mod harness;` in `main.rs` rather than a plain `mod`: a macro has to be in scope
//! before the module that calls it is parsed.
//!
//! # The port helper is the one piece of accumulated knowledge here
//!
//! `free_port_run` holds every port of a run before releasing any, because `bind(0)` on
//! `macos-latest` hands back the port it just released — see its own comment. Do not replace it
//! with a `bind(0)` convenience.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use volucer_fcgi::{message::BeginRequest, nvpair, protocol::RecordType, record};

/// The `volucer` binary, found next to this test's own executable.
pub(crate) fn volucer_binary() -> Option<PathBuf> {
    // target/<profile>/deps/<test>.exe -> target/<profile>/volucer[.exe]
    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let name = if cfg!(windows) {
        "volucer.exe"
    } else {
        "volucer"
    };
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}

pub(crate) fn find_php_cgi() -> Option<PathBuf> {
    volucer_testkit::find_php_cgi()
}

/// Find `php` on `PATH`, for the worker-backend test.
pub(crate) fn find_php() -> Option<PathBuf> {
    volucer_testkit::find_php()
}

/// A run of consecutive free ports, since the pool increments from `base_port`.
///
/// **Not `bind(0)`.** A `bind(0)` hands back a port the kernel has just released, and on
/// `macos-latest` it hands back the *most recently* released one first. That turns "probe a port,
/// release it, bind it a moment later" into a repeatable collision rather than a rare one: the
/// next reservation in this binary is offered the very port that was just given up. The loser is
/// the back-end, because the caller tells the front-end to listen on the first port of the run and
/// the pool starts on the second — so a stolen pool port is a slot whose address answers with
/// somebody else's HTTP listener, and a FastCGI client is handed an HTTP `200` ("unsupported
/// FastCGI version 72", where 72 is `H`).
///
/// So the scan starts at a per-process offset and *holds* every port of the run before releasing
/// it, which is the same question `bind(0)` was being asked, minus the recycling. The reservation
/// is still only a hint — see [`start_server_on_a_free_port`] for the retry that covers the gap
/// to the real bind — but no two reservations in this binary are offered the same ports in the
/// same order.
pub(crate) fn free_port_run(count: usize) -> Option<u16> {
    // Any port the OS will hand out is fine here, and the exact range must not be assumed: macOS
    // keeps its ephemeral ports up to 65535, Windows reserves swathes of 49xxx-65xxx for Hyper-V,
    // and Linux starts at 32768. Only "consecutive and currently free" matters.
    const FIRST: u16 = 20_000;
    const LAST: u16 = 60_000;

    // A per-call offset, not just a per-process one: every test in this binary runs as a thread of
    // the same process, so a `pid`-derived start alone would have them all walking the same ports
    // in the same order — which is the collision this replaces, one layer up.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let call = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let span = u32::from(LAST - FIRST - count as u16);
    let start = (std::process::id().wrapping_mul(2654435761) ^ call.wrapping_mul(40503)) % span;
    for attempt in 0..64u32 {
        let base = FIRST + ((start + attempt * 97) % span) as u16;
        let mut held = Vec::with_capacity(count);
        for offset in 0..count {
            match std::net::TcpListener::bind(("127.0.0.1", base + offset as u16)) {
                Ok(listener) => held.push(listener),
                Err(_) => break,
            }
        }
        if held.len() == count {
            drop(held);
            return Some(base);
        }
    }
    None
}

/// Start a server, re-reserving when the *port* was taken between probe and `bind`.
///
/// `free_port_run` binds a range, releases it, and the server binds it a moment later. Nothing can
/// hold that range across the gap: this workspace's integration tests are separate processes, each
/// probing ports the same way, so a probe result is a hint rather than a reservation. On
/// `macos-latest` the kernel hands out the most recently released port first, which turns the gap
/// into a repeatable collision instead of a rare one -- `a_missing_script_is_an_error_response_not
/// _a_hang` failed there at `the server started` while the same code was green on Linux.
///
/// The retry is narrow: only when the server did not come up, a fresh range each time, and ten
/// failures panic naming the port. That is deliberately not "retry until green" -- a real
/// misconfiguration still fails, and it fails on the port rather than on a timeout.
pub(crate) fn start_server_on_a_free_port(
    binary: &Path,
    php_cgi: &Path,
    root: &Path,
    workers: u32,
) -> Option<Server> {
    let mut tried = Vec::new();
    for _ in 0..10 {
        let base_port = free_port_run((workers + 1) as usize)?;
        tried.push(base_port);
        if let Some(server) = start_server(binary, php_cgi, root, workers, base_port) {
            return Some(server);
        }
    }
    panic!("the server did not start on any of ten reserved ports: {tried:?}");
}

/// Start a server from a configuration that has to be **written per attempt**.
///
/// `start_server_on_a_free_port` covers the common case, where the only thing that differs
/// between retries is a port the caller already holds. A test whose configuration *contains*
/// a `base_port` cannot use it — the port is inside the file, so a fresh range means a fresh
/// file. Taking a closure is what lets the retry happen without duplicating the template at
/// the call site, and the closure is free to reserve a new port each time it is called.
pub(crate) fn start_server_with_config(
    binary: &Path,
    config_path: &Path,
    config_for: &dyn Fn() -> String,
    what: &str,
) -> Server {
    for _ in 0..10 {
        std::fs::write(config_path, config_for()).expect("write the config");
        if let Some(server) = Server::start(binary, config_path) {
            return server;
        }
    }
    panic!("the server did not start on any of ten reserved ports: {what}");
}

/// A `volucer serve` process that is killed when the test ends.
pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) address: String,
    /// The HTTP listener's address, when the configuration asked for one.
    pub(crate) http_address: Option<String>,
    /// The HTTPS listener's address, when the configuration asked for one.
    ///
    /// Separate from `http_address` because they are separate listeners: `http` stays
    /// plaintext when `https` is set, so folding one into the other would make a test
    /// believe a cleartext listener existed when only a TLS one did.
    pub(crate) https_address: Option<String>,
    /// The metrics and status listener's address, when a `[metrics]` or `[status]` table asked for
    /// one. Read from the banner for the same reason the other two are: a test that guessed a port
    /// would be testing its own ability to find a free one.
    pub(crate) status_address: Option<String>,
    /// Everything the banner printed before the server started serving.
    ///
    /// Kept because some of it is a *decision* rather than an address: a static layer that the
    /// configuration enables and the document root cannot use is turned off at startup, and the
    /// banner is where a deployment learns that. A test that only asked the request path would
    /// not be able to tell "the layer answered no" from "the layer never ran".
    pub(crate) banner: String,
    /// What the server wrote to stderr, read by [`Server::diagnostics`].
    ///
    /// **A failed test needs a reason, and this is where the reason is.** These tests assert on
    /// status codes, and a 502 is the server saying "the backend failed" — the *why* is a log
    /// line. With `Stdio::null` on stderr, a 502 arrived with no explanation at all, and the only
    /// way to diagnose it was to guess and rerun, which is exactly what happened to
    /// `Test (windows-latest)` in run 39829499236.
    pub(crate) diagnostics: Option<std::thread::JoinHandle<String>>,
    /// Everything the server wrote to stdout *after* the banner, drained for the same reason as
    /// `diagnostics` and one more.
    ///
    /// The extra reason is a panic: `println!` to a pipe nobody reads fails with `Broken pipe`,
    /// and `println!` panics on that failure. Reading the banner and then dropping the pipe — which
    /// is what this did — made every shutdown `println!` (`http: N request(s)`) abort the process
    /// with exit 101, so a correctly draining server looked like a crashed one. A test that stops a
    /// server and asserts on its exit status cannot leave stdout undrained.
    pub(crate) stdout_tail: Option<std::thread::JoinHandle<String>>,
}

impl Server {
    pub(crate) fn start(binary: &Path, config: &Path) -> Option<Self> {
        Server::start_with(binary, config, &[])
    }

    /// Start the server with extra command-line arguments.
    ///
    /// `--document-root` is one of those: it is what routing *and* static serving
    /// resolve against, so a test that writes a file elsewhere has to say so.
    pub(crate) fn start_with(binary: &Path, config: &Path, extra: &[&str]) -> Option<Self> {
        Server::spawn(binary, config, extra, None)
    }

    /// Start the server with a working directory of its own.
    ///
    /// Needed to test a *relative* document root: the path is relative to the
    /// process's working directory, so the child has to be started where the
    /// fixture lives.
    pub(crate) fn start_in(binary: &Path, config: &Path, cwd: &Path) -> Option<Self> {
        Server::spawn(binary, config, &[], Some(cwd))
    }

    pub(crate) fn spawn(
        binary: &Path,
        config: &Path,
        extra: &[&str],
        cwd: Option<&Path>,
    ) -> Option<Self> {
        let mut args = vec![
            std::ffi::OsStr::new("serve"),
            std::ffi::OsStr::new("--config"),
            config.as_os_str(),
        ];
        args.extend(extra.iter().map(std::ffi::OsStr::new));
        Server::spawn_args(binary, &args, cwd)
    }

    /// Start the server from a bare argument list, with **no** `--config`.
    ///
    /// The whole point of the fileless mode: a deployment whose configuration is the command line
    /// has no `serve --config …` prefix to add, so a helper that always wrote one could not test it.
    pub(crate) fn spawn_args(
        binary: &Path,
        args: &[&std::ffi::OsStr],
        cwd: Option<&Path>,
    ) -> Option<Self> {
        Server::spawn_args_with_env(binary, args, cwd, &[])
    }

    /// The same, with environment variables the server inherits.
    ///
    /// A module whose identity a test has to choose — `embedded_prefork` only accepts a
    /// non-thread-safe one, and the fixture reports itself thread-safe unless told otherwise —
    /// cannot be configured into that state from the TOML, so the variable is the only way in.
    pub(crate) fn spawn_args_with_env(
        binary: &Path,
        args: &[&std::ffi::OsStr],
        cwd: Option<&Path>,
        env: &[(&str, &str)],
    ) -> Option<Self> {
        let mut command = Command::new(binary);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in env {
            command.env(name, value);
        }
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().ok()?;

        // Drained on its own thread, from the moment the process exists. A pipe nobody reads
        // eventually fills and blocks the server on its next log line, which would turn a
        // diagnostic into a hang — so this has to start here, before the banner is read.
        let diagnostics = child.stderr.take().map(|stderr| {
            std::thread::spawn(move || {
                let mut buffer = String::new();
                let mut reader = BufReader::new(stderr);
                let _ = reader.read_to_string(&mut buffer);
                buffer
            })
        });

        let mut server = Server {
            child,
            address: String::new(),
            http_address: None,
            https_address: None,
            status_address: None,
            banner: String::new(),
            diagnostics,
            stdout_tail: None,
        };
        let stdout = server.child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            server.banner.push_str(&line);
            // The banner is read line by line and parsed by field name rather than
            // by whole line, so the surrounding text can grow without breaking
            // every test that starts a server. Reading stops at the line that says
            // the server is up, which is also the last thing printed before it
            // starts serving.
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("fastcgi:") {
                // The first whitespace-delimited token, so a line that carries a suffix can still
                // be read: `http:` prints `(https)` after the address when TLS shares the port,
                // and a parser that took the rest of the line would hand a caller
                // `127.0.0.1:8080 (https)` as an address.
                let address = rest.split_whitespace().next().unwrap_or("");
                if !address.is_empty() && address != "(disabled)" {
                    server.address = address.to_string();
                }
            } else if let Some(rest) = trimmed.strip_prefix("http:") {
                let address = rest.split_whitespace().next().unwrap_or("");
                if !address.is_empty() && address != "(disabled)" {
                    server.http_address = Some(address.to_string());
                }
            } else if let Some(rest) = trimmed.strip_prefix("https:") {
                // A listener in its own right, so it counts as one: a configuration with
                // only `https` has a live socket, and waiting for a `http:` line that will
                // never come would kill the server and report "did not start".
                let address = rest.split_whitespace().next().unwrap_or("");
                if !address.is_empty() && address != "(disabled)" {
                    server.https_address = Some(address.to_string());
                }
            } else if let Some(rest) = trimmed.strip_prefix("status:") {
                // The status listener is one socket, printed under `status:`.
                let address = rest.split_whitespace().next().unwrap_or("");
                if !address.is_empty() && address != "(disabled)" {
                    server.status_address = Some(address.to_string());
                }
            } else if trimmed.starts_with("press Ctrl-C") {
                // The banner ends here, and this is the last line printed before
                // the listeners serve. Which addresses appear depends on the
                // configuration, so the requirement is that *something* was
                // reported — not that a particular listener was. Waiting for the
                // FastCGI address specifically hangs a config that has only
                // `http`, and it hangs *silently*: `read_line` has no timeout, so
                // the deadline above is never re-checked while it blocks.
                if server.address.is_empty()
                    && server.http_address.is_none()
                    && server.https_address.is_none()
                    && server.status_address.is_none()
                {
                    break;
                }
                // The banner is over. **Keep reading**, on a thread: the server's
                // shutdown prints its summary with `println!`, and `println!`
                // panics when the write fails — and it fails with `Broken pipe`
                // if nobody holds the read end. Dropping the pipe here made
                // every clean stop exit 101, which is a test harness turning a
                // correct server into a crashing one.
                server.stdout_tail = Some(std::thread::spawn(move || {
                    let mut rest = String::new();
                    let _ = reader.read_to_string(&mut rest);
                    rest
                }));
                return Some(server);
            }
        }
        let _ = server.child.kill();
        None
    }

    /// The banner `serve` printed before it started listening.
    pub(crate) fn banner(&self) -> &str {
        &self.banner
    }

    /// Everything the server printed after the banner, waiting for it to exit if it has not.
    ///
    /// This is the shutdown summary — the `http: N request(s)` line. Reading it proves the process
    /// reached the end of its shutdown rather than dying partway, so a test can tell "drained and
    /// summarised" from "exited for some other reason".
    ///
    /// Only [`Server::stop_gracefully`] calls it: a graceful stop needs a signal, and the platforms
    /// that have one are the ones that can assert on the summary.
    #[cfg(unix)]
    pub(crate) fn summary(&mut self) -> String {
        let Some(handle) = self.stdout_tail.take() else {
            return String::new();
        };
        handle.join().unwrap_or_default()
    }

    /// What the server logged to stderr, after asking it to stop.
    ///
    /// **`&mut self`, and it ends the server**, because reading a pipe to the end needs the writer
    /// closed: killing the child here is what turns "wait for EOF" into a bounded call. That is why
    /// the callers are failure paths — the message is worth more than the running server.
    pub(crate) fn diagnostics(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let Some(handle) = self.diagnostics.take() else {
            return String::new();
        };
        let collected = handle.join().unwrap_or_else(|_| String::new());
        if collected.trim().is_empty() {
            return String::new();
        }
        collected
    }

    /// A failure message that carries the server's own log, or says there was none.
    ///
    /// One helper rather than `format!` at each assertion, so every failure in this file is
    /// diagnosable the same way and none of them silently omits the log.
    pub(crate) fn failure(&mut self, what: &str) -> String {
        let log = self.diagnostics();
        if log.trim().is_empty() {
            format!("{what}: the server wrote nothing to stderr")
        } else {
            format!("{what}\nthe server's stderr:\n{log}")
        }
    }

    /// Whether the banner said this, which is how a startup *decision* is asserted.
    pub(crate) fn banner_mentions(&self, text: &str) -> bool {
        self.banner.contains(text)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Ask the server to stop the way an operator or a supervisor does, and wait for it to exit.
    ///
    /// **`drop` is not this, and the difference is the whole point.** `Drop` calls `Child::kill`,
    /// which is `SIGKILL`: the process dies where it stands, so no shutdown path runs at all — no
    /// drain, no socket unlink, no summary. A test that asserted any of those after a `drop` would
    /// be asserting a behaviour it had just made impossible, and would fail against correct code.
    ///
    /// `SIGTERM` is what `systemd`, `docker stop` and a Kubernetes `preStop` actually send, so this
    /// exercises the path a deployment exercises. Returns the exit status, because "exited 0" is
    /// half of what "clean" means.
    ///
    /// **Unix, not Linux.** This said `target_os = "linux"` and that restriction is what made the
    /// `unix:` socket test fail on macOS: the graceful-stop block there is also `linux`-only, so on
    /// macOS the server was only ever `SIGKILL`ed, and a `SIGKILL`ed process cannot unlink its
    /// socket path — the assertion then failed against correct server code, reporting a leak that
    /// the harness itself had created. `SIGTERM` and `signal_hook` are Unix, and `serve` installs
    /// the same handler on both, so the only platforms excluded here are the ones without a
    /// signal at all.
    ///
    /// Windows stays out: it has no `SIGTERM`, and the shutdown path there is a console control
    /// event a child cannot be sent from a test. `serve` states the same limitation for `SIGHUP`.
    #[cfg(unix)]
    pub(crate) fn stop_gracefully(
        &mut self,
        within: Duration,
    ) -> (std::process::ExitStatus, String) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: `kill` on a pid we own. A failure here means the child is already gone, which the
        // `wait` below reports properly.
        let sent = unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(
            sent,
            0,
            "SIGTERM could not be delivered to the server: {}",
            std::io::Error::last_os_error()
        );

        let deadline = Instant::now() + within;
        let status = loop {
            match self.child.try_wait().expect("poll the child") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("the server did not exit within {within:?} of SIGTERM");
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        // Joined after the exit, so the pipe reaches EOF and the summary is complete rather than
        // racing the process it describes.
        (status, self.summary())
    }
}

pub(crate) fn io_err(err: volucer_fcgi::FcgiError) -> std::io::Error {
    match err {
        volucer_fcgi::FcgiError::Io(io) => io,
        other => std::io::Error::other(other.to_string()),
    }
}

/// `SIGHUP`, by number rather than through a constant: `[cfg(unix)]` code only, like `signal`.
#[cfg(unix)]
pub(crate) const SIGHUP: i32 = 1;

/// Send a signal to a running server, on a platform that has that signal.
///
/// `None` on Windows, where the test is skipped with a reason rather than failing: there is no
/// `SIGHUP` and no equivalent, so "reload by signal" is not something a Windows build can be
/// asked to do. The skip is *stated* for the same reason the restart-only list is — a capability
/// that is absent should say so rather than look untested.
#[cfg(unix)]
pub(crate) fn signal(child: &Child, signal: i32) -> Option<()> {
    // `child.id()` is a `u32` in Rust but a `pid_t` (`i32`) to the kernel, and a pid above
    // `i32::MAX` is not a thing Linux produces.
    let pid = i32::try_from(child.id()).ok()?;
    let rc = unsafe { libc_kill(pid, signal) };
    (rc == 0).then_some(())
}

#[cfg(unix)]
extern "C" {
    /// `kill(2)`, declared here rather than reaching through another crate's re-export of `libc`.
    /// `libc` is a direct dev-dependency of this crate, so the other suites call `libc::kill`
    /// directly; this declaration stays because it is what the `SIGHUP` helpers above need and it
    /// keeps `harness` free of a module import for one call.
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}

/// A decoded response: status, headers and body.
pub(crate) type Decoded = (u16, Vec<(String, String)>, String);

/// Send one request over a fresh connection and read the response back.
pub(crate) fn request(
    address: &str,
    params: &[(Vec<u8>, Vec<u8>)],
    body: &[u8],
) -> std::io::Result<Decoded> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;

    let mut wire = Vec::new();
    let header = record::Header::new(RecordType::BeginRequest, 1, 8);
    header.write(&mut wire).map_err(io_err)?;
    wire.write_all(&BeginRequest::responder(false).encode())?;
    let payload = nvpair::encode_pairs(
        params
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice())),
    );
    record::write_records(&mut wire, RecordType::Params, 1, &payload, true).map_err(io_err)?;
    record::write_records(&mut wire, RecordType::Stdin, 1, body, true).map_err(io_err)?;
    stream.write_all(&wire)?;
    stream.flush()?;

    let mut stdout = Vec::new();
    while let Some(record) = record::read_record(&mut stream).map_err(io_err)? {
        match record.record_type() {
            RecordType::Stdout => stdout.extend_from_slice(&record.content),
            RecordType::EndRequest => break,
            _ => continue,
        }
    }

    // A server that dies before answering — the crashing lane this suite asserts — sends no record
    // at all. `parse` would read that empty stream as a 200, so it is refused here: no response is
    // not a response.
    if stdout.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the server sent no response before closing the connection",
        ));
    }

    Ok(parse(&stdout))
}

/// Split a FastCGI response into status, headers and body.
///
/// **An empty stdout is not a 200.** `parse` defaults an absent `Status:` line to 200, which is the
/// CGI default for a response that *exists* — but a request that crashes the lane sends no record
/// at all, and defaulting that to `(200, [], "")` turned "no answer" into a success for the
/// `embedded_crash` suite. `request` refuses an empty stream before reaching here, so a fabricated
/// 200 never reaches a test whose assertion is about the absence of one.
pub(crate) fn parse(stdout: &[u8]) -> Decoded {
    let text = String::from_utf8_lossy(stdout);
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((head, body)) => (head, body),
        None => match text.split_once("\n\n") {
            Some((head, body)) => (head, body),
            None => (text.as_ref(), ""),
        },
    };

    let mut status = 200u16;
    let mut headers = Vec::new();
    for (index, line) in head.split('\n').enumerate() {
        let line = line.trim_end_matches('\r');
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if index == 0 && name.eq_ignore_ascii_case("status") {
            status = value
                .split_whitespace()
                .next()
                .and_then(|code| code.parse().ok())
                .unwrap_or(200);
        } else {
            headers.push((name.trim().to_string(), value.to_string()));
        }
    }
    (status, headers, body.to_string())
}

pub(crate) fn params_for(root: &Path, uri: &str, body_len: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    let routing = volucer_fcgi::Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..volucer_fcgi::Routing::default()
    };
    let info = volucer_fcgi::RequestInfo {
        method: if body_len > 0 { "POST" } else { "GET" }.to_string(),
        uri: uri.to_string(),
        body_len,
        ..volucer_fcgi::RequestInfo::default()
    };
    volucer_fcgi::build_params(&info, &routing).expect("params build")
}

/// Write the config the server will read, then start it.
///
/// The document root is written into the config rather than passed as a flag:
/// this is the path a deployment takes, and the flag is only the override.
pub(crate) fn start_server(
    binary: &Path,
    php_cgi: &Path,
    root: &Path,
    workers: u32,
    base_port: u16,
) -> Option<Server> {
    let config_path = root.join("volucer.toml");
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"cgi\"\nfastcgi = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n[backends.cgi]\nkind = \"spawn_cgi\"\nbinary = {binary:?}\nworkers = {workers}\nbind_host = \"127.0.0.1\"\nbase_port = {base_port}\n",
        binary = php_cgi.display().to_string(),
    );
    std::fs::write(&config_path, config).expect("write the config");
    Server::start(binary, &config_path)
}

///
/// Unused only because `sdk_skip_reason` delegates the whole check, which looks the directory up
/// itself; the wrapper stays so the probe name a reader looks for resolves in this file.
#[allow(dead_code)]
pub(crate) fn sdk_dir() -> PathBuf {
    volucer_testkit::sdk_dir()
}

/// The SDK's example worker, which is what the worker backend is pointed at.
pub(crate) fn example_worker() -> PathBuf {
    volucer_testkit::example_worker()
}

/// Why a worker-backed test cannot run here, if it cannot.
///
/// The SDK is a separate checkout, so "the test ran" and "the test was skipped"
/// are easy to confuse. `VOLUCER_E2E=1` turns the skip into a failure, because
/// libtest hides the stderr of a passing test and a skip is otherwise invisible.
///
/// The check also covers `php` itself, which this suite used to ask for separately: a
/// `[backends.app]` worker is started with `php`, so an SDK checkout and no interpreter is the same
/// failure one step later, reported by the wrong test.
pub(crate) fn sdk_skip_reason() -> Option<String> {
    volucer_testkit::php_worker_skip_reason()
}

/// Why a test that needs two loopback destinations cannot run here, if it cannot.
///
/// The `addresses` binding is proved against the address a connection actually arrived on, and
/// two loopback addresses are the only way to do that without a real interface or any privilege.
/// `127.0.0.2` is a destination out of the box on Linux and Windows. **macOS is the exception**:
/// it puts only `127.0.0.1` on `lo0`, so a connection to `127.0.0.2` is routed nowhere and times
/// out rather than being refused — which reads as a hang in the suite, not as a missing alias.
///
/// The probe binds the second address and connects to it, because that is the same two operations
/// the tests perform and the same pair macOS answers differently from the rest.
pub(crate) fn second_loopback_skip_reason() -> Option<String> {
    const ADDRESS: &str = "127.0.0.2";

    // Both halves are tried, because macOS answers differently depending on whether the address
    // is refused at `bind` (`EADDRNOTAVAIL`) or accepted and then never routed. Either one means
    // the same thing to a caller, so either one reports the same hint.
    let unusable = |err: std::io::Error| {
        Some(format!(
            "{ADDRESS} is not a usable destination on this host ({err}); macOS has only \
             127.0.0.1 on lo0 by default — run `sudo ifconfig lo0 alias {ADDRESS} up` to add it"
        ))
    };

    let probe = match std::net::TcpListener::bind((ADDRESS, 0)) {
        Ok(probe) => probe,
        Err(err) => return unusable(err),
    };
    let address = match probe.local_addr() {
        Ok(address) => address,
        Err(err) => return unusable(err),
    };
    match std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
        // The probe never accepts, so a completed connection is the kernel routing a packet to a
        // socket on that address and nothing else — which is all this needs to know.
        Ok(_) => None,
        Err(err) => unusable(err),
    }
}

/// Skip a worker-backed test, loudly, when the SDK checkout is missing.
macro_rules! require_sdk {
    () => {
        if let Some(reason) = sdk_skip_reason() {
            skip_or_fail!(reason);
        }
    };
}

/// Skip a test that needs a second loopback destination, loudly, where the host has only one.
macro_rules! require_second_loopback {
    () => {
        if let Some(reason) = second_loopback_skip_reason() {
            skip_or_fail!(reason);
        }
    };
}

/// Leave a test unrun, unless something says a skip is a failure.
///
/// **`VOLUCER_E2E` is what makes the difference**, and the reason is libtest: it hides the stderr of
/// a passing test, so a skipped test and a test that ran are the same green line. Eight suites in
/// this repository can skip — a missing binary, a missing `php`, a missing `php-cgi`, a missing SDK
/// checkout, a host with no second loopback address, a `unix` host the job is not on — and a CI run
/// that skipped all of them would report the same success as one that exercised them.
///
/// The decision itself lives in `volucer_testkit`, so that this suite and the eight others cannot
/// disagree about what `VOLUCER_E2E` means. They did: `php_cgi.rs` printed its skip and never looked
/// at the variable at all.
macro_rules! skip_or_fail {
    ($reason:expr) => {{
        let reason = $reason;
        volucer_testkit::skip(&reason);
        return;
    }};
}

/// Bind the built `volucer` binary, or leave the test unrun.
///
/// The identifier is a **parameter**, not something the macro invents: a `let` inside a
/// `macro_rules!` body is hygienic, so a name introduced there would not be visible to the code
/// following the call. Passing it in keeps the caller's spelling, which is the only version that
/// works.
///
/// A macro that *binds* rather than one that only checks, because every use needs the path
/// afterwards and fifty call sites writing their own `let … else` is fifty places for the message to
/// drift — three spellings of it had already appeared before this existed, and each one was a skip
/// nobody could grep for.
macro_rules! require_binary {
    ($name:ident) => {
        let Some($name) = volucer_binary() else {
            skip_or_fail!("the volucer binary is not built (run `cargo build`)");
        };
    };
}

/// Bind the `php` interpreter tests drive, or leave the test unrun.
///
/// Named `_php` at every call site because the checks that need it only need to know it is *there* —
/// the command string they build says `php`. A macro that checks presence and binds nothing would
/// lose the path a future test needs, so it binds and the caller ignores it.
macro_rules! require_php {
    ($name:ident) => {
        let Some($name) = find_php() else {
            skip_or_fail!("no php on PATH");
        };
    };
}

/// Bind the `php-cgi` binary tests drive, or leave the test unrun.
macro_rules! require_php_cgi {
    ($name:ident) => {
        let Some($name) = find_php_cgi() else {
            skip_or_fail!("no php-cgi on PATH");
        };
    };
}

/// Quote a string for a TOML basic (`"…"`) string.
///
/// A Windows path has to be escaped here: in a TOML basic string a backslash
/// starts an escape sequence, so `C:\Users` is a parse error, not a path. The
/// same papercut is waiting for anyone who writes this configuration by hand, so
/// the docs recommend a literal (`'…'`) string instead — but a test cannot rely
/// on the temp directory being free of the characters that would break a literal
/// string, so it escapes.
pub(crate) fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Start the server with a `worker` backend, so the whole chain runs on the
/// volucer worker protocol rather than on FastCGI to `php-cgi`.
pub(crate) fn start_worker_server(binary: &Path, root: &Path) -> Option<Server> {
    let config_path = root.join("volucer.toml");
    let script = example_worker();
    assert!(
        script.is_file(),
        "the SDK example worker is missing at {}",
        script.display()
    );
    let command = toml_string(&format!("php \"{}\"", script.display()));
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nfastcgi = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n[backends.app]\nkind = \"worker\"\ncommand = {command}\nworkers = 2\n",
    );
    std::fs::write(&config_path, config).expect("write the config");
    Server::start(binary, &config_path)
}

/// Start the server with both listeners and a worker backend.
pub(crate) fn start_dual_listener_server(binary: &Path, root: &Path) -> Option<Server> {
    let config_path = root.join("volucer.toml");
    let script = example_worker();
    assert!(
        script.is_file(),
        "the SDK example worker is missing at {}",
        script.display()
    );
    let command = toml_string(&format!("php \"{}\"", script.display()));
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:0\"\nfastcgi = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n[backends.app]\nkind = \"worker\"\ncommand = {command}\nworkers = 2\n",
    );
    std::fs::write(&config_path, config).expect("write the config");
    Server::start(binary, &config_path)
}

/// Start the server with both listeners, a worker backend and static files.
///
/// The document root is written into the config, so the file served by the
/// *shipped binary* is resolved from the *shipped config* — nothing about the
/// path is passed on a command line.
pub(crate) fn start_static_server(binary: &Path, root: &Path) -> Option<Server> {
    let config_path = root.join("volucer.toml");
    let command = toml_string(&format!("php \"{}\"", example_worker().display()));
    let document_root = toml_string(&root.display().to_string());
    let config = format!(
        "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:0\"\nfastcgi = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n[server.static_files]\nenabled = true\ncache_control = \"public, max-age=60\"\n\n[backends.app]\nkind = \"worker\"\ncommand = {command}\nworkers = 2\n",
    );
    std::fs::write(&config_path, config).expect("write the config");
    Server::start_with(binary, &config_path, &[])
}

/// Run a subcommand that **must exit**, and fail rather than hang if it does not.
///
/// `Command::output` waits forever, so a regression that turned "refused at startup" into
/// "serving happily" would wedge the whole suite instead of failing one test. A deadline turns
/// that into a message that names the hang.
pub(crate) fn run_to_exit(binary: &Path, args: &[&str]) -> std::process::Output {
    let mut child = Command::new(binary)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the child starts");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => return child.wait_with_output().expect("collect the output"),
            None if Instant::now() > deadline => {
                let _ = child.kill();
                panic!("`{} {args:?}` did not exit within 30 s", binary.display());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// A minimal HTTP response reader, for the dual-listener smoke test.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl HttpResponse {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) fn http_get(address: &str, path: &str) -> HttpResponse {
    http_get_with(address, path, &[])
}

/// The same, with extra request headers — so a test can send the id this server adopts.
pub(crate) fn http_get_with(address: &str, path: &str, extra: &[(&str, &str)]) -> HttpResponse {
    http_request(address, "GET", path, extra)
}

/// One HTTP request with a method, for the endpoints that mutate.
pub(crate) fn http_request(
    address: &str,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
) -> HttpResponse {
    let mut stream = TcpStream::connect(address).expect("connect to the HTTP listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    // A caller that supplies its own `Host` gets exactly that one: two `Host` headers would be an
    // invalid request, and `hyper` would answer on the first — which reads as "the header the test
    // sent was ignored" rather than as the malformed request it is.
    if !extra
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        request.push_str("Host: example.test\r\n");
    }
    for (name, value) in extra {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    // A `Content-Length: 0` on a method that carries a body, because `hyper` would otherwise frame
    // the request by the connection closing and the answer would arrive after the client stopped
    // writing — which works, but is not what a caller does.
    if method != "GET" {
        request.push_str("Content-Length: 0\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("write the HTTP request");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");

    parse_http_response(&raw)
}

/// Parse one raw HTTP response.
///
/// Split out so the unix-socket tests read an answer the same way the TCP ones do: a second parser
/// would be a second chance to be lenient about framing, and framing is the half of a response a
/// test should be strict about.
pub(crate) fn parse_http_response(raw: &[u8]) -> HttpResponse {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {:?}", String::from_utf8_lossy(raw)));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head:?}"));
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();

    HttpResponse {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

/// Send one HTTP request over a unix socket and read the whole answer.
#[cfg(unix)]
pub(crate) fn http_get_over_unix(path: &Path, target: &str) -> HttpResponse {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path).expect("connect to the unix socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("a read timeout");
    let request =
        format!("GET {target} HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("write");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    parse_http_response(&raw)
}
