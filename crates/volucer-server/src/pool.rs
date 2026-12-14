//! A pool of FastCGI slots, each an address with a process tree behind it.
//!
//! This is the `spawn_cgi` backend, and it is the only way to get a per-request reset on
//! Windows, where `php-fpm` does not exist. The shape is forced by the platform:
//!
//! - **A slot is an address with a concurrency**, not a process. `children = 0` (or
//!   `concurrency = 0`) is one process per slot. `children = n` is a preforked master plus `n`
//!   children, all sharing the one listening socket and the one OPcache segment; each child
//!   accepts its own connections. `concurrency = n` is the same number for a `command` slot,
//!   which does its own forking and reports its width instead of having it dictated.
//! - **`PHP_FCGI_CHILDREN` works on both platforms**, by different mechanisms: `fork()` on
//!   Unix (`cgi_main.c:1995`) and `CreateProcess` on Windows (`cgi_main.c:2083`). An earlier
//!   version of this comment said the Linux path ignored
//!   it, which was wrong; what is true is that a lone `php-cgi -b` with no children serves
//!   its connections **one at a time**.
//! - Several processes cannot share one port via `SO_REUSEADDR` on Windows, so each *slot*
//!   needs its own port. Within a slot, the children share the one bound socket because the
//!   master binds once and forks afterwards.
//! - FastCGI request ids would allow multiplexing, but neither driver does `FCGI_MPXS_CONNS` —
//!   `php-cgi` refuses it outright (`main/fastcgi.c:490`) and an application server behind
//!   `command` is an ordinary CGI framework, so one request per connection either way. More
//!   concurrency out of one slot means more processes, which is what `children` and
//!   `concurrency` are, and a demux table would buy nothing.
//!
//! **Two drivers, one pool.** Everything above the spawn is shared: the addresses, the
//! readiness probe, the restart on death, `max_requests`, and the per-slot admission. What
//! differs is the argv ([`SpawnDriver`]) and whether `PHP_FCGI_*` is exported — so the pool
//! holds a [`SlotLaunch`] and asks it to build a command, rather than branching at every site.
//!
//! The pool owns the processes, assigns the addresses, health-checks by connecting, restarts a
//! slot that died, and lends a connection per request. Concurrency within a slot is admitted by
//! [`SlotPermits`] rather than by the slot's lock, so a slot's lock is held only for
//! bookkeeping — which is what lets a slot's whole concurrency be in flight against one address at
//! once.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use volucer_core::config::{
    SpawnCgiConfig, SpawnDriver, FCGI_ADDRESS_ENV, FCGI_ADDRESS_PLACEHOLDER,
    FCGI_CONCURRENCY_PLACEHOLDER,
};
use volucer_core::program::{resolve_program, split_command};
#[cfg(unix)]
use volucer_fcgi::AsyncClient;
use volucer_fcgi::{Client, Endpoint, Request, Response};

use crate::error::{Hint, Result, ServerError};
use crate::lifecycle::{configure_command, spawn, LifecycleGuard};
use crate::relay::Relayed;
use crate::respawn::RespawnReport;

/// What a backend answered with.
///
/// The two shapes a request path has to distinguish, and the distinction is a *size* one rather than
/// a protocol one: a response that fits in the buffer is everything it ever was — compressible,
/// length-declaring, truncation-checked — and one that does not is relayed as it arrives.
#[derive(Debug)]
pub enum Delivery {
    /// A whole response, in memory.
    Buffered(Response),
    /// A response whose body is still being produced. The head is known; see [`Relayed`].
    Relayed(Relayed),
}

/// A streamed response that has been opened.
///
/// # Why this is a type at all
///
/// The FastCGI path hands back a [`Relayed`] and nothing else, because its reader thread has already
/// taken the slot's permit: it will be released when that thread finishes. A *worker* has one
/// exchange thread per worker for the worker's whole life, and the pool keeps the lease — so the
/// ending is a callback the pool must run, not a `Drop` on something the reader owns. This pairs the
/// two so they cannot be separated: a caller either holds both or neither.
pub(crate) struct RelayOpening {
    /// The head and the body still arriving.
    pub(crate) relayed: Relayed,
}

impl RelayOpening {
    pub(crate) fn new(relayed: Relayed) -> Self {
        RelayOpening { relayed }
    }
}

/// Render a worker response the way the synchronous streamed path does.
///
/// The relay policy can refuse to relay a response that arrived on the async path — an error page,
/// an `X-Sendfile` instruction, a body the worker measured — and when it does the caller must get
/// exactly the bytes it would have got from the ordinary path. One helper, so the two cannot drift.
pub(crate) fn rendered(response: volucer_worker::codec::WorkerResponse) -> Response {
    crate::worker_pool::render_worker(response)
}

/// What an async streamed exchange opened: a body still arriving, or a complete response.
///
/// The distinction exists because `request_streamed_async` cannot know which it will get — the
/// relay policy is consulted *after* the head, by the worker's own thread — so the caller is told
/// which of the two meanings its answer has rather than having to ask again.
pub(crate) enum Opened {
    /// The relay policy refused to relay it: an error page, an `X-Sendfile` instruction, or a body
    /// the worker measured. Complete, and answered exactly as a buffered dispatch would be.
    Buffered(Response),
    /// The head is known and the body is arriving.
    Relayed(RelayOpening),
}

/// How long to wait for a slot to start accepting connections.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How many ports to try when a slot loses the bind race during startup.
///
/// Only reached when php-cgi **exits**, which means it could not bind — see
/// `CgiPool::spawn_port_slot`. Ten is enough to outlast a burst of probe-and-release
/// from concurrent test processes without turning a genuinely broken binary into a
/// slow failure: a real misconfiguration fails on the first attempt.
const PORT_ATTEMPTS: usize = 10;

/// Timeout for a single request to a slot.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait after the startup probe connects before believing the address is ours.
///
/// **What this detects, and why it can be short.** The port a slot is about to use was freed by a
/// `port_is_free` probe and is bound by `php-cgi` a moment later, so between the two a sibling
/// process can take it. A connect then succeeds against *somebody else's* listener, the slot is
/// recorded as healthy, and the first real request comes back a 502 — which is exactly what
/// `Test (windows-latest)` reported: a green banner and a 502 on the first request.
///
/// What has to become visible here is one thing only: a `php-cgi` that **lost the bind exits**.
/// That is an `exit()` after a failed `bind()`, which is microseconds of work, not a PHP boot. So
/// the window only has to cover a process exit plus one trip through the scheduler.
///
/// It was briefly 50 ms, on the reasoning that CI is slow. That was a guess, and with
/// `workers = 32` it cost 1.6 s of start-up for a window nothing needed — see
/// [`CgiPool::start`], which now spawns slots concurrently so the per-slot cost is not multiplied.
///
/// **Why not a FastCGI handshake instead?** Tried, measured, rejected as the primary guard.
/// `php-cgi` binds its listening socket *before* its children are ready to accept, so a
/// `GET_VALUES` probe arriving in that window blocks until it times out and the settle runs
/// anyway: a 32-child start-up measured 372 ms against 91 ms for this. The handshake proves more,
/// but it costs a timeout on every slot in the ordinary case, which is the wrong trade for a
/// question the process's own exit status already answers.
const SETTLE_AFTER_CONNECT: Duration = Duration::from_millis(10);

/// One `php-cgi` listening socket, the process tree behind it, and its connections.
///
/// **A slot is an address with a concurrency, not a process.** With `children = 0` the two are
/// the same thing and this is what it always was — one process, one connection, the slot
/// mutex serialising requests. With `children = n` the master has forked `n` children that
/// share the listening socket, so it can answer `n` requests at once and needs `n`
/// connections to do it. Everything the pool decides — recycle, restart, kill, count — stays
/// per slot, which is what keeps `children` a number the pool declared and can therefore
/// enforce rather than a number hidden inside a process.
#[derive(Debug)]
struct Slot {
    /// The master process. With children it serves nothing itself: it forks, reaps and
    /// replaces, and the children accept.
    child: Child,
    /// The slot's position, derived from the address it was given.
    ///
    /// **From the address rather than from a parameter**, because `spawn_slot` already receives the
    /// address and the index is part of it (`{prefix}.{index}.sock`, `\\.\pipe\{name}.{index}`). A
    /// second parameter would be a second source of truth for a number the path already spells.
    index: u32,
    /// Loopback TCP or a unix socket, depending on the configuration.
    endpoint: Endpoint,
    /// Requests this slot has served, for `max_requests` recycling.
    ///
    /// **An `AtomicU64` rather than a `u64`**, because a *relayed* response is still being served
    /// after it has been handed to the front-end: the reader thread counts it, and it can only do so
    /// through a shared handle. A plain counter would make `max_requests` a suggestion for a
    /// deployment that streams.
    ///
    /// **Slot-wide, not per child.** `php-cgi` gives no way to see a child's count from
    /// outside, and the replacement unit is the group — which is the only thing `killpg` can
    /// express. So this counter measures what the pool can act on.
    served: Arc<AtomicU64>,
    /// Live connections, up to the slot's concurrency.
    ///
    /// The slot's warm connections, in whichever mode the requests that left them put them.
    ///
    /// **One list, one connection per child, and a mode — not one list per mode.** `php-cgi` serves
    /// one *connection* at a time per child (`FCGI_MPXS_CONNS` is 0), so a slot that kept a warm
    /// connection in each mode would hold two sockets against one child and the second request would
    /// wait for the first child to finish — measured as an 8-second stall, with `connect` succeeding
    /// and the write never being read. A slot therefore owns at most `concurrency` connections, and
    /// each is tagged with the runtime mode it is currently in.
    clients: Vec<WarmClient>,
    /// Set when this slot has served `max_requests` and must be replaced before it serves again.
    ///
    /// **A flag rather than a replacement, because the request that crosses the limit can be a
    /// *streamed* one.** Its last byte arrives on a reader thread or a pump task — neither of which
    /// may stop and respawn a process tree while it is unwinding a response — so the reader records
    /// the fact and [`CgiPool::next_slot_index`] acts on it, before the slot is handed out again.
    recycle_due: bool,
    /// Set while this slot has no listener that can be trusted to accept.
    ///
    /// **The gap this closes is the whole reason it exists.** [`CgiPool::replace_locked`] stops the
    /// old process before it starts the replacement, because one address can only be bound once —
    /// so between the `kill` and the successor's first `accept` a request admitted to this slot is
    /// answered `502`, and on a slow application boot that window is bounded only by
    /// [`STARTUP_TIMEOUT`]. Marking the slot for exactly that window keeps the request path from
    /// being the thing that discovers it.
    ///
    /// Not an `AtomicBool` and not outside the slot's lock: every writer holds the lock (both
    /// `replace_locked` callers, and `restart`), and both readers — [`CgiPool::next_slot_index`] and
    /// the idleness probe in [`CgiPool::respawn_idle`] — do too, so the flag cannot be read torn.
    replacing: bool,
    /// Which generation of this slot's address the process is bound to.
    ///
    /// `0` for the slot the pool started with, then `1`, `2`, … for each graceful replacement. The
    /// address is derived from it, so a successor never has to wait for the predecessor to release a
    /// port: it binds `…g1` while the predecessor still owns `…g0`.
    generation: u64,
    /// The process and address a graceful replacement is draining, if one is.
    ///
    /// **Held by the slot rather than by a single field on the pool**, because it is per slot: two
    /// slots at different points in a roll each have their own predecessor, and the `overlap_slots`
    /// bound is a count over these. The retired process is killed and reaped when the slot's in-flight
    /// count reaches zero, or after [`CgiPool::drain_timeout`] — see [`RetiredGeneration`].
    retiring: Vec<RetiredGeneration>,
}

/// A generation of a slot that no new request may be sent to, and the process still serving the ones
/// already admitted.
#[derive(Debug)]
struct RetiredGeneration {
    /// The predecessor's master, killed by group when the drain completes.
    child: Child,
    /// Its address, unlinked on the same occasion.
    endpoint: Endpoint,
    /// When the drain deadline expires, whatever the permit count says.
    deadline: std::time::Instant,
}

/// A connection a slot is holding warm, and how it is currently driven.
///
/// `O_NONBLOCK` and the cleared `SO_RCVTIMEO` are properties of the *file description*, not of the
/// handle, so a socket's mode is a property of the connection and cannot be inferred from anything
/// else. Tagging it is what lets a slot reuse one child's connection from either request path
/// without ever holding two, which is the difference between a pool that works on `php-cgi` and one
/// that stalls.
#[derive(Debug)]
enum WarmClient {
    Blocking(Client),
    #[cfg(unix)]
    Awaited(AsyncClient),
}

impl WarmClient {
    /// Whether the connection can serve another request, in whatever mode it is in.
    fn is_reusable(&self) -> bool {
        match self {
            WarmClient::Blocking(client) => client.is_reusable(),
            #[cfg(unix)]
            WarmClient::Awaited(client) => client.is_reusable(),
        }
    }

    /// Which client drives it. See [`Mode`].
    fn mode(&self) -> Mode {
        match self {
            WarmClient::Blocking(_) => Mode::Blocking,
            #[cfg(unix)]
            WarmClient::Awaited(_) => Mode::Awaited,
        }
    }
}

impl Slot {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// The address this slot is bound to, reconstructed so a replacement can bind
    /// the same one.
    ///
    /// Derived from `endpoint` rather than stored separately, so a slot cannot
    /// hold two disagreeing notions of where it listens.
    fn address(&self) -> SlotAddress {
        slot_address_of(&self.endpoint)
    }

    /// Take this slot's warm connection, if it is one this mode can drive.
    ///
    /// **The entry is *found*, not popped.** A slot can legitimately hold several connections in
    /// several modes: `children = n` is `n` children behind one address, `concurrency` is equally
    /// many permits, so a concurrent blocking request and an awaited one each leave a warm
    /// connection of their own. Popping the last entry would then drop a live connection whenever
    /// that entry happened to be the other mode — and forfeit the matching one that sat earlier in
    /// the list, which is the worst of both: a reconnect *and* a closed child.
    ///
    /// **A connection in the other mode is closed, not converted, and not kept.** A single
    /// `php-cgi -b` serves one *connection* and loops on it: it never accepts a second until the
    /// first closes, so an idle warm connection holds its child away from any new one. Measured three
    /// ways: one slot with one child hangs; the same slot with `children = 4` passes; `strace` shows
    /// the child serving the first connection and never accepting the second. So when there is no
    /// connection in `mode`, the ones in the other mode go before a new one is opened — which is also
    /// what keeps the slot at `concurrency` connections rather than one more.
    ///
    /// Closing costs a reconnect on the request that changes mode. That is the right trade — a
    /// deployment's traffic does not alternate paths per request (one front-end uses one), and a
    /// reconnect is a round trip where a second connection is a stall.
    fn take_warm(&mut self, mode: Mode) -> Option<WarmClient> {
        self.clients.retain(WarmClient::is_reusable);
        match self.clients.iter().position(|warm| warm.mode() == mode) {
            Some(at) => Some(self.clients.swap_remove(at)),
            None => {
                // Nothing this mode can drive. Dropping them closes the sockets, which is what
                // hands the children back for the connection about to be opened.
                self.clients.clear();
                None
            }
        }
    }

    /// Put a streamed response's connection back and count the request that owned it.
    ///
    /// **Called from the reader thread or the pump task, after the last byte** — the one place that
    /// knows how the response ended and the only place that may count it. Both are the same two
    /// steps the buffered path takes inline, so a streamed response no longer costs a reconnect and
    /// is no longer invisible to `max_requests`.
    ///
    /// `served` is the counter handle the relay captured when the response started. If it is no
    /// longer this slot's, the slot was replaced while the body was being relayed and `warm` belongs
    /// to a process that is gone: it is dropped rather than handed to the replacement, and the
    /// request is not counted against a slot that did not serve it.
    ///
    /// **`recycle_due` rather than a replacement**, because this runs mid-unwind of a response:
    /// stopping a process tree here would block the thread that is still handing bytes to the
    /// front-end, and a pump task may not respawn anything at all. [`CgiPool::next_slot_index`]
    /// honours the flag before the slot is lent out again, which is the earliest moment a
    /// replacement is safe.
    fn returned(
        &mut self,
        served: &Arc<AtomicU64>,
        max_requests: Option<u64>,
        warm: Option<WarmClient>,
    ) -> bool {
        if !Arc::ptr_eq(&self.served, served) {
            return false;
        }
        if let Some(warm) = warm {
            self.clients.push(warm);
        }
        let total = self.served.fetch_add(1, Ordering::Relaxed) + 1;
        if max_requests.is_some_and(|max| max > 0 && total >= max) {
            self.recycle_due = true;
        }
        true
    }
}

/// Which client drives a connection, and therefore which of the two can use it.
///
/// A connection's mode is a property of its *file description* — `O_NONBLOCK` and the cleared
/// `SO_RCVTIMEO` — so it cannot be inferred from anything else and has to be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Blocking,
    #[cfg(unix)]
    Awaited,
}

