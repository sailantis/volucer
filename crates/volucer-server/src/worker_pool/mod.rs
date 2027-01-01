//! A pool of persistent PHP workers, spoken to over their pipes.
//!
//! This is the `worker` backend. `crates/volucer-worker` owns the codec and
//! `docs/worker-protocol.md` owns the wire format; this owns the processes:
//! starting them, completing the handshake, correlating requests, draining
//! `stderr`, recycling on a threshold, and making sure nothing is left running.
//!
//! Four things here are forced rather than chosen, and each one is the
//! difference between a pool that recovers and one that hangs:
//!
//! 1. **`stderr` is drained, always.** A worker whose `stderr` pipe fills up
//!    blocks for ever on its next write, and nothing about the failure looks
//!    like a crash. So there is one reader thread per worker, and it logs what
//!    it reads: for PHP that is where `display_errors = stderr` output goes, so
//!    it is also the only place a syntax error or an uncaught fatal ever
//!    appears.
//! 2. **Every wait has a deadline, and the deadline is enforced by killing the
//!    worker.** A pipe read has no portable timeout, so the exchange runs on a
//!    thread the caller is free to stop waiting on, and the worker is killed to
//!    end it. The process *is* the cancellation token. Every worker owns that
//!    thread for its whole life — a request is handed to it and answered over a
//!    channel — so the deadline costs one `recv_timeout` and never a thread
//!    creation.
//! 3. **Recycling is the pool's business, not the client's.** A worker that
//!    reported `keep_alive = false`, hit `max_requests`, or exceeded
//!    `memory_limit_mb` is replaced in place, so the pool keeps its size and the
//!    next request never sees the difference.
//! 4. **A clean shutdown is the worker's own doing.** Its stdin is closed and it
//!    exits by itself; killing is the fallback, never the first move.
//!
//! One difference from the FastCGI backends is deliberate and worth stating,
//! because the other two do the opposite: **a failed request is retried only when
//! the method says replaying it is safe.** There, a transport error means the
//! request never reached the application — the bytes of a half-written frame
//! cannot have been executed — so replaying any method is safe. Here, a failure can
//! happen *after* the application ran and produced side effects, and a frame the
//! server did not finish reading is not evidence that nothing happened. So
//! `GET`/`HEAD`/`OPTIONS`/`TRACE`/`PUT`/`DELETE` are replayed on a fresh worker when
//! the old one's stream ended, and `POST`/`PATCH` are reported as failures instead:
//! replaying a `POST` because its response was malformed is how an application is
//! made to run twice.
//!
//! **Concurrency is a lease, one per slot.** The pool takes `&self`, and a slot is only ever
//! handed out by taking it out of the pool's free list and returned when the [`slots::Lease`] that
//! holds it drops. So a pool of `n` workers serves `n` requests at once, a request is never
//! given a slot another request is using, and a request that finds every slot taken waits for
//! one rather than for a particular worker. The protocol's one-request-at-a-time rule is per
//! *worker*, not per pool, and the lease is what enforces it now: a slot cannot be leased twice,
//! so two requests cannot reach one worker at once.
//!
//! This replaced a scan that walked the slots from an atomic cursor and locked each one until a
//! worker answered "healthy". That is a different question from "free", and it was answered
//! with the mutex released before the caller took it again — so under load several threads were
//! told the same slot was theirs and then raced for it, queueing behind one worker while others
//! idled. Measured, that cost a p99 of 16 ms against a p50 of 19 µs at concurrency 32: most
//! requests were served at once and a few waited for whole requests. What the free list buys is
//! that a wait is always for the slot the request will actually use, and what [`MAX_SLOT_WAIT`]
//! buys is that the wait cannot grow without end.
//!
//! # How this module is laid out
//!
//! This file is the facade: it defines [`WorkerPool`], the shared constants,
//! and the re-exports that keep every existing path working. The machinery is
//! split into child modules along the seams between concerns:
//!
//! - [`startup`] builds and tears down a pool; [`slots`] owns the slots, the
//!   free list, leases and the per-slot capability flags.
//! - [`requests`] holds the synchronous, streaming, relayed and awaited request
//!   paths; [`runtime`] owns the runtime that drives attached connections.
//! - [`keepalive`] pings idle workers; [`metrics`] queues and publishes worker
//!   telemetry; [`jobs`] serves the job-consumer path.
//! - [`status`] answers introspection, readiness and contention questions;
//!   [`retry`] owns the replay policy; [`respawn`] replaces workers and
//!   re-dials attached ones.
//! - [`spec`] decides *what* to run; [`handshake`] runs it and waits;
//!   [`exchange`] is the pipe and its thread; [`wire`] is the awaitable
//!   protocol; [`request`] and [`response`] are the two pure translations, and
//!   neither touches a process or a lock.
pub use request::borrowed_request;
pub use request::request_header;
pub use request::{BorrowedRequest, CgiHeader, RequestHeaderParams};

