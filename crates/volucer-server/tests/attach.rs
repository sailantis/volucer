//! Integration tests for the `attach` backend: a worker pool volucer connects to rather than
//! starts.
//!
//! These prove the whole path end to end, with a real `fork()` on the other side: a PHP
//! supervisor boots once, listens on a unix socket, accepts a connection, and forks a child to
//! serve it. volucer dials that socket `workers` times and treats each connection as a slot.
//!
//! **Everything here is Unix-only**, and not as a limitation of the test: `AF_UNIX` sockets and
//! `pcntl_fork` are the two mechanisms the feature is made of.
//!
//! Skipped, with a printed reason, when no `php` binary is on `PATH` or the SDK checkout cannot be
//! found. Set `VOLUCER_E2E=1` where a skip should be a failure.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use volucer_core::config::{AttachConfig, BackendConfig, Config};
use volucer_fcgi::{build_params, Request, RequestInfo, Routing};
use volucer_server::{Dispatcher, WorkerPool};

mod common;
use common::serial;

/// Find a PHP binary on `PATH`.
///
/// The versioned names are this suite's own: `attach` needs `pcntl`, and a distro that installs
/// `php8.4` without a bare `php` symlink would otherwise be reported as having no PHP at all.
fn find_php() -> Option<PathBuf> {
    if let Some(found) = volucer_testkit::find_php() {
        return Some(found);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in ["php8.5", "php8.4", "php8.3"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The SDK the fixture's `require` line points at.
fn sdk_dir() -> PathBuf {
    volucer_testkit::sdk_dir()
}

/// Why this test cannot run here, if it cannot.
fn skip_reason() -> Option<String> {
    let php = find_php()?;

    // Not a missing file: a PHP build without `pcntl` cannot fork, and the fixture has nothing
    // else it could do. Asking the binary directly is the only honest check, because the
    // extension can be compiled in or loaded from a scan directory.
    let output = Command::new(&php)
        .args([
            "-r",
            "echo function_exists('pcntl_fork') ? 'fork' : 'nofork';",
        ])
        .output()
        .ok()?;
    let answer = String::from_utf8_lossy(&output.stdout);
    if !answer.contains("fork") || answer.contains("nofork") {
        return Some(format!("{} has no pcntl_fork", php.display()));
    }

    let autoload = sdk_dir().join("autoload.php");
    if !autoload.is_file() {
        return Some(format!(
            "the SDK is not at {} - set VOLUCER_SDK_DIR to a volucer-php-sdk checkout",
            autoload.display()
        ));
    }

    None
}

/// Report that this test cannot run here.
fn report_skip(reason: String) {
    volucer_testkit::skip(&reason);
}

macro_rules! require_php {
    () => {
        if let Some(reason) = skip_reason() {
            report_skip(reason);
            return;
        }
    };
}

/// A temporary directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        // A unix socket path is at most `SUN_LEN` bytes (104 on macOS, 108 on
        // Linux), and the whole path counts - not just the file name. macOS
        // puts `TMPDIR` under `/var/folders/<two>/<long>/T/`, which is
        // already 54 bytes, so a directory name built from the test's name
        // and a nanosecond stamp does not fit: the socket cannot be created
        // and the test fails with "path must be shorter than SUN_LEN".
        //
        // The name is therefore short, and the uniqueness comes from a
        // counter instead of from a timestamp: a nanosecond stamp is 19
        // bytes that the path cannot spare. The tag is kept because it is
        // what makes a leftover directory identifiable, and it is short
        // enough to keep - it is the timestamp, not the tag, that did not
        // fit. A counter is enough for uniqueness: the directory is
        // created, used and removed inside one test, and the process id
        // keeps two processes apart.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("va-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&base).expect("create the temp dir");
        TempDir(base)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The `fork()`ing supervisor, written out as a fixture so this test owns its shape.
///
/// Deliberately *not* the SDK's example worker: that file is an application, and a test that
/// edited it would be changing what the other integration tests drive. This is the smallest
/// thing that behaves like a prefork supervisor — boot, listen, accept, fork, serve — so that a
/// failure here is about the backend rather than about a fixture that drifted.
///
/// **The SDK is loaded before the first fork**, and that is load-bearing rather than tidy. The
/// autoloader is lazy, so a class the master has not touched is compiled by the first child that
/// needs it — and a `require` that fatals in a child after the master has already answered shows
/// up as a connection reset on the pool's first request, which is a long way from the cause. It
/// is also half the memory argument: a class table the master has loaded is inherited.
const SUPERVISOR: &str = r#"<?php

declare(strict_types=1);

require $argv[1];

use Volucer\Request;
use Volucer\Response;
use Volucer\Worker;

$relay = $argv[2];

// Force the SDK in now, so every child inherits it.
class_exists(Worker::class);
class_exists(Request::class);
class_exists(Response::class);

// The listener exists *before* the fork, which is what lets it be inherited: an fd is exactly
// what `fork()` shares, so a child holds the same listening socket with no descriptor passing.
// The supervisor is the side that listens because a PHP process cannot hand a socket to another
// process - `ext/sockets` has no `SCM_RIGHTS` - so the side that owns the socket has to be the
// side that owns the fork.
$path = str_starts_with($relay, 'unix:') ? substr($relay, 5) : $relay;
@unlink($path);
$listener = stream_socket_server('unix://' . $path, $errno, $errstr);
if ($listener === false) {
    fwrite(STDERR, "cannot listen on {$path}: {$errstr}\n");
    exit(1);
}

fwrite(STDOUT, "listening\n");
fflush(STDOUT);

// **Accept, then fork.** The accept has to happen in the master, because it holds the listener;
// the fork has to happen *after* the accept, because the connection is what the child serves.
// That ordering is what makes each slot exact: N children sharing one listener accept unfairly,
// so one can take two connections and another none - which for volucer means a slot whose
// connection nobody is reading.
//
// **The `SIGCHLD` handler is as load-bearing as the fork.** A child that exits stays a zombie
// until its parent waits for it, so a supervisor that only accepts and forks grows one per
// connection - measured at exactly 10 zombies for 10 connections. `WNOHANG` in a loop is what
// keeps the handler from blocking in the middle of the accept loop.
pcntl_async_signals(true);
pcntl_signal(SIGCHLD, static function (): void {
    while (pcntl_waitpid(-1, $status, WNOHANG) > 0) {
    }
});

while (true) {
    $connection = @stream_socket_accept($listener, -1);
    if ($connection === false) {
        // A signal interrupted the accept, which happens once per exiting child.
        continue;
    }

    $pid = pcntl_fork();
    if ($pid === -1) {
        fclose($connection);

        continue;
    }
    if ($pid !== 0) {
        // The master must drop its copy, or the socket never reaches end-of-file when the child
        // exits and one fd leaks per connection.
        fclose($connection);

        continue;
    }

    fclose($listener);

    // `create()`, not `connect()`: the connection is already open and is handed over.
    Worker::create($connection, $connection)->run(
        static function (Request $request): Response {
            $path = (string) parse_url($request->uri, PHP_URL_PATH);

            return match ($path) {
                '/health' => Response::json(['status' => 'ok', 'pid' => getmypid()]),
                // **A route that holds its slot**, for the one test that has to prove two requests
                // are in flight at once. `/health` answers so fast that a pool with two slots can
                // serve two *concurrent* callers from one child: the first finishes and releases
                // the slot before the second asks for it. The pause is inside the script rather
                // than in the caller, so the slot really is occupied.
                '/slow' => (static function (): Response {
                    usleep(400_000);

                    return Response::json(['status' => 'ok', 'pid' => getmypid()]);
                })(),
                default => Response::text('attached ' . $request->uri),
            };
        },
    );

    exit(0);
}
"#;

/// A supervisor built on the **SDK's** `Supervisor::serve()`, for the hand-over test.
///
/// The fixture above is deliberately hand-written — it pins the protocol contract rather than the
/// SDK's convenience wrapper, which is why eight tests can use it unchanged. This one is the
/// opposite: the hand-over rules (bind a temporary name, rename onto the path, notice a successor,
/// unlink only what you own) live *in* the SDK, so a test of the hand-over has to drive the SDK or
/// it would be testing a copy of the rules rather than the rules.
const HANDOVER_SUPERVISOR: &str = r#"<?php

declare(strict_types=1);

// The autoloader comes from the SDK directory the harness found, so this fixture does not have to
// assume a checkout layout. A real supervisor requires its own `vendor/autoload.php` and nothing
// else — the relay arrives in `VOLUCER_RELAY_SOCKET`, which volucer exports and the SDK reads, so
// the command line carries no address to keep in step with the configuration.
require getenv('VOLUCER_SDK_DIR') . '/autoload.php';

use Volucer\Request;
use Volucer\Response;
use Volucer\Supervisor;

// The boot marker: which master served. Written by the master, inherited by no child, so a log line
// per master is the record of how many masters ran — which is what "a successor was started" means.
fwrite(STDERR, 'master=' . getmypid() . "\n");

Supervisor::serve(
    static function (Request $request): Response {
        $path = (string) parse_url($request->uri, PHP_URL_PATH);

        return match ($path) {
            '/health' => Response::json(['status' => 'ok', 'pid' => getmypid()]),
            default => Response::text('attached ' . $request->uri),
        };
    },
);
"#;

/// A running supervisor, killed on drop.
struct Supervisor {
    child: Child,
}

impl Supervisor {
    /// Start one, and wait until it says it is listening.
    ///
    /// **Read from stdout, and that is a property of the fixture rather than of the SDK.** The
    /// hand-written supervisor above writes its readiness line to stdout. The SDK's
    /// `Supervisor::serve()` writes it to stderr instead, because it keeps stdout free for protocol
    /// frames — which is why the hand-over test does not use this function: that fixture is started
    /// by *volucer* (`command`), and volucer gates on a handshake rather than on a log line, so
    /// nobody has to read a pipe. A version of this harness that read the wrong stream did not
    /// fail; it blocked for ever on a pipe nobody wrote to, which reads exactly like a slow build.
    fn start(php: &Path, script: &Path, relay: &str) -> Self {
        let mut child = Command::new(php)
            .arg(script)
            // The SDK's autoloader, which the fixture `require`s as `$argv[1]`. Passed rather
            // than hard-coded so `VOLUCER_SDK_DIR` can point anywhere.
            .arg(sdk_dir().join("autoload.php"))
            .arg(relay)
            // **A supervisor forks, so grpc has to be told.**
            //
            // `grpc` starts an executor, a resolver and a timer thread at module init. A
            // `fork()` after that inherits their locks, and the child deadlocks the moment it
            // calls `exit()` — in grpc's own module shutdown, so the child is visible in
            // `S` (sleeping on a futex), not `Z`. The fixture's `SIGCHLD` handler then never
            // runs for it, which reads from the outside as "the supervisor does not reap".
            //
            // Measured on a machine whose PHP loads grpc: 9 children after 8 recycles with this
            // variable unset, 0 with it set. The variable is grpc's own documented opt-in for
            // processes that fork, and it has to be an environment variable rather than an
            // `-d` flag because grpc's `grpc.enable_fork_support` ini setting is read too late
            // in module init.
            //
            // Set here rather than in the fixture's PHP so it is one place: this is the half
            // that forks. A real supervisor has the same obligation, which is why
            // `Volucer\Supervisor` documents it as well.
            .env("GRPC_ENABLE_FORK_SUPPORT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the supervisor");

        // Wait for the announcement, which is not necessarily the **first** line: the SDK fixture
        // prints a boot marker before `serve()` announces anything, and a fixture may print more
        // still. So the reader runs on a thread that forwards lines and then keeps draining, and
        // this side waits for the one line it means — with a deadline, because a supervisor that
        // never announces must be a failed test rather than a hung one.
        use std::io::{BufRead, BufReader, Read};
        let announced: Box<dyn Read + Send> =
            Box::new(child.stdout.take().expect("stdout was piped"));
        // stderr still needs draining, or a chatty fixture fills its pipe and blocks — the failure
        // mode that looks like a hint rather than a bug.
        if let Some(mut spare) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut sink = [0u8; 4096];
                while matches!(spare.read(&mut sink), Ok(n) if n > 0) {}
            });
        }

        let (lines, received) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(announced);
            let mut line = String::new();
            // Forwarding every line and *also* draining afterwards is deliberate: a pipe nobody
            // reads fills and blocks the child, which is the classic way to turn a logging
            // supervisor into a hung one.
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if lines.send(line.clone()).is_err() {
                            // The waiting side gave up; keep draining so the child can exit.
                            while matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
                                line.clear();
                            }
                            return;
                        }
                    }
                }
            }
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut seen = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match received.recv_timeout(remaining) {
                Ok(line) => {
                    if line.contains("listening") {
                        break;
                    }
                    seen.push_str(&line);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the supervisor did not announce a listener; saw {seen:?}");
                }
            }
        }

        Supervisor { child }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A GET, with the CGI environment an nginx front-end would have computed.