/// Send one request over a slot's address, returning the connection it used.
///
/// **A free function rather than a `Slot` method**, and that is what makes `children` work:
/// the slot's lock is not held here, so several requests can be in flight against one address
/// at once. Everything the request needs about the slot is its `endpoint`, which is copied
/// before this is called.
///
/// `take` is a connection this slot already owned, or `None` to open one. Returning the
/// connection rather than storing it keeps the slot free of state that would have to be
/// synchronised across a request.
fn exchange(
    endpoint: &Endpoint,
    request: &Request,
    take: Option<Client>,
    backend: &str,
    timeout: Duration,
) -> Result<(Response, Client)> {
    // Reuse the connection only when the previous request said it may be
    // reused; a CGI backend may close after every request, and assuming
    // otherwise is how a pool ends up writing into a dead socket.
    //
    // **Named**, not hardcoded: this used to report every failure as
    // `backend: "spawn_cgi"`, so a deployment with two FastCGI backends could not tell which
    // one refused the request from the error — and the log line named a configuration block
    // that may not even exist under that name.
    let mut client = match take {
        Some(client) if client.is_reusable() => client,
        _ => Client::connect(endpoint, Some(timeout)).map_err(|source| ServerError::Worker {
            backend: backend.to_string(),
            source,
        })?,
    };

    let mut attempt = 0;
    loop {
        match client.request(request) {
            Ok(response) => return Ok((response, client)),
            // One retry on a transport error: a slot may have recycled between requests
            // without the address changing, and `php-cgi` closes the connection even when
            // keep-alive was requested.
            //
            // **But not when the deadline expired**, and that condition is not a detail: a timed-out
            // request has already been waited for once, so retrying it spends a second whole budget
            // on a worker that is plainly not answering. Measured: a three-second fixture with
            // `request_timeout_ms = 1000` answered after 2.1 s rather than one second.
            Err(err)
                if attempt == 0
                    && retryable(&err)
                    && !crate::backend::is_deadline_expired(&err) =>
            {
                attempt += 1;
                client = Client::connect(endpoint, Some(timeout)).map_err(|source| {
                    ServerError::Worker {
                        backend: backend.to_string(),
                        source,
                    }
                })?;
            }
            Err(source) => {
                // **Named as the deadline it is**, rather than passed through as a socket timeout.
                // `os error 10060` and "a connection attempt failed" are what the OS says when a
                // read times out; the operator configured `request_timeout_ms`, and the message has
                // to say so or the fix is a search for a network problem that does not exist.
                if crate::backend::is_deadline_expired(&source) {
                    return Err(ServerError::Worker {
                        backend: backend.to_string(),
                        source: volucer_fcgi::FcgiError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "the backend did not answer within {} ms — that is the deadline \
                                 `request_timeout_ms` sets for this backend, not a network timeout",
                                timeout.as_millis()
                            ),
                        )),
                    });
                }
                return Err(ServerError::Worker {
                    backend: backend.to_string(),
                    source,
                });
            }
        }
    }
}

fn is_connection_error(err: &volucer_fcgi::FcgiError) -> bool {
    crate::backend::is_transport_error(err)
}

/// Open a connection that a runtime — `runtime`, specifically — owns.
///
/// **Synchronous on purpose, and the two calls it makes are the reason.** A `tokio` connection
/// resolves its driver from the *current* runtime context at the moment it is constructed
/// (`from_std`), and that runtime must outlive the connection. `AsyncClient::connect` is a future,
/// so which runtime it registers under depends on who polls it — the *caller's* — and a slot's warm
/// connection is later polled by whoever asks next. Registering it on the caller's runtime and
/// storing it in the slot is therefore the same bug `AsyncRuntime` documents: a socket whose driver
/// is gone fails its next poll with *"a Tokio 1.x context was found, but it is being shutdown"*.
///
/// So the transport is opened with the blocking `Endpoint::connect` (a loopback connect or a unix
/// socket: no name server, no park worth avoiding) and handed to `adopt`, which runs
/// `prepare_for_async` and `from_std`. Both happen inside `enter`, and **neither is across an
/// `await`** — an `EnterGuard` is thread-local state, so holding one across a yield point would
/// leave the pool's runtime "entered" for whatever unrelated task the thread ran next.
///
/// A `?` here cannot leak the guard: it is a plain binding dropped at the end of the function.
#[cfg(unix)]
fn connect_awaited(
    runtime: &crate::worker_pool::AsyncRuntime,
    endpoint: &Endpoint,
    backend: &str,
    timeout: Duration,
) -> Result<AsyncClient> {
    let _entered = runtime.enter();
    let stream = endpoint
        .connect(Some(timeout))
        .map_err(|source| crate::backend::deadline_or_worker(backend, timeout, source))?;
    let adopted = volucer_fcgi::adopt(&stream).map_err(|source| ServerError::Worker {
        backend: backend.to_string(),
        source,
    })?;
    Ok(AsyncClient::from_stream(adopted))
}

/// [`exchange`], across an `await`.
///
/// The same sequence and the same two decisions: reuse the connection only when the previous request
/// said it may be reused, and retry once on a transport error — but not when the deadline expired,
/// because a timed-out request has already been waited for once.
///
/// Returns the connection so the caller can put it back, exactly as [`exchange`] does: a slot's warm
/// connection is what makes the next request to it cheap, and on this path it is also what keeps the
/// connection on the runtime that owns its waker.
///
/// # The deadline is enforced here, by `tokio::time::timeout`
///
/// **It has to be, because this path has no socket timeout at all.** The blocking client's deadline
/// is its `SO_RCVTIMEO`, set by `Endpoint::connect`; `prepare_for_async` *clears* it, since a pending
/// `epoll` operation against a receive timeout is documented to panic. `timeout` therefore reaches
/// this function as a connect budget and a number to quote in the error message, and without a
/// wrapper a backend that accepts the request and never answers would hold this future — and the
/// slot's [`PermitGuard`] — for ever, shrinking the pool one request at a time until nothing is
/// admitted. The wrapper is what makes `request_timeout_ms` mean the same thing on both paths.
///
/// Nothing is retried after an expiry: a timed-out request has already been waited for once, and
/// spending a second budget on a process that is plainly not answering is what
/// [`crate::backend::is_deadline_expired`] exists to prevent.
#[cfg(unix)]
async fn exchange_async(
    runtime: &crate::worker_pool::AsyncRuntime,
    endpoint: &Endpoint,
    request: &Request,
    take: Option<AsyncClient>,
    backend: &str,
    timeout: Duration,
) -> Result<(Response, AsyncClient)> {
    let mut client = match take {
        Some(client) if client.is_reusable() => client,
        _ => connect_awaited(runtime, endpoint, backend, timeout)?,
    };

    let mut attempt = 0;
    loop {
        match tokio::time::timeout(timeout, client.request(request)).await {
            Ok(Ok(response)) => return Ok((response, client)),
            // **The connection is not returned after an expiry.** It is mid-exchange with a
            // process that did not answer, so the next request must not find it in the slot: it is
            // dropped with `client`, which closes the socket and hands the child back.
            Ok(Err(err))
                if attempt == 0
                    && retryable(&err)
                    && !crate::backend::is_deadline_expired(&err) =>
            {
                attempt += 1;
                client = connect_awaited(runtime, endpoint, backend, timeout)?;
            }
            Ok(Err(source)) => {
                return Err(crate::backend::deadline_or_worker(backend, timeout, source))
            }
            Err(_) => return Err(crate::backend::deadline_expired(backend, timeout)),
        }
    }
}

/// Gives a slot's place back on drop, on every path out of a request.
///
/// A guard rather than a call before each `return`: `?` accounts for three of the exits, and
/// a missed release shrinks the slot permanently — a failure that only shows up as a pool
/// that gets slower and never recovers.
#[derive(Debug)]
struct PermitGuard(Arc<SlotPermits>);

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// The retry predicate, kept named so the intent is visible at the call site.
fn retryable(err: &volucer_fcgi::FcgiError) -> bool {
    is_connection_error(err)
}

/// How one slot's process is started, resolved once at construction.
///
/// A value rather than a branch at every spawn site, and *resolved* rather than read from the
/// configuration again: a replacement slot must be started on the terms the pool was configured
/// with, not on whatever the file says now — the same rule `children` and `env` follow.
#[derive(Debug, Clone)]
struct SlotLaunch {
    kind: SlotKind,
    /// The environment every slot is started with, already merged over `[server.env]`.
    env: BTreeMap<String, String>,
    working_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
enum SlotKind {
    /// `php-cgi -b <address>` plus the prefork variables.
    PhpCgi {
        binary: PathBuf,
        /// `PHP_FCGI_CHILDREN`: `0` for one process, `n` for a preforked master.
        children: u32,
    },
    /// A configured command, with `{address}` substituted per slot.
    Command {
        /// The program, resolved through `PATH` once so a mistyped name is a startup error
        /// rather than a pool of 502s, and so `check` and `serve` agree about which file runs.
        binary: PathBuf,
        /// The remaining tokens, still carrying `{address}` (and `{concurrency}`) where the
        /// operator put them.
        args: Vec<String>,
        /// What `{concurrency}` becomes, resolved once here rather than read from the
        /// configuration at each spawn.
        ///
        /// **Carried for the same reason `children` is.** A replacement slot has to be started
        /// on the terms the pool was configured with, and `{concurrency}` is now one of those
        /// terms — so a recycled slot must see the same number as the one it replaces, not
        /// whatever the file says if it were re-read. Resolved through
        /// [`SpawnCgiConfig::slot_concurrency`] so `concurrency = 0` becomes the `1` the pool
        /// actually admits, never a `0` the program would read as "start nothing".
        concurrency: usize,
    },
}

impl SlotLaunch {
    /// Resolve a slot's launch from the configuration, before anything is spawned.
    ///
    /// Every check that can be made without a process happens here, so a mistyped `binary` or
    /// `command` is a startup failure naming the key rather than a slot that spawns and exits.
    fn from_config(config: &SpawnCgiConfig, backend: &str) -> Result<Self> {
        let kind = match config.driver() {
            SpawnDriver::PhpCgi => {
                let configured =
                    config
                        .binary
                        .clone()
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: backend.to_string(),
                            reason: "`binary` is required for the php-cgi driver".to_string(),
                        })?;
                // Resolved exactly as `check` resolves it, so a bare `php-cgi` means the same
                // file to both commands. A value with a separator is returned unchanged.
                let binary = volucer_core::php::resolve_cgi_binary(&configured);
                if !binary.is_file() {
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "{} does not exist{}",
                            binary.display(),
                            if binary == configured {
                                String::new()
                            } else {
                                format!(" (from binary \"{}\")", configured.display())
                            }
                        ),
                    });
                }
                SlotKind::PhpCgi {
                    binary,
                    children: config.fcgi_children(),
                }
            }
            SpawnDriver::Command => {
                let command =
                    config
                        .command
                        .as_deref()
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: backend.to_string(),
                            reason: "`command` is required when no `binary` is set".to_string(),
                        })?;
                let (program, args) =
                    split_command(command).map_err(|reason| ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason,
                    })?;
                let binary = resolve_program(&program);
                if !binary.is_file() {
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "the slot program {} does not exist (from command {command:?})",
                            binary.display()
                        ),
                    });
                }
                // Checked here rather than at the spawn, because the failure it prevents is
                // worse than a wrong path: a command with no `{address}` and no reader of
                // `VOLUCER_FCGI_ADDRESS` ignores the address it was given and binds somewhere
                // of its own, so the pool connects to nothing and every request is a 502 after
                // the startup timeout. There is no way to tell the two apart from here, so the
                // placeholder requirement is stated rather than guessed: the variable is
                // documented as the alternative for a program that reads one, and a program
                // that reads *neither* cannot be started by a supervisor that assigns
                // addresses.
                if !args
                    .iter()
                    .any(|arg| arg.contains(FCGI_ADDRESS_PLACEHOLDER))
                {
                    // `{address}` may also be the program's own path, which is legal though
                    // unusual — `resolve_program` would have failed on it, so it cannot reach
                    // here; the check is on the args for that reason.
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "the command {command:?} does not use {FCGI_ADDRESS_PLACEHOLDER}, so \
                             this slot would never be told the address to bind; put \
                             {FCGI_ADDRESS_PLACEHOLDER} where the program expects it (e.g. \
                             \"gunicorn app.wsgi --bind {FCGI_ADDRESS_PLACEHOLDER}\"), or, if it \
                             reads {FCGI_ADDRESS_ENV} from the environment, name it in the command \
                             so the placeholder is still present"
                        ),
                    });
                }
                SlotKind::Command {
                    binary,
                    args,
                    concurrency: config.slot_concurrency(),
                }
            }
        };

        if let Some(dir) = &config.working_dir {
            if !dir.is_dir() {
                return Err(ServerError::Misconfigured {
                    backend: backend.to_string(),
                    reason: format!("working_dir {} is not a directory", dir.display()),
                });
            }
        }

        Ok(SlotLaunch {
            kind,
            env: config.env.clone(),
            working_dir: config.working_dir.clone(),
        })
    }

    /// The command for one slot, with the address substituted.
    fn command(&self, address: &str) -> Command {
        match &self.kind {
            SlotKind::PhpCgi { binary, children } => {
                let mut command = Command::new(binary);
                command
                    .arg("-b")
                    .arg(address)
                    // php-cgi's own preforking, which the pool *declares* rather than
                    // suppresses.
                    //
                    // A `php-cgi` started with `-b` is not necessarily one process: it is a
                    // parent that forks (or, on Windows, `CreateProcess`es)
                    // `PHP_FCGI_CHILDREN` children, all sharing the one bound socket, and each
                    // child accepts its own connections. The variable is read from php-cgi's
                    // *own* environment (`cgi_main.c:1964`), so leaving it unset inherits
                    // whatever a deployment exported for php-fpm — measured at 20 on a 12-core
                    // machine, which made `workers` a lie.
                    //
                    // So the value is always written, and it is always the pool's own
                    // decision: `children`, or `0` to mean one process per slot.
                    .env("PHP_FCGI_CHILDREN", children.to_string())
                    .env("PHP_FCGI_MAX_REQUESTS", "0")
                    .envs(&self.env);
                command
            }
            SlotKind::Command {
                binary,
                args,
                concurrency,
            } => {
                let mut command = Command::new(binary);
                // `replace` rather than a shell: the tokenizer has already made each token one
                // argument, so a path with a space in it stays one argument, and an address can
                // never become shell syntax. A token may carry either placeholder more than once
                // and any number of tokens may — `--bind {address} --pidfile {address}.pid` is
                // an ordinary pairing.
                //
                // `{concurrency}` is replaced with the *resolved* number, so the value the
                // program is told to fork equals the number of permits this pool holds for the
                // same address. Writing the configured value instead would pass `0` for
                // `concurrency = 0`, which means one, and a program told `--workers 0` starts
                // nothing while the pool happily admits a request to it.
                let concurrency = concurrency.to_string();
                for arg in args {
                    let arg = arg
                        .replace(FCGI_ADDRESS_PLACEHOLDER, address)
                        .replace(FCGI_CONCURRENCY_PLACEHOLDER, &concurrency);
                    command.arg(arg);
                }
                command.envs(&self.env);
                command
            }
        }
    }

    /// The binary, for error messages.
    fn binary(&self) -> &Path {
        match &self.kind {
            SlotKind::PhpCgi { binary, .. } => binary,
            SlotKind::Command { binary, .. } => binary,
        }
    }

    /// Whether this driver's process is known to exit when it loses the bind race.
    ///
    /// `php-cgi` does — `exit()` after a failed `bind()`, which is the whole reason
    /// [`CgiPool::spawn_port_slot`] retries on the next port. A configured command's behaviour
    /// is not knowable from here, and retrying a program that died for the operator's own reason
    /// (a syntax error, a missing module) would turn one loud failure into ten slow ones. So the
    /// retry stays a php-cgi property, which is the one thing about the two drivers that differs
    /// in *policy* rather than in argv.
    fn retries_lost_bind(&self) -> bool {
        matches!(self.kind, SlotKind::PhpCgi { .. })
    }
}

/// Read a slot's output pipe into the log until it closes.
///
/// A thread per pipe rather than `Stdio::null()`, because the reason a non-PHP slot never started
/// listening is usually one line in one of these: a Python traceback, a Ruby `LoadError`, a
/// `php-cgi` warning about an extension. Nulling them turned every one of those into a bare
/// startup timeout.
///
/// `debug` rather than `info`, and that is the same level `upstream_pool` uses for an origin's
/// output: an application's access log belongs to the application, and a server that echoed every
/// request line at `info` would bury its own operational messages. A crash still surfaces —
/// through the slot's exit status in `StartupExited`, and through this line when the level is
/// raised.
///
/// The thread is detached and ends when the pipe does, which happens when the child exits or is
/// killed: nothing joins it, and nothing needs to, because it owns no state the pool reads.
fn drain<R>(backend: String, pid: u32, source: R, stream: &'static str)
where
    R: std::io::Read + Send + 'static,
{
    use std::io::BufRead;
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(source);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim_end();
                    if !text.is_empty() {
                        tracing::debug!(backend = %backend, pid, stream, line = %text, "slot output");
                    }
                }
                Err(err) => {
                    tracing::debug!(backend = %backend, pid, stream, %err, "slot output ended");
                    break;
                }
            }
        }
    });
}