pub use runtime::AsyncRuntime;
pub(crate) use startup::shared;

use crate::calls::MethodRegistry;
use crate::error::{Result, ServerError};
use crate::lifecycle::LifecycleGuard;
use crate::pool::worker_count;
use crate::pool::Delivery;
use crate::respawn::RespawnReport;
use handshake::{boot, Link, Ready};
use keepalive::KeepaliveParker;
use metrics::PendingMetrics;
use request::{encode_head, text_param};
use response::render;
use slots::{FreeSlots, Slot, SlotExchange};
use spec::{Launch, Spec};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use volucer_core::config::{AttachConfig, JobsPoolConfig, WorkerConfig};
use volucer_fcgi::{Request, Response};
use volucer_worker::codec::RequestStage;
use volucer_worker::codec::WorkerResponse;
use volucer_worker::message::MetricRecord;
use volucer_worker::{Ack, Control, HelloAck, JobHeader, MessageType, WorkerError, UNSOLICITED};

mod exchange;
mod handshake;
mod jobs;
mod keepalive;
mod metrics;
mod request;
mod requests;
mod respawn;
mod response;
mod retry;
mod runtime;
mod slots;
mod spec;
mod startup;
mod status;
pub(crate) mod websocket;
/// The worker protocol over `AsyncRead`/`AsyncWrite`, for a slot whose transport can be awaited.
///
/// Separate from [`exchange`] rather than a mode of it because the difference is the *shape*: an
/// exchange thread parks on a blocking read and answers over a channel, while this owns the
/// connection and is driven by a runtime. Everything that decides what a frame looks like stays in
/// `volucer-worker`; see the module's own docs.
mod wire;

/// Render a worker's response into the crate's `Response`.
///
/// Re-exported beside `render_head` for the async streamed path, which reaches a complete response
/// after the relay policy has already been consulted and must answer with the same bytes the
/// synchronous path would have produced.
pub(crate) fn render_worker(
    response: volucer_worker::codec::WorkerResponse,
) -> volucer_fcgi::Response {
    response::render(response)
}