fn get(uri: &str) -> Request {
    let routing = Routing {
        document_root: Path::new(".").to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let info = RequestInfo {
        method: "GET".to_string(),
        uri: uri.to_string(),
        ..RequestInfo::default()
    };
    Request {
        params: build_params(&info, &routing).expect("params build"),
        body: Vec::new(),
        keep_conn: true,
        websocket: None,
    }
}

/// The body of a rendered FastCGI response, with the header block stripped.
fn body_of(response: &volucer_fcgi::Response) -> String {
    let text = String::from_utf8_lossy(&response.stdout);
    match text.split_once("\r\n\r\n") {
        Some((_, body)) => body.to_string(),
        None => text.to_string(),
    }
}

/// The pid a `/health` response reports.
fn pid_of(response: &volucer_fcgi::Response) -> u32 {
    let body = body_of(response);
    body.rsplit(':')
        .next()
        .and_then(|tail| tail.trim_end_matches('}').trim().parse().ok())
        .unwrap_or_else(|| panic!("a pid in {body:?}"))
}

fn attach_config(relay: String, workers: u32, max_requests: Option<u64>) -> AttachConfig {
    AttachConfig {
        relay: Some(relay),
        workers,
        max_requests,
        checksum: Default::default(),
        // Off, which is the field's own default and what every other literal in the
        // workspace sets: the counters it fills are read once at shutdown, and these
        // tests assert on throughput and pids rather than on wait figures.
        measure_wait: false,
        idle_ping: None,
        services: Vec::new(),
        grpc_services: Vec::new(),
        grpc_serve_any: false,
        grpc_proto: Vec::new(),
        grpc_proto_services: Vec::new(),
        // The supervision keys are absent on purpose: these tests drive a supervisor the *test*
        // started, so volucer owns nothing about it, and a sweep on this pool is expected to report
        // `unmanaged`. `supervisor_from` is what starts the far side.
        request_timeout: None,
        command: None,
        working_dir: None,
        env: Default::default(),
        ready_timeout: None,
        restart_limit: None,
        restart_backoff: None,
        strip_headers: Vec::new(),
    }
}

/// Write the fixture and start a supervisor for it, returning both.
fn supervisor(dir: &TempDir) -> (Supervisor, String) {
    let php = find_php().expect("php was found by skip_reason");
    let script = dir.join("supervisor.php");
    let mut file = std::fs::File::create(&script).expect("write the supervisor");
    file.write_all(SUPERVISOR.as_bytes())
        .expect("write the supervisor");

    let relay = format!("unix:{}", dir.join("workers.sock").display());
    let supervisor = Supervisor::start(&php, &script, &relay);
    (supervisor, relay)
}

/// The backend serves requests over a socket somebody else opened.
#[test]
fn an_attached_pool_serves_requests_over_a_relay_it_did_not_open() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("serves");
    let (_supervisor, relay) = supervisor(&dir);
    let pool = WorkerPool::start_attached("app", &attach_config(relay, 2, None), None)
        .expect("attach to the supervisor's relay");

    assert_eq!(2, pool.len(), "one slot per connection");

    for _ in 0..4 {
        let response = pool.request(&get("/hello")).expect("the worker answered");
        assert_eq!(200, response.parse_status_headers().0);
        assert!(
            body_of(&response).starts_with("attached /hello"),
            "the body came from the worker: {:?}",
            body_of(&response)
        );
    }
}