/// Where a slot binds: a loopback port, a unix socket path, or a Windows pipe.
#[derive(Debug, Clone)]
enum SlotAddress {
    Port(u16),
    Socket(PathBuf),
    #[cfg(windows)]
    Pipe(PathBuf),
}

impl SlotAddress {
    /// The address string this slot's program is given.
    ///
    /// **One string, both drivers.** `php-cgi -b` takes a bare path for a unix socket and
    /// `host:port` for TCP; a configured command is handed the `unix:` form, because that is
    /// what the rest of the world spells a socket and what the same value looks like in
    /// [`FCGI_ADDRESS_ENV`] — a program reading the variable and a program reading the argument
    /// must not see two spellings of one address.
    fn bind_argument(&self, bind_host: &str, driver: SpawnDriver) -> String {
        match self {
            SlotAddress::Port(port) => format!("{bind_host}:{port}"),
            SlotAddress::Socket(path) => match driver {
                // `php-cgi -b` parses its argument and only falls back to TCP when it contains
                // a `:` or is all digits, so the bare path is the form it understands. The
                // `unix:` prefix would be taken as a host name.
                SpawnDriver::PhpCgi => path.display().to_string(),
                SpawnDriver::Command => format!("unix:{}", path.display()),
            },
            #[cfg(windows)]
            SlotAddress::Pipe(name) => name.display().to_string(),
        }
    }

    /// The address the client connects to.
    ///
    /// Fallible rather than infallible because the `Socket` variant is
    /// unrepresentable as an [`Endpoint`] on Windows; config validation rejects
    /// such a configuration before a pool is built, so reaching the error here
    /// means the pool was constructed by hand.
    fn endpoint(&self, bind_host: &str, backend: &str) -> Result<Endpoint> {
        match self {
            SlotAddress::Port(port) => Ok(Endpoint::Tcp(format!("{bind_host}:{port}"))),
            SlotAddress::Socket(path) => Endpoint::parse(&format!("unix:{}", path.display()))
                .map_err(|source| ServerError::Misconfigured {
                    backend: backend.to_string(),
                    reason: format!("{} cannot be a unix socket here: {source}", path.display()),
                }),
            #[cfg(windows)]
            SlotAddress::Pipe(name) => Ok(Endpoint::Pipe(name.display().to_string())),
        }
    }
}