/// How long a single request may take before the worker is replaced.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a single job may take before the consumer is replaced.
///
/// The same span as [`REQUEST_TIMEOUT`], and that is a decision rather than a copy: a job is work an
/// application chose to do *later*, so the interesting cases are long, and the only thing this bounds is
/// how long the pool waits before deciding the consumer is gone. It is deliberately **not** the pipeline's
/// `job_lease_seconds` — that is how long the *queue* holds the reservation, this is how long the *pool*
/// waits for an answer, and making them one number would mean a deployment could not give a job a lease
/// longer than its answer timeout without also making a hung consumer look alive.
///
/// See `JobsPoolConfig::job_lease_seconds` in `volucer-core`.
const JOB_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a worker has to exit after being told to, before it is killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a keepalive `PING` waits for its `PONG` before the probe is abandoned.
///
/// Deliberately short, and deliberately **not** a worker timeout. The keepalive runs on a thread of
/// its own, one slot at a time, so waiting as long as [`REQUEST_TIMEOUT`] would stall every slot
/// behind it. Three seconds is longer than an answer on a connection that is already open should
/// take, and the two numbers mean different things: this bounds *the probe*, whereas `REQUEST_TIMEOUT`
/// bounds *a request* and kills the worker when it expires.
///
/// **Giving up here does not kill the worker.** It switches the keepalive off for the pool, because a
/// worker that is hung and one that cannot speak `PING` are indistinguishable from the failure — see
/// `WorkerPool::keepalive_once`. A keepalive must never be able to cost a worker.
const PING_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a request may wait for a slot before it is refused.
///
/// Not `None`. A bounded wait is what the tail measurement asked for, but *refusing* as soon
/// as every slot is busy would answer a full pool with a 503 — which is a throughput
/// regression on any workload whose concurrency exceeds `workers`, and the measurement that
/// led here showed the pool reaching 19,000 rps at c=32 with 12 workers. Twelve workers
/// cannot serve 32 clients without someone waiting, so the choice is not whether to queue but
/// how to queue fairly and how far to let the queue grow.
///
/// So the queue is fair and this is its bound. A request that waits longer than this is
/// refused with `503`, which is the point at which waiting has stopped being queueing and
/// started being a latency leak: it caps both queue depth and the latency a client can see.
/// The bound is deliberately generous relative to a request's cost — `GET /items` takes about
/// 600 µs, so half a second is roughly eight hundred requests of queue, which is far past any
/// depth this pool produces in practice. It exists to stop an unbounded tail, not to shape
/// ordinary load.
const MAX_SLOT_WAIT: Option<Duration> = Some(Duration::from_millis(500));

/// How long a **sweep** waits for one busy slot before reporting it as skipped.
///
/// Deliberately far longer than [`MAX_SLOT_WAIT`], and the two are not the same question. That one
/// bounds how long a *client* may be queued before it is refused, because a request that has waited
/// is a request the operator is paying for in latency. This one bounds how long a *deployment* waits
/// for a slot to become free, because a sweep that does not finish leaves two masters running and the
/// code undeployed — the cost of waiting is a slower deploy, and the cost of not waiting is a deploy
/// that cannot complete under load.
///
/// Thirty seconds, which is the same order as the request deadline: a slot that has not freed in that
/// time holds a request that has already exceeded `request_timeout_ms`, so it is a slot the pool has
/// given up on rather than one that is merely busy.
const SWEEP_SLOT_WAIT: Duration = Duration::from_secs(30);

/// How often a sweep looks at a slot it is waiting for.
///
/// Polling rather than a [`std::sync::Condvar`]: `release` notifies one waiter, and the sweep is not a
/// waiter the free list counts (it must not block clients while it holds a slot). A 5 ms poll is
/// invisible next to the re-dial that follows it, and it cannot be lost the way a notification whose
/// waiter was not yet parked can.
const SWEEP_SLOT_POLL: Duration = Duration::from_millis(5);

/// How many buckets a slot wait is counted into, for reading a percentile out of it.
///
/// Twenty covers 1 microsecond to a second in powers of two, which is the whole range a
/// slot wait can occupy: below a microsecond it is measurement noise, and above a second
/// the request has hit `REQUEST_TIMEOUT` and been replaced. Powers of two rather than
/// even steps because the question is "is a tail of milliseconds real", and a bucket
/// width of a millisecond cannot resolve the microseconds a healthy wait lives at.
const WAIT_BUCKETS: usize = 20;