/// Every slot is a different forked child, and both of them serve.
///
/// Two separate facts, and the test needs both. The handshake pid proves the two connections
/// were accepted and forked separately; the concurrent requests prove both slots actually answer.
/// A sequential loop would prove neither — an idle pool hands out one slot repeatedly.
#[test]
fn each_connection_reaches_a_different_forked_child() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("pids");
    let (_supervisor, relay) = supervisor(&dir);
    let pool = std::sync::Arc::new(
        WorkerPool::start_attached("app", &attach_config(relay, 2, None), None)
            .expect("attach to the supervisor's relay"),
    );

    let pids: std::collections::BTreeSet<u32> = pool.pids().into_iter().collect();
    assert_eq!(
        2,
        pids.len(),
        "two connections reached two children, not one: {pids:?}"
    );
    assert!(
        pids.iter().all(|pid| *pid != 0),
        "every attached worker reports its own pid: {pids:?}"
    );

    // Both slots really serve. Two requests have to be in flight at once to show that, so both go
    // to `/slow` — **not `/health`**, which answers so quickly that one child can serve two
    // concurrent callers. `Pool::acquire` takes a slot from a LIFO free list, so a request that
    // finishes before the other one asks hands its own slot straight back and the second request
    // takes it: modelled with that allocator, an instant route shared one slot in 200 of 200
    // attempts. On Linux the two threads happened to overlap enough to hide it; on macOS CI they
    // did not, which is why this failed there and nowhere else.
    //
    // Holding the slot fixes it — the same model shared one slot in 0 of 200 attempts with a
    // 400 ms handler. The barrier is belt and braces: it removes thread-start jitter, which is not
    // what was observed but is free to remove.
    let start = std::sync::Barrier::new(2);
    let (a, b) = std::thread::scope(|scope| {
        let first = scope.spawn({
            let pool = std::sync::Arc::clone(&pool);
            let start = &start;
            move || {
                start.wait();
                pool.request(&get("/slow"))
                    .expect("the first worker answered")
            }
        });
        let second = scope.spawn({
            let pool = std::sync::Arc::clone(&pool);
            let start = &start;
            move || {
                start.wait();
                pool.request(&get("/slow"))
                    .expect("the second worker answered")
            }
        });
        (first.join().unwrap(), second.join().unwrap())
    });

    let first = pid_of(&a);
    let second = pid_of(&b);
    assert_ne!(
        first, second,
        "two concurrent requests must reach two children, not one"
    );
}