/// The slot index an address spells, or `0` for an address that names none.
///
/// The inverse of [`versioned_address`]'s index half: `…/cgi.3.sock` is slot 3 and
/// `\\.\pipe\volucer-cgi.5` is slot 5. `0` for a bare `host:port`, whose slot number is not in the
/// address at all — the pool allocates those serially, so a slot that cannot say its index only
/// loses the ability to name a successor's socket, which a TCP pool does not use.
fn slot_index_of(address: &SlotAddress) -> u32 {
    let spelled = match address {
        SlotAddress::Port(_) => return 0,
        SlotAddress::Socket(path) => path.to_string_lossy().into_owned(),
        #[cfg(windows)]
        SlotAddress::Pipe(name) => name.to_string_lossy().into_owned(),
    };
    spelled
        .rsplit_once('.')
        .and_then(|(_, tail)| {
            // `cgi.3.sock` and `volucer-cgi.5` both put the index last, with an optional suffix.
            tail.strip_suffix(".sock").or(Some(tail))
        })
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// The unix socket path an endpoint names, if it is one.
///
/// An extension trait rather than a `match` at each of the two unlink sites, and it is here rather
/// than inherent on [`Endpoint`] because `Endpoint::Unix` is `#[cfg(unix)]` while the calls are
/// compiled on every platform — a Windows build has no such variant, and a `match` written out twice
/// would need the `#[cfg]` twice as well.
trait UnixPath {
    /// A borrow of the socket path.
    fn unix_path(&self) -> Option<&std::path::Path>;
}

impl UnixPath for Endpoint {
    fn unix_path(&self) -> Option<&std::path::Path> {
        #[cfg(unix)]
        {
            match self {
                Endpoint::Unix(path) => Some(std::path::Path::new(path)),
                Endpoint::Tcp(_) => None,
                #[cfg(windows)]
                Endpoint::Pipe(_) => None,
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// Recover the bind address from a live endpoint.///
/// This is the inverse of [`SlotAddress::endpoint`], and it is what lets recycling
/// and restart bind the *same* place again. A slot stores only its endpoint, so
/// there is no second field that could drift out of agreement with it.
fn slot_address_of(endpoint: &Endpoint) -> SlotAddress {
    match endpoint {
        Endpoint::Tcp(spec) => SlotAddress::Port(
            spec.rsplit_once(':')
                .and_then(|(_, port)| port.parse().ok())
                .unwrap_or_else(|| panic!("a TCP endpoint always carries a port, got {spec:?}")),
        ),
        #[cfg(windows)]
        Endpoint::Pipe(name) => SlotAddress::Pipe(PathBuf::from(name)),
        #[cfg(unix)]
        Endpoint::Unix(path) => SlotAddress::Socket(PathBuf::from(path)),
    }
}

/// The address slot `index` binds in `generation`, when the pool has a socket prefix to version.
///
/// Generation `0` is the address the pool starts with today — `{prefix}.{index}.sock` or
/// `\\.\pipe\{name}.{index}` — so an untouched slot keeps the path an operator may have in a
/// monitoring config. Later generations append `.g{n}`, which is how a successor coexists with the
/// predecessor it will replace: **`php-cgi` can only bind one listener, so a second process needs a
/// second name.**
///
/// `None` means "allocate a fresh TCP port instead", which is a decision for the caller: the prefix
/// is what a `socket =` deployment has, and a `base_port` one does not.
fn versioned_address(prefix: &str, index: u32, generation: u64) -> SlotAddress {
    let base = if generation == 0 {
        volucer_core::config::cgi_socket_path(prefix, index)
    } else {
        let versioned = format!("{prefix}.g{generation}");
        volucer_core::config::cgi_socket_path(&versioned, index)
    };
    #[cfg(windows)]
    if base.to_str().is_some_and(|p| p.starts_with(r"\\.\pipe\")) {
        return SlotAddress::Pipe(base);
    }
    SlotAddress::Socket(base)
}

/// A configured `request_timeout`, resolved or refused.
///
/// The same rule the worker pool's `Spec` applies, and stated separately because the two crates do
/// not share a module: a zero span is refused rather than read as "no limit". A `php-cgi` with no
/// deadline holding its slot is indistinguishable from a slow request until the pool runs out of
/// slots, and by then the cause is gone.
fn request_timeout_of(
    configured: Option<volucer_core::TimeSpan>,
    backend: &str,
) -> Result<Duration> {
    match configured {
        None => Ok(REQUEST_TIMEOUT),
        Some(timeout) if timeout.is_zero() => Err(ServerError::Misconfigured {
            backend: backend.to_string(),
            reason: format!(
                "request_timeout = {timeout} would give a slot no deadline at all, so a hung \
                 request could hold it for ever; write a span such as \"30s\" instead"
            ),
        }),
        Some(timeout) => Ok(timeout.as_duration()),
    }
}

/// A pool of `php-cgi` processes.
#[derive(Debug)]
pub struct CgiPool {
    name: String,
    /// Each slot behind its own lock, so the pool serves as many requests at once
    /// as it has slots and their concurrency allows.
    ///
    /// The lock is per *slot*, not per process: with `children > 0` one slot is several
    /// processes behind one address, and the slot's [`SlotPermits`] is what bounds concurrent
    /// requests to that address. The lock is only held while a connection is taken or
    /// returned, never across a request — which is the difference between "one request per
    /// slot" and "`children` or `concurrency` requests per slot".
    ///
    /// **An `Arc`, because a streamed response outlives its request.** The reader thread or the pump
    /// task that finishes a body has to give the connection back and count the request, and it runs
    /// after the caller has returned — see [`Self::shared`] and [`Slot::returned`]. The pool still
    /// owns the slots: dropping it stops them, and the relay's handle then finds nothing to return to.
    slots: Arc<Vec<Mutex<Slot>>>,
    /// Admission per slot, so a slot's concurrency is enforced without holding its lock.
    ///
    /// Sized to the slot count and created from `config.slot_concurrency()`, so a slot's permit
    /// count and the number of processes the driver was told to start are the same number read
    /// from the same place.
    /// Behind an `Arc` because a relayed response releases its place from the reader thread, after
    /// the request that took it has already returned: `&self` cannot own that guard far enough.
    permits: Vec<Arc<SlotPermits>>,
    /// Round-robin position, so work and therefore memory are spread evenly.
    cursor: AtomicUsize,
    /// How one slot's process is started, resolved once at construction.
    ///
    /// Held as a value rather than re-derived from the configuration, because a replacement slot
    /// must be started on the terms the pool was configured with — the same rule `concurrency`
    /// and `env` follow.
    launch: SlotLaunch,
    /// Which driver built `launch`, for the three decisions that are not about argv: whether a
    /// Windows `socket` is a pipe, how a unix address is spelled, and whether a lost bind is
    /// retried.
    driver: SpawnDriver,
    bind_host: String,
    /// Socket paths this pool bound and therefore must unlink on the way out.
    socket_paths: Vec<PathBuf>,
    /// The configured `socket` prefix, kept so a successor can be given a *versioned* address.
    ///
    /// **The reason generations exist at all.** `php-cgi` binds its own listener and has no
    /// inherited-socket path and no `SO_REUSEPORT`, so two masters cannot share one address. A
    /// graceful replacement therefore needs a second address, and the successor's is
    /// [`Self::address_prefix`] plus the slot index plus a generation — see
    /// [`versioned_address`]. `None` for a TCP pool, which allocates a fresh port instead.
    address_prefix: Option<String>,
    /// The lowest port a slot may use, so a successor for a TCP pool can be given a free one.
    base_port: u16,
    /// How many slots may have a successor running beside them at once.
    ///
    /// **One by default, and that is a memory decision rather than a throughput one.** A hand-over
    /// doubles the processes of the slots it touches, so `overlap_slots = 1` bounds the spike at one
    /// slot's tree: at `workers = 16` that is +6 %, against +100 % for handing over the whole pool at
    /// once. The green/blue cost is real either way; this only decides how much of it is paid at a
    /// time.
    overlap_slots: usize,
    /// How long a replaced generation may keep serving before it is killed.
    ///
    /// A retiring master is stopped as soon as the slot reports no request in flight — which is the
    /// graceful case — and this is the bound for the case that never arrives: a request that has
    /// already outlived `request_timeout_ms` holds the slot, and waiting for it would hold the sweep
    /// for ever. Defaults to the request deadline.
    /// How long the slot's process may exceed its concurrency before it is treated as gone.
    ///
    /// One place for the number, read by the janitor and by nothing else; the deadline it enforces is
    /// the one [`RetiredGeneration`] carries.
    drain_timeout: Duration,
    /// Stopped by `shutdown`, so the janitor thread ends rather than sleeping into a dead pool.
    janitor_stopped: Arc<std::sync::atomic::AtomicBool>,
    max_requests: Option<u64>,
    /// How long one request may take before the slot's process is treated as gone.
    ///
    /// Resolved once at construction from `[backends.<n>].request_timeout_ms`, for the same reason
    /// `max_requests` is: a deadline is a property of the pool this process built, so a reload does
    /// not change it — `restart_only` says so, and reading the configuration per request would let
    /// the two disagree.
    request_timeout: Duration,
    /// The runtime that drives a slot's connections, when this pool can use one at all.
    ///
    /// `None` on Windows (a slot's address may be a named pipe, which no runtime can drive) and
    /// `Some` everywhere else. Its presence is exactly what [`Self::drives_connections`] answers,
    /// which is the question the front-end's gate asks.
    ///
    /// **Owned by the pool rather than borrowed from the front-end**, and that is a rule rather than
    /// a preference: a connection's waker belongs to whichever runtime first polls it, and that
    /// runtime must outlive the connection. `CgiPool::start` runs long before any listener exists,
    /// so there is no front-end runtime to borrow. `worker_pool::AsyncRuntime` states the same rule
    /// from the other side, for the same measured reason — a socket whose runtime was shut down
    /// fails its next poll with *"a Tokio 1.x context was found, but it is being shutdown"*.
    #[cfg(unix)]
    runtime: Option<crate::worker_pool::AsyncRuntime>,
    /// Held for the life of the pool; dropping it reaps every slot.
    _guard: LifecycleGuard,
}

/// How many requests one slot may serve at once.
///
/// A counter with **two ways to wait on it**, because the same count has two kinds of caller.
/// A synchronous request (the FastCGI front-end, the control plane, a test) has to *block* —
/// blocking is the feature, since the alternative is opening a connection no child is there to
/// accept, which queues in the listen backlog where nothing counts it. An awaited request on the
/// HTTP front-end must **not** park its thread: at `c=100` with twelve slots, a hundred requests
/// park twelve runtime threads and nothing is left running to release one. So there is one number
/// and two wake-ups, and which one a request uses is a property of the path it took — never of the
/// limit, which would be a second limit.
///
/// **One counter rather than one per kind, and that is a correctness requirement.** With two, a slot
/// whose concurrency is 1 would admit a blocking request and an awaited one simultaneously — two
/// requests inside an address `php-cgi` serves strictly one at a time. Worse, [`CgiPool::respawn_idle`]
/// reads this count to decide whether a slot is serving, so a request counted in a list it did not
/// read would be replaced mid-response.
///
/// The concurrency is `children.max(1)` for `binary` and `concurrency.max(1)` for `command`.
/// With `children = 0` it is 1, so the observable behaviour of an existing configuration is
/// exactly what it was.
#[derive(Debug)]
struct SlotPermits {
    state: Mutex<usize>,
    /// Blocking waiters. Signalled on every release, whether or not one is waiting.
    released: Condvar,
    /// Awaited waiters. Signalled on every release for the same reason, and the cost of a signal
    /// nobody is waiting for is a lock-free no-op — the same trade
    /// [`WorkerPool::release`](crate::WorkerPool) makes for its two kinds.
    released_async: tokio::sync::Notify,
    concurrency: usize,
}

impl SlotPermits {
    fn new(concurrency: usize) -> Self {
        SlotPermits {
            state: Mutex::new(0),
            released: Condvar::new(),
            released_async: tokio::sync::Notify::new(),
            concurrency,
        }
    }

    /// Wait until the slot is below its concurrency, then count the request.
    ///
    /// A poisoned lock is recovered rather than propagated: a panic in one request must not
    /// wedge every later one behind a condvar nobody will signal again.
    fn enter(&self) {
        let mut in_flight = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *in_flight >= self.concurrency {
            in_flight = self
                .released
                .wait(in_flight)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *in_flight += 1;
    }

    /// [`Self::enter`], without parking the calling thread.
    ///
    /// The notification is registered **before** the check, so a `leave` that lands between the two
    /// cannot be lost: `enable()` arms it and the loop re-tests after every wake. That ordering is
    /// load-bearing rather than stylistic — a request that missed the wake would wait for a release
    /// that has already happened, for the rest of the slot's life.
    ///
    /// `#[cfg(unix)]` because its only callers are, and not as a convenience: a Windows slot address
    /// may be a named pipe, which no runtime can drive, so on that platform every request takes
    /// [`Self::enter`] and this would be dead code rather than a second path.
    #[cfg(unix)]
    async fn enter_async(&self) {
        loop {
            let released = self.released_async.notified();
            tokio::pin!(released);
            released.as_mut().enable();

            {
                let mut in_flight = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *in_flight < self.concurrency {
                    *in_flight += 1;
                    return;
                }
            }

            released.await;
        }
    }

    /// Give the place back, which is what wakes a waiting request — of either kind.
    fn leave(&self) {
        {
            let mut in_flight = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *in_flight = in_flight.saturating_sub(1);
        }
        // Both signals for one release, and that is how a pool with two kinds of waiter works:
        // whichever kind is queued takes the place, and the other kind's signal finds nobody
        // waiting. Signalled outside the lock so the woken request does not immediately contend
        // with the releaser for the value it was just told had changed.
        self.released.notify_one();
        self.released_async.notify_one();
    }

    /// How many requests the slot is serving right now, or `None` if even reading that would
    /// block.
    ///
    /// `try_lock`, because the answer is only wanted by a rolling restart, and a sweep that
    /// waited here would be waiting for the requests it is supposed to leave alone. `None` means
    /// "not knowable from here", which the caller treats as busy — the conservative direction.
    ///
    /// Counts both kinds of request, because there is one count: see the type's own note on why a
    /// second counter would be a second limit.
    fn in_flight(&self) -> Option<usize> {
        self.state.try_lock().ok().map(|in_flight| *in_flight)
    }
}

impl CgiPool {
    /// Start a pool from configuration.
    pub fn start(name: &str, config: &SpawnCgiConfig) -> Result<Self> {
        // Resolved before anything is spawned: a mistyped `binary`, a `command` naming a program
        // that is not there, and a command with no `{address}` are all startup failures that name
        // the key rather than a pool of slots that spawn and exit.
        let launch = SlotLaunch::from_config(config, name)?;
        let request_timeout = request_timeout_of(config.request_timeout, name)?;
        let overlap_slots = match config.overlap_slots {
            None => 1,
            Some(0) => {
                return Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: "overlap_slots = 0 would mean no slot is ever handed over, so a roll \
                             could not finish; write 1 (the default) or more"
                        .to_string(),
                })
            }
            Some(count) => count as usize,
        };
        let drain_timeout = match config.drain_timeout {
            None => request_timeout,
            Some(span) if span.is_zero() => {
                return Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!(
                        "drain_timeout = {span} would kill a replaced generation the instant it \
                         was retired, truncating the requests it is still serving; write a span \
                         such as \"30s\" instead"
                    ),
                })
            }
            Some(span) => span.as_duration(),
        };

        let guard = LifecycleGuard::new(&format!("volucer-{name}")).map_err(|source| {
            ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("could not create the process lifecycle guard: {source}"),
            }
        })?;

        let count = worker_count(config.workers);
        let concurrency = config.slot_concurrency();
        let mut pool = CgiPool {
            name: name.to_string(),
            slots: Arc::new(Vec::with_capacity(count as usize)),
            permits: (0..count)
                .map(|_| Arc::new(SlotPermits::new(concurrency)))
                .collect(),
            cursor: AtomicUsize::new(0),
            launch,
            driver: config.driver(),
            bind_host: config.bind_host.clone(),
            socket_paths: Vec::new(),
            address_prefix: config.socket.clone(),
            base_port: config.base_port,
            overlap_slots,
            drain_timeout,
            janitor_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_requests: config.max_requests,
            request_timeout,
            #[cfg(unix)]
            runtime: Some(
                crate::worker_pool::AsyncRuntime::start(name, count as usize).map_err(
                    |source| ServerError::Misconfigured {
                        backend: name.to_string(),
                        reason: format!(
                        "could not start the runtime that would drive this pool's connections: \
                         {source}"
                    ),
                    },
                )?,
            ),
            _guard: guard,
        };

        pool.spawn_every_slot(config)?;

        tracing::info!(
            backend = %pool.name,
            slots = pool.slots.len(),
            driver = pool.driver.as_str(),
            program = %pool.launch.binary().display(),
            concurrency = pool.permits.first().map_or(0, |permits| permits.concurrency),
            // **The ports, in slot order**, which is what lets an operator — and a test — tell this
            // pool's `php-cgi` processes from any other's. A socket or pipe pool has none, and the
            // field is then empty rather than a list of zeroes.
            ports = ?pool.ports(),
            "FastCGI pool started"
        );
        Ok(pool)
    }

    /// Spawn every slot, **concurrently**.
    ///
    /// The slots are independent — each owns its own address and its own process tree, and nothing
    /// in this loop reads another's state — so starting them one at a time was a serialisation
    /// with no purpose. What it cost was every per-slot wait, multiplied: the settle after each
    /// connect (see [`SETTLE_AFTER_CONNECT`]) plus each child's own boot. At `workers = 32` that
    /// turned a fixed cost into a linear one, and it is start-up latency on a deployment that is
    /// not yet serving.
    ///
    /// **Ports are still allocated serially, and that has to be the case.** `port_is_free` is a
    /// probe-then-bind: two threads probing at once would both be told the same port is free and
    /// hand it to two children. So the *addresses* are chosen here, in order, and only the spawn
    /// and the wait happen in parallel. That keeps the allocation's single-threaded semantics
    /// exactly as they were.
    ///
    /// Results are collected **in index order**, so a failure reports the slot it belongs to and
    /// the pool is all-or-nothing: a partial pool would be a server that silently serves with
    /// fewer slots than its configuration asked for.
    fn spawn_every_slot(&mut self, config: &SpawnCgiConfig) -> Result<()> {
        let count = self.permits.len() as u32;

        // Addresses, decided up front so the port arithmetic stays single-threaded.
        let mut addresses = Vec::with_capacity(count as usize);
        let mut port = config.base_port;
        for index in 0..count {
            let address = match &config.socket {
                // Generation `0`, which is the naming every deployment already has. A successor gets
                // `versioned_address(prefix, index, 1)` — see `graceful_swap`.
                Some(_) => {
                    versioned_address(self.address_prefix.as_deref().unwrap_or_default(), index, 0)
                }
                None => {
                    // Skip ports that are already taken rather than failing the whole
                    // pool: another service on 19001 should not stop startup. The
                    // *probe* is only a hint — php-cgi binds the port itself a
                    // moment later, so it can still lose it — which is what
                    // `spawn_port_slot` handles.
                    while !port_is_free(&self.bind_host, port) {
                        port = port
                            .checked_add(1)
                            .ok_or_else(|| ServerError::Misconfigured {
                                backend: self.name.clone(),
                                reason: "ran out of ports while allocating slots".to_string(),
                            })?;
                    }
                    let chosen = port;
                    port = port
                        .checked_add(1)
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: self.name.clone(),
                            reason: "ran out of ports while allocating slots".to_string(),
                        })?;
                    SlotAddress::Port(chosen)
                }
            };
            addresses.push(address);
        }

        let mut spawned: Vec<Result<Slot>> = std::thread::scope(|scope| {
            let pool: &CgiPool = self;
            let handles: Vec<_> = addresses
                .iter()
                .map(|address| {
                    // `&self` is borrowed immutably and shared by every thread: spawning reads
                    // the binary, the bind host and the lifecycle guard, and mutates none of
                    // them. `CgiPool::start` has not published this pool to anyone yet.
                    scope.spawn(move || match address {
                        // Only a driver whose process exits on a lost bind gets a retry — see
                        // `SlotLaunch::retries_lost_bind`. A configured command that dies is
                        // reported as itself, because the next port would not be the fix.
                        SlotAddress::Port(first) if pool.launch.retries_lost_bind() => {
                            pool.spawn_port_slot(*first)
                        }
                        other => pool.spawn_slot(other),
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(ServerError::Misconfigured {
                            backend: "spawn".to_string(),
                            reason: "a slot-spawning thread panicked".to_string(),
                        })
                    })
                })
                .collect()
        });

        // Index order, so the error names the slot it came from rather than whichever thread
        // happened to finish first.
        let mut slots = Vec::with_capacity(addresses.len());
        for (index, result) in spawned.drain(..).enumerate() {
            let slot = result?;
            if let SlotAddress::Socket(path) = &addresses[index] {
                self.socket_paths.push(path.clone());
            }
            slots.push(Mutex::new(slot));
        }
        // Published in one step, and shared from the start: a relayed response takes its own handle
        // to this list before the pool is ever returned to a caller (see `Self::shared`).
        self.slots = Arc::new(slots);
        Ok(())
    }

    /// Recycle a slot after this many requests, the equivalent of php-fpm's
    /// `pm.max_requests`. **`0` means never recycle**, as it does there.
    pub fn with_max_requests(mut self, max_requests: Option<u64>) -> Self {
        self.max_requests = max_requests.filter(|max| *max > 0);
        self
    }

    /// Spawn a slot on a port, retrying only when the port was lost to a race.
    ///
    /// `CgiPool::start` probes a port with `port_is_free` and then hands it to php-cgi,
    /// which binds it itself a moment later. **Nothing can hold the port across that
    /// gap**: the probe binds and immediately drops, so between the two calls the port
    /// is free for anything else on the machine to take — including another test
    /// process doing exactly this. On macOS the kernel hands the most recently released
    /// port out first, which turns the gap into a repeatable collision rather than a
    /// rare one, and it showed up as an intermittent `StartupExited` from php-cgi
    /// (which exits non-zero when it cannot bind) and, from the outside, as a server
    /// that printed no banner.
    ///
    /// The retry is narrow on purpose. A child that **exited** during startup failed to
    /// bind, so a different port is the fix and the next one is already known. A child
    /// that is still running but never accepted a connection is a real misconfiguration
    /// — a wrong `-b`, a stuck interpreter — and is returned unchanged rather than
    /// retried, so this cannot turn a broken deployment into a slow one.
    ///
    /// When every attempt has been used, the **last child's own error is returned**, not
    /// a message about ports. A binary that is genuinely broken also exits, so it is
    /// retried too — and reporting "could not bind a port in 10 attempts" for a missing
    /// extension or a bad interpreter would replace the one diagnostic that names the
    /// real cause with one that sends the operator looking at the network. Each retry is
    /// a spawn that exits immediately, so the cost of being wrong here is small and the
    /// message stays true.
    fn spawn_port_slot(&self, first: u16) -> Result<Slot> {
        let mut port = first;
        let mut attempts = 0;
        loop {
            if !port_is_free(&self.bind_host, port) {
                port = port
                    .checked_add(1)
                    .ok_or_else(|| ServerError::Misconfigured {
                        backend: self.name.clone(),
                        reason: "ran out of ports while allocating slots".to_string(),
                    })?;
                continue;
            }
            match self.spawn_slot(&SlotAddress::Port(port)) {
                Ok(slot) => return Ok(slot),
                // The child died before accepting: it lost the bind race.
                Err(err @ ServerError::StartupExited { .. }) => {
                    attempts += 1;
                    if attempts >= PORT_ATTEMPTS {
                        return Err(err);
                    }
                    tracing::debug!(
                        backend = %self.name,
                        port,
                        attempt = attempts,
                        "the slot exited while binding; trying the next port"
                    );
                    port = port
                        .checked_add(1)
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: self.name.clone(),
                            reason: "ran out of ports while allocating slots".to_string(),
                        })?;
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn spawn_slot(&self, address: &SlotAddress) -> Result<Slot> {
        let bind = address.bind_argument(&self.bind_host, self.driver);
        let mut command = self.launch.command(&bind);
        // Written after the configured `env`, so a table cannot point the program at an address
        // the pool is not connecting to — the same ordering `VOLUCER_WORKER_SOCKET` uses for a
        // worker's address. Exported for both drivers: `php-cgi` ignores it, and a command that
        // reads it instead of taking `{address}` is the case this exists for.
        command
            .env(FCGI_ADDRESS_ENV, &bind)
            // And the version last, so it cannot be shadowed.
            .env(volucer_core::config::VERSION_ENV, crate::build::VERSION);
        if let Some(dir) = &self.launch.working_dir {
            command.current_dir(dir);
        }
        // **Piped and drained, not nulled.** A `php-cgi` slot with a broken extension writes a
        // start-up warning here and then serves; a Python or Ruby application writes the
        // traceback that explains why it will not, and nulling it left an operator with a 502
        // and no reason. The same courtesy `upstream_pool` extends to a supervised origin, and
        // for the same reason: a dropped pipe is the half of the story that matters.
        //
        // stdin stays null: nothing volucer starts here reads it, and a program that blocks on
        // a terminal that never arrives would hang the slot rather than fail it.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_command(&mut command);

        // Through `lifecycle::spawn` rather than `command.spawn()`: this runs on whichever
        // thread asked for a slot — a `thread::scope` thread at start-up, a request thread on
        // a restart — and on Linux `PR_SET_PDEATHSIG` ties the child to *that* thread's
        // lifetime. See `lifecycle`'s module doc.
        let mut child = spawn(command).map_err(|source| ServerError::Spawn {
            binary: self.launch.binary().to_path_buf(),
            source,
        })?;

        // Drained before the readiness wait, because the reason a slot never listens is very
        // often in one of these two pipes — and a pipe nobody reads fills up and blocks the
        // child, which would turn "the application logged a lot while booting" into a startup
        // timeout with no output at all.
        if let Some(stdout) = child.stdout.take() {
            drain(self.name.clone(), child.id(), stdout, "slot stdout");
        }
        if let Some(stderr) = child.stderr.take() {
            drain(self.name.clone(), child.id(), stderr, "slot stderr");
        }

        // Adopt before waiting, so a failure here cannot leave an orphan.
        self._guard
            .adopt(&child)
            .map_err(|source| ServerError::Spawn {
                binary: self.launch.binary().to_path_buf(),
                source,
            })?;

        let mut slot = Slot {
            child,
            index: slot_index_of(address),
            endpoint: address.endpoint(&self.bind_host, &self.name)?,
            served: Arc::new(AtomicU64::new(0)),
            clients: Vec::new(),
            recycle_due: false,
            replacing: false,
            generation: 0,
            retiring: Vec::new(),
        };
        wait_until_listening(&mut slot, self.launch.binary(), STARTUP_TIMEOUT)?;
        Ok(slot)
    }

    /// Number of live slots.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The slots as a shared, `'static` handle for work that outlives a borrowed request.
    ///
    /// **A streamed response ends after the request that opened it has returned**, on a reader
    /// thread or a pump task, and that ending has to reach the slot its connection belongs to. The
    /// alternatives are both wrong: capturing `&self` is impossible (the relay may outlive any borrow
    /// the caller has), and cloning a `LifecycleGuard` is exactly what its own doc comment forbids —
    /// a second handle to a Windows job object can be closed while the first is still adopting
    /// children. A shared `Arc` around the slot list is the smallest thing that is neither.
    ///
    /// `Arc` rather than the pool itself, so the handle cannot be mistaken for ownership of the
    /// processes: dropping the pool still stops every slot, and a relay that ends afterwards finds a
    /// replaced (or emptied) list and simply does not return its connection.
    fn shared(&self) -> Arc<Vec<Mutex<Slot>>> {
        Arc::clone(&self.slots)
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Whether this pool's connections are ones a runtime drives, rather than ones a thread holds.
    /// Asked by the front-end before it decides to `await` a request, and answered from the pool
    /// rather than from the configuration: on Unix every address a slot can have — a loopback port or
    /// a unix socket — is one [`volucer_fcgi::adopt`] can hand to a runtime, so the runtime's own
    /// presence is the whole answer. On Windows it is `false` whenever an address may be a named
    /// pipe, which no runtime can drive; see [`volucer_fcgi::AsyncClient::connect`], which refuses
    /// the same case from the other side.
    ///
    /// A property of the pool, so constant for its life, which is why it can be asked per request
    /// without touching a slot.
    pub fn drives_connections(&self) -> bool {
        #[cfg(unix)]
        {
            // A pool cannot outlive its runtime: the `Option` is emptied only by `Drop`, which runs
            // after every slot has been stopped.
            self.runtime.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Send a request through the pool.
    ///
    /// Takes `&self`. Admission is per slot and *outside* the slot's lock: a request first
    /// waits for a place in a slot (`children` places, or one when prefork is off), and only
    /// then takes the lock to borrow a connection. That is what lets `children = n` serve `n`
    /// requests at once from one address while still leaving the pool able to recycle, count
    /// and kill the slot as one unit.
    ///
    /// Replacing the child process is `restart`'s job.
    pub fn request(&self, request: &Request) -> Result<Response> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);

        // Blocking rather than refusing: the front-end's own connection limit is where a
        // request is refused, and turning a full slot into an error here would make a pool
        // that is merely busy into a source of 502s. With `children = 0` the concurrency is one,
        // so this is a mutex by another name — exactly what it replaces.
        permits.enter();
        // Given back on every path out, including the `?` below. A `Drop` guard is the only
        // way to get that right without a `catch_unwind`, and a leaked permit would shrink
        // the slot for the life of the process.
        let _permit = PermitGuard(permits);

        // The lock covers *bookkeeping only* — take a warm connection, note the endpoint —
        // and is released before any I/O. Holding it across the request is what used to make
        // a slot strictly one request at a time; with `children > 0` that would throw away
        // the whole point, because the far side can answer several at once.
        let (endpoint, taken) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Blocking) {
                Some(WarmClient::Blocking(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken)
        };

        let (response, client) =
            exchange(&endpoint, request, taken, &self.name, self.request_timeout)?;

        let served = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // The connection goes back so the next request to this slot is warm. Retention is
            // per slot and bounded by concurrency, which *is* the number of processes behind the
            // address — so a warm connection is one warm child and cannot starve a sibling.
            slot.clients.push(WarmClient::Blocking(client));
            slot.served.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.recycle_if_needed(index, served)?;
        Ok(response)
    }

    /// [`Self::request`], without parking the calling thread while the slot's process thinks.
    ///
    /// The awaited twin, and it exists for the reason the front-end's gate exists: on a runtime
    /// thread, `permits.enter()` parks a thread the runtime needs to keep serving. Twelve parked
    /// threads out of twelve is the stall `WorkerPool::acquire_owned_async` documents — measured
    /// there as 35–50 rps with `too many connections`, which is what a self-inflicted deadlock
    /// looks like from outside.
    ///
    /// Every *rule* is the same as the blocking path's, deliberately, because a difference between
    /// them would be a correctness bug on one:
    ///
    /// - admission is per slot and outside the slot's lock, so `children = n` still serves `n` at
    ///   once from one address;
    /// - the lock covers bookkeeping only and is released before any I/O;
    /// - the connection goes back to the slot it came from, so the next request to that slot is warm;
    /// - the permit is given back on every path out, including the `?`s below.
    ///
    /// What differs is only *which* connection and *how the place is waited for*: both paths take from
    /// the same one list, and a connection is only reused by the mode that can drive it — a mode
    /// mismatch closes it rather than opening a second, because `php-cgi` serves one *connection* at a
    /// time per child and a second would wait for the first child to finish (see [`Slot::take_warm`]).
    /// The place is taken with [`SlotPermits::enter_async`] rather than on the `Condvar` the blocking
    /// path uses.
    ///
    /// Returns `WrongProtocol` rather than falling back when the address is one this path cannot
    /// drive, because a caller that asked for an awaited exchange has already told its front-end it
    /// may `await`; answering it synchronously anyway would be the silent stall
    /// `Backend::request_async` was written to remove.
    #[cfg(unix)]
    pub async fn request_async(&self, request: &Request) -> Result<Response> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(runtime) = &self.runtime else {
            return Err(ServerError::WrongProtocol {
                backend: self.name.clone(),
            });
        };

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        // Awaited rather than entered: the wait yields the runtime thread instead of consuming it,
        // on the *same* count the blocking path uses.
        permits.enter_async().await;
        let _permit = PermitGuard(permits);

        // Bookkeeping only, and released before any I/O — the same critical section the blocking
        // path takes.
        let (endpoint, taken) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Awaited) {
                Some(WarmClient::Awaited(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken)
        };

        // **Every socket on this path is opened by `exchange_async`, inside the pool's runtime, and
        // never across an `await`.** See `connect_awaited`: a connection's driver is resolved when it
        // is constructed and must outlive it, so it cannot be registered on whichever runtime happens
        // to poll the future.
        let (response, client) = exchange_async(
            runtime,
            &endpoint,
            request,
            taken,
            &self.name,
            self.request_timeout,
        )
        .await?;

        let served = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.clients.push(WarmClient::Awaited(client));
            slot.served.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.recycle_if_needed(index, served)?;
        Ok(response)
    }

    /// Replace a slot's process when it has reached `max_requests`.
    ///
    /// Recycle on the request count, mirroring `pm.max_requests`: this is what bounds the effect of
    /// any leak in the application. `0` means never, as it does for php-fpm — see
    /// `WorkerConfig::max_requests`.
    ///
    /// Slot-wide, and deliberately: with children each counts its own requests and php-cgi offers no
    /// way to read those from outside, so the only count that exists is the one this slot has
    /// served. Replacing the slot replaces the group, which is the unit `killpg` can express anyway.
    ///
    /// `served` is the value the caller observed *before* this check, so a concurrent request that
    /// also crossed the threshold does not replace a slot the first one has already replaced — that
    /// would kill a group that has served nothing.
    ///
    /// **The buffered paths call this directly; a streamed response cannot, and does not need to.**
    /// It ends on a reader thread or a pump task, which may not stop a process tree mid-response, so
    /// [`Slot::returned`] sets `recycle_due` instead and [`Self::next_slot_index`] replaces the slot
    /// before lending it out again. Both routes read the same `max_requests` and the same counter, so
    /// a deployment cannot get one behaviour for small responses and another for large ones.
    fn recycle_if_needed(&self, index: usize, served: u64) -> Result<()> {
        let Some(max) = self.max_requests.filter(|max| *max > 0) else {
            return Ok(());
        };
        if served < max {
            return Ok(());
        }
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.served.load(Ordering::Relaxed) >= max {
            // Recycling is a roll of one slot, so it takes the graceful path when it can: a pool at
            // `max_requests` is under load by definition, and a kill-then-bind window there would be a
            // 502 on the next request this very slot is about to serve.
            self.replace_locked(&mut slot, true)?;
        }
        Ok(())
    }

    /// Pick a slot, preferring a live one.
    ///
    /// A slot that died is restarted in place so the pool keeps its size; the
    /// alternative is a pool that silently shrinks under repeated crashes.
    ///
    /// **A slot whose `max_requests` was crossed while a streamed response was ending is replaced
    /// here**, before it is lent out again. That is the earliest safe moment: the flag is set by the
    /// reader thread or the pump task (see [`Slot::returned`]), which cannot stop a process tree
    /// while it is still unwinding a response. The permit for that request has already been released,
    /// so the replacement is not racing the body it was serving.
    fn next_slot_index(&self) -> usize {
        let count = self.slots.len();
        let base = self.cursor.fetch_add(1, Ordering::Relaxed);
        for offset in 0..count {
            let index = (base + offset) % count;
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // **A slot mid-replacement is not handed out**, and it is checked before anything
            // else for the reason the flag exists: the in-place path stops the process before it
            // binds the successor, so a request admitted here would be answered 502 by the
            // application's absence rather than by its failure. The caller then tries the next
            // slot, which is the same thing it does for a slot that died.
            if slot.replacing {
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a slot is being replaced; trying the next one"
                );
                continue;
            }
            // **A predecessor that finished draining is stopped here**, on the admission path, because
            // this is the moment the pool learns that a slot became free — the same moment a retired
            // generation may be killed without truncating a response. A hand-over under continuous
            // traffic reaps itself within one request; one on an idle pool is reaped by the next sweep
            // or by shutdown, and its deadline is what bounds the wait.
            if !slot.retiring.is_empty() {
                self.retire_drained_locked(&mut slot);
            }
            if slot.recycle_due {
                slot.recycle_due = false;
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a slot reached max_requests while relaying; replacing it before it serves again"
                );
                if let Err(err) = self.replace_locked(&mut slot, false) {
                    tracing::warn!(backend = %self.name, %err, "could not recycle a slot");
                    continue;
                }
                return index;
            }
            if slot.is_alive() {
                return index;
            }
            // Give up on restart here rather than in a dispatch path: if this
            // fails the slot is replaced lazily on the next tick.
            tracing::warn!(
                backend = %self.name,
                address = %slot.endpoint,
                "a FastCGI slot died; restarting"
            );
            if let Err(err) = self.replace_locked(&mut slot, false) {
                tracing::warn!(backend = %self.name, %err, "could not restart a slot");
                continue;
            }
            return index;
        }
        // Every slot is gone; the first one will be replaced on the next request.
        0
    }

    /// Send a request through the pool, relaying the body instead of buffering it.
    ///
    /// The same admission, the same slot choice and the same permit accounting as [`Self::request`],
    /// with one difference at the end: when the response does not fit in `buffer` bytes the body is
    /// pumped by a thread of its own into a bounded channel, and the caller gets the header block
    /// immediately.
    ///
    /// # Why the permit is released by the reader thread
    ///
    /// The slot is *still serving this request* while its body is being relayed — a streamed response
    /// has not finished when its head arrives. So the permit has to live until `END_REQUEST`, which
    /// happens on the reader thread. Releasing it at return time would let the pool admit `children`
    /// more requests than there are processes and queue them invisibly inside the backend.
    ///
    /// # The connection goes back, and the request is counted, on that same thread
    ///
    /// A streamed response used to drop both: the client was owned by the reader thread until the
    /// response ended and simply died there, so the next request paid for a reconnect, and `served`
    /// was incremented without anything acting on it, so `max_requests` never recycled a slot that
    /// only served large responses. Both are the buffered arm's two steps, moved to where they
    /// belong — see [`Slot::returned`]. Because a replacement cannot be made from a reader thread,
    /// crossing `max_requests` there only *marks* the slot, and [`Self::next_slot_index`] replaces it
    /// before it is lent out again.
    pub fn request_relayed(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<Delivery> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        permits.enter();
        // Moved into the reader thread when the response is streamed, and dropped here otherwise.
        // Either way it is released exactly once, which is why it is a guard rather than a call.
        let permit = PermitGuard(permits);

        let (endpoint, taken) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Blocking) {
                Some(WarmClient::Blocking(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken)
        };

        let mut client = match taken {
            Some(client) if client.is_reusable() => client,
            _ => Client::connect(&endpoint, Some(self.request_timeout)).map_err(|source| {
                ServerError::Worker {
                    backend: self.name.clone(),
                    source,
                }
            })?,
        };

        let delivery = client
            .request_streaming(request, buffer, relay)
            .map_err(|source| {
                // The slot's connection is mid-response or dead; nothing goes back.
                ServerError::Worker {
                    backend: self.name.clone(),
                    source,
                }
            })?;

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                let served = {
                    let mut slot = self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    slot.clients.push(WarmClient::Blocking(client));
                    slot.served.fetch_add(1, Ordering::Relaxed) + 1
                };
                self.recycle_if_needed(index, served)?;
                Ok(Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let served = Arc::clone(
                    &self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .served,
                );
                let slots = self.shared();
                let max_requests = self.max_requests;
                // **Both the permit and the count are released on the reader thread**, and the
                // connection goes back to the slot: a streamed response ends on that thread, so it
                // is the only place that knows the slot is free again. See [`Slot::returned`].
                let report = crate::relay::spawn_reader(
                    self.name.clone(),
                    client,
                    stream,
                    move |client, stream| {
                        // Only a stream that reached `END_REQUEST` leaves a connection worth
                        // keeping; a truncated or failed one is dropped here, which closes it and
                        // hands the child back.
                        let warm = (stream.is_finished() && client.is_reusable())
                            .then(|| WarmClient::Blocking(client));
                        {
                            let mut slot = slots[index]
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            slot.returned(&served, max_requests, warm);
                        }
                        drop(permit);
                    },
                )
                .map_err(|source| ServerError::Spawn {
                    binary: std::path::PathBuf::from("volucer-relay"),
                    source,
                })?;
                Ok(Delivery::Relayed(report))
            }
        }
    }

    /// [`Self::request_relayed`], without parking the calling thread while the slot's process thinks.
    ///
    /// The awaited twin, and the rules are the blocking one's unchanged: the permit is held until
    /// `END_REQUEST` because the slot is still serving the request while its body is being relayed,
    /// and the connection, the served count and `max_requests` are settled by whatever finishes the
    /// body — see [`Slot::returned`]. The head read and every body chunk are bounded by
    /// `request_timeout_ms`, exactly as the buffered path is.
    ///
    /// What differs is what pumps the body and where the endpoint comes from — see
    /// [`Self::request_async`] for both, and [`crate::backend`]'s `external_relayed_async` for the
    /// same shape on the `external` backend.
    #[cfg(unix)]
    pub async fn request_relayed_async(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<Delivery> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(runtime) = &self.runtime else {
            return Err(ServerError::WrongProtocol {
                backend: self.name.clone(),
            });
        };

        let index = self.next_slot_index();
        let permits = Arc::clone(&self.permits[index]);
        permits.enter_async().await;
        // Moved into the pump task when the response is streamed, and dropped here otherwise.
        // Either way it is released exactly once, which is why it is a guard rather than a call.
        let permit = PermitGuard(permits);

        let (endpoint, taken) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let taken = match slot.take_warm(Mode::Awaited) {
                Some(WarmClient::Awaited(client)) => Some(client),
                _ => None,
            };
            (slot.endpoint.clone(), taken)
        };

        // One retry on a transport error, on the same terms as the blocking path: a slot may have
        // recycled between requests without the address changing, and `php-cgi` closes the
        // connection even when keep-alive was requested. Never on a deadline — see
        // `backend::is_deadline_expired`, which is the same predicate the blocking path consults.
        //
        // The connection is opened by `connect_awaited`, on the pool's runtime — see there for why it
        // cannot be an `await` on this path.
        let mut client = match taken {
            Some(client) if client.is_reusable() => client,
            _ => connect_awaited(runtime, &endpoint, &self.name, self.request_timeout)?,
        };
        let mut attempt = 0;
        // **Bounded, like the buffered exchange.** The head read is where a backend that accepts the
        // request and then says nothing would park this future — and the slot's permit with it — for
        // ever, because the awaited socket has no `SO_RCVTIMEO` to stop it (`prepare_for_async`
        // clears it). The body is bounded per chunk below, for the same reason.
        let delivery = loop {
            match tokio::time::timeout(
                self.request_timeout,
                client.request_streaming(request, buffer, relay),
            )
            .await
            {
                Ok(Ok(delivery)) => break delivery,
                Ok(Err(err))
                    if attempt == 0
                        && retryable(&err)
                        && !crate::backend::is_deadline_expired(&err) =>
                {
                    attempt += 1;
                    client = connect_awaited(runtime, &endpoint, &self.name, self.request_timeout)?;
                }
                Ok(Err(source)) => {
                    // **Named as the deadline it is**, exactly as the blocking path does: the
                    // operator configured `request_timeout_ms`, and a message that says "socket
                    // timeout" sends them looking for a network problem that does not exist.
                    return Err(crate::backend::deadline_or_worker(
                        &self.name,
                        self.request_timeout,
                        source,
                    ));
                }
                Err(_) => {
                    return Err(crate::backend::deadline_expired(
                        &self.name,
                        self.request_timeout,
                    ));
                }
            }
        };

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                let served = {
                    let mut slot = self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    slot.clients.push(WarmClient::Awaited(client));
                    slot.served.fetch_add(1, Ordering::Relaxed) + 1
                };
                self.recycle_if_needed(index, served)?;
                Ok(Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let served = Arc::clone(
                    &self.slots[index]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .served,
                );
                let slots = self.shared();
                let max_requests = self.max_requests;
                let timeout = self.request_timeout;
                let head = stream.head().to_vec();
                let head_duration = stream.head_duration();
                let verdict = crate::relay::Verdict::new();
                // The pump publishes through its own clone of the handles. `Verdict` clones the two
                // `Arc`s and never the answer, so there is one verdict either way.
                let published = verdict.clone();
                let (sender, receiver) = crate::relay::channel();
                let backend = self.name.clone();

                // **A task, not a thread** — the difference between this and
                // `crate::relay::spawn_reader`. The blocking client must be pumped by a thread
                // because `blocking_send` on a runtime worker would consume the thread the receiver
                // needs to drain the channel; an awaited client has no such problem, because
                // `send` is a future. That is the whole of what this path buys on a large response.
                tokio::spawn(async move {
                    let mut stream = stream;
                    let mut failed = false;
                    loop {
                        // **Every chunk is bounded by the same deadline as the head.**
                        // `SO_RCVTIMEO` is cleared on an adopted socket, so without this a backend
                        // that stalls half way through a body would park this task — and the slot's
                        // permit — for ever. A per-chunk budget rather than a whole-body one,
                        // because a large response legitimately takes longer than
                        // `request_timeout_ms`; what the deadline means here is "the backend stopped
                        // answering", which is exactly one read.
                        match tokio::time::timeout(timeout, client.next_chunk(&mut stream)).await {
                            Ok(Ok(Some(chunk))) => {
                                if sender.send(bytes::Bytes::from(chunk)).await.is_err() {
                                    // The client went away: drain rather than abandon, so the
                                    // slot's connection is not left half-read.
                                    while let Ok(Ok(Some(_))) = tokio::time::timeout(
                                        timeout,
                                        client.next_chunk(&mut stream),
                                    )
                                    .await
                                    {}
                                    break;
                                }
                            }
                            Ok(Ok(None)) => break,
                            Ok(Err(err)) => {
                                tracing::warn!(
                                    backend = %backend,
                                    %err,
                                    "a streamed response failed part way through"
                                );
                                failed = true;
                                break;
                            }
                            Err(_) => {
                                tracing::warn!(
                                    backend = %backend,
                                    timeout_ms = timeout.as_millis() as u64,
                                    "a streamed response stalled past `request_timeout_ms`; \
                                     abandoning the connection"
                                );
                                failed = true;
                                break;
                            }
                        }
                    }
                    let complete = stream.is_finished() && !failed;
                    published.publish(stream.stderr(), complete);
                    // **The connection goes back to the slot it came from**, exactly as the
                    // buffered arm above does, so a streamed response does not force the next
                    // request to reconnect. Only when it is genuinely reusable: a truncated or
                    // stalled stream leaves a connection mid-response, and `take_warm`'s `retain`
                    // would drop it there anyway — dropping it here closes the child sooner.
                    let warm = client.is_reusable().then_some(WarmClient::Awaited(client));
                    // The slot serves this request until its last byte, so the count — and
                    // `max_requests`, which the flag defers to the next slot hand-out — are
                    // recorded here and nowhere earlier. The permit follows, last, so a request
                    // admitted in this window cannot see a slot that has not been counted.
                    {
                        let mut slot = slots[index]
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        slot.returned(&served, max_requests, warm);
                    }
                    drop(permit);
                });

                Ok(Delivery::Relayed(crate::relay::Relayed::new(
                    head,
                    receiver,
                    head_duration,
                    verdict,
                )))
            }
        }
    }

    /// Replace the process in a slot, keeping its address.
    ///
    /// A single targeted reset, so it hands over gracefully when it can and reports rather than
    /// returning a reason: the caller of a *sweep* is told why, but `restart` has no report to put it
    /// in and its failure is already visible as a slot that did not change.
    pub fn restart(&self, index: usize) -> Result<()> {
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = self.replace_locked(&mut slot, true);
        // A retiring generation that emptied while this ran is reaped here too, so a `workers.reset`
        // does not leave a predecessor behind until the next request happens to arrive.
        self.retire_drained_locked(&mut slot);
        outcome
    }

    /// [`Self::restart`], in the vocabulary `workers.reset` answers with.
    ///
    /// The same two questions the worker pool's `restart` answers — is there such a slot, and is it
    /// free — plus one of its own: a slot that is *already* being replaced is refused as busy rather
    /// than killed a second time, which would take out the successor that replacement has just
    /// booted.
    ///
    /// **The global index is not this method's business.** `PoolDirectory` rebases it before calling
    /// here, so a refusal is rebased on the way back out; this speaks only in the pool's own numbering.
    pub fn restart_refused(
        &self,
        index: usize,
    ) -> std::result::Result<(), crate::calls::ResetRefusal> {
        let Some(slot) = self.slots.get(index) else {
            return Err(crate::calls::ResetRefusal::NoSuchWorker {
                index,
                workers: self.slots.len(),
            });
        };
        // The permit count is the admission test a request goes through, so it is the honest answer
        // to "is this slot busy" — `children = n` means several requests per address, and the lock
        // alone cannot see them.
        if self.permits[index].in_flight().unwrap_or(1) != 0 {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }
        let mut slot = match slot.try_lock() {
            Ok(slot) => slot,
            Err(_) => return Err(crate::calls::ResetRefusal::Busy { index }),
        };
        if slot.replacing {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }
        match self.replace_locked(&mut slot, true) {
            Ok(()) => {
                self.retire_drained_locked(&mut slot);
                Ok(())
            }
            Err(err) => Err(crate::calls::ResetRefusal::Failed {
                index,
                reason: err.to_string(),
            }),
        }
    }

    /// One entry per slot, as `workers.list` describes it.
    ///
    /// The same shape a `WorkerPool` reports, so one route and one command serve both, and the
    /// figures are the ones this pool actually has:
    ///
    /// - `pid` is the **master's**, which is the process an operator kills by hand and the one whose
    ///   replacement is what "did the deploy land" means. The children are that master's business, and
    ///   `php-cgi` offers no way to enumerate them from outside.
    /// - `served` is slot-wide for the same reason the recycle counter is: each child counts its own
    ///   requests and nothing reads those from outside.
    /// - `idle` is the permit count, which is the same number admission uses — `children = n` means
    ///   several requests per address, so "the lock is free" would be a lie.
    /// - `runtime` names the driver rather than a version: a FastCGI process speaks no handshake, so
    ///   there is nothing to ask, and printing `php-cgi` is the honest answer.
    /// - `boot_id` is `0`. It means "which master did this child fork from", and a `spawn_cgi` slot has
    ///   no such notion — the placeholder is the same value an SDK that cannot report one gives,
    ///   which is already documented as unknown.
    pub fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        self.slots
            .iter()
            .enumerate()
            .map(|(slot, locked)| match locked.try_lock() {
                Ok(locked) => crate::calls::WorkerStatus {
                    backend: self.name.clone(),
                    index: slot,
                    slot,
                    pid: locked.child.id(),
                    idle: self.permits[slot].in_flight() == Some(0) && !locked.replacing,
                    served: locked.served.load(Ordering::Relaxed),
                    memory_bytes: 0,
                    runtime: self.driver.as_str().to_string(),
                    boot_id: 0,
                },
                // The lock is held for bookkeeping only, so this is a slot whose answer is not
                // observable at this instant — reported as busy with no counters, which is the same
                // conservative answer `SlotPermits::in_flight` gives a sweep. A blocking lock here
                // would wait for a boot (`replace_locked` holds it across stop-and-spawn), which a
                // status read must never do.
                Err(_) => crate::calls::WorkerStatus {
                    backend: self.name.clone(),
                    index: slot,
                    slot,
                    pid: 0,
                    idle: false,
                    served: 0,
                    memory_bytes: 0,
                    runtime: self.driver.as_str().to_string(),
                    boot_id: 0,
                },
            })
            .collect()
    }

    /// Replace every slot's process that is not serving a request, and report what was left.
    ///
    /// The FastCGI half of a rolling restart of application code. It is the same shape as
    /// [`WorkerPool::respawn_idle`](crate::WorkerPool::respawn_idle) and deliberately the same
    /// conservative test: a slot is skipped unless it is *known* idle, because replacing one
    /// mid-request truncates the response and looks, from the client, like an application bug.
    ///
    /// # What "idle" means here, and why it is two conditions
    ///
    /// A slot's concurrency is `children` (or `concurrency`), so "the slot lock is free" is not
    /// enough: with a preforked master the lock is only held for bookkeeping and *several*
    /// requests may be in flight against one address. [`SlotPermits`] is where that is counted, so
    /// a slot is idle when its permit count is zero **and** its lock is uncontended. Both are read
    /// with `try_lock`, so a sweep never waits for a request to finish; either one failing is a
    /// skip.
    ///
    /// # The address is the reason this stops the old process first
    ///
    /// [`CgiPool::replace_locked`] already explains it: a slot keeps its address, and a port can
    /// only be bound once. Nothing about a sweep changes that, so a sweep is not "boot the new one
    /// beside the old one" — it is "stop, then boot", on the same address, one slot at a time.
    pub fn respawn_idle(&self) -> RespawnReport {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to the slots a selector names.
    ///
    /// `respawn_idle` above is this with [`RespawnSelector::all`], for the reason the worker pool's
    /// twin gives: one implementation of "which slots were asked for" and of "what is idle", reached
    /// by every trigger.
    ///
    /// A slot outside the selection is **skipped before either probe**, so a targeted sweep does not
    /// even read the permit count of a slot it will not touch — the probes are cheap but they are not
    /// free, and a slot nobody asked about must not appear in the report at all.
    pub fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> RespawnReport {
        let mut report = RespawnReport::new(self.name.clone());
        if !selector.selects(&self.name, None) {
            return report;
        }
        for index in 0..self.slots.len() {
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            // Both probes first, and neither waits: a request that is starting right now has
            // already taken a permit, so the window between this check and the replacement below
            // is a window in which the slot has been counted as idle and nothing else can have
            // claimed it — `replace_locked` holds the slot lock across the whole stop-and-spawn,
            // and a request needs that lock to take a connection.
            if self.permits[index].in_flight().unwrap_or(1) != 0 {
                report.skipped_busy.push(index);
                continue;
            }
            // **The memory bound is applied before the slot lock is taken**, and that ordering is the
            // whole reason it moved here: a budget computed while this sweep already holds a slot would
            // see its own lock held and count it as draining, which is a sweep that always thinks the
            // pool is busy. `overlap_slots = 1` therefore means "at most one slot is mid-hand-over",
            // this one included.
            if !self.overlap_has_room() {
                report.skipped_busy.push(index);
                continue;
            }
            let mut slot = match self.slots[index].try_lock() {
                Ok(slot) => slot,
                Err(_) => {
                    report.skipped_busy.push(index);
                    continue;
                }
            };
            // **Someone else is already replacing this slot**, so this pass must not touch it: the
            // kill below would take out a successor another caller has just booted. Reported
            // rather than retried, because the honest advice is "sweep again", and the flag is what
            // says so.
            // **Counted against `overlap_slots` before anything is booted**, so the peak is the bound
            // rather than the width of the pool. A slot already draining a predecessor is finished by
            // a later pass; the next one waits here until at least one drain has completed below.
            if slot.replacing {
                report.skipped_replacing.push(index);
                continue;
            }
            match self.replace_locked(&mut slot, true) {
                Ok(()) => report.replaced.push(index),
                Err(err) => {
                    tracing::error!(
                        backend = %self.name,
                        slot = index,
                        %err,
                        "could not replace a FastCGI slot during a rolling restart; the next \
                         request through this slot will retry"
                    );
                    report.failed.push(index);
                }
            }
            // Retired after the replacement, so a slot that has just handed over and is already idle
            // is stopped in this pass rather than on some later request — which is what keeps
            // `overlap_slots = 1` from meaning "wait for traffic to arrive before the next slot".
            self.retire_drained_locked(&mut slot);
        }
        report
    }

    /// How many slots are still draining a predecessor, which is what `overlap_slots` bounds.
    ///
    /// `try_lock`, and a contended slot counts as draining: a slot lock is held across a swap and boot,
    /// so "mid-hand-over" is exactly what a contended slot is. **Called only from outside a slot's
    /// lock** — a sweep that asked this while holding one would count itself and see the pool as busy.
    fn draining_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| match slot.try_lock() {
                Ok(slot) => !slot.retiring.is_empty(),
                Err(_) => true,
            })
            .count()
    }

    /// Whether another slot may begin a hand-over without exceeding `overlap_slots`.
    ///
    /// One less than the bound, because the slot about to be handed over is not yet draining and will
    /// occupy one: with `overlap_slots = 1` this is `draining == 0`, which is the one-at-a-time rule
    /// stated positively.
    fn overlap_has_room(&self) -> bool {
        self.draining_slots() < self.overlap_slots
    }

    /// Replace a locked slot's process **without a window in which its address has no listener**.
    ///
    /// Three phases, and the order is the whole feature:
    ///
    /// 1. **Boot the successor at a new address.** `php-cgi` binds its own listener and has no
    ///    inherited-socket path and no `SO_REUSEPORT`, so two masters cannot share one address — the
    ///    successor gets generation `n + 1` (`{prefix}.{index}.g{n}.sock`, or a fresh TCP port) and
    ///    binds it while the predecessor keeps serving. A successor that cannot boot leaves the
    ///    predecessor untouched and returns its error: nothing is lost, and the pool is exactly as it
    ///    was.
    /// 2. **Swap under the slot's lock.** `slot.endpoint` becomes the successor's, so every request
    ///    admitted from now on is dialled there; the predecessor moves to `retiring`, where no new
    ///    request may reach it.
    /// 3. **Retire the predecessor when its requests finish.** The kill is deferred to
    ///    [`Self::retire_drained`], which runs on the next admission, the next sweep and at shutdown —
    ///    so a draining master is never left behind, and is never killed while a request it forked is
    ///    still reading.
    ///
    /// **Why the predecessor must be killed at all**, rather than simply abandoned to its warm
    /// connections: `php-cgi`'s master forks a replacement child whenever one exits, so a group nobody
    /// signals lives for ever. `killpg` is what makes the OPcache segment go away, which is the point
    /// of a deploy.
    ///
    /// The stop-then-bind order this replaces was correct and is still the **fallback**: with no second
    /// address to give (a TCP pool with no free port, or an operator-fixed name), `graceful` is false
    /// and the old kill-then-boot sequence runs with the slot marked [`Slot::replacing`] so no request
    /// is admitted to it in the gap.
    fn replace_locked(&self, slot: &mut Slot, graceful: bool) -> Result<()> {
        if graceful {
            if let Some(outcome) = self.graceful_swap(slot)? {
                return Ok(outcome);
            }
        }
        self.replace_in_place(slot)
    }

    /// Phase 1 and 2 of [`Self::replace_locked`]: boot beside, then swap.
    ///
    /// `Ok(None)` when there is no second address to give — the caller then falls back to
    /// [`Self::replace_in_place`]. `Ok(Some(()))` after a successful swap. `Err` when the successor
    /// could not be booted, in which case **the predecessor is still serving and still bound**.
    fn graceful_swap(&self, slot: &mut Slot) -> Result<Option<()>> {
        // **Refused while a predecessor is still draining**, because two successors would mean three
        // listeners for one slot's traffic and a second `retiring` entry whose deadline is not the one
        // the operator configured. The sweep reports it as skipped and the next pass, once the first
        // drain has finished, completes the roll — the same shape `attach`'s hand-over uses.
        if !slot.retiring.is_empty() {
            return Err(ServerError::Misconfigured {
                backend: self.name.clone(),
                reason: "this slot still has a previous generation draining; sweep again once it \
                         has finished"
                    .to_string(),
            });
        }

        let next = slot.generation + 1;
        let address = match &self.address_prefix {
            // A socket or pipe pool: the successor's name is a pure function of the generation, which is
            // why this works on Linux, macOS and Windows alike — a path is free to version, a port is
            // not (see `docs/14-DEPLOYING.md` on why `SO_REUSEADDR` is not a substitute).
            Some(prefix) => versioned_address(prefix, slot.index, next),
            // A TCP pool: a fresh port, taken from **above the pool's own range** so a successor never
            // steals a port a later slot of this pool was configured to use. The current port stays
            // bound by the predecessor, which is what makes this an overlap rather than a race.
            None => {
                let index = slot.index;
                let current = match slot.address() {
                    SlotAddress::Port(port) => port,
                    // A `Socket`/`Pipe` with no prefix is a slot built by hand; no second address can
                    // be invented for it, so the caller takes the in-place path.
                    _ => return Ok(None),
                };
                let above = self
                    .base_port
                    .saturating_add(self.permits.len() as u16)
                    .max(current.saturating_add(1));
                match self.free_port_from(above) {
                    Some(port) => SlotAddress::Port(port),
                    // No free port above the slot's own: fall back rather than fail, and the report
                    // says the roll was not graceful.
                    None => {
                        tracing::warn!(
                            backend = %self.name,
                            slot = index,
                            "no free port above {current} for a successor; this slot is replaced \
                             in place, which briefly leaves its address unserved"
                        );
                        return Ok(None);
                    }
                }
            }
        };

        let successor = match self.spawn_slot(&address) {
            Ok(successor) => successor,
            // **The predecessor is untouched.** This is the property that makes an overlap worth its
            // memory: a successor that cannot boot costs nothing but the attempt, where the in-place
            // path would have stopped a working process first.
            Err(err) => {
                tracing::warn!(
                    backend = %self.name,
                    slot = slot.index,
                    address = %address.bind_argument(&self.bind_host, self.driver),
                    %err,
                    "a successor could not boot; this slot keeps serving its current generation"
                );
                return Err(err);
            }
        };

        // Phase 2: the swap. Everything about the predecessor that must survive — its process, its
        // address and the deadline its drain is bounded by — moves into `retiring`; the successor
        // becomes the slot. The permit count is *not* reset: a request admitted to the predecessor a
        // moment ago is still counted, which is exactly what defers the kill until it finishes.
        slot.retiring.push(RetiredGeneration {
            child: std::mem::replace(&mut slot.child, successor.child),
            endpoint: std::mem::replace(&mut slot.endpoint, successor.endpoint),
            deadline: std::time::Instant::now() + self.drain_timeout,
        });
        slot.generation = next;
        slot.served = successor.served;
        // Any warm connection belongs to the predecessor now, so it must not be used for a request the
        // successor is about to serve.
        slot.clients.clear();
        tracing::info!(
            backend = %self.name,
            slot = slot.index,
            generation = next,
            address = %slot.endpoint,
            "a successor is listening; the previous generation is draining"
        );
        Ok(Some(()))
    }

    /// The fallback: stop, wait, then bind the same address again.
    ///
    /// The sequence this pool used before generations existed, and still the correct one when no
    /// second address is available. **The old process is stopped before the replacement is spawned,
    /// and that order is not negotiable** — `php-cgi` that loses the bind exits with status 255, which
    /// surfaces as `StartupExited` on the request path. macOS refuses the second bind outright, and
    /// the platforms that *appear* to allow it allow it by sharing the port (Windows `SO_REUSEADDR`
    /// lets a second process take a listening port; measured, every connection still reached the
    /// first). So this path has a real gap, which [`Slot::replacing`] covers by keeping the request
    /// path away from it.
    fn replace_in_place(&self, slot: &mut Slot) -> Result<()> {
        let address = slot.address();
        slot.replacing = true;
        let _ = crate::lifecycle::kill(&mut slot.child);
        let _ = slot.child.wait();

        match self.spawn_slot(&address) {
            Ok(replacement) => {
                // The generation is unchanged on purpose: the successor took the same name, so it is
                // the same generation of the address as far as anything observing it is concerned.
                let generation = slot.generation;
                *slot = replacement;
                slot.generation = generation;
                Ok(())
            }
            Err(err) => {
                // The slot is left with no process. It is *not* marked: the next request through it
                // repairs it through this same function, and a slot that refused to be lent out while
                // dead would make a broken application a permanently shrunken pool.
                slot.replacing = false;
                Err(err)
            }
        }
    }

    /// Kill and unlink every retiring generation whose drain has finished.
    ///
    /// Called from every place that can observe a slot becoming free — the sweep, the next admission,
    /// the janitor below, and shutdown — because a drain ends when the last request finishes, which is
    /// something those paths already learn. A generation is done when its permit count is zero (no
    /// request it forked is still in flight) or when its deadline has passed; the deadline is what keeps
    /// a wedged request from holding a dead master's memory for ever.
    ///
    /// **Why a janitor is still needed on top of the paths above.** A hand-over that completes while the
    /// pool is idle has no next admission to notice it, and a deploy on a quiet host is exactly that
    /// case: the predecessor would keep its process — and its OPcache segment — until traffic arrived or
    /// the process exited. The janitor is the one caller that does not need a request to be happening.
    fn retire_drained_locked(&self, slot: &mut Slot) -> usize {
        if slot.retiring.is_empty() {
            return 0;
        }
        // **The slot's count, not the generation's**, and that is the conservative direction: a request
        // admitted to the successor after the swap also counts, so the predecessor may be kept a little
        // longer than strictly necessary. Being late costs memory; being early truncates a response.
        let idle = self.permits[slot.index as usize].in_flight() == Some(0);
        let now = std::time::Instant::now();
        let mut retired = 0;
        slot.retiring.retain_mut(|generation| {
            if !idle && now < generation.deadline {
                return true;
            }
            // Killed by group, so the master's children go with it — the same rule `shutdown` and
            // `terminate` follow.
            let _ = crate::lifecycle::kill(&mut generation.child);
            let _ = generation.child.wait();
            if let Some(path) = generation.endpoint.unix_path() {
                if let Err(err) = std::fs::remove_file(path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(
                            backend = %self.name,
                            path = %path.display(),
                            %err,
                            "could not unlink a retired generation's socket"
                        );
                    }
                }
            }
            retired += 1;
            // Reported with the reason it went, because "drained" and "timed out" are different facts:
            // the first is a roll that finished, the second is a request that outlived its deadline.
            if idle {
                tracing::info!(
                    backend = %self.name,
                    slot = slot.index,
                    "a retired generation finished draining and was stopped"
                );
            } else {
                tracing::warn!(
                    backend = %self.name,
                    slot = slot.index,
                    "a retired generation passed its drain deadline with a request still in flight \
                     and was killed; that request will fail"
                );
            }
            false
        });
        retired
    }

    /// The first free port at or above `from`, or `None` when the range is exhausted.
    ///
    /// A linear probe, for the reason the start-up allocator is serial: `port_is_free` is a
    /// probe-then-bind, so two threads probing at once would be told the same port is free.
    fn free_port_from(&self, from: u16) -> Option<u16> {
        let mut port = from;
        loop {
            if port_is_free(&self.bind_host, port) {
                return Some(port);
            }
            port = port.checked_add(1)?;
        }
    }

    /// Retire drained generations on a timer, so a hand-over on an idle pool finishes on its own.
    ///
    /// **A thread per pool, not a task per generation**, and not a wake-up per slot: the question is a
    /// property of the pool ("is anything waiting to be reaped"), the check is a `try_lock` per slot, and
    /// a roll is rare enough that a 20 ms poll costs nothing measurable. The alternative — a timer per
    /// hand-over — would have to be cancelled when a slot is swept again, which is one more piece of
    /// state that can go wrong.
    ///
    /// Separate from [`Self::start`] because a janitor needs a `'static` handle and `&self` cannot give
    /// one; production builds the pool behind an `Arc` and calls this straight after, so the two are one
    /// line at the one site that matters. A pool nobody watches still reaps — on its next admission, its
    /// next sweep and at shutdown — so a missed call costs promptness, not correctness.
    pub fn watch(self: &Arc<Self>) {
        let pool = Arc::clone(self);
        let stopped = Arc::clone(&self.janitor_stopped);
        let name = self.name.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("cgi-drain-{name}"))
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                    for slot in pool.slots.iter() {
                        // `try_lock` only: a slot serving a request is busy by definition, and its
                        // generation is not ready to be reaped anyway.
                        if let Ok(mut slot) = slot.try_lock() {
                            if !slot.retiring.is_empty() {
                                pool.retire_drained_locked(&mut slot);
                            }
                        }
                    }
                }
            });
        if let Err(err) = spawned {
            // Not fatal: the admission path and the sweep still reap, so a deployment that could not
            // start this thread leaks a draining master until its next request rather than for ever.
            tracing::warn!(
                backend = %name,
                %err,
                "could not start the retiring-generation janitor; drained generations will be reaped \
                 on the next request instead"
            );
        }
    }

    /// Stop every slot, waiting for it to exit.
    ///
    /// `&mut self` because stopping means retiring the slot list, and only the owner
    /// may do that. Nothing on the request path needs it: the server drops the
    /// pool, and `Drop` calls this.
    ///
    /// **A relay still pumping a body keeps its handle to the old list**, and that is deliberate:
    /// waiting for a body to finish would hang a shutdown on a slow client. The processes are killed
    /// here either way, and the pool then publishes an empty list — so a relay that ends afterwards
    /// puts its connection back into a list nobody serves from, and a request against a stopped pool
    /// is refused as `NoWorker` rather than by a slot whose process is gone.
    pub fn shutdown(&mut self) {
        // Asked to stop first, so the janitor is not holding a slot lock when the reaping below starts.
        self.janitor_stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        for slot in self.slots.iter() {
            let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = crate::lifecycle::kill(&mut slot.child);
            let _ = slot.child.wait();
            // **Every retiring generation goes too.** A predecessor kept alive for a request that has
            // not finished is still a process this pool started, and a shutdown that reaped only the
            // current generation would leak one tree per slot — the same accumulation the `SIGTERM`
            // handling exists to prevent. Its in-flight request is abandoned here for the reason the
            // shutdown as a whole abandons them: the drain deadline has been reached.
            for generation in slot.retiring.drain(..) {
                let mut child = generation.child;
                let _ = crate::lifecycle::kill(&mut child);
                let _ = child.wait();
                if let Some(path) = generation.endpoint.unix_path() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        self.slots = Arc::new(Vec::new());
        // `php-cgi` unlinks a stale path before binding, so a leftover socket is
        // not fatal — but a stopped pool should not leave litter behind, and on
        // Linux an unlinked file is what releases the name for the next run.
        for path in self.socket_paths.drain(..) {
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        backend = %self.name,
                        path = %path.display(),
                        %err,
                        "could not remove a unix socket"
                    );
                }
            }
        }
    }

    /// How many requests each slot is serving right now, in slot order.
    ///
    /// The count is the one admission uses — both paths, one number — so a test can assert that a
    /// request was *admitted* rather than infer it from how long something took. `None` for a slot
    /// whose bookkeeping lock is held at this instant, which is the same answer
    /// [`SlotPermits::in_flight`] gives to a rolling restart.
    ///
    /// **The permit count, not the number of sockets.** A request that is waiting to be admitted is
    /// absent from it, which is the whole distinction a "the two paths share one limit" test needs.
    pub fn in_flight(&self) -> Vec<Option<usize>> {
        self.permits
            .iter()
            .map(|permits| permits.in_flight())
            .collect()
    }

    /// The ports in use, for diagnostics. Unix-socket and pipe slots are not
    /// represented: they hold no port.
    pub fn ports(&self) -> Vec<u16> {
        self.locked_slots()
            .iter()
            .filter_map(|slot| match &slot.endpoint {
                Endpoint::Tcp(spec) => spec
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse::<u16>().ok()),
                #[cfg(windows)]
                Endpoint::Pipe(_) => None,
                #[cfg(unix)]
                Endpoint::Unix(_) => None,
            })
            .collect()
    }

    /// Every slot's address, in slot order, for diagnostics and tests.
    pub fn endpoints(&self) -> Vec<String> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.endpoint.to_string())
            .collect()
    }

    /// The unix socket paths this pool bound.
    pub fn socket_paths(&self) -> &[PathBuf] {
        &self.socket_paths
    }

    /// The process ids of the slots, for diagnostics and tests.
    pub fn pids(&self) -> Vec<u32> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.child.id())
            .collect()
    }

    /// Every slot, locked in turn, for a read that does not span a request.
    fn locked_slots(&self) -> Vec<std::sync::MutexGuard<'_, Slot>> {
        self.slots
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
            .collect()
    }
}