/// How many worker-emitted samples one pool holds before it starts dropping them.
///
/// **A cap rather than no cap, and the reason is a leak that shipped.** The obvious account of this
/// queue — "a worker that emits a per-request metric is bounded by the requests it serves" — is true
/// and irrelevant, because it describes the producer. The consumer is a *scrape*, and a deployment
/// with `[server.access_log]` and no `[status.metrics]` table has no scrape at all: `publish_metrics` has one
/// caller, `DispatcherMetrics::refresh`. So every sample an application emitted accumulated for the
/// process's life. The queue was described in its own doc comment as bounded by the drain, and it was
/// — when there was a drain.
///
/// 4096 records of `{String, f64, String}` is a few hundred kilobytes in the worst case and nothing in
/// the ordinary one: an application emitting ten samples a request and scraped once a minute fills it
/// long before a scrape, so the cap is not a throughput limit. What it bounds is the pathological case,
/// which is the only one that needs bounding.
const MAX_PENDING_METRICS: usize = 4096;

/// How often a pool that is dropping samples says so, in samples.
///
/// A warning per dropped sample on a queue that is full by definition would be a log line per request
/// — the flood that makes an operator stop reading the log, which is worse than the silence this
/// replaces. Every 1024th is rare enough to be read and frequent enough to be noticed.
const DROP_WARNING_INTERVAL: u64 = 1024;