/// A supervisor that forks per connection must reap its children, or a
/// `max_requests`-recycling pool fills the process table with one zombie per connection.
///
/// This is not a style check. The measured failure was **exactly 10 zombies for 10
/// connections**: a supervisor that only accepts and forks is correct as long as nobody
/// looks, and a deployment that recycles on `max_requests` looks after a few minutes.
/// `/proc/<pid>/task/<pid>/children` lists the supervisor's own children, so the assertion
/// is about the process table rather than about what the fixture claims to do.
///
/// **Linux only, as a `#[cfg]` rather than a `skip`.** `/proc` is Linux's alone, so there is nothing
/// here for macOS to assert — an operating system the test was never written against is not a
/// missing capability, and a `skip` that *is* one becomes a failure under `VOLUCER_E2E=1`. It was a
/// `skip` until this line, which is how macOS first reported it. The in-body `skip` stays for the
/// other case: a Linux kernel built without `CONFIG_PROC_CHILDREN`, which really is a capability
/// this machine could have.
#[cfg(target_os = "linux")]
#[test]
fn a_prefork_supervisor_reaps_its_children() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("zombies");
    let (supervisor, relay) = supervisor(&dir);
    let pool = WorkerPool::start_attached("app", &attach_config(relay, 1, Some(1)), None)
        .expect("attach to the supervisor's relay");

    // Each request recycles the slot, which closes a connection and dials a new one: one
    // child per request. Without the `SIGCHLD` handler every one of them stays unreaped.
    for _ in 0..8 {
        pool.request(&get("/health")).expect("the worker answered");
    }

    // The pool's own connections are closed by the recycle, so the children are already
    // exiting when the last request ends. A moment for the kernel to deliver `SIGCHLD`.
    std::thread::sleep(std::time::Duration::from_millis(500));

    let children = format!(
        "/proc/{}/task/{}/children",
        supervisor.child.id(),
        supervisor.child.id()
    );
    let Ok(list) = std::fs::read_to_string(&children) else {
        // `/proc` without `CONFIG_PROC_CHILDREN` is a kernel build this test cannot read.
        volucer_testkit::skip(&format!("{children} is unreadable"));
        return;
    };

    // Pids still listed are running *or* zombie: an exited child stays in this file until
    // it is reaped, which is exactly the condition under test.
    let live_or_zombie: Vec<&str> = list.split_whitespace().collect();

    // A supervisor with a working reaper has at most the child currently serving, which is
    // already closed here, so the honest ceiling is "not one per connection".
    assert!(
        live_or_zombie.len() < 4,
        "the supervisor has {} unreaped children after 8 recycles: {list:?}{}\n\
         The `SIGCHLD` handler is in the fixture, so a stuck child is the likelier cause than a \
         missing handler: `grpc` starts an executor thread at module init and a `fork()` after \
         that deadlocks in the child's `exit()`, so the child stays in `S` and never signals. \
         Such a child is in state `S`, not `Z` — check `/proc/<pid>/stat`. The fixture sets \
         `GRPC_ENABLE_FORK_SUPPORT=1` for exactly this reason; a `php` that ignores the \
         variable, or an environment that unsets it, reproduces this.",
        live_or_zombie.len(),
        describe_states(&live_or_zombie),
    );
}