impl Drop for CgiPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Turn a configured worker count into an actual count.
///
/// `0` is documented as "one per logical CPU", matching the example
/// configuration and php-fpm's own `pm.start_servers` convention.
///
/// Shared with the worker pool, so both pool kinds interpret `workers = 0` the
/// same way.
pub(crate) fn worker_count(configured: u32) -> u32 {
    if configured > 0 {
        return configured;
    }
    std::thread::available_parallelism()
        .map(|count| count.get() as u32)
        .unwrap_or(1)
}

/// Whether a port can be bound right now.
fn port_is_free(host: &str, port: u16) -> bool {
    TcpListener::bind((host, port)).is_ok()
}

/// Wait for a slot to accept connections.
///
/// Connects through the slot's own endpoint, so this works the same whether the
/// slot bound a port or a unix socket — and it is the only startup probe that
/// proves the *client* can reach the address, rather than that something is
/// listening somewhere.
///
/// **A connect that succeeds is not yet proof that *our* child is the one listening.** See
/// [`SETTLE_AFTER_CONNECT`] for the failure this guards: a foreign listener on the same address,
/// a healthy-looking slot, and a 502 on the first real request. A successful connect is therefore
/// followed by one settle, and then the child itself is asked whether it survived — which is the
/// only evidence that distinguishes "our backend is up" from "somebody else is on our port".
fn wait_until_listening(slot: &mut Slot, binary: &Path, timeout: Duration) -> Result<()> {
    wait_until_listening_with(slot, binary, timeout, &mut |_| {
        std::thread::sleep(SETTLE_AFTER_CONNECT)
    })
}