/// A pool of persistent PHP workers.
#[derive(Debug)]
pub struct WorkerPool {
    name: String,
    /// What the pool reaches, behind an `Arc` for one reason: a streamed response outlives the
    /// call that started it, and the ending it hands to the exchange thread needs the spec. A
    /// borrowed spec would tie that ending to a caller's stack frame; a clone would be a second
    /// owner of the attached pool's master. The `Arc` is neither.
    spec: Arc<Spec>,
    /// The workers, each independently lockable.
    ///
    /// The lock is per slot rather than around the pool, so a pool of `n`
    /// workers serves `n` requests at once. That is the whole point of
    /// `workers`: the PHP processes are separate and the protocol is
    /// one-request-at-a-time *per worker*, so nothing about the protocol wants
    /// requests serialised. A single lock around the pool would make `workers`
    /// buy recycling and memory spreading but not parallelism, which is a
    /// surprising thing for a setting called "workers" to mean.
    slots: Vec<Mutex<Slot>>,
    /// The slots no request is using, as a stack: the head is taken first.
    ///
    /// A `Mutex<Vec<usize>>` rather than a channel because the common case is "take one and
    /// go" — an uncontended mutex plus a `Vec::pop` is a few nanoseconds and allocates
    /// nothing — and the uncommon case is "wait for one", which the paired `Condvar` covers
    /// without a second structure.
    ///
    /// The list is what makes the queue fair, and that is the whole fix: a request waits for
    /// *the slot it will actually use*, never for one that another request has already been
    /// given. The old scan could not make that promise, which is why a request could be told
    /// a slot was free, lose it in the window before taking it, and then queue behind one
    /// worker while eleven sat idle. A released slot goes straight back to the head of this
    /// list, so it is available to the next request immediately rather than reserved for
    /// whichever waiter has been waiting longest — what matters is that the slot is *free
    /// and unused*, not which order the waiting requests are in.
    free: Mutex<FreeSlots>,
    /// Woken when a slot is released, so a request that is waiting for one is told rather
    /// than left to poll.
    ///
    /// Only used when [`WorkerPool::max_wait`] is set: the default refuses instead of
    /// waiting, so on a default pool this is never waited on and the fast path never touches
    /// it.
    released: Condvar,
    /// Wakes an **awaited** request that is waiting for a slot.
    ///
    /// The counterpart of [`Self::released`] for a caller that must not park a runtime thread: at
    /// `c=100` with twelve workers, a hundred requests parked on that `Condvar` consume all twelve
    /// runtime threads and nothing is left to run the code that releases a slot. One `Notify` rather
    /// than a channel per waiter, so one release is one wake and every waiter re-checks the free
    /// list — the same shape as the `Condvar`.
    slot_freed: tokio::sync::Notify,
    /// How long a request may wait for a slot before it is refused, or `None` to be
    /// refused the moment no slot is free.
    ///
    /// Some bound by default; see [`MAX_SLOT_WAIT`] for why it is not `None` and why it is
    /// not zero. The queue this bounds is *fair* — the fairness is the free list, not this
    /// number — so what is left for the number to decide is only how much latency is
    /// acceptable before a 503 is the more honest answer.
    max_wait: Option<Duration>,
    /// What waiting for each slot has cost, in microseconds, summed over the requests
    /// that had to wait.
    ///
    /// Per slot rather than one pool-wide total, because the question is never "is
    /// the pool contended" but "is one slot being fought over". A single total could
    /// not tell that apart from a cost spread evenly over the pool, and the shape is
    /// the whole answer to whether the slot assignment is what a slow tail is made of.
    ///
    /// `Relaxed` throughout: these are counters for a human to read, nothing in the
    /// program branches on them, and ordering them would put a fence on the request
    /// path to make a diagnostic look tidier.
    ///
    /// **Empty unless something reads them.** They are consumed at shutdown and nowhere
    /// else — [`crate::backend::Backend::worker_contention`] has one caller, the exit
    /// summary — so a deployment that never looks was paying two `Instant::now()` calls
    /// per request for figures it would not read. That is not a small read on every host:
    /// where the clocksource is not TSC (`xen` here) `clock_gettime` is a syscall at
    /// ~245 ns, and the pair sat on the hot path of every request. Empty is the honest
    /// representation of "nobody is counting", and it makes the getters below report
    /// nothing rather than report zero as if they had measured.
    wait_us: Vec<AtomicU64>,
    /// Every slot wait, counted into powers of two, so a percentile can be read without
    /// keeping a sample per request.
    ///
    /// A mean alone cannot answer the question this exists for. Two pools with the same
    /// mean wait are not the same pool: one may give every request a fair share, and the
    /// other may serve most requests quickly and starve a few, and only the second has a
    /// tail. The shape is the finding.
    ///
    /// Boxed for size rather than for speed. Twenty counters inline make the pool large
    /// enough that `Backend::Worker` would dominate its own enum - a lint, and a real one:
    /// the enum is moved around on the startup path, not per request. One allocation, once
    /// per pool, in exchange for not paying for the counters on every move.
    ///
    /// Empty for the same reason [`Self::wait_us`] is; the two are always the same
    /// emptiness, and [`Self::record_wait_us`] is the only thing that reads both.
    wait_buckets: Box<[AtomicU64]>,
    /// Whether a slot wait should be measured at all.
    ///
    /// One relaxed load on a `bool` is what replaces two clock reads, so it is worth
    /// having even though it duplicates "the vectors are not empty": the vectors are
    /// `Vec`s, and asking them costs a length load through a pointer on a path that is
    /// otherwise two syscalls cheaper than it was.
    measure_wait: bool,
    /// Requests served, so a total can be read as a mean. Counts *attempts*, so a
    /// request the pool replayed on a second slot counts twice.
    served: AtomicU64,
    /// When this pool started, for `rr_http_uptime_seconds`.
    started_at: std::time::Instant,
    /// Requests that found no slot free and had to wait, for `rr_http_no_free_workers_total`.
    no_free_workers: AtomicU64,
    /// `memory_limit_mb` in bytes, worked out once.
    memory_limit_bytes: Option<u64>,
    max_requests: Option<u64>,
    /// Metrics the workers themselves have emitted, on their way to the registry.
    ///
    /// **A queue between the worker and the scrape, and that indirection is the whole design.** A
    /// worker's `METRIC` frame arrives mid-request, on the exchange thread, holding no reference to
    /// any registry — and it must not: the frame layer would then know what a metric is, and the
    /// registry would become reachable from a thread that exists to shuffle bytes. So the pool
    /// accumulates, and the next scrape drains. The alternative, publishing on arrival, would need the
    /// registry threaded through the exchange, which is the coupling `volucer-metrics` exists to avoid.
    ///
    /// **Bounded, and it has to be: the consumer is a scrape, and a deployment need not have one.**
    /// `publish_metrics` has exactly one caller in this server — the scrape's `refresh` — so with no
    /// `[status.metrics]` table there is no drain at all, and an earlier version of this field grew for the
    /// process's life while its own documentation claimed the drain bounded it. That account was true
    /// when a scrape happens and silently false when one does not, which is the kind of limit that is
    /// only wrong on the deployments nobody watches. See [`MAX_PENDING_METRICS`].
    ///
    /// A plain `Mutex`, not an async one: the write is once per worker per metric and the read is once
    /// per scrape, so neither side is on a hot path, and nothing awaits inside the lock.
    pending_metrics: Mutex<PendingMetrics>,
    /// The unix socket paths this pool bound, and therefore must unlink on the way out.
    ///
    /// Empty for a pipe, for an attached pool, and for a socket-transport pool on a loopback
    /// port — the three cases where volucer binds no file. Empty is also what makes the cleanup
    /// loop below free rather than guarded by a `cfg`.
    ///
    /// Collected from the spec at startup rather than accumulated per slot, so a path can only be
    /// removed by the pool that asked for it: a second pool pointed at the same prefix is a
    /// configuration error the bind reports, not a shutdown that unlinks somebody else's socket.
    socket_paths: Vec<PathBuf>,
    /// Held for the life of the pool; dropping it reaps every worker.
    guard: LifecycleGuard,
    /// What this pool's workers may call, or `None` to grant nothing.
    ///
    /// **Held by the pool and not by the caller**, because a worker is replaced many times over a
    /// deployment's life — on `max_requests`, on a memory threshold, on a failed request, on an
    /// operator's `workers.reset` — and every one of those goes through the same `boot`. A registry that
    /// had to be handed in again at each replacement is a registry that would eventually be forgotten at
    /// one of them, and the symptom would be one recycled worker in a pool that silently cannot call
    /// anything while its siblings can.
    call_handler: Option<Arc<MethodRegistry>>,