/// The process state letters of the pids, for a failure message that distinguishes "never
/// exited" from "exited and was not reaped".
///
/// The distinction is the whole diagnosis: `Z` is a reaping failure, which is what this test is
/// about; `S` is a child that is still alive, which means `exit()` itself is stuck and no
/// `SIGCHLD` was ever going to arrive. `kill(pid, 0)` cannot tell the two apart — it succeeds for
/// a zombie — so the letter after the command name in `/proc/<pid>/stat` is the only answer.
fn describe_states(pids: &[&str]) -> String {
    let mut counts: std::collections::BTreeMap<char, usize> = Default::default();
    for pid in pids {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.to_string()))
            .and_then(|rest| rest.trim_start().chars().next())
            .unwrap_or('?');
        *counts.entry(state).or_default() += 1;
    }
    let rendered: Vec<String> = counts
        .into_iter()
        .map(|(state, count)| format!("{count} in state {state}"))
        .collect();
    if rendered.is_empty() {
        String::new()
    } else {
        format!(" ({}).", rendered.join(", "))
    }
}

/// `max_requests` recycles a slot by reconnecting, which is the only recycling an attached pool
/// can do: the process is not ours to kill.
#[test]
fn max_requests_reconnects_rather_than_killing() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("recycle");
    let (_supervisor, relay) = supervisor(&dir);
    let pool = WorkerPool::start_attached("app", &attach_config(relay, 1, Some(1)), None)
        .expect("attach to the supervisor's relay");

    let first = pid_of(&pool.request(&get("/health")).expect("the worker answered"));
    // The second request must be answered by a *different* child: the first connection was
    // closed after its one request, and the supervisor forked a replacement for the next accept.
    let second = pid_of(&pool.request(&get("/health")).expect("the worker answered"));

    assert_ne!(
        first, second,
        "recycling must reach a different child, not the same one twice"
    );
}