/// The same probe, with the settle injected.
///
/// Exists so the guard can be **falsified** rather than merely exercised. A test that raced a real
/// child against a real clock would pass whether or not the guard ran — the child would usually
/// still be alive 10 ms after a successful connect — which is the "a test that cannot fail on the
/// machine it runs on is not evidence" defect this file keeps recording. Taking the
/// settle as a closure lets a test make the child exit *inside* the window, deterministically.
fn wait_until_listening_with(
    slot: &mut Slot,
    binary: &Path,
    timeout: Duration,
    settle: &mut dyn FnMut(&mut Child),
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match slot.child.try_wait() {
            Ok(Some(status)) => {
                return Err(ServerError::StartupExited {
                    binary: binary.to_path_buf(),
                    status: status.to_string(),
                    hint: Hint::default(),
                })
            }
            Ok(None) => {}
            Err(source) => return Err(ServerError::Io(source)),
        }
        if slot
            .endpoint
            .connect(Some(Duration::from_millis(250)))
            .is_ok()
        {
            // The settle: long enough for a child whose bind lost the race to exit, and no
            // longer, because that is the only thing it is waiting for.
            settle(&mut slot.child);
            match slot.child.try_wait() {
                // Still running, so the listener we just reached is ours.
                Ok(None) => return Ok(()),
                // It exited between the connect and now: it never held the port, so the
                // address belongs to somebody else. Reported as the bind failure it is, which
                // is the one error the caller retries on a fresh port.
                Ok(Some(status)) => {
                    tracing::debug!(
                        binary = %binary.display(),
                        address = %slot.endpoint,
                        %status,
                        "the slot exited just after its address answered; the listener was \
                         somebody else's"
                    );
                    return Err(ServerError::StartupExited {
                        binary: binary.to_path_buf(),
                        status: status.to_string(),
                        hint: Hint::default(),
                    });
                }
                Err(source) => return Err(ServerError::Io(source)),
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(ServerError::StartupTimeout {
        binary: binary.to_path_buf(),
        address: slot.endpoint.to_string(),
        timeout,
        hint: Hint::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialise the unit tests in this module that need a loopback port.
    ///
    /// The same reasoning as `tests/common::serial`, which the integration tests use, applied one
    /// layer down: `port_is_free_reports_the_truth` releases an ephemeral port and then asserts it
    /// can be bound again, and "can I bind this port" is a fact about the whole machine, not about
    /// this test. Fifteen other tests in this workspace bind ephemeral ports while it runs, so the
    /// assertion was racing them for a port number the OS had just handed back. It failed only on
    /// macos-latest, where the released port sits in the ephemeral range that the next `bind(0)`
    /// picks from first, which is why it looked platform-specific rather than like a race.
    fn port_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn zero_workers_means_the_available_parallelism() {
        assert!(worker_count(0) >= 1);
        assert_eq!(worker_count(4), 4);
        assert_eq!(worker_count(1), 1);
    }

    /// `{concurrency}` becomes the *resolved* number in the argv the pool is about to spawn.
    ///
    /// Asserted on the `Command` the pool builds rather than on the configuration string, because
    /// the substitution is the thing that can be wrong: a `replace` on the wrong token, or the
    /// configured `0` instead of the resolved `1`, both leave a file that looks correct and a
    /// program that starts no workers. `get_args` is the same argv `spawn_slot` hands the OS.
    #[test]
    fn a_command_substitutes_the_resolved_concurrency() {
        let program = if cfg!(windows) { "cmd" } else { "true" };
        let mut config = SpawnCgiConfig {
            binary: None,
            command: Some(format!(
                "{program} --workers {{concurrency}} --bind {{address}}"
            )),
            workers: 2,
            bind_host: "127.0.0.1".to_string(),
            base_port: 19_001,
            socket: None,
            max_requests: None,
            request_timeout: None,
            children: 0,
            concurrency: 4,
            working_dir: None,
            env: Default::default(),
            legacy_capacity: None,
            services: Vec::new(),
            overlap_slots: None,
            drain_timeout: None,
            strip_headers: Vec::new(),
        };

        let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
        let args: Vec<String> = launch
            .command("127.0.0.1:19001")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--workers".to_string(),
                "4".to_string(),
                "--bind".to_string(),
                "127.0.0.1:19001".to_string()
            ],
            "both placeholders are replaced, and neither survives into the argv"
        );

        // `concurrency = 0` means one. Passing the configured value through would hand the
        // program `--workers 0`, which starts nothing, while the pool holds one permit for it.
        config.concurrency = 0;
        let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
        let args: Vec<String> = launch
            .command("127.0.0.1:19001")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args[1], "1",
            "zero means one, so that is what the program is told: {args:?}"
        );
    }

    /// A placeholder the pool does not substitute is left exactly as written.
    ///
    /// `-DKEY={value}` is a legal argument for a program that takes one, so the substitution must
    /// not be a general "replace every brace" pass. Only the named tokens move; anything else
    /// reaches the program intact, which is what makes adding a placeholder safe for the
    /// deployments that already work.
    #[test]
    fn an_unknown_placeholder_is_left_alone() {
        let program = if cfg!(windows) { "cmd" } else { "true" };
        let config = SpawnCgiConfig {
            binary: None,
            command: Some(format!("{program} --define={{a:1}} --bind {{address}}")),
            workers: 1,
            bind_host: "127.0.0.1".to_string(),
            base_port: 19_001,
            socket: None,
            max_requests: None,
            request_timeout: None,
            children: 0,
            concurrency: 2,
            working_dir: None,
            env: Default::default(),
            legacy_capacity: None,
            services: Vec::new(),
            overlap_slots: None,
            drain_timeout: None,
            strip_headers: Vec::new(),
        };

        let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
        let args: Vec<String> = launch
            .command("127.0.0.1:19001")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args[0], "--define={a:1}",
            "an unrelated brace pair is untouched: {args:?}"
        );
        assert_eq!(
            args[2], "127.0.0.1:19001",
            "the address is still substituted: {args:?}"
        );
    }

    #[test]
    fn a_slot_address_knows_how_to_bind_and_how_to_connect() {
        let port = SlotAddress::Port(19_001);
        assert_eq!(
            port.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
            "127.0.0.1:19001"
        );
        assert_eq!(
            port.bind_argument("127.0.0.1", SpawnDriver::Command),
            "127.0.0.1:19001",
            "a TCP address is spelled the same way for both drivers"
        );
        assert_eq!(
            port.endpoint("127.0.0.1", "test")
                .expect("a port is always an endpoint"),
            Endpoint::Tcp("127.0.0.1:19001".to_string())
        );

        let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
        assert_eq!(
            socket.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
            "/run/volucer/cgi.0.sock",
            "php-cgi takes a bare path for a unix socket, not the `unix:` prefix"
        );
        assert_eq!(
            socket.bind_argument("127.0.0.1", SpawnDriver::Command),
            "unix:/run/volucer/cgi.0.sock",
            "a configured command is handed the `unix:` form, the same spelling \
             VOLUCER_FCGI_ADDRESS carries"
        );
    }

    /// Where unix sockets exist they resolve to a `Unix` endpoint; where they do
    /// not, the same input is an error rather than a silent fallback to TCP.
    #[cfg(unix)]
    #[test]
    fn a_unix_slot_address_resolves_to_a_unix_endpoint() {
        let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
        assert_eq!(
            socket
                .endpoint("127.0.0.1", "test")
                .expect("unix sockets exist here"),
            Endpoint::Unix("/run/volucer/cgi.0.sock".to_string())
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn a_unix_slot_address_is_refused_where_the_platform_has_none() {
        let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
        let err = socket
            .endpoint("127.0.0.1", "test")
            .expect_err("a unix socket cannot be reached here");
        assert!(err.to_string().contains("cannot be a unix socket"), "{err}");
    }

    /// A Windows pipe slot hands `php-cgi` the bare pipe name and connects to it.
    #[cfg(windows)]
    #[test]
    fn a_pipe_slot_address_binds_and_connects_by_name() {
        let pipe = SlotAddress::Pipe(PathBuf::from(r"\\.\pipe\volucer-cgi.0"));
        assert_eq!(
            pipe.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
            r"\\.\pipe\volucer-cgi.0",
            "php-cgi takes the pipe name verbatim, not `host:port`"
        );
        assert_eq!(
            pipe.endpoint("127.0.0.1", "test")
                .expect("a pipe is always an endpoint"),
            Endpoint::Pipe(r"\\.\pipe\volucer-cgi.0".to_string())
        );
        // And the round trip has to come back to the same place, or a recycled slot
        // would bind a differently named pipe.
        assert!(matches!(
            slot_address_of(&pipe.endpoint("127.0.0.1", "test").unwrap()),
            SlotAddress::Pipe(_)
        ));
    }

    #[test]
    fn a_slot_address_round_trips_through_an_endpoint() {
        // `slot_address_of` recovers the bind address from a live endpoint, which
        // is how recycling and restart bind the same place again. If that
        // reconstruction drifts, a recycled slot silently moves.
        let port = SlotAddress::Port(19_444);
        let endpoint = port
            .endpoint("127.0.0.1", "test")
            .expect("a port is always reachable");
        match slot_address_of(&endpoint) {
            SlotAddress::Port(recovered) => assert_eq!(recovered, 19_444),
            SlotAddress::Socket(path) => panic!("expected a port, got {path:?}"),
            #[cfg(windows)]
            SlotAddress::Pipe(name) => panic!("expected a port, got pipe {name:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_slot_address_round_trips_through_an_endpoint() {
        let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.3.sock"));
        let endpoint = socket
            .endpoint("127.0.0.1", "test")
            .expect("unix sockets exist here");
        match slot_address_of(&endpoint) {
            SlotAddress::Socket(recovered) => {
                assert_eq!(recovered, PathBuf::from("/run/volucer/cgi.3.sock"));
            }
            SlotAddress::Port(port) => panic!("expected a socket, got port {port}"),
            #[cfg(windows)]
            SlotAddress::Pipe(name) => panic!("expected a socket, got pipe {name:?}"),
        }
    }

    #[test]
    fn port_is_free_reports_the_truth() {
        let _serial = port_lock();

        // The "held" half is asserted first and is the one that matters: it is what the startup
        // path uses to decide a port is taken. The "released" half proves the predicate is not
        // simply always false.
        //
        // **The released half has to retry, and the mutex cannot help it.** `port_lock` only
        // serialises this binary; the workspace's integration tests run as *separate processes* and
        // bind ephemeral ports concurrently, so any of them can take the port in the window
        // between `drop(listener)` and the check. On macos-latest that window is unusually wide
        // because the kernel hands the just-released port out first, which is why the failure
        // looked platform-specific. Retrying here is not hiding a product bug: the property under
        // test is "the predicate answers honestly about *some* free port", and a port stolen by
        // another process is the environment changing, not the predicate lying. The "held" half is
        // still asserted on every attempt, and exhausting the attempts is a real failure.
        for attempt in 1..=10 {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
            let port = listener.local_addr().unwrap().port();
            assert!(!port_is_free("127.0.0.1", port), "the port is held");
            drop(listener);
            if port_is_free("127.0.0.1", port) {
                return;
            }
            assert!(
                attempt < 10,
                "port_is_free called {port} taken on all 10 attempts after releasing it"
            );
        }
    }

    /// The startup probe must not mistake *somebody else's* listener for its own child.
    ///
    /// **This is the falsification of the guard, not a test of the happy path.** The defect it
    /// pins: a slot's port is freed by a probe and bound by `php-cgi` a moment later, so another
    /// process can be on it. A connect then succeeds, the slot is recorded as healthy, and the
    /// first real request comes back a 502 — which is what `Test (windows-latest)` reported in
    /// run 39829499236.
    ///
    /// The settle is injected so the child can be made to exit *inside* the window,
    /// deterministically. With the guard removed this test fails, because the slot is reported
    /// healthy; with it, the exit is seen and the error is the one the caller retries on.
    #[test]
    fn a_listener_that_is_not_ours_is_not_mistaken_for_a_started_slot() {
        let _serial = port_lock();

        // A stand-in for the foreign process: something listening on the port that is not the
        // child, and that will never answer a FastCGI record.
        let squatter = TcpListener::bind("127.0.0.1:0").expect("bind the squatted port");
        let port = squatter.local_addr().expect("address").port();

        // A child that has already ended, which is exactly the state a `php-cgi` that lost the
        // bind is in.
        let child = if cfg!(windows) {
            Command::new("cmd")
                .args(["/C", "exit", "3"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        } else {
            Command::new("true").spawn()
        }
        .expect("spawn a child that exits immediately");

        let mut slot = Slot {
            child,
            // A TCP endpoint names no slot in its address, and `slot_index_of` answers 0 for it — which
            // is what this test wants: it never replaces this slot, it only waits on the child.
            index: 0,
            endpoint: Endpoint::Tcp(format!("127.0.0.1:{port}")),
            served: Arc::new(AtomicU64::new(0)),
            clients: Vec::new(),
            recycle_due: false,
            replacing: false,
            generation: 0,
            retiring: Vec::new(),
        };

        // The settle waits for the child to be gone, so the test does not depend on how long
        // that takes on a loaded runner.
        let err = wait_until_listening_with(
            &mut slot,
            Path::new("php-cgi-that-lost-the-bind"),
            Duration::from_secs(5),
            &mut |child| {
                let _ = child.wait();
            },
        )
        .expect_err("a listener belonging to another process is not a started slot");

        assert!(
            matches!(err, ServerError::StartupExited { .. }),
            "a lost bind has to look like one, because that is the only error the caller retries \
             on a fresh port: {err:?}"
        );
        drop(squatter);
    }

    /// Take the connection the requested mode can drive, **wherever it is in the list**.
    ///
    /// A slot with `children = n` holds up to `n` connections and each is tagged with the mode of
    /// the request that left it, so a mixed list is the ordinary case rather than a curiosity: one
    /// blocking request and one awaited request leave `[Blocking, Awaited]`. Popping the last entry
    /// and checking its mode would discard a live connection — closing its child — and report
    /// nothing available even though a usable one sat in front of it, which is a reconnect *and* a
    /// closed child on every alternation.
    ///
    /// **Both orders are asserted**, because "search" and "pop" agree on the order where the wanted
    /// connection happens to be last. Only the other order distinguishes them, so it is the one that
    /// fails against the old `pop()`.
    ///
    /// The connections are real: a scripted FastCGI server on loopback answers one request each, so
    /// both entries are `is_reusable()` — which is a precondition of the list surviving
    /// `take_warm`'s `retain`, and therefore part of what is being tested rather than scaffolding.
    #[cfg(unix)]
    #[test]
    fn take_warm_finds_a_matching_connection_anywhere_in_the_list() {
        use volucer_fcgi::{read_record, write_records, EndRequest, RecordType, REQUEST_ID};

        /// One connection's worth of server: read a request, answer it, keep the connection open.
        ///
        /// Reads until the `PARAMS` and `STDIN` terminators rather than a fixed number of records:
        /// the count depends on how the parameters happen to be split, and an empty body means the
        /// `STDIN` terminator follows `PARAMS` immediately. Counting a fixed number is how this
        /// fixture hung the first time it ran — see `append_records` for the shape it must match.
        fn serve_one(mut stream: volucer_fcgi::Stream) {
            let (mut params_done, mut stdin_done) = (false, false);
            while !(params_done && stdin_done) {
                match read_record(&mut stream) {
                    Ok(Some(record)) => {
                        // A terminator is an empty record of a stream type; there is no LAST flag
                        // in this protocol, so emptiness *is* the signal.
                        let terminator = record.content.is_empty();
                        match record.header.record_type {
                            RecordType::Params => params_done |= terminator,
                            RecordType::Stdin => stdin_done |= terminator,
                            _ => {}
                        }
                    }
                    _ => return,
                }
            }
            let body = b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\nWARM";
            if write_records(&mut stream, RecordType::Stdout, REQUEST_ID, body, true).is_err() {
                return;
            }
            let end = EndRequest::complete();
            let _ = write_records(
                &mut stream,
                RecordType::EndRequest,
                REQUEST_ID,
                &end.encode(),
                false,
            );
            // Held open so the client's view of the connection stays valid.
            std::thread::sleep(Duration::from_secs(5));
        }

        /// A listener that answers exactly `count` connections, one thread each.
        ///
        /// A thread per connection rather than a loop, because a warm connection is *held open*:
        /// a serial accept loop would make the second connection wait for the first to be dropped,
        /// and building a two-connection fixture would then deadlock against itself.
        fn scripted_server(count: usize) -> (Endpoint, Vec<std::thread::JoinHandle<()>>) {
            let listener =
                TcpListener::bind("127.0.0.1:0").expect("bind a scripted FastCGI server");
            let address = listener.local_addr().expect("address");
            let mut handles = Vec::with_capacity(count);
            for _ in 0..count {
                let listener = listener
                    .try_clone()
                    .expect("clone the scripted server's listener");
                handles.push(std::thread::spawn(move || {
                    if let Ok((stream, _)) = listener.accept() {
                        serve_one(volucer_fcgi::Stream::Tcp(stream));
                    }
                }));
            }
            (Endpoint::Tcp(address.to_string()), handles)
        }

        fn a_request() -> Request {
            Request {
                params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
                body: Vec::new(),
                keep_conn: true,
                websocket: None,
            }
        }

        /// A warm blocking client: one request answered with keep-alive, which is what makes
        /// `is_reusable()` true.
        fn warm_blocking(endpoint: &Endpoint) -> WarmClient {
            let mut client = Client::connect(endpoint, Some(Duration::from_secs(5)))
                .expect("connect a blocking client");
            client
                .request(&a_request())
                .expect("the scripted server answers");
            assert!(client.is_reusable(), "the connection must be warm");
            WarmClient::Blocking(client)
        }

        /// The same, on the runtime's client.
        fn warm_awaited(runtime: &tokio::runtime::Runtime, endpoint: &Endpoint) -> WarmClient {
            let mut client = {
                let _inside = runtime.enter();
                let stream = endpoint
                    .connect(Some(Duration::from_secs(5)))
                    .expect("connect a blocking socket");
                let adopted = volucer_fcgi::adopt(&stream).expect("adopt the socket");
                AsyncClient::from_stream(adopted)
            };
            runtime
                .block_on(client.request(&a_request()))
                .expect("the scripted server answers");
            assert!(client.is_reusable(), "the connection must be warm");
            WarmClient::Awaited(client)
        }

        fn slot_with(clients: Vec<WarmClient>) -> Slot {
            Slot {
                child: Command::new("true").spawn().expect("a harmless child"),
                // A TCP endpoint names no slot, and this fixture never replaces one.
                index: 0,
                endpoint: Endpoint::Tcp("127.0.0.1:1".to_string()),
                served: Arc::new(AtomicU64::new(0)),
                clients,
                recycle_due: false,
                replacing: false,
                generation: 0,
                retiring: Vec::new(),
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a throwaway runtime");

        // The wanted entry is **not** last. A `pop()` would look at the awaited one, refuse it, and
        // drop it — closing a live child's connection — while leaving the blocking one unused.
        let (endpoint, server) = scripted_server(2);
        let awaited = warm_awaited(&runtime, &endpoint);
        let blocking = warm_blocking(&endpoint);
        let mut mixed = slot_with(vec![blocking, awaited]);
        let taken = mixed.take_warm(Mode::Blocking);
        assert!(
            taken.is_some(),
            "a blocking connection earlier in the list must be found"
        );
        assert!(matches!(taken, Some(WarmClient::Blocking(_))));
        assert_eq!(mixed.clients.len(), 1, "only the taken entry is removed");
        assert_eq!(
            mixed.clients[0].mode(),
            Mode::Awaited,
            "the unrelated connection is left alone, not closed"
        );

        // And the same shape asked for the other mode takes the other entry, so each mode gets its
        // own connection — which is exactly what a slot with two children is entitled to keep.
        let (endpoint, server2) = scripted_server(2);
        let awaited = warm_awaited(&runtime, &endpoint);
        let blocking = warm_blocking(&endpoint);
        let mut mixed = slot_with(vec![blocking, awaited]);
        let taken = mixed.take_warm(Mode::Awaited);
        assert!(matches!(taken, Some(WarmClient::Awaited(_))));
        assert_eq!(mixed.clients.len(), 1);
        assert_eq!(mixed.clients[0].mode(), Mode::Blocking);

        // Nothing in the wanted mode: every connection goes, which is what clears the way for the
        // one about to be opened. Leaving them would hold their children away from it.
        let (endpoint, server3) = scripted_server(1);
        let mut only_blocking = slot_with(vec![warm_blocking(&endpoint)]);
        assert!(
            only_blocking.take_warm(Mode::Awaited).is_none(),
            "a blocking connection cannot serve an awaited request"
        );
        assert!(
            only_blocking.clients.is_empty(),
            "the other mode's connections must be closed, or they hold their children away from \
             the connection about to be opened"
        );

        // The scripted servers exit when their client side is dropped; the handles are not joined
        // because each one deliberately holds its connection open for longer than the test runs.
        drop((mixed, only_blocking));
        let _ = (server, server2, server3);
    }

    /// **An awaited exchange against a backend that never answers is bounded by its deadline.**
    ///
    /// The blocking path's deadline is the socket's `SO_RCVTIMEO`, set by `Endpoint::connect`;
    /// `prepare_for_async` **clears** it, because a pending operation against a receive timeout is
    /// documented to panic. So on this path the configured deadline used to bound the *connect* and
    /// nothing else, and a backend that accepted a connection and then said nothing held the exchange
    /// future — and the slot's [`PermitGuard`] with it — for as long as it liked. With one slot that
    /// shrinks the pool to nothing, one request at a time.
    ///
    /// **Measured as "it returns at all".** A future that is not bounded never completes, so the
    /// assertion is only that the call ends within a generous ceiling and reports a deadline, which
    /// no amount of runner slowness can turn into a false pass or a false failure.
    #[cfg(unix)]
    #[test]
    fn an_awaited_exchange_is_bounded_by_the_deadline() {
        use std::time::Instant;

        const TIMEOUT: Duration = Duration::from_millis(400);
        /// Well above the deadline and far below "never", which is what an unbounded future does.
        const CEILING: Duration = Duration::from_secs(10);

        // A backend that reads whatever arrives and never answers: the shape of a worker stuck in a
        // loop, which is what a deadline exists for.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a stalled backend");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let Ok(clone) = stream.try_clone() else {
                    return;
                };
                held.push(clone);
                let _ = std::io::copy(&mut stream, &mut std::io::sink());
            }
        });

        let runtime =
            crate::worker_pool::AsyncRuntime::start("deadline-test", 1).expect("a pool runtime");
        let endpoint = Endpoint::Tcp(address.to_string());
        let request = Request {
            params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
            body: Vec::new(),
            keep_conn: true,
            websocket: None,
        };

        let started = Instant::now();
        let outcome = runtime.handle().block_on(exchange_async(
            &runtime, &endpoint, &request, None, "stalled", TIMEOUT,
        ));
        let elapsed = started.elapsed();

        let err = outcome.expect_err("a backend that never answers must fail");
        assert!(
            elapsed < CEILING,
            "the exchange returned after {elapsed:?}, far past the {TIMEOUT:?} deadline it was \
             given: `client.request(...).await` is not bounded, so a backend that accepts a request \
             and never answers holds this future and the slot's permit indefinitely"
        );
        assert!(
            elapsed >= TIMEOUT,
            "the exchange must not give up early: {elapsed:?}"
        );
        // Named as the deadline it is, with the configured number in it: that sentence is what an
        // operator acts on.
        let message = err.to_string();
        assert!(
            message.contains("did not answer within")
                && message.contains(&TIMEOUT.as_millis().to_string()),
            "a deadline has to be reported as one, with the configured number in it: {message}"
        );
        assert!(
            match &err {
                ServerError::Worker { source, .. } => crate::backend::is_deadline_expired(source),
                other => panic!("expected a worker error, got {other:?}"),
            },
            "the error must be classified as a deadline so nothing retries it: {message}"
        );
    }

    #[test]
    fn a_missing_binary_is_a_misconfiguration_not_a_panic() {
        let config = SpawnCgiConfig {
            binary: Some(PathBuf::from("definitely-not-a-php-cgi")),
            command: None,
            workers: 1,
            bind_host: "127.0.0.1".to_string(),
            base_port: 19_700,
            socket: None,
            children: 0,
            concurrency: 0,
            max_requests: None,
            request_timeout: None,
            working_dir: None,
            env: Default::default(),
            legacy_capacity: None,
            services: Vec::new(),
            overlap_slots: None,
            drain_timeout: None,
            strip_headers: Vec::new(),
        };
        let err = CgiPool::start("test", &config).unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn connection_errors_are_recognised_for_retry() {
        use volucer_fcgi::FcgiError;
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::UnexpectedEof,
        ] {
            assert!(is_connection_error(&FcgiError::Io(std::io::Error::new(
                kind, "test"
            ))));
        }
        assert!(is_connection_error(&FcgiError::IncompleteResponse {
            request_id: 1,
            complete: true
        }));
        // A protocol-level refusal is not a connection problem.
        assert!(!is_connection_error(&FcgiError::BackendProtocolStatus {
            status: volucer_fcgi::ProtocolStatus::Overloaded
        }));
    }
}