    /// Whether **every** slot advertised `stream_request_body`, cached.
    ///
    /// This answers a question the front-end asks **once per request** — before it decides whether
    /// to open a body pump — so it must not be computed by walking the slots. Computing it that way
    /// (`locked_slots().iter().all(...)`) locks every slot mutex, allocates a `Vec` of guards, and
    /// then drops them all immediately before [`Self::acquire`] takes one of the same locks again.
    /// Measured on a hello-world page, that pattern cost **3.9×** throughput: 47,084 rps before the
    /// capability existed, 11,671 after. The spinlock share of the profile went from 28.1% to 21.9%
    /// while the request rate fell, which is what a lock-order collision looks like from above.
    ///
    /// An `AtomicBool` is the honest representation because the value is a property of the pool's
    /// *set of slots*, which only changes when a worker is replaced. It is recomputed on every
    /// replacement, so a pool that respawns a worker on an older SDK stops advertising the
    /// capability — the conservative direction, which the comment on [`Self::streams_request_bodies`]
    /// already required.
    all_slots_stream_bodies: AtomicBool,
    /// Whether **every** slot advertised `websocket`, cached beside the streaming flag.
    ///
    /// Cached for the same reason and with the same conservative direction: a caller that got `true`
    /// here and then landed on a slot that never advertised it would hand a connection's event to a
    /// worker that cannot answer it. Maintained by [`Self::refresh_stream_capability`], which is
    /// called from every path that boots a replacement, so the two answers cannot drift apart ?
    /// one sweep, two flags.
    all_slots_serve_websockets: AtomicBool,

    /// Each slot's last *observed* `stream_request_body`, one flag per slot.
    ///
    /// Kept beside the pool-wide cache so a refresh that cannot lock a busy slot has something
    /// honest to fall back to: the value that slot's own handshake last reported, rather than a
    /// guess in the conservative direction. See [`Self::refresh_stream_capability`] for why a
    /// guessed `false` is not the safe answer — it is silently sticky.
    stream_capable: Box<[AtomicBool]>,