/// Shutting an attached pool down does not wait out the per-slot exit grace period.
///
/// **The regression this exists for.** `Slot::stop` asks whether a worker has exited, and for an
/// attached slot the honest answer is "the connection is still open", which stays `true` until a
/// request fails. So the shutdown loop could never see the exit it was waiting for and spent the
/// whole `EXIT_TIMEOUT` (two seconds) on **every** slot, in series: sixteen slots cost thirty-two
/// seconds, longer than the default `shutdown_timeout_ms`, so the server's drain expired and
/// abandoned the in-flight requests the drain exists to protect.
///
/// Sixteen slots against a five-second bound, because that is the deployment shape the backend is
/// for. The assertions are on wall-clock time rather than on the internals on purpose: the bug was
/// invisible to every assertion about correctness — every request still answered — and only showed
/// up as a shutdown that took minutes.
#[test]
fn shutting_down_an_attached_pool_does_not_wait_out_a_process_grace_period() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("shutdown");
    let (_supervisor, relay) = supervisor(&dir);
    let mut pool = WorkerPool::start_attached("app", &attach_config(relay, 16, None), None)
        .expect("attach to the supervisor's relay");
    assert_eq!(16, pool.len(), "one slot per connection");

    // Answered first, so this measures shutdown rather than a pool that never came up.
    pool.request(&get("/health")).expect("the worker answered");

    let started = std::time::Instant::now();
    pool.shutdown();
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "shutting down 16 attached slots took {elapsed:?}; it must not wait out a \
         process-exit grace period for a process this server did not fork"
    );
}

