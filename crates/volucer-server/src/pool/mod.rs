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
//!
//! # How this module is laid out
//!
//! This file is the facade: it defines [`CgiPool`], the shared constants and the
//! re-exports that keep every existing path working. The machinery is split into
//! child modules along the seams between concerns:
//!
//! - [`slot`] owns the slot, its warm connections and a retired generation;
//!   [`permits`] is the per-slot admission count and its guard.
//! - [`address`] decides where a slot binds and recovers that from an endpoint;
//!   [`launch`] decides what to run for a slot and drains its output.
//! - [`exchange`] is the one-request conversation with a slot, blocking and awaited.
//! - [`startup`] builds and stops a pool; [`requests`] holds the buffered, relayed
//!   and awaited request paths; [`replace`] swaps a slot's process generation and
//!   reaps drained ones; [`sweep`] is the restart and respawn paths and the janitor;
//!   [`status`] answers introspection questions.

use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use volucer_core::config::SpawnDriver;
use volucer_fcgi::Response;

use crate::lifecycle::LifecycleGuard;
use crate::relay::Relayed;

use launch::SlotLaunch;
use permits::SlotPermits;
use slot::Slot;

mod address;
mod exchange;
mod launch;
mod permits;
mod replace;
mod requests;
mod slot;
mod startup;
mod status;
mod sweep;

#[cfg(test)]
mod tests;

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
    /// after the caller has returned — see [`Self::shared`] and [`slot::Slot::returned`]. The pool still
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
    /// [`address::versioned_address`]. `None` for a TCP pool, which allocates a fresh port instead.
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
    /// the one [`slot::RetiredGeneration`] carries.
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