    /// Each slot's last *observed* `websocket`, one flag per slot, for the same reason and with the
    /// same fallback rule as [`Self::stream_capable`].
    websocket_capable: Box<[AtomicBool]>,

    /// Whether the keepalive is still allowed to run, once it has been switched off.
    ///
    /// **Off is permanent, and that is the whole point.** The keepalive pings only a worker that
    /// advertised [`HelloAck::answers_ping`], so a failed `PONG` should mean "this worker is in
    /// trouble" rather than "this worker does not speak PING". But the two are indistinguishable
    /// from the failure alone — a worker that does not understand the frame exits rather than
    /// ignoring it — so a pool that kept trying would respawn every slot on every tick for the
    /// process's life. One failure disables the keepalive for the pool and is logged; the pool then
    /// behaves exactly as it did before the key existed, which is the safe direction.
    ///
    /// [`HelloAck::answers_ping`]: volucer_worker::HelloAck::answers_ping
    keepalive_on: AtomicBool,

    /// The keepalive thread's parking place, when it has one.
    ///
    /// `Some` only when a keepalive was actually started, and `None` for every pool that did not ask
    /// for one — which is every pool by default. Held so `Drop` can wake the thread instead of
    /// leaving a process to wait out a period for a thread that is about to do nothing.
    keepalive_parker: Option<Arc<KeepaliveParker>>,

    /// Whether each slot has served a request since the last sweep.
    ///
    /// **Stamped in [`Self::release`]**, the one function every path returns a slot through, so the
    /// keepalive's notion of "idle" is derived from the same place as the free list's "may be taken"
    /// and the two cannot drift apart.
    ///
    /// A flag rather than a timestamp, and that is a correction rather than a preference: the first
    /// version compared `now - released_at` against the period, which is *unfalsifiable in the
    /// direction that matters* — a pool whose sweep was never reached, or whose period never quite
    /// elapsed, looks exactly like a pool whose pings all succeed. A flag makes "this slot has been
    /// idle since I last looked" the question the sweep actually asks, so one sweep always acts on
    /// every idle slot regardless of jitter, and a test can prove it did.
    ///
    /// Empty when no keepalive is configured, so a pool that never pings never writes to it.
    used_since_sweep: Box<[AtomicBool]>,

    /// Whether each slot is **leased right now**, one flag per slot.
    ///
    /// Written at the same two moments the free list is: cleared where a slot is taken off it, set
    /// where one is put back. The keepalive needs this rather than the slot `Mutex` because an
    /// awaited request releases that mutex for the whole time its worker is thinking, so a locked
    /// slot is not the same thing as a busy one — see [`is_leased`].
    leased: Box<[AtomicBool]>,

    /// Whether [`Self::start_keepalive`] has run, so a second call cannot start a second thread.
    ///
    /// The pool is built unshared and only becomes an `Arc` in `Backend`, which is where the
    /// keepalive starts — there is no `Arc` to hold during construction, and a thread that held a
    /// bare reference could not outlive the constructor. This makes the start idempotent rather than
    /// assuming it is called exactly once.
    keepalive_started: AtomicBool,

    /// How many `PING`s this pool has sent and had answered.
    ///
    /// A counter rather than nothing, because the keepalive is the one feature here whose *absence*
    /// is invisible: a pool that never pings looks exactly like a pool whose pings all succeed, and
    /// the failure it defends against is silent. It is also what lets a test assert that a sweep
    /// actually did something instead of passing on an empty slot list.
    pings_sent: AtomicU64,
}

#[cfg(test)]
use volucer_fcgi::NameValuePairs;
#[cfg(test)]
pub(super) fn params(pairs: &[(&str, &str)]) -> NameValuePairs {
    pairs
        .iter()
        .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect()
}