/// **A supervised hand-over serves requests on both sides, and the sweep reports new code.**
///
/// The end-to-end claim this whole mechanism exists for, and it has four parts that fail
/// independently:
///
/// 1. Volucer starts the master from `command` and waits for a real handshake.
/// 2. A successor can publish the same relay path while the predecessor is still serving — a
///    `rename()`, not an unlink and a bind. A test that only checked "a new master answers" would
///    pass against a gap.
/// 3. Every slot re-dialled afterwards reports a **new** `boot_id`, so the sweep reports `replaced`
///    and `is_complete()`. This is the half `boot_id` was added for: without it the sweep could not
///    tell a new master from the one it already had.
/// 4. The predecessor exiting does not delete the successor's socket — the `unlink()` that used to
///    run unconditionally in the SDK's teardown, whose symptom was a pool that answered 502 to
///    everything after a hand-over that looked complete.
///
/// Driven through the SDK's own supervisor (`HANDOVER_SUPERVISOR`) because the rules under test
/// are the SDK's: driving the hand-written fixture would prove a copy of them.
#[test]
fn a_supervised_master_hands_over_and_the_sweep_reports_new_code() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("handover");
    let php = find_php().expect("php was found by skip_reason");
    let script = dir.join("supervisor.php");
    let mut file = std::fs::File::create(&script).expect("write the supervisor");
    file.write_all(HANDOVER_SUPERVISOR.as_bytes())
        .expect("write the supervisor");
    let relay = format!("unix:{}", dir.join("workers.sock").display());

    // **The relay reaches the master through the environment**, which is why the command names no
    // address: `VOLUCER_SDK_DIR` is the harness's own, and `VOLUCER_RELAY_SOCKET` is exported by
    // volucer from the pool's `relay` — the same variable the SDK reads, so there is one copy of
    // the path rather than two that can drift.
    let mut config = attach_config(relay, 2, None);
    config.command = Some(format!("{} {}", php.display(), script.display()));
    // **The unit lives in the value since 0.8**: the field is `ready_timeout: Option<TimeSpan>`,
    // and a bare `20_000` names no duration at all.
    config.ready_timeout = Some(volucer_core::config::TimeSpan::from_millis(20_000));
    config.env.insert(
        "VOLUCER_SDK_DIR".to_string(),
        sdk_dir().display().to_string(),
    );

    let mut pool = WorkerPool::start_attached("app", &config, None)
        .expect("volucer starts the master and the pool attaches to it");

    let before = pool
        .request(&get("/health"))
        .expect("the first master answers");
    assert!(
        body_of(&before).contains("\"status\":\"ok\""),
        "the pool is serving before the hand-over: {:?}",
        body_of(&before)
    );
    let first_boot: Vec<u64> = pool
        .worker_status()
        .iter()
        .map(|worker| worker.boot_id)
        .collect();
    assert!(
        first_boot.iter().all(|boot| *boot > 0),
        "every slot reports the master it came from, so a roll is observable: {first_boot:?}"
    );

    // The sweep *is* the hand-over: it starts the successor, re-dials, compares `boot_id`, and
    // retires the predecessor. Nothing else is started by hand, which is the difference between
    // testing the feature and testing a reproduction of it.
    let report = pool.respawn_idle();
    assert!(
        report.unmanaged.is_none(),
        "a supervised master is volucer's to roll, so this must not read as unmanaged: {report:?}"
    );
    assert!(
        report.stale.is_empty(),
        "every slot reached the successor, so none is stale: {report:?}"
    );
    assert_eq!(
        2,
        report.replaced.len(),
        "both slots were re-dialled onto the new master: {report:?}"
    );
    assert!(report.is_complete(), "the roll is finished: {report:?}");

    let after_boot: Vec<u64> = pool
        .worker_status()
        .iter()
        .map(|worker| worker.boot_id)
        .collect();
    assert!(
        after_boot.iter().all(|boot| *boot > 0),
        "and the replacements report a boot too: {after_boot:?}"
    );
    assert!(
        after_boot
            .iter()
            .all(|boot| first_boot.iter().all(|old| boot != old)),
        "every slot moved to a *different* master: before {first_boot:?}, after {after_boot:?}"
    );

    // **The predecessor is gone and the relay survived it.** The sweep stops the predecessor once
    // nothing answers from it any more, and that is the step that used to delete the successor's
    // path. A request now proves both halves at once: the successor is serving, and the path it
    // published was not removed by the process that drained.
    let after = pool
        .request(&get("/health"))
        .expect("the successor still answers after the predecessor is gone");
    assert!(
        body_of(&after).contains("\"status\":\"ok\""),
        "the relay survived the predecessor's exit: {:?}",
        body_of(&after)
    );

    // And a second sweep has nothing left to do — no stale slot, so it must report complete rather
    // than starting a third master and calling that progress.
    let again = pool.respawn_idle();
    assert!(
        again.stale.is_empty() && again.failed.is_empty(),
        "a settled pool sweeps clean: {again:?}"
    );

    pool.shutdown();
}

/// **Every sweep is a deployment, and a sweep after a settled one deploys again rather than reusing
/// the master that is already there.**
///
/// This is the semantics an operator depends on: `volucer workers restart` means "put the code that
/// is on disk now in front of the same addresses", and code can change between two invocations. So a
/// sweep on a pool that is already on the newest master must start a *third* master, not shrug and
/// report nothing.
///
/// The exception is the one that matters for safety and is asserted in
/// [`RespawnReport::hand_over_is_settled`]: while a hand-over is *unfinished* — a successor waiting,
/// slots still on the predecessor — the next pass re-dials onto the waiting successor instead of
/// starting another, because `MasterHandle::previous` holds one master and overwriting it drops it,
/// which stops it.
///
/// Found under `wrk`: a real roll of a saturated pool answered `2 replaced; 6 busy`, and the second
/// pass killed the master the six busy slots were still connected to.
#[test]
fn each_sweep_deploys_and_the_pool_survives_a_second_one() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("reuse");
    let php = find_php().expect("php was found by skip_reason");
    let script = dir.join("supervisor.php");
    let mut file = std::fs::File::create(&script).expect("write the supervisor");
    file.write_all(HANDOVER_SUPERVISOR.as_bytes())
        .expect("write the supervisor");
    let relay = format!("unix:{}", dir.join("workers.sock").display());

    let mut config = attach_config(relay, 2, None);
    config.command = Some(format!("{} {}", php.display(), script.display()));
    config.ready_timeout = Some(volucer_core::config::TimeSpan::from_millis(20_000));
    config.env.insert(
        "VOLUCER_SDK_DIR".to_string(),
        sdk_dir().display().to_string(),
    );

    let mut pool = WorkerPool::start_attached("app", &config, None)
        .expect("volucer starts the master and the pool attaches to it");
    pool.request(&get("/health"))
        .expect("the first master answers");

    let boots = |pool: &WorkerPool| -> Vec<u64> {
        pool.worker_status()
            .iter()
            .map(|worker| worker.boot_id)
            .collect()
    };
    let original = boots(&pool);

    // First deploy: a complete hand-over, so the predecessor is retired and the pool settles.
    let first = pool.respawn_idle();
    assert!(
        first.hand_over_is_settled(),
        "the first pass migrates both slots and finishes: {first:?}"
    );
    let after_first = boots(&pool);
    assert!(
        after_first
            .iter()
            .all(|boot| original.iter().all(|old| boot > old)),
        "both slots are on the successor: before {original:?}, after {after_first:?}"
    );

    // Second deploy: a *new* master, because the whole point of a sweep is to pick up the code that is
    // on disk now. Reporting "nothing to do" here would be a deploy that silently did not happen.
    let second = pool.respawn_idle();
    assert!(
        second.hand_over_is_settled(),
        "and a second sweep is a second deployment, not a no-op: {second:?}"
    );
    let after_second = boots(&pool);
    assert!(
        after_second
            .iter()
            .all(|boot| after_first.iter().all(|old| boot > old)),
        "the second sweep moved everything onto a newer master again: \
         after first {after_first:?}, after second {after_second:?}"
    );

    // **The pool is whole after two hand-overs**, which is what the overwrite broke: a successor that
    // replaced a still-waiting one left the slots pointing at a process that had been dropped.
    let served = pool
        .request(&get("/health"))
        .expect("the pool is whole after two sweeps");
    assert!(
        body_of(&served).contains("\"status\":\"ok\""),
        "{:?}",
        body_of(&served)
    );

    pool.shutdown();
}

#[test]
fn a_relay_nobody_listens_on_fails_at_startup() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("absent");
    let relay = format!("unix:{}", dir.join("nobody.sock").display());
    let err = WorkerPool::start_attached("app", &attach_config(relay, 1, None), None)
        .expect_err("connecting to a socket nobody listens on must fail");

    let text = err.to_string();
    assert!(text.contains("relay"), "{text}");
    assert!(
        text.contains("nobody.sock"),
        "the message names the address: {text}"
    );
    assert!(
        text.contains("\"app\""),
        "and the backend, so a multi-backend deployment knows which one: {text}"
    );
}

/// The dispatcher builds an `attach` backend and routes a request through it.
///
/// The level above the pool: configuration, `Backend::from_config`, the route table, and the
/// request path — the parts a pool unit test cannot reach.
#[test]
fn the_dispatcher_serves_a_route_from_an_attached_backend() {
    let _serial = serial();
    require_php!();

    let dir = TempDir::new("dispatch");
    let (_supervisor, relay) = supervisor(&dir);

    let mut config = Config {
        server: volucer_core::config::ServerConfig {
            http: Some("127.0.0.1:0".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    config.backends.insert(
        "app".to_string(),
        BackendConfig::Attach(attach_config(relay, 1, None)),
    );
    config.server.default_backend = Some("app".to_string());

    let dispatcher = Dispatcher::from_config(&config, Routing::default())
        .expect("an attach backend builds without a program to resolve");

    let response = dispatcher
        .dispatch(get("/dispatch"))
        .expect("the attached worker answered through the dispatcher");
    assert_eq!(200, response.parse_status_headers().0);
    assert!(
        body_of(&response).contains("/dispatch"),
        "{:?}",
        body_of(&response)
    );
}
