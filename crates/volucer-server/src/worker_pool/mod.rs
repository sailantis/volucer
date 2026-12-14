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
//! handed out by taking it out of the pool's free list and returned when the [`Lease`] that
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
//! The pool's own machinery — the slots, the request path, recycling, the retry
//! policy and the lifecycle guard — is here. Everything else was split out along
//! the seams where it was already separable, and each piece is reachable through
//! this module as [`spec`], [`handshake`], [`exchange`], [`request`], [`response`],
//! so nothing moved further than the item itself:
//!
//! - [`spec`] decides *what* to run; [`handshake`] runs it and waits;
//!   [`exchange`] is the pipe and its thread.
//! - [`request`] and [`response`] are the two pure translations, and neither
//!   touches a process or a lock.

pub use request::borrowed_request;
pub use request::request_header;
pub use request::{BorrowedRequest, CgiHeader, RequestHeaderParams};

use crate::calls::MethodRegistry;
use crate::error::{Result, ServerError};
use crate::lifecycle::LifecycleGuard;
use crate::pool::worker_count;
use crate::pool::Delivery;
use crate::respawn::RespawnReport;
use handshake::{boot, Link, Ready};
use request::{encode_head, text_param};
use response::render;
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
mod request;
mod response;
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
mod spec;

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

/// The keepalive thread's parking place: a sleep that shutdown can cut short.
///
/// A plain `thread::sleep` would make `Drop` wait out a whole `idle_ping_ms` — at the periods this
/// key is worth setting, that is tens of seconds a process would spend shutting down for a thread
/// that is about to find no pool. A `Condvar` with a timeout is the smallest thing that sleeps
/// without polling, and it is signalled exactly once, by `Drop`.
///
/// Not a `tokio::sync::Notify` because the pool is built before any runtime exists — see
/// [`WorkerPool::start_keepalive`].
#[derive(Debug, Default)]
struct KeepaliveParker {
    /// `false` until the pool is dropped; guarded by `wake`'s mutex because that is the condition
    /// the `Condvar` is waiting on.
    stopping: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

impl KeepaliveParker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Sleep for `period`, or until [`Self::stop`] — `true` only for the second.
    fn wait_for(&self, period: Duration) -> bool {
        let stopping = self
            .stopping
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (stopping, _) = self
            .wake
            .wait_timeout_while(stopping, period, |stopping| !*stopping)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *stopping
    }

    /// Wake the thread and tell it to stop. Idempotent, and safe after the thread has gone.
    fn stop(&self) {
        *self
            .stopping
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.wake.notify_all();
    }
}

/// The bucket a wait of `micros` belongs in.
///
/// Never negative and never zero-valued, so the index is `floor(log2)` of the wait.
/// `micros == 0` is counted in bucket 0 with the sub-microsecond waits rather than
/// discarded: a request that waited nothing is data too, and dropping it would make every
/// percentile a percentile of the waits that happened to be long enough.
fn wait_bucket(micros: u64) -> usize {
    let value = micros.max(1);
    let floor_log2 = 63 - value.leading_zeros() as usize;
    floor_log2.min(WAIT_BUCKETS - 1)
}

/// The largest wait a bucket can hold, in microseconds.
///
/// A bucket's upper edge is what is reported, and reading a percentile from a histogram
/// always means choosing an edge: this one never understates the bucket, which is the
/// direction that matters when the number is being used to decide whether a tail is real.
fn bucket_upper_edge(index: usize) -> u64 {
    1u64 << (index + 1)
}

/// The worker-emitted samples waiting for a scrape, and what could not fit.
///
/// # Why this is a type rather than a bare `Vec`
///
/// Because the overflow has to be *counted*, and a counter written by two call sites that each
/// remembered to check the cap is a counter that eventually stops matching the drops. Every push goes
/// through [`PendingMetrics::push`], so there is one place the cap is applied and one place the
/// count moves.
#[derive(Debug, Default)]
struct PendingMetrics {
    /// Samples already counted for a drop, so the arithmetic is O(batch) rather than O(queue).
    records: Vec<MetricRecord>,
    /// How many samples were refused because the queue was full.
    ///
    /// **Reported rather than swallowed**, on three paths, because each covers a deployment the
    /// others do not:
    ///
    /// - `volucer_metrics_dropped_total` when a scrape does happen, so a graph shows a gap instead of
    ///   a silently flat line;
    /// - a rate-limited warning, so the log of a deployment with no `[status.metrics]` table says so;
    /// - the shutdown summary, so a load test's log records it even when nobody was reading either.
    dropped: u64,
    /// How much of `dropped` has already reached the registry.
    ///
    /// The registry's series is a **counter** — the name ends in `_total`, and a gauge there would
    /// break `rate()` on it — so what the scrape adds is the difference, and this is where the
    /// difference is remembered. Setting the gauge to the running total instead would work today and
    /// be wrong for anyone graphing it, which is the audience a metric exists for.
    reported: u64,
}

impl PendingMetrics {
    /// Add samples, keeping at most [`MAX_PENDING_METRICS`] and counting the rest.
    ///
    /// Returns how many were dropped, so the caller can warn **outside** the lock: a `tracing` call
    /// under a mutex every worker contends for is a log line that can stall the request path, and this
    /// queue is written from the exchange thread.
    fn push(&mut self, records: &[MetricRecord]) -> u64 {
        let room = MAX_PENDING_METRICS.saturating_sub(self.records.len());
        let take = room.min(records.len());
        self.records.extend_from_slice(&records[..take]);
        let dropped = (records.len() - take) as u64;
        self.dropped = self.dropped.saturating_add(dropped);
        dropped
    }

    /// Take everything, for a drain.
    fn drain(&mut self) -> Vec<MetricRecord> {
        std::mem::take(&mut self.records)
    }

    /// How many samples were dropped over this pool's life.
    fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Every sample this queue ever took in, whether it fitted or not.
    fn handled(&self) -> u64 {
        self.records.len() as u64 + self.dropped
    }

    /// How many drops have not yet reached the registry, marking them reported.
    ///
    /// A drain, in the sense that matters: the scrape asks once and the next scrape asks for what
    /// happened since.
    fn take_unreported(&mut self) -> u64 {
        let delta = self.dropped - self.reported;
        self.reported = self.dropped;
        delta
    }

    /// How many are waiting.
    fn len(&self) -> usize {
        self.records.len()
    }
}

/// The pool's free slots, and how many requests are owed one.
///
/// The two live under one mutex because they have to be read together: a slot on the list that
/// a waiter has already been woken for is not available to a request arriving now, and that is
/// only knowable if the count and the list are consistent.
#[derive(Debug, Default)]
struct FreeSlots {
    ids: Vec<usize>,
    /// Requests parked waiting for a slot.
    ///
    /// Counted so an arriving request can tell whether the next release is already owed to
    /// someone. Waking a waiter and that waiter re-acquiring the mutex are not atomic, so
    /// without this a later request can barge into the gap and take the slot the woken waiter
    /// was told about — the classic barging problem, and under sustained load it is what would
    /// preserve a tail: the requests that queue would be the ones repeatedly overtaken, which
    /// is the unfairness this change exists to remove.
    waiters: usize,
}

impl FreeSlots {
    /// The slot a request arriving now may take.
    ///
    /// `None` while any request is parked: the next release is owed to one of them, and giving
    /// it to a newcomer instead would leave the parked request waiting for a slot that has
    /// already been handed out.
    fn take_available(&mut self) -> Option<usize> {
        if self.waiters > 0 {
            return None;
        }
        self.ids.pop()
    }

    /// The slot a parked request takes when it is woken.
    ///
    /// Identical to [`FreeSlots::take_available`] except that it does not check the waiter
    /// count — a parked request *is* the waiter that count is about. Keeping them separate is
    /// what makes the barging rule legible: the only thing distinguishing a newcomer from a
    /// request that has been waiting is which of these two it is allowed to call.
    fn take_woken(&mut self) -> Option<usize> {
        self.ids.pop()
    }

    /// Whether `index` is on the list.
    fn contains(&self, index: usize) -> bool {
        self.ids.contains(&index)
    }
}

/// A slot handed to one request for as long as it serves it.
/// The fairness mechanism, and therefore the reason a request cannot be served on a slot
/// another request is using: a lease can only be obtained for a slot sitting in the pool's
/// free list, and holding it is what keeps it out of that list. No request has to be
/// *told* a slot is free, which was the old scan's job and its defect — it asked whether a
/// worker was healthy, took the mutex to find out, and left a window in which two requests
/// could both be told the same slot was theirs.
///
/// `Drop` is what returns the slot, and that is deliberate: the request path has several
/// early returns — a protocol error, a worker that died mid-request — and a release that
/// had to be written at each of them is a release that will eventually be missed. A leaked
/// slot is not a lost request, it is a pool that silently shrinks.
///
/// The queue is fair, and it is bounded by [`WorkerPool::max_wait`]: a request that waits
/// longer than the bound is refused with `503` rather than parked indefinitely, because an
/// unbounded wait is what made the p99 grow without limit in the first place.
struct Lease<'a> {
    pool: &'a WorkerPool,
    index: usize,
}

impl<'a> Lease<'a> {
    fn index(&self) -> usize {
        self.index
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.pool.release(self.index);
    }
}

/// Invalidate an awaited connection if the request it belongs to is abandoned.
///
/// **A cancelled future releases its slot but leaves the wire mid-exchange.** Every awaited path
/// holds its [`OwnedLease`] inside a local, and a dropped future drops that local — so the slot goes
/// back on the free list while the connection still holds whatever half of an exchange was in
/// flight. The next request to lease the slot then reads the abandoned answer as its own, which is
/// the frame-desynchronisation failure the whole pool exists to avoid, and it presents as a
/// mysterious wrong response rather than as an error.
///
/// Armed *after* the exchange has been posted and disarmed only on the paths that know the
/// connection's position: a completed exchange, or a failure the caller has already decided to
/// repair. Everything else — a client that went away, a `select!` that chose another branch, a
/// shutdown — leaves it armed and the worker is replaced rather than trusted.
struct InvalidateOnDrop {
    connection: Arc<wire::AsyncExchange>,
    armed: bool,
}

impl InvalidateOnDrop {
    fn new(connection: Arc<wire::AsyncExchange>) -> Self {
        InvalidateOnDrop {
            connection,
            armed: true,
        }
    }

    /// The exchange ended where the caller can see it, so the connection's position is known.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InvalidateOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.connection.poison();
        }
    }
}

/// A slot released from wherever an async request finished, rather than borrowed from the caller.
///
/// # Why the ordinary lease cannot do this
///
/// A streamed response keeps its slot until the last byte of its body, and that byte is read on the
/// worker's **exchange thread** — created when the worker boots, outliving every request. So the
/// thing that releases the slot cannot borrow the pool: the borrow ends when `request_relayed`
/// returns, and the body outlives that.
///
/// `request_relayed` therefore takes `&Arc<Self>` and hands out this instead, which is the same
/// release through a different owner. One `release`, so the free list cannot drift; the only
/// difference is where the reference count came from.
struct OwnedLease {
    pool: Arc<WorkerPool>,
    index: usize,
}

impl Drop for OwnedLease {
    fn drop(&mut self) {
        self.pool.release(self.index);
    }
}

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

/// Whether **every** slot advertised `answers_ping`, which is the gate on the keepalive.
///
/// `all`, not `any`, and not a per-slot decision. A pool that pinged the workers that can answer and
/// left the others alone would need a per-slot flag and would still be wrong in the direction that
/// matters: the protocol has no way to ask a worker whether it understands `PING` without risking the
/// frame that would kill it, so "all" is the only answer that is never a guess. One worker on an SDK
/// without the field disables the keepalive for the pool, and the pool then behaves exactly as it did
/// before the key existed.
///
/// Factored out of construction so the rule has one definition and a test can exercise it; see
/// `a_keepalive_needs_the_capability_and_not_merely_the_key`.
fn every_slot_answers_ping(advertised: &[bool]) -> bool {
    !advertised.is_empty() && advertised.iter().all(|answers| *answers)
}

/// Mark a slot as having served a request, the way [`WorkerPool::release`] does.
///
/// `true` is what makes the *next* sweep leave this slot alone: the worker's read has only now
/// returned to waiting, and a `PING` written immediately after a response is a frame the worker may
/// still be parsing its own answer around. Named rather than inlined so the direction is stated once
/// and a test can drive it — see `a_released_slot_is_used_until_a_sweep_clears_it`, which exists
/// because the store was `false` and the flag therefore never became `true` at all.
fn mark_used(flags: &[AtomicBool], index: usize) {
    if let Some(used) = flags.get(index) {
        used.store(true, Ordering::Relaxed);
    }
}

/// Claim a slot for this sweep: `true` means it was used since the last one, so leave it alone.
///
/// A `swap`, so the claim and the clear are one operation and a slot that served a request between
/// two sweeps is skipped exactly once. An index with no flag — a pool that never pings — answers
/// `true`, because a slot nothing tracks has no evidence of being idle.
fn claim_idle(flags: &[AtomicBool], index: usize) -> bool {
    flags
        .get(index)
        .map(|used| used.swap(false, Ordering::Relaxed))
        .unwrap_or(true)
}

/// Whether a slot is **leased right now**, which is the only honest idleness test for a sweep.
///
/// The slot's `Mutex` cannot answer this for an awaited request: `attempt_async` and the relayed
/// paths post the exchange and then *release* the guard before awaiting it, so the mutex is
/// unlocked for the entire time a worker is thinking. A sweep that used `try_lock` as its busiest
/// test would therefore find an awaited slot "idle" mid-request, take the lock, and write a `PING`
/// into the connection while the request's own answer is still on it.
///
/// The free list is the pool's existing answer to "may a request be given this slot", written under
/// the same lock at the same moment it is taken and returned, so it is the answer that cannot drift.
fn is_leased(leased: &[AtomicBool], index: usize) -> bool {
    leased
        .get(index)
        .map(|leased| leased.load(Ordering::Acquire))
        // No bookkeeping, so no evidence — treat it as leased and leave it alone.
        .unwrap_or(true)
}

/// Fold per-slot capability observations into the pool-wide answer, recording what was observed.
///
/// `observed` is `None` for a slot the caller could not inspect — a busy sibling — and the rule for
/// that case is the reason this is a function rather than a loop: **an unobserved slot contributes
/// its last recorded value, never a guess.** Folding it in as `false` would publish a `false` the
/// pool has never actually seen, and since the cache is only rewritten on a replacement, one busy
/// sibling during one replacement would advertise "cannot stream" until the next replacement — on a
/// quiet deployment, possibly never. Every upload in between would be buffered.
///
/// Factored out so that rule has one definition and a test can drive all three cases; see
/// `an_unobserved_slot_keeps_its_last_answer_rather_than_guessing`.
fn fold_stream_capability(
    recorded: &[std::sync::atomic::AtomicBool],
    observed: &[Option<bool>],
) -> bool {
    if observed.is_empty() {
        // No slots is not a pool that can stream, and it is the one case `all` would answer `true`
        // for on an empty iterator.
        return false;
    }
    observed.iter().enumerate().all(|(index, seen)| match seen {
        Some(seen) => {
            if let Some(known) = recorded.get(index) {
                known.store(*seen, Ordering::Relaxed);
            }
            *seen
        }
        None => recorded
            .get(index)
            .map(|known| known.load(Ordering::Relaxed))
            .unwrap_or(false),
    })
}

/// Start a pool and hand back a shared one, with its keepalive running if it asked for one.
///
/// The two steps are one function because they cannot be separated: the keepalive thread holds a
/// `Weak`, so it can only be started once the pool is an `Arc`, and a `WorkerPool` is only an `Arc`
/// after this. Doing it here means every backend that can have a keepalive gets one, and a caller
/// cannot forget.
pub(crate) fn shared(pool: WorkerPool) -> Arc<WorkerPool> {
    let shared = Arc::new(pool);
    if let Some(period) = shared.spec.keepalive {
        if shared.keepalive_on.load(Ordering::Relaxed) {
            shared.start_keepalive(period);
        } else {
            tracing::debug!(
                backend = %shared.name,
                "idle_ping_ms is set but no worker advertised `answers_ping`; \
                 the keepalive will not send one"
            );
        }
    }
    shared
}

impl WorkerPool {
    /// Start a pool from configuration.
    ///
    /// Every worker is booted and handshaken here, so a worker that cannot start
    /// is reported at startup rather than on the first request that lands on it.
    ///
    /// This is [`WorkerPool::start_with`] with no call handler: the pool's workers may call nothing,
    /// which is what a backend with no `services` gets.
    pub fn start(name: &str, config: &WorkerConfig) -> Result<Self> {
        Self::start_with(name, config, None)
    }

    /// Start a pool from a jobs pool's configuration.
    ///
    /// The consumers' side of `[jobs.pool]`, and it exists because that table is a
    /// [`JobsPoolConfig`] rather than a [`WorkerConfig`] — see that type's documentation for why the
    /// fields differ. What the two have in common is everything `WorkerPool` actually does: boot,
    /// handshake, lease a slot, enforce a deadline by killing, recycle on a threshold. So this
    /// translates one table into the other rather than duplicating the pool, and the translation is
    /// the entire content of the function.
    ///
    /// **`max_requests` is `max_jobs`, and this is where that is said out loud.** On a consumer pool
    /// one slot serves one job at a time, so "requests served" and "jobs handled" are the same counter
    /// counting the same events. That is also why `after_response` — the recycling decision, which
    /// reads that counter — needs no jobs-specific version.
    ///
    /// `services` is empty and always will be: a consumer's channel carries `JOB`, `ACK` and `CALL`
    /// from the application, and the config table has no key to grant anything because there is nothing
    /// sensible for it to grant. A consumer needing something from the server asks *through the
    /// application*, not through its own channel.
    pub fn start_consumers(name: &str, config: &JobsPoolConfig) -> Result<Self> {
        // Through the spec rather than by hand-building a `WorkerConfig`: `Spec::from_jobs_config`
        // is the one place the translation lives, so a field added to `[jobs.pool]` cannot be
        // carried into the pool by one path and forgotten by the other. This is the same shape
        // `start_with` takes, minus the call handler a consumer never has.
        let spec = Spec::from_jobs_config(name, config)?;
        Self::start_spec(
            name,
            spec,
            worker_count(config.workers),
            config.max_jobs,
            config.memory_limit,
            None,
        )
    }
    /// Start a pool whose workers may make calls.
    ///
    /// The same pool as [`WorkerPool::start`] with a method registry installed on every worker's
    /// channel, including those started later to replace a recycled one. Two constructors rather than
    /// one taking an `Option`, because the distinction they draw is not "configured or not" but
    /// **capability or no capability**, and a caller that has to write `None` at the call site has to
    /// think about which one it means. The per-backend capability boundary is the argument for keeping
    /// that decision visible.
    pub fn start_with(
        name: &str,
        config: &WorkerConfig,
        call_handler: Option<Arc<MethodRegistry>>,
    ) -> Result<Self> {
        let spec = Spec::from_config(name, config)?;
        Self::start_spec(
            name,
            spec,
            worker_count(config.workers),
            config.max_requests,
            config.memory_limit,
            call_handler,
        )
    }

    /// Start a pool of workers somebody else started, by connecting to their relay.
    ///
    /// The counterpart of [`WorkerPool::start_with`] for a backend whose processes volucer does
    /// not own. It is the *same pool*: every slot is a handshake, an exchange thread and a lock,
    /// and only the way the far end comes to exist differs — see [`Link`].
    ///
    /// There is no memory limit here, and that is not an omission: `memory_limit_mb` recycles a
    /// worker by killing it, and a process volucer did not fork has no signal we may send. An
    /// attached pool bounds a leak with `max_requests` instead, which closes the connection and
    /// dials again — the supervisor's child sees end-of-file and exits, and its own supervisor
    /// forks a replacement. That is the recycling contract the two halves can actually share.
    pub fn start_attached(
        name: &str,
        config: &AttachConfig,
        call_handler: Option<Arc<MethodRegistry>>,
    ) -> Result<Self> {
        let spec = Spec::from_attach_config(name, config)?;
        let count = spec
            .attached_workers()
            .expect("an attach spec always carries its connection count");
        Self::start_spec(name, spec, count, config.max_requests, None, call_handler)
    }

    /// Build the pool once the spec and the slot count are known.
    ///
    /// The one place that boots slots, so the two constructors above cannot drift: they differ
    /// only in how they produce a `Spec` and a count, and everything from the boot loop on is
    /// identical for a spawned and an attached worker.
    fn start_spec(
        name: &str,
        spec: Spec,
        count: u32,
        max_requests: Option<u64>,
        memory_limit: Option<volucer_core::ByteSize>,
        call_handler: Option<Arc<MethodRegistry>>,
    ) -> Result<Self> {
        let guard = LifecycleGuard::new(&format!("volucer-{name}")).map_err(|source| {
            ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("could not create the process lifecycle guard: {source}"),
            }
        })?;

        let mut slots = Vec::with_capacity(count as usize);
        for index in 0..count {
            // A failure here returns early, and `slots` is dropped — which kills
            // every worker that did start, so a partial pool leaves nothing
            // behind. That is why the booted workers are collected as `Slot`s and not
            // as the `Ready`s `boot` returns: `Slot::drop` reaps the process and
            // `Ready` has no `Drop` at all, so a vector of `Ready`s would leak every
            // PHP child this loop had already started.
            let ready = boot(name, &spec, index, &guard, call_handler.as_ref())?;
            slots.push(Mutex::new(Slot::from_boot(ready, index)));
        }
        // Collected after the loop rather than inside it, from the same spec that bound
        // them, so the paths a pool unlinks are exactly the ones it asked to bind. Doing it
        // inside the loop would need a second `?` path that also cleans up.
        let socket_paths: Vec<PathBuf> = (0..count).filter_map(|i| spec.worker_socket(i)).collect();

        // Computed before `slots` is moved into the pool, from the handshakes that just completed.
        // After construction it is maintained by `refresh_stream_capability` on every replacement —
        // never derived per request, which is what this cache exists to prevent.
        let all_slots_stream_bodies = !slots.is_empty()
            && slots.iter().all(|slot| {
                slot.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .hello
                    .stream_request_body
            });
        // The same sweep, for the same reason: a pool serves a WebSocket connection only when every
        // worker in it can, so one worker on an SDK that predates the capability vetoes the pool.
        let all_slots_serve_websockets = !slots.is_empty()
            && slots.iter().all(|slot| {
                slot.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .hello
                    .websocket
            });

        // Per slot, read from the same handshakes, because a later refresh that cannot lock a busy
        // slot has to fall back to something: this slot's own last observation rather than a guess.
        let stream_capable: Box<[AtomicBool]> = slots
            .iter()
            .map(|slot| {
                AtomicBool::new(
                    slot.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .hello
                        .stream_request_body,
                )
            })
            .collect();

        // **Every** slot, not any: a pool with one worker that cannot answer a `PING` must not ping
        // the others, because the failure mode of getting it wrong is a respawn loop rather than a
        // slower request. A replacement that fails to advertise the capability switches it off
        // again — checked per slot in `keepalive_once`, because that is the only place a replaced
        // worker's handshake is read before a ping is sent to it.
        let starts_keepalive = {
            let advertised: Vec<bool> = slots
                .iter()
                .map(|slot| {
                    slot.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .hello
                        .answers_ping
                })
                .collect();
            every_slot_answers_ping(&advertised)
        };

        // Created only when a keepalive will run, so a pool that never pings holds no parker and its
        // `Drop` has nothing to wake.
        let keepalive_parker =
            (spec.keepalive.is_some() && starts_keepalive).then(KeepaliveParker::new);

        // Read before `spec` is moved into the pool below: it decides whether the two counters are
        // allocated at all, and whether any request path reads a clock for them.
        let measure_wait = spec.measure_wait;

        let pool = WorkerPool {
            name: name.to_string(),
            spec: Arc::new(spec),
            // Reversed so that taking from the head serves slot 0 first: a cold pool's
            // traffic then lands in index order, which makes a log or a diagnostic read
            // the way it was configured.
            free: Mutex::new(FreeSlots {
                ids: (0..slots.len()).rev().collect(),
                waiters: 0,
            }),
            released: Condvar::new(),
            slot_freed: tokio::sync::Notify::new(),
            max_wait: MAX_SLOT_WAIT,
            slots,
            wait_us: if measure_wait {
                (0..count as usize).map(|_| AtomicU64::new(0)).collect()
            } else {
                Vec::new()
            },
            wait_buckets: if measure_wait {
                (0..WAIT_BUCKETS).map(|_| AtomicU64::new(0)).collect()
            } else {
                Box::new([])
            },
            measure_wait,
            served: AtomicU64::new(0),
            memory_limit_bytes: memory_limit.map(volucer_core::ByteSize::as_u64),
            max_requests,
            pending_metrics: Mutex::new(PendingMetrics::default()),
            socket_paths,
            guard,
            call_handler,
            // Seeded from the value computed above rather than `false`: the field is only ever
            // assigned here (every later write goes through `refresh_stream_capability`, which holds
            // `&self`), so a literal would have to be right before the pool can serve. It is not
            // re-derived afterwards because there is no `&self` to derive it from until `pool`
            // exists.
            all_slots_stream_bodies: AtomicBool::new(all_slots_stream_bodies),
            all_slots_serve_websockets: AtomicBool::new(all_slots_serve_websockets),
            // Seeded from the same handshakes the pool-wide cache was computed from, so the two
            // cannot start out disagreeing. One flag per slot, always: unlike the keepalive's
            // bookkeeping this one is read by a refresh that may have been triggered by any slot, so
            // it cannot be sized to "only when in use".
            stream_capable,
            // **Only on when a worker actually advertised the capability**, not merely when the key
            // was set. A deployment that writes `idle_ping_ms` and attaches an SDK that cannot answer
            // a `PING` never sends one, because discovery-by-destruction is what pinging an
            // unadvertised worker amounts to.
            keepalive_on: AtomicBool::new(starts_keepalive),
            // One flag per slot, but only when a keepalive exists: an empty slice keeps a pool that
            // never pings from paying for the bookkeeping at all.
            //
            // **Seeded `false`, i.e. not used**, so the very first sweep pings a pool that has just
            // booted. That is the case the keepalive most needs to cover: a server started, warmed
            // once, and then left quiet is exactly how the pool lost every child in the measurement
            // this feature came from. Seeding `true` would leave a booted-and-idle pool unprotected
            // for one whole period, which is the only period that matters when nobody is calling.
            used_since_sweep: if keepalive_parker.is_some() {
                (0..count as usize)
                    .map(|_| AtomicBool::new(false))
                    .collect()
            } else {
                Box::new([])
            },
            // Always sized: the free list is the request path's own bookkeeping, and this mirrors it
            // rather than being derived from it. One relaxed load per lease is cheaper than the lock
            // it stands in for.
            leased: (0..count as usize)
                .map(|_| AtomicBool::new(false))
                .collect(),
            keepalive_parker,
            keepalive_started: AtomicBool::new(false),
            pings_sent: AtomicU64::new(0),
        };

        tracing::info!(
            backend = %pool.name,
            workers = pool.slots.len(),
            // The command for a spawned pool, the relay for an attached one: the thing an
            // operator looks for first when a pool misbehaves. A socket-transport pool's
            // address is part of it, because the transport is invisible on the wire and the
            // address is the one thing that has to be checked when no worker connects.
            target = %pool.spec.describe(),
            "worker pool started"
        );
        Ok(pool)
    }

    /// Number of workers in the pool, which does not change.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The mean time a request waited for a slot, in microseconds.
    ///
    /// The request path times each request from the moment it asks for a slot to the
    /// moment it holds one, and adds that up here; the mean is over the requests this
    /// backend served, not over the slots, so it is comparable with the client-side
    /// figures a load generator reports. It is the queueing half of a request's latency:
    /// a slot is held for the whole request, so this is time spent behind another
    /// request rather than any time the worker spent working.
    ///
    /// Its floor is not zero: the measurement spans the scan as well as the serving
    /// lock, because a request can wait in either, so every request contributes the cost
    /// of a lock taken and released to ask a question - microseconds, against the
    /// milliseconds a real queue is made of.
    ///
    /// Read at shutdown and reported in the log. Near zero on a pool whose workers were
    /// never contended for, which is the answer that matters: it is what says a slow
    /// tail belongs to the front-end or the load generator rather than to the pool.
    ///
    /// Its floor is not zero. The measurement spans the scan as well as the serving
    /// lock, because a request can wait in either, so every request contributes the cost
    /// of a lock taken and released to ask a question — microseconds, against the
    /// milliseconds a real queue is made of. A figure of a few microseconds on an idle
    /// pool is that cost, not contention.
    pub fn mean_slot_wait_us(&self) -> Option<u64> {
        // Empty means nothing was measured, which `total / served` would otherwise report as
        // `0` and read as an idle pool rather than an uninstrumented one.
        if self.wait_us.is_empty() {
            return None;
        }
        let total: u64 = self
            .wait_us
            .iter()
            .map(|us| us.load(Ordering::Relaxed))
            .sum();
        let served = self.served.load(Ordering::Relaxed);
        // A pool that served nothing has no mean to report; that is still "measured", but there
        // is no quotient, and inventing one would be a number nobody asked for.
        (served != 0).then(|| total / served)
    }

    /// The largest wait that at most `fraction` of requests exceeded, in microseconds.
    ///
    /// The pool's own p99, or p50, or whatever fraction is asked for - the counterpart of
    /// the client's figure, measured inside the pool so the two can be compared without a
    /// load generator in between. A histogram edge rather than an exact sample, so the
    /// answer is never smaller than the truth; see [`bucket_upper_edge`].
    pub fn slot_wait_percentile_us(&self, fraction: f64) -> Option<u64> {
        if !self.measure_wait {
            return None;
        }
        let served = self.served.load(Ordering::Relaxed);
        if served == 0 {
            return None;
        }
        let counts: Vec<u64> = self
            .wait_buckets
            .iter()
            .map(|bucket| bucket.load(Ordering::Relaxed))
            .collect();
        let mut cumulative = 0u64;
        for (index, count) in counts.iter().enumerate() {
            cumulative += count;
            if cumulative as f64 >= fraction * served as f64 {
                return Some(bucket_upper_edge(index));
            }
        }
        Some(bucket_upper_edge(WAIT_BUCKETS - 1))
    }

    /// Requests this pool attempted, which is the denominator of the means above.
    pub fn requests_served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    /// The slot with the most wait attributed to it, and that wait in microseconds.
    ///
    /// The counterpart of [`WorkerPool::mean_slot_wait_us`]: a mean hides the shape
    /// this exists to detect, where one slot takes the queueing and the rest are idle.
    pub fn busiest_slot_wait_us(&self) -> Option<(usize, u64)> {
        if !self.measure_wait {
            return None;
        }
        self.wait_us
            .iter()
            .enumerate()
            .map(|(index, us)| (index, us.load(Ordering::Relaxed)))
            .max_by_key(|(_, us)| *us)
    }

    /// Charge one request's wait for a slot to the counters the shutdown report reads.
    ///
    /// `queued_at` is the acquisition's `Instant`, or `None` when this pool is not measuring. The
    /// `Option` carries the decision rather than a closure so that the clock is read once, at the
    /// one place it is taken, and only when someone will read the answer — on a host whose
    /// clocksource is `xen`, reading it is a syscall rather than a vDSO call.
    #[inline]
    fn record_wait_us(&self, index: usize, queued_at: Option<Instant>) {
        let Some(queued_at) = queued_at else {
            return;
        };
        let waited_us = queued_at.elapsed().as_micros() as u64;
        if let Some(counter) = self.wait_us.get(index) {
            counter.fetch_add(waited_us, Ordering::Relaxed);
        }
        if let Some(bucket) = self.wait_buckets.get(wait_bucket(waited_us)) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The process ids of the workers, for diagnostics and tests.
    ///
    /// A replaced worker gets a new one, so this is also how a test observes a
    /// recycle without having to make the pool report it.
    pub fn pids(&self) -> Vec<u32> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.link.id())
            .collect()
    }

    /// What each worker last reported as its peak resident set, in bytes.
    ///
    /// Zero until a worker has served a request, because the figure comes from
    /// the `END` frame and a worker that has served nothing has not reported one.
    pub fn peak_memory_bytes(&self) -> Vec<u64> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.peak_memory_bytes)
            .collect()
    }

    /// The PHP version each worker reported at handshake.
    ///
    /// Worth knowing at startup: a pool running an unexpected PHP version is a
    /// deployment problem, and the handshake is the only place it is ever said.
    /// Owned strings rather than borrows, because the values live behind a lock
    /// that is released as soon as this returns.
    pub fn php_versions(&self) -> Vec<String> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.hello.php_version.clone())
            .collect()
    }

    /// Whether each worker agreed to omit the per-frame checksum.
    ///
    /// The worker's *answer*, recorded from its `HELLO_ACK`, not the pool's configuration: a
    /// worker running an SDK that predates the option answers `false` whatever was offered, and
    /// an operator comparing this against `checksum = "optional"` is the only way to see the
    /// difference. A `false` here while the configuration says `optional` means that worker is
    /// still hashing every frame.
    pub fn no_checksum_agreed(&self) -> Vec<bool> {
        self.locked_slots()
            .iter()
            .map(|slot| slot.hello.no_checksum)
            .collect()
    }

    /// Serve one request whose body is still arriving, forwarding it as it comes.
    ///
    /// Returns only when the **response** is complete, exactly like [`Self::request`]: the request
    /// body is what is streamed, not the response — that is [`Self::request_relayed`]'s job, and
    /// conflating the two would make `max_body_bytes` and `stream_threshold_bytes` describe the same
    /// request in opposite directions.
    ///
    /// # Why this takes a closure rather than a buffer
    ///
    /// The body crosses a thread boundary here: this function runs on the exchange thread's
    /// caller, and the bytes arrive on a runtime thread reading the client's socket. A closure that
    /// **pulls** is what avoids a second thread: the exchange thread calls it and blocks until the
    /// next piece is ready, so the HTTP front-end's bounded channel is the backpressure and the
    /// client feels it. A `Vec` would put the whole upload in memory, which is the bug this exists
    /// to remove.
    ///
    /// # Preconditions
    ///
    /// The caller must have checked [`Self::streams_request_bodies`] and must pass a head with no
    /// `body_len` and with `flags::STREAMED` set. Both are the front-end's responsibility because it
    /// is the only place that knows the request will not have to be retried: a streamed body cannot
    /// be replayed, since its bytes were consumed from a socket that is now empty.
    pub fn request_streaming(
        &self,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> Result<Response> {
        self.attempt_streaming(request, chunks)
            .map_err(|failure| failure.source)
    }

    /// One try at a streamed request.
    ///
    /// **Deliberately no retry**, unlike [`Self::attempt`]'s caller. A buffered body can be sent a
    /// second time because the pool still holds it; a streamed one was consumed from the client's
    /// socket frame by frame and there is nothing left to send. A retry here would deliver a
    /// truncated body and claim success.
    fn attempt_streaming(
        &self,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> std::result::Result<Response, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire().map_err(|source| FailedAttempt {
            source,
            retryable: false,
        })?;
        let index = lease.index();
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Checked *before* the head goes out, and this is the one place it matters most: a worker
        // that cannot read a streamed body would either refuse the frame (and the sender would then
        // block forever on a body nobody drains) or, if it silently read `body_len` as absent, treat
        // the first `BODY` frame as the answer to its request. So a slot that is not capable is
        // reported rather than used, and the front-end only calls this when the whole pool is.
        if !slot.hello.stream_request_body {
            return Err(FailedAttempt {
                source: ServerError::NoWorker {
                    backend: self.name.clone(),
                },
                retryable: false,
            });
        }

        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: false,
            });
        }

        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(None);
            encode_head(&draft)
        };

        let outcome = match slot.exchange.as_mut() {
            Some(SlotExchange::Threaded(exchange)) => {
                exchange.request_streaming(head, chunks, self.spec.request_timeout)
            }
            // **An attached slot answers this on the blocking bridge.** A streamed *request* body
            // arrives from the client through a closure that blocks, so this path is already one
            // thread per upload and gains nothing from being a future. The frame ownership and the
            // deadline are the same either way, and the front-end takes this path only when the
            // worker advertised `stream_request_body` and the body has no declared length.
            Some(SlotExchange::Awaited(exchange)) => {
                let connection = Arc::clone(exchange);
                let waiting = Arc::clone(&connection);
                let timeout = self.spec.request_timeout;
                connection.block_on(async move {
                    let mut stage = RequestStage::Sending;
                    let mut track = |reported: RequestStage| stage = reported;
                    match waiting
                        .request_streaming(head, chunks, &mut track, timeout)
                        .await
                    {
                        Ok(response) => Ok(response),
                        Err(source) => Err((stage, source)),
                    }
                })
            }
            None => Err((
                RequestStage::Sending,
                WorkerError::Closed("the worker has no exchange".to_string()),
            )),
        };

        match outcome {
            Ok(response) => {
                // The worker has read this body to `LAST` and written its whole answer, so its pipes
                // are at a frame boundary and the slot goes back into rotation exactly as a buffered
                // request leaves it. `after_response` is the same recycling decision — a worker past
                // `max_requests` or over its memory ceiling is replaced here, not later.
                if !response.metrics.is_empty() {
                    self.stash_metrics(response.metrics.to_vec());
                }
                self.after_response(&mut slot, &response);
                drop(slot);
                drop(lease);
                Ok(render(response))
            }
            Err((stage, source)) => {
                if source.is_fatal() {
                    slot.terminate();
                }
                // `may_retry` is not consulted, and `stage` is kept only so a log line can say where
                // it broke: a streamed request body has been consumed from the client's socket, so
                // there is nothing left to replay. `retryable: false` is the honest answer whatever
                // the verb is.
                let _ = stage;
                drop(slot);
                Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable: false,
                })
            }
        }
    }

    /// Whether this pool can stream a request body instead of buffering it.
    ///
    /// `true` only when **every** slot advertised `stream_request_body`, because a caller that got
    /// `true` here and then landed on a slot that did not would have to fall back after the body was
    /// already half-read — and a body can only be drained once. The conservative answer costs one
    /// `Vec` per upload on a mixed pool, which is exactly what happened before this existed;
    /// the optimistic one would corrupt a request.
    ///
    /// A pool whose workers are all older than the capability answers `false` for the same reason,
    /// which is what makes this safe to ship before every SDK has caught up.
    pub fn streams_request_bodies(&self) -> bool {
        self.all_slots_stream_bodies.load(Ordering::Relaxed)
    }

    /// Recompute [`Self::all_slots_stream_bodies`] after a slot was replaced.
    ///
    /// Called from every path that boots a replacement, so the cached answer can only ever be
    /// conservative: a pool that respawns one worker on an SDK without the capability stops
    /// advertising it, which is the direction the rule above requires. Cheap and rare — once per
    /// replacement, never per request.
    ///
    /// # `try_lock`, and why this is not `locked_slots`
    ///
    /// **Most callers hold the slot they just replaced**, so a `lock` here would re-lock a
    /// `std::sync::Mutex` from the thread that already owns it and hang that thread for the life of the
    /// process. That is not a theoretical objection: the first version of this cache used `lock`, and
    /// `a_worker_that_asks_to_be_recycled_is_replaced` deadlocked — 0.1 s of CPU in 15 minutes — because
    /// `after_response` and `PoolEnding::finish` both refresh while their guard is live.
    ///
    /// `slot` names the one guard the caller is known to hold, so it is read through that guard and
    /// never locked again. Every other slot is `try_lock`ed, for the reason
    /// [`Self::worker_status`] gives at length: this is reachable from an exchange thread whose own
    /// worker is mid-request.
    ///
    /// # A slot that cannot be locked is *unknown*, not "no", and unknown is not cached
    ///
    /// A busy sibling is not evidence about the worker inside it, so folding it into the answer
    /// would publish a `false` this pool has never observed — and because the cache is only written
    /// here, one replacement during a busy period would advertise "cannot stream" until the *next*
    /// replacement, which on a quiet deployment could be never. Every upload in between would be
    /// buffered. So a `WouldBlock` **leaves the cached value alone** rather than storing the
    /// conservative guess: the earlier `true` came from handshakes that were actually read, and it
    /// stays true until something is actually observed to contradict it.
    ///
    /// That is also why the answer is kept **per slot** rather than as one boolean: the value a
    /// replacement contributes is stored on the slot it belongs to, so a later refresh with the lock
    /// in hand can fold it in without having to observe the busy one again.
    fn refresh_stream_capability(&self, slot: Option<(usize, &Slot)>) {
        // The slot this caller holds is read through its own guard; every other slot is
        // `try_lock`ed. `None` means "could not observe", which the fold treats as "last answer
        // stands" rather than as a guess.
        let observed: Vec<Option<bool>> = self
            .slots
            .iter()
            .enumerate()
            .map(|(index, candidate)| match slot {
                Some((held, held_slot)) if held == index => {
                    Some(held_slot.hello.stream_request_body)
                }
                _ => match candidate.try_lock() {
                    Ok(guard) => Some(guard.hello.stream_request_body),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        Some(poisoned.into_inner().hello.stream_request_body)
                    }
                    // Busy: this slot's own cached answer stands, which is an answer that was read
                    // from a handshake rather than a guess.
                    Err(std::sync::TryLockError::WouldBlock) => None,
                },
            })
            .collect();
        let all = fold_stream_capability(&self.stream_capable, &observed);
        self.all_slots_stream_bodies.store(all, Ordering::Relaxed);

        // **The WebSocket capability is swept in the same pass**, and the reason is the one the
        // streaming flag's own note gives: a second sweep would be a second place to remember, and the
        // two would drift the first time a replacement path was added. The difference is only the
        // direction of the fold ? a slot that cannot stream costs a buffered `Vec`, while a slot that
        // cannot serve a WebSocket would be handed a connection's event it cannot answer, so the same
        // conservative `false` is the safe answer for both.
        let observed: Vec<Option<bool>> = self
            .slots
            .iter()
            .enumerate()
            .map(|(index, candidate)| match slot {
                Some((held, held_slot)) if held == index => Some(held_slot.hello.websocket),
                _ => match candidate.try_lock() {
                    Ok(guard) => Some(guard.hello.websocket),
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        Some(poisoned.into_inner().hello.websocket)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => None,
                },
            })
            .collect();
        let all = fold_stream_capability(&self.stream_capable, &observed);
        self.all_slots_serve_websockets
            .store(all, Ordering::Relaxed);
    }

    /// Whether this pool can serve a WebSocket connection's events.
    ///
    /// `true` only when **every** slot advertised `websocket`, for the reason
    /// [`Self::streams_request_bodies`] states about its own flag: the caller that got `true` and then
    /// landed on a slot that never advertised it would hand a connection's event to a worker that
    /// cannot answer. The conservative answer refuses the upgrade at the handshake, which is a client
    /// that retries rather than a client that believes it is connected.
    pub fn serves_websockets(&self) -> bool {
        self.all_slots_serve_websockets.load(Ordering::Relaxed)
    }

    /// Start the thread that keeps idle workers from timing themselves out.
    ///
    /// Called once the pool is shared, which is `Backend::new` — see [`Self::keepalive_started`] for
    /// why the constructor cannot do it. Idempotent, so a caller that is unsure cannot start two
    /// threads pinging the same workers.
    ///
    /// # Why a thread and not a `tokio` task
    ///
    /// The pool is built before any runtime exists — `Dispatcher::from_config` runs ahead of every
    /// listener, so a misconfigured backend is reported before a port is occupied — and a
    /// `spawn_blocking` thread is reachable from a `std` context where a runtime task is not. The
    /// thread does one `PING` per period and is asleep the rest of the time, so its cost is a parked
    /// thread and one wake per period per pool, not per slot and not per request.
    ///
    /// # Why it holds a `Weak`
    ///
    /// The thread outlives nothing: it upgrades to the pool for each sweep and drops the reference
    /// before sleeping. A `Drop` that signalled `keepalive_stop` is therefore the only coordination
    /// needed, and the thread cannot keep a pool alive — which matters, because a pool that leaked a
    /// live thread would leak every PHP process it owns.
    /// Whether this pool is currently keeping its idle workers alive.
    ///
    /// `false` for a pool with no `idle_ping_ms`, for one whose workers did not advertise
    /// [`HelloAck::answers_ping`], and for one whose keepalive switched itself off after a failed
    /// probe. The three are deliberately one answer: an operator asking "why is my pool still losing
    /// workers when I set `idle_ping_ms`" needs to know the keepalive is not running, and the log
    /// line at startup or at the failure says which of the three it was.
    ///
    /// [`HelloAck::answers_ping`]: volucer_worker::HelloAck::answers_ping
    pub fn keepalive_running(&self) -> bool {
        self.spec.keepalive.is_some() && self.keepalive_on.load(Ordering::Relaxed)
    }

    /// How many `PING`s this pool has sent and had answered.
    ///
    /// The number that distinguishes "the keepalive is working" from "the keepalive was configured
    /// and did nothing". Both look identical from the outside, because the failure it defends against
    /// is silent — so a sweep that finds no idle slot, or one whose capability gate never opened, is
    /// otherwise indistinguishable from a healthy pool.
    pub fn pings_sent(&self) -> u64 {
        self.pings_sent.load(Ordering::Relaxed)
    }

    pub(crate) fn start_keepalive(self: &Arc<Self>, period: Duration) {
        if self.keepalive_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = Arc::downgrade(self);
        let name = self.name.clone();
        let Some(parker) = self.keepalive_parker.as_ref().map(Arc::clone) else {
            return;
        };

        let spawned = std::thread::Builder::new()
            .name(format!("volucer-keepalive-{name}"))
            .spawn(move || {
                tracing::debug!(backend = %name, ?period, "worker keepalive started");
                loop {
                    // Parked until the period expires or the pool is dropped, whichever is first, so
                    // shutdown is immediate rather than up to one period late.
                    if parker.wait_for(period) {
                        return;
                    }
                    let Some(upgraded) = pool.upgrade() else {
                        return;
                    };
                    if !upgraded.keepalive_on.load(Ordering::Relaxed) {
                        tracing::debug!(backend = %name, "worker keepalive is off; stopping");
                        return;
                    }
                    upgraded.keepalive_once();
                    drop(upgraded);
                }
            });

        if let Err(err) = spawned {
            tracing::warn!(
                backend = %self.name,
                %err,
                "could not start the worker keepalive thread; workers will not be pinged"
            );
        }
    }

    /// Ping every slot that is idle, once.
    ///
    /// # Only idle slots, and the slot lock is what proves it
    ///
    /// A slot that a request holds cannot be locked, so `try_lock` failing *is* the "busy" answer —
    /// no extra state, and no way for the two to disagree. That matters because the ping crosses the
    /// same connection a request uses: pinging a slot mid-request would put a frame into a response
    /// the front-end is reading.
    ///
    /// # A failure switches the keepalive off rather than killing the worker
    ///
    /// A worker that does not answer a `PING` is either broken or does not speak it, and the two look
    /// identical from here. Killing it would be a respawn per period for the second case, so the pool
    /// stops pinging instead and says so once. The worker is left exactly as it would have been had
    /// the key never been set.
    /// `pub` rather than private so a test can drive one sweep on demand instead of waiting out the
    /// thread's period. The sweep is the whole of the behaviour and the thread around it is only a
    /// parking loop, so this is the surface worth testing — but it is not part of the deployment
    /// surface, and nothing calls it except that thread.
    pub fn keepalive_once(&self) {
        if self.spec.keepalive.is_none() {
            return;
        }

        for (index, slot) in self.slots.iter().enumerate() {
            if !self.keepalive_on.load(Ordering::Relaxed) {
                return;
            }

            // **Leased first, and the order matters.** `try_lock` succeeding does not mean the
            // worker is idle: an awaited request releases the slot's mutex before it awaits the
            // exchange, so the mutex is unlocked for the whole time the worker is thinking. The free
            // list is the pool's own answer to "may a request be given this slot", written under the
            // same lock at the moment it is taken and returned.
            if is_leased(&self.leased, index) {
                continue;
            }

            let mut guard = match slot.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                // Reserved by another path between the check above and here — a rolling restart's
                // `take_specific`, or a request that took it in that window. Serving a request,
                // which is the definition of "not idle".
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };

            // A slot whose worker is gone has nothing to ping; the ordinary request path replaces it
            // on the next lease, and doing it here would race that path for the same slot.
            if guard.exchange.is_none() || !guard.link.is_alive() {
                continue;
            }

            // **A request has finished on this connection since the last sweep, so it is not idle.**
            // The flag is set by `release` and claimed here, which makes one sweep act on every slot
            // that has been quiet since the previous one — no timer arithmetic to jitter, and no way
            // for "the sweep never ran" to look like "every ping succeeded". `claim_idle` is where
            // the direction of the flag is stated.
            if claim_idle(&self.used_since_sweep, index) {
                continue;
            }

            // **A slot whose worker did not advertise `answers_ping` is never pinged**, and it is
            // checked here rather than only at construction because a slot can be *replaced*.
            // `keepalive_on` was computed once from the booted pool and a replacement never touched
            // it, so a worker swapped for an older SDK — or for a third-party one, which is the case
            // this whole feature exists for — would have been sent a `PING` it treats as an unknown
            // frame type. That worker exits rather than ignoring it, so the pool would lose a
            // healthy slot every period: exactly the failure the keepalive was added to prevent,
            // reached from the other direction.
            //
            // Checked on the slot's own handshake instead of recomputing a pool-wide flag, because
            // the answer is per worker and the sweep already holds the lock that makes it readable.
            if !guard.hello.answers_ping {
                tracing::debug!(
                    backend = %self.name,
                    slot = index,
                    "a replacement worker does not advertise `answers_ping`; the keepalive is off \
                     for this backend"
                );
                self.keepalive_on.store(false, Ordering::Relaxed);
                return;
            }

            match guard.exchange.as_mut().map(|e| e.ping(PING_TIMEOUT)) {
                Some(Ok(())) => {
                    self.pings_sent.fetch_add(1, Ordering::Relaxed);
                }
                Some(Err((_, source))) => {
                    // Off for the whole pool, once, because the next slot will fail identically.
                    self.keepalive_on.store(false, Ordering::Relaxed);
                    tracing::warn!(
                        backend = %self.name,
                        slot = index,
                        %source,
                        "a worker did not answer a keepalive ping; the keepalive is now off for \
                         this backend, and workers are reached exactly as they were before \
                         `idle_ping_ms` was set"
                    );
                    return;
                }
                None => {}
            }
        }
    }

    /// This pool's workers, one entry each, for `workers.list`.
    ///
    /// `backend` is left empty and filled in by the caller that knows what this pool is called — the
    /// dispatcher — because a pool does not know its own configured name in the sense a list needs: it
    /// has one, but it is a label for logs, and a status entry whose backend came from the pool could
    /// disagree with the key the dispatcher indexed it under.
    ///
    /// # `try_lock`, never `lock`, and why that is not a shortcut
    ///
    /// **This method is reachable from a call, and a call is served on the exchange thread of a worker
    /// whose request is in flight** — which holds that worker's slot lock for the whole of the request.
    /// So a `workers.list` that took each slot lock in turn would block on the caller's *own* slot,
    /// waiting for a lock the caller is holding. That is not a theoretical race: it is what the first
    /// end-to-end test of the call plane did, hanging until the 30-second request deadline killed the
    /// worker with no hint of which call was to blame. It is also why `locked_slots`'s "the lock is never
    /// held across a request" is no longer true — a call runs *inside* one.
    ///
    /// `try_lock` turns that into an answer. A contended slot is one that is serving a request right now,
    /// which is precisely what `idle: false` means, so it is described correctly rather than skipped or
    /// waited for. Its counters are behind the lock the request holds and are reported as zero, which is
    /// the honest value for "not observable from here" — and they are not actionable anyway: a worker
    /// serving a request cannot be reset, `WorkerPool::restart` refuses it with `AllBusy`.
    ///
    /// A poisoned lock is reported the same way. It should not happen — the only panic inside a slot is
    /// caught by `catch_unwind` in the codec — and a pool whose locks are poisoned is not one to hand
    /// work to, so "not idle, nothing known" is the safer of the two available answers.
    pub fn worker_status(&self) -> Vec<crate::calls::WorkerStatus> {
        // The free list is read **once**, before the slots are, so one answer describes one instant: a
        // slot cannot be described as idle here and taken a microsecond later by a request that this
        // list never saw.
        let free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ids
            .clone();
        self.slots
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let unobserved = crate::calls::WorkerStatus {
                    backend: String::new(),
                    index,
                    slot: index,
                    pid: 0,
                    idle: false,
                    served: 0,
                    memory_bytes: 0,
                    runtime: String::new(),
                    boot_id: 0,
                };
                match slot.try_lock() {
                    Ok(slot) => crate::calls::WorkerStatus {
                        pid: slot.link.id(),
                        idle: free.contains(&index),
                        served: slot.served,
                        memory_bytes: slot.peak_memory_bytes,
                        runtime: format!("{} ({})", slot.hello.php_version, slot.hello.sapi),
                        boot_id: slot.hello.boot_id,
                        ..unobserved
                    },
                    Err(_) => unobserved,
                }
            })
            .collect()
    }

    /// Every slot, locked in turn.
    ///
    /// The lock is held only long enough to read a field, so this is safe from any thread that is *not*
    /// serving one of these workers. It is **not** safe from the exchange thread: a call is handled there
    /// while its request holds the slot lock, so a call that reached this would wait for itself; see
    /// [`WorkerPool::worker_status`] for the `try_lock` version the call path uses.
    fn locked_slots(&self) -> Vec<std::sync::MutexGuard<'_, Slot>> {
        self.slots
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
            .collect()
    }

    /// Whether this pool has at least one worker able to take a request.
    ///
    /// **A pool is ready when a slot is free, not when every worker is idle.** The distinction
    /// matters because a worker pool is built by starting every process and waiting for each to
    /// finish its handshake, and that takes as long as the application takes to boot — hundreds of
    /// milliseconds for a framework, more for one that opens database connections at boot. So a
    /// readiness probe that waited for all of them would hold traffic back long after the first
    /// worker could have answered, while one that answered immediately would send traffic to a pool
    /// that has nothing to serve it with.
    ///
    /// A free slot is exactly the condition the request path needs, which is why this asks it that
    /// way rather than counting handshakes: `free_slots` is already what `pick_slot` waits on, and a
    /// second, subtly different notion of "available" is how a readiness probe and a dispatcher come
    /// to disagree about whether a deployment is up.
    pub fn is_ready(&self) -> bool {
        self.free_slots() > 0
    }

    /// Hand one job to the next consumer in rotation.
    ///
    /// # Why this does not reuse `attempt`'s retry policy
    ///
    /// A request is replayed when the failure proves the application may not have run it — that is what
    /// `may_retry` decides, from the stage and the verb. **A job has no verb**, and a stage alone is not
    /// enough: a job that failed while `Sending` certainly did not reach the consumer, but the sensible
    /// answer there is not "try the next consumer" either — it is to hand the job back to the pipeline,
    /// where its `attempts` counter and its lease are the application's to reason about.
    ///
    /// So this reports the failure and the caller requeues. Doing it here would put a retry policy in the
    /// server that no application asked for, and it would be one that cannot be turned off: the two
    /// consumers of one job would be two different database transactions.
    ///
    /// The consumer's *fate* is still decided here, and the rule is the one a request uses: a fatal
    /// failure drops the exchange so the slot is replaced before it serves anything else, and a
    /// non-fatal one leaves the consumer in rotation.
    pub fn job(&self, pipeline: &str, job: &volucer_jobs::Job) -> Result<Ack> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire()?;
        let index = lease.index();
        // The same three counters the request path charges, and for the same reason: a consumer waiting
        // for a slot is queueing exactly as a request is, and a pool that published `requests_queue` and
        // the wait histogram as zero for a busy consumer pool would be a graph that says there is no
        // contention while jobs queue behind one another.
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);
        // Restored here: the job path is the one that *does* consume a duration, through
        // `after_job`, so its clock was never the dead one.
        let started = Instant::now();

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // The same question `attempt` asks and for the same reason: a leased slot can still hold a dead
        // consumer, and the process is the only thing that answers it.
        if !slot.is_available() {
            tracing::warn!(pool = %self.name, slot = index, "a consumer died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return match outcome {
                Ok(()) => Err(ServerError::NoWorker {
                    backend: self.name.clone(),
                }),
                Err(source) => Err(source),
            };
        }

        let outcome = match invoke_job(&mut slot, pipeline, job) {
            Ok((ack, metrics)) => {
                self.stash_metrics(metrics);
                ack
            }
            Err(AttemptError { source, .. }) => {
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source,
                });
            }
        };

        let duration = started.elapsed();
        self.after_job(&mut slot, &outcome, duration);
        Ok(outcome)
    }

    /// Hand one job back to its pipeline, whatever the reason.
    ///
    /// A free function rather than a method on the driver, because "requeue" means the same thing to
    /// every driver and a driver that could refuse it would be a driver whose `nack` is an error the
    /// caller cannot act on. The error is returned rather than logged so the caller can decide whether
    /// the *failure to requeue* is worth more than the failure that caused it.
    pub fn requeue(
        driver: &dyn volucer_jobs::Driver,
        pipeline: &str,
        reservation: &str,
    ) -> Result<()> {
        driver
            .nack(pipeline, reservation)
            .map_err(|source| ServerError::JobHandoff {
                reason: source.to_string(),
            })
    }

    /// Decide what a completed job means for the consumer that produced it.
    ///
    /// The counterpart of [`WorkerPool::after_response`], and it deliberately shares its *rules* rather
    /// than its code: the three recycling signals are the same three (the consumer asked, a count was
    /// reached, memory went over a limit), and reading them from an `Ack` instead of an `END` is the whole
    /// difference. The per-slot counter it reads is the same one — a slot serves one job at a time, so
    /// "served" is "handled" for a consumer pool, which is why `max_jobs` and `max_requests` are the same
    /// threshold under two names.
    ///
    /// `duration` is passed in rather than taken from the `Ack`: the figure a worker reports is the
    /// application's own time, and the pool's is the same span measured from this side. The pool's is
    /// what a recycle threshold on *slow work* would be built from, and it is not used for one today.
    fn after_job(&self, slot: &mut Slot, ack: &Ack, duration: Duration) {
        slot.served += 1;
        slot.peak_memory_bytes = ack.peak_memory_bytes;

        let mut recycle = if ack.keep_alive {
            None
        } else {
            Some("the consumer asked to be recycled")
        };

        if recycle.is_none() {
            if let Some(max) = self.max_requests {
                // `max_jobs` in the configuration, and `0` means never — the same rule the request
                // pool documents at length, and the same reason it is not a bare comparison.
                if max > 0 && slot.served >= max {
                    recycle = Some("max_jobs");
                }
            }
        }

        if recycle.is_none() {
            if let Some(limit) = self.memory_limit_bytes {
                if slot.peak_memory_bytes > limit {
                    recycle = Some("memory_limit_mb");
                }
            }
        }
        if let Some(reason) = recycle {
            tracing::debug!(
                pool = %self.name,
                pid = slot.link.id(),
                reason,
                duration_us = duration.as_micros() as u64,
                "recycling a consumer"
            );
            replace(
                &self.name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                slot,
            );
            self.refresh_stream_capability(Some((slot.index as usize, slot)));
        }
    }

    /// Jobs this pool has handed to its consumers.
    ///
    /// The same counter [`WorkerPool::requests_served`] reads, reported under the name that is true for a
    /// consumer pool. One counter rather than two, because `job` charges exactly what `attempt` charges —
    /// a slot wait, a bucket and a served count — and a second counter would be one more thing that can
    /// disagree with the recycling decision, which reads this one.
    pub fn jobs_served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    /// Publish this pool's gauges into a metrics registry.
    ///
    /// One call at one moment, so the numbers a scrape reads are one picture of the pool: the parts
    /// sum to the whole by construction. `total_workers` is written even when a pool has no workers
    /// yet, because "zero workers" is the answer a graph needs rather than a missing series.
    ///
    /// The per-worker figures come from the slots, which is why this holds every lock in turn — the
    /// same thing `pids` and `peak_memory_bytes` do, and safe for the same reason: no lock is held
    /// across a request.
    pub fn publish_metrics(&self, registry: &volucer_metrics::Registry) {
        // What the workers themselves emitted, first — so a sample from a worker that has since been
        // recycled still reaches the graph, and so this drain happens even if the pool turns out to
        // have no slots to describe below.
        //
        // Drained rather than copied, so a sample is never counted twice by two concurrent scrapes —
        // the `Mutex` makes the drain atomic, and the second scrape finds an empty queue.
        //
        // **The drain is not what bounds the queue**, and this comment used to say it was. Only a
        // scrape drains, and a deployment need not have one: with no `[status.metrics]` table nothing calls
        // this at all. The bound is `MAX_PENDING_METRICS`, applied where samples are pushed. What the
        // drain owes is the *drop count*, so a graph shows the gap rather than a flat line that looks
        // like an application which stopped emitting.
        let (samples, dropped_now) = {
            let mut pending = self
                .pending_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dropped_now = pending.take_unreported();
            (pending.drain(), dropped_now)
        };
        if dropped_now > 0 {
            volucer_metrics::http::count_dropped_metrics(registry, dropped_now);
        }
        for record in samples {
            // `record` rather than `observe`, because the *declaration* decides what a sample means:
            // a counter's is an increment and a gauge's is a reading, and a worker sending
            // `emitMetric('app_orders_total', 1.0)` has no way to say which. See `Registry::record`.
            //
            // An undeclared name is refused by the registry and counted there, which is the right
            // place for that answer: whether a name is known is a property of the registry, not of
            // the pool that forwarded it.
            if !registry.record(&record.name, &[], record.value) && !record.unit.is_empty() {
                // The unit is the one field with nowhere to go: Prometheus puts it in the *name*
                // (`_seconds`, `_bytes`), so a declaration that says `app_latency_seconds` has
                // already said it and the record's copy is redundant. Warned about only when the
                // sample was refused, because that is the case where the worker's own idea of the
                // name may be what disagreed — and a warning per sample on the accepted path would
                // be a log line per request.
                tracing::debug!(
                    metric = %record.name,
                    unit = %record.unit,
                    "a refused sample carried a unit; Prometheus takes the unit from the name"
                );
            }
        }

        // The free list is the pool's own answer to "which slots are available", so both the count
        // and the per-worker state are read from it rather than inferred from a second flag that
        // could disagree with it. Taken and released immediately: this is a reading, not a lease.
        //
        // A `HashSet` rather than a `Vec::contains`, because this runs once per scrape and the
        // membership test is inside a per-slot loop — quadratic on a pool large enough that the
        // numbers matter.
        let free_ids: std::collections::HashSet<usize> = {
            let free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free.ids.iter().copied().collect()
        };
        let idle = free_ids.len();

        let slots = self.locked_slots();
        let total = slots.len();
        let working = total.saturating_sub(idle);
        let mut workers = Vec::with_capacity(total);
        for (index, slot) in slots.iter().enumerate() {
            // A slot is either in the free list or leased by a request. There is no third state,
            // because a worker that fails is replaced rather than parked.
            let state = if free_ids.contains(&index) {
                volucer_metrics::http::state::READY
            } else {
                volucer_metrics::http::state::WORKING
            };
            workers.push(volucer_metrics::http::WorkerSnapshot {
                pid: slot.link.id(),
                state,
                // From the worker's own `END` frame, so it is the peak it reported and zero until it
                // has served something. Reporting the pool's own resident set instead would be a
                // different number wearing the same name.
                memory_bytes: slot.peak_memory_bytes,
            });
        }

        volucer_metrics::http::set_pool(
            registry,
            &volucer_metrics::http::PoolSnapshot {
                total_workers: total,
                workers_ready: idle,
                workers_working: working,
                // Nothing here can be "invalid": the pool replaces a worker that fails rather than
                // keeping it in the rotation, so a slot in the list is one that is expected to serve.
                // Reported as zero rather than omitted, because a dashboard that queries this wants a
                // line, and the absence of a line is indistinguishable from a broken exporter.
                workers_invalid: 0,
                workers,
            },
        );
    }

    /// Serve one request on the next worker in rotation.
    ///
    /// Takes `&self`, so the same pool can be serving other requests on other
    /// threads at the same time; each one holds only its own slot's lock, and
    /// only for as long as its worker needs.
    pub fn request(&self, request: &Request) -> Result<Response> {
        match self.attempt(request) {
            Err(failure) if failure.retryable => {
                // The worker died while this request was in flight, and the pool
                // has already replaced it. `invoke` decided a replay is sound: the
                // stage says whether the request could have been delivered, and the
                // verb says whether delivering it twice would matter. Without this
                // a recycled worker answers the request that landed during the
                // restart with a 502, which is a routine event rather than a fault:
                // `max_requests` recycling, a memory-limit recycle and a worker that
                // crashed and was restarted all land here.
                self.attempt(request).map_err(|failure| failure.source)
            }
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// Serve one request, relaying its body when the worker streams one.
    ///
    /// # Why this is a second entry point rather than a mode of [`Self::request`]
    ///
    /// The two differ in *when they answer*, not in what they answer with. `request` returns when
    /// the response is complete and owns nothing afterwards. This returns when the head is known
    /// and keeps the slot until the last byte, which is the only way a 1 GB generated download does
    /// not have to be held in memory — and it is the difference the front-ends already model as
    /// `Delivery`.
    ///
    /// # The three answers it can give, and why none of them is a fourth shape
    ///
    /// - `Buffered` — the worker measured its response, or `relay` refuses to relay it (an error
    ///   page, an `X-Sendfile` instruction). Byte-identical to what `request` would have returned.
    /// - `Relayed` — the head arrived and the body is arriving. The deployment's own policy decided
    ///   this, not the pool; a pool that guessed would make `stream_threshold_bytes` mean two things.
    /// - `Err` — nothing was opened, and the retry rule is the ordinary one.
    ///
    /// # The lease is released on the exchange thread
    ///
    /// **This is the part that must not be got wrong.** A worker's exchange thread is already
    /// running when a streamed body starts, and it is the only thread that may touch that worker's
    /// pipe. So the slot is handed to it, not held here: `on_end` releases the slot and takes the
    /// recycling decision after the last frame. Releasing at return time would let the pool hand the
    /// same worker a second request while the first response's body was still on its pipe — which
    /// interleaves two responses' frames, and a rolling restart would then kill a stream that looked
    /// idle.
    pub fn request_relayed(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self.attempt_relayed(request, relay) {
            Err(failure) if failure.retryable => self
                .attempt_relayed(request, relay)
                .map_err(|failure| failure.source),
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// [`Self::request_relayed`], without parking the calling thread while the worker thinks.
    ///
    /// The async counterpart of the streamed path, and it exists for the same reason
    /// [`Self::request_async`] does: the exchange is unchanged, only the waiting moves. The body
    /// still travels on `crate::relay`'s bounded channel from the worker's exchange thread to the
    /// front-end, so back-pressure and truncation behave exactly as they did.
    ///
    /// The lease is released by the exchange thread when the last frame is read — that is what
    /// `on_end` is for, and it is why this takes `&Arc<Self>` — so a relayed body outliving this
    /// call is the ordinary case, not a leak.
    pub async fn request_relayed_async(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self.attempt_relayed_async(request, relay).await {
            Err(failure) if failure.retryable => self
                .attempt_relayed_async(request, relay)
                .await
                .map_err(|failure| failure.source),
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// One try at an async relayed request, choosing the attempt that suits the pool's transport.
    ///
    /// Two attempts exist and the choice is a property of the *pool*, not of the request. A spawned
    /// worker's pipes are blocking, so its exchange runs on the worker's own thread and only the
    /// wait is awaited. An attached worker's connection is a socket the runtime drives, so its whole
    /// exchange — **including the slot acquisition** — is awaited inline. The acquisition is the
    /// part that had to differ: parking a runtime thread for a slot, a hundred times at `c=100`,
    /// consumes all twelve and leaves nothing running to release one.
    async fn attempt_relayed_async(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        if self.drives_connections() {
            return self.attempt_relayed_awaited(request, relay).await;
        }
        self.attempt_relayed_async_threaded(request, relay).await
    }

    /// Whether this pool's slots are connections a runtime drives, rather than threads.
    ///
    /// A property of the spec, so constant for the pool's life — which is why it can be asked per
    /// request without touching a slot, let alone locking one.
    ///
    /// **One question, not two.** It used to be `Launch::Attach(_) && runtime.is_some()`, which
    /// conflated *who started the process* with *who drives the connection*. Those are genuinely
    /// different: a `worker` on the socket transport is spawned by this server and its connection is
    /// still adoptable, so it should be awaited too. What actually decides it is the exchange the
    /// slot holds, and asking the spec's runtime is the cheap proxy for that (a slot's exchange can
    /// only be `Awaited` when a runtime exists to drive it).
    fn drives_connections(&self) -> bool {
        self.spec.runtime.is_some()
    }

    /// One try at an async relayed request on an attached worker's connection.
    ///
    /// Every wait here is a future: the lease (via [`Self::acquire_owned_async`]), the exchange, and
    /// the body's pump task. Nothing parks a thread, which is the whole reason this path exists.
    ///
    /// Everything *after* the acquisition — the slot lock, the liveness check, the respawn, the
    /// ending, the recycling decision — is deliberately the same code in the same order as
    /// [`Self::attempt_relayed`], because none of it differs for an awaited exchange. Only the wait
    /// moved.
    async fn attempt_relayed_awaited(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // One critical section for everything that needs the slot, and the wait is `await`ed
        // outside it: a `MutexGuard` across an `await` would make this future `!Send`, and the
        // front-end spawns it.
        let (connection, head) = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            let Some(connection) = slot.exchange.as_ref().and_then(SlotExchange::awaited) else {
                drop(slot);
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source: WorkerError::Closed(
                            "the worker has no awaited exchange".to_string(),
                        ),
                    },
                    retryable: true,
                });
            };
            (Arc::clone(connection), encode_relayed_head(request))
        };

        // The ending owns the lease, so the slot comes back when the body does — the same contract
        // the blocking path has.
        let started = Instant::now();
        let ending = PoolEnding {
            pool: Arc::clone(self),
            spec: Arc::clone(&self.spec),
            call_handler: self.call_handler.clone(),
            lease,
            started,
        };
        let ended = Arc::new(std::sync::Mutex::new(Some(ending)));
        let finished = Arc::clone(&ended);
        let callback = Box::new(move |done| {
            if let Some(ending) = finished.lock().ok().and_then(|mut held| held.take()) {
                ending.finish(done);
            }
        });

        // The connection is poisoned if this future is dropped before the exchange has finished.
        // See [`InvalidateOnDrop`]: the lease is released by `Drop`, so without this a cancelled
        // request hands the next one a connection holding half of its own exchange.
        let mut guard_connection = InvalidateOnDrop::new(Arc::clone(&connection));

        // **The opening is awaited under the request deadline.** A connected worker that accepts the
        // head and then never answers leaves this future pending for ever, and with it the lease —
        // the slot is never released and the pool shrinks by one per silent worker. The threaded
        // arm has always bounded this; `post_streamed_async` has no timer of its own, so the bound
        // has to be here.
        //
        // A timeout is `Reading` and therefore *not* retryable for a non-idempotent verb, which is
        // the same rule the threaded path's timeout follows: the bytes reached the worker, so a
        // replay could run the application twice.
        let opening = tokio::time::timeout(
            self.spec.request_timeout,
            connection.post_streamed_async(head, &request.body, relay, callback),
        )
        .await;
        let opening = match opening {
            Ok(opening) => opening,
            Err(_) => {
                // The worker is silent, which is exactly the condition `is_fatal` covers for a
                // read: it must not serve again. The lease is still inside `ended` at this point —
                // the callback has not run — so dropping `ended` here returns the slot as well.
                self.repair_streamed_slot(index, &ended);
                drop(ended);
                return Err(FailedAttempt {
                    retryable: may_retry(RequestStage::Reading, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source: WorkerError::Timeout(self.spec.request_timeout),
                    },
                });
            }
        };

        // The call returned, so the wire's position is known and the failure branch below repairs
        // the worker on its own terms.
        guard_connection.disarm();

        match opening {
            Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
            Ok(crate::pool::Opened::Relayed(opening)) => {
                Ok(crate::pool::Delivery::Relayed(opening.relayed))
            }
            Err((stage, source)) => {
                if source.is_fatal() {
                    self.repair_streamed_slot(index, &ended);
                }
                Err(FailedAttempt {
                    retryable: may_retry(stage, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                })
            }
        }
    }

    /// Replace the worker behind a streamed exchange that failed, **unless its ending already did**.
    ///
    /// A streamed response reports its own ending through `on_end`, which is
    /// [`PoolEnding::finish`] — and `finish` replaces the worker whenever `complete` is `false`,
    /// which is every fatal failure. So the caller that observes the failure must not replace it a
    /// second time: the slot it would grab already holds the *replacement*, and killing that one
    /// costs a healthy worker and a respawn for every streamed error.
    ///
    /// `ending` is the `Arc` the callback consumes, and taking the option is the ownership test. If
    /// it is already `None` the ending ran and cleaned up; if it is still `Some` the ending has not
    /// run — `post_streamed_async` returns before `on_end` on a connection that was already ended —
    /// and this caller is the only owner left.
    ///
    /// # Why not "is the exchange still the one that failed"
    ///
    /// That is the obvious alternative and it is a race: `finish` holds the slot lock only while it
    /// decides, so a comparison made here could see a replacement that `finish` installed and then
    /// be pre-empted by *another* request leasing that slot. The `Option` is set exactly once, by
    /// whoever reaches it first, so it cannot be misread.
    fn repair_streamed_slot(&self, index: usize, ending: &std::sync::Mutex<Option<PoolEnding>>) {
        // `None` is the proof that an ending ran: the callback `take`s the ending before calling
        // `PoolEnding::finish`, and `finish` is what replaces the worker when the body did not
        // complete. Replacing again here would kill the replacement it just installed.
        let ending_ran = match ending.lock() {
            Ok(held) => held.is_none(),
            // A poisoned lock means the callback panicked inside `finish`, so whether it replaced
            // anything is unknown. Replacing is the safe repair.
            Err(_) => false,
        };
        if ending_ran {
            return;
        }

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.exchange.is_some() {
            replace(
                &self.name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
        }
        drop(slot);
        self.refresh_stream_capability(None);
    }

    /// One try at an async relayed request on a spawned worker's exchange thread.
    async fn attempt_relayed_async_threaded(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        // The awaited acquisition, for the reason `attempt_async` gives: this is reached from
        // `request_relayed_async`, which the front-end awaits, so the thread waiting here is a new
        // runtime one. A pipe worker's *exchange* stays on its own thread — that is what this
        // attempt is for — but the *wait for a slot* has nothing to do with which thread owns a
        // pipe, and parking a runtime thread for it is the same stall either way.
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(Some(request.body.len() as u64));
            encode_head(&draft)
        };
        let timeout = self.spec.request_timeout;

        // The ending, built while the slot is held: it needs the pool's own state, and it runs on the
        // exchange thread once the last frame is read. Exactly the synchronous path's ending.
        let waiting = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            let started = Instant::now();
            let ending = PoolEnding {
                pool: Arc::clone(self),
                spec: Arc::clone(&self.spec),
                call_handler: self.call_handler.clone(),
                lease,
                started,
            };
            // Posted under the lock and awaited outside it, and the exchange stays in the slot — see
            // `attempt_async` for what moving it out cost.
            match slot.exchange.as_ref() {
                Some(SlotExchange::Threaded(exchange)) => {
                    match exchange.post_streamed_async(
                        head,
                        &request.body,
                        relay,
                        Box::new(move |done| ending.finish(done)),
                    ) {
                        Ok(waiting) => waiting,
                        Err((stage, source)) => {
                            drop(slot);
                            return Err(FailedAttempt {
                                source: ServerError::WorkerProtocol {
                                    backend: self.name.clone(),
                                    source,
                                },
                                retryable: may_retry(stage, request),
                            });
                        }
                    }
                }
                // An awaited slot never reaches here: `attempt_relayed_async` routes it to
                // `attempt_relayed_awaited` before the lease is taken. Reported rather than
                // panicked, because a panic would take the server down for one request.
                Some(SlotExchange::Awaited(_)) => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed(
                                "an awaited exchange reached the threaded attempt".to_string(),
                            ),
                        },
                        retryable: false,
                    });
                }
                None => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed("the worker has no exchange".to_string()),
                        },
                        // The ending was consumed by the match above; the lease it holds is dropped
                        // with it, which returns the slot.
                        retryable: false,
                    });
                }
            }
        };

        let outcome = match tokio::time::timeout(timeout, waiting).await {
            Ok(outcome) => outcome,
            Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
        };

        // A fatal failure leaves the slot unusable, so it is replaced exactly as the synchronous
        // relayed path does. The lease is *not* released here on the success paths: the ending owns
        // it, and releases the slot after the last body frame.
        if matches!(&outcome, Err((_, source)) if source.is_fatal()) {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.terminate();
            replace(
                &self.name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            self.refresh_stream_capability(Some((index, &slot)));
        }

        match outcome {
            Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
            Ok(crate::pool::Opened::Relayed(opened)) => Ok(Delivery::Relayed(opened.relayed)),
            Err((stage, source)) => Err(FailedAttempt {
                source: ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source,
                },
                retryable: may_retry(stage, request),
            }),
        }
    }

    /// Serve one request without parking the calling thread while the worker thinks.
    ///
    /// # Why this exists beside [`Self::request`]
    ///
    /// `request` is correct and is what the FastCGI front-end and every synchronous caller use. Its
    /// cost is not the work — a worker reads a request and writes a response, and that is the job —
    /// but *waiting*: it blocks the thread that called it for the whole exchange. On the HTTP
    /// front-end that thread is a `tokio` runtime thread, and measured on this codebase the
    /// consequence was severe: a `c=100` run carried **150 threads** for 12 workers, throughput went
    /// flat at the thread count, and 31 µs of every request went on thread hand-offs.
    ///
    /// The exchange itself does not move — [`ChannelExchange`] is still the one thread allowed to
    /// touch a worker's pipe — so this saves no hops. What it saves is *parking*: the caller awaits a
    /// `oneshot`, so one runtime thread can hold many requests in flight instead of one.
    ///
    /// # The slot lock is not held while the worker thinks
    ///
    /// It does not have to be. The [`OwnedLease`] already grants this request this slot exclusively —
    /// no other request can be *given* it — so the lock only ever guards a mutation, and every
    /// mutation below happens in one short critical section. Holding it across the `await` would be
    /// both unnecessary and a deadlock waiting to happen: a `std::sync::MutexGuard` held across an
    /// `await` makes the future `!Send`, and the front-end spawns it.
    pub async fn request_async(self: &Arc<Self>, request: &Request) -> Result<Response> {
        match self.attempt_async(request).await {
            Err(failure) if failure.retryable => {
                // The same replay rule `request` applies, for the same reason: `invoke`'s failure
                // says whether the request could have been delivered and the verb says whether a
                // second delivery would matter. Doing it twice is what `request` does.
                self.attempt_async(request)
                    .await
                    .map_err(|failure| failure.source)
            }
            outcome => outcome.map_err(|failure| failure.source),
        }
    }

    /// One try at an async request. The counterpart of [`Self::attempt`].
    async fn attempt_async(
        self: &Arc<Self>,
        request: &Request,
    ) -> std::result::Result<Response, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        // **The awaited acquisition, not `acquire`.** `acquire` parks the calling thread on a
        // `Condvar` when the pool is full, and the caller here is a task on the HTTP front-end's
        // runtime: at `c=100` with twelve workers a hundred of these park every runtime thread and
        // nothing is left to run the code that releases a slot. `acquire_owned_async` waits on a
        // `tokio` notification instead and keeps the same fairness rule — see its own docs — and
        // that is why it exists.
        let lease = self
            .acquire_owned_async()
            .await
            .map_err(|source| FailedAttempt {
                source,
                retryable: false,
            })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // The head is encoded here, while the CGI environment it borrows is alive — the exchange
        // thread cannot borrow it, for the reason `invoke` documents.
        let head = {
            let translated = borrowed_request(request);
            let draft = translated.draft(Some(request.body.len() as u64));
            encode_head(&draft)
        };
        let timeout = self.spec.request_timeout;

        // Everything that needs the slot is done in one critical section, and the answer is awaited
        // *outside* it. The guard is a plain `MutexGuard`, so it must not cross an `await`; a block is
        // what enforces that, rather than a comment saying so.
        //
        // The third element is the connection an awaited arm is about to use, when there is one, so
        // the wait below can poison it if this future is dropped mid-exchange. See
        // [`InvalidateOnDrop`].
        let posted = {
            let mut slot = self.slots[index]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !slot.is_available() {
                tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
                let outcome = respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                );
                drop(slot);
                self.refresh_stream_capability(None);
                return Err(FailedAttempt {
                    source: match outcome {
                        Ok(()) => ServerError::NoWorker {
                            backend: self.name.clone(),
                        },
                        Err(source) => source,
                    },
                    retryable: true,
                });
            }

            // Posted **under the slot lock**, which is then released before the wait. The exchange
            // never leaves the slot, and that is not tidiness: `is_available` reads whether it is
            // `Some`, so moving it out would make this slot look like a dead worker to the next
            // request and the pool would respawn it — a respawn loop, measured at 2.4k rps before it
            // was fixed.
            match slot.exchange.as_ref() {
                Some(SlotExchange::Threaded(exchange)) => {
                    match exchange.post_request_async(head, &request.body) {
                        Ok(waiting) => Ok((
                            Box::pin(waiting)
                                as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
                            None,
                        )),
                        Err((stage, source)) => Err((stage, source)),
                    }
                }
                // The same exchange on an awaited connection, and the wait is a future either way.
                // The connection is held in an `Arc`, so the future owns a clone and needs no borrow
                // of the slot — which is what lets the caller release the lock before awaiting it.
                Some(SlotExchange::Awaited(exchange)) => {
                    let connection = Arc::clone(exchange);
                    let awaited = Arc::clone(&connection);
                    Ok((
                        Box::pin(
                            async move { awaited.post_request_async(head, &request.body).await },
                        )
                            as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
                        Some(connection),
                    ))
                }
                // A slot is only chosen while it has an exchange, so this cannot happen; reported
                // rather than panicked, because a panic here would take the server down for one
                // request.
                None => {
                    drop(slot);
                    return Err(FailedAttempt {
                        source: ServerError::WorkerProtocol {
                            backend: self.name.clone(),
                            source: WorkerError::Closed("the worker has no exchange".to_string()),
                        },
                        retryable: false,
                    });
                }
            }
        };

        // The third element is the connection an awaited arm is about to use, when there is one, so
        // the wait below can poison it if this future is dropped mid-exchange. See
        // [`InvalidateOnDrop`].
        let (waiting, awaited_connection) = match posted {
            Ok(posted) => posted,
            Err((stage, source)) => {
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable: may_retry(stage, request),
                });
            }
        };

        // Armed for an awaited connection only: a threaded exchange's cancellation is already
        // handled by the exchange thread, which owns the pipe and reports through its own channel.
        let mut invalidate = awaited_connection
            .as_ref()
            .map(|connection| InvalidateOnDrop::new(Arc::clone(connection)));

        let outcome = match tokio::time::timeout(timeout, waiting).await {
            Ok(outcome) => outcome,
            // The exchange is still blocked in a read on this worker, so the caller kills it — the
            // same contract `round_trip`'s timeout has, and `is_fatal` is what tells it to.
            Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
        };

        // The exchange has returned, so the connection's position is known, and the failure branch
        // below is responsible for repairing the worker on its own terms.
        if let Some(guard) = invalidate.as_mut() {
            guard.disarm();
        }

        // Its fate is decided exactly as `invoke` decides it.
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let response: WorkerResponse = match outcome {
            Ok(response) => response,
            Err((stage, source)) => {
                if source.is_fatal() {
                    slot.terminate();
                }
                // A slot without an exchange needs a replacement, exactly as in `attempt`.
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    // The same rule the synchronous path uses, from the same two facts.
                    retryable: may_retry(stage, request),
                });
            }
        };

        if !response.metrics.is_empty() {
            self.stash_metrics(response.metrics.to_vec());
        }
        self.after_response(&mut slot, &response);
        Ok(render(response))
    }

    /// One try at a relayed request. The counterpart of [`Self::attempt`].
    fn attempt_relayed(
        self: &Arc<Self>,
        request: &Request,
        relay: volucer_fcgi::Relay,
    ) -> std::result::Result<Delivery, FailedAttempt> {
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire_owned().map_err(|source| FailedAttempt {
            source,
            retryable: false,
        })?;
        let index = lease.index;
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: true,
            });
        }

        let Some(head) = slot.exchange.as_ref().map(|_| encode_relayed_head(request)) else {
            drop(slot);
            return Err(FailedAttempt {
                source: ServerError::WorkerProtocol {
                    backend: self.name.clone(),
                    source: volucer_worker::WorkerError::Closed(
                        "the worker has no exchange".to_string(),
                    ),
                },
                retryable: true,
            });
        };

        // The ending: release the slot, then decide whether the worker may serve again. Built here
        // because it needs the pool's own state, and moved to the exchange thread because that is
        // where the last frame is read. It holds the pool rather than the pool's fields, so the
        // lifecycle guard is still reached through the one handle that owns it.
        let started = Instant::now();
        let ending = PoolEnding {
            pool: Arc::clone(self),
            spec: Arc::clone(&self.spec),
            call_handler: self.call_handler.clone(),
            lease,
            started,
        };

        let outcome = match slot.exchange.as_mut() {
            Some(SlotExchange::Threaded(exchange)) => exchange.request_streamed(
                head,
                &request.body,
                self.spec.request_timeout,
                relay,
                Box::new(move |done| ending.finish(done)),
            ),
            // **An attached slot, reached from a synchronous caller.** The FastCGI front-end and the
            // control plane arrive here, and they have no runtime to lend the connection, so the
            // wait is bridged onto the pool's own — which is safe because these callers are not the
            // HTTP front-end and cannot park twelve runtime threads between them.
            //
            // The slot lock is released first: `on_end` takes it, and on a buffered answer it runs
            // inside `post_streamed_async` on this thread, so holding the guard is a self-deadlock.
            // Observed as `too many connections` at 50 rps before this was fixed.
            Some(SlotExchange::Awaited(connection)) => {
                let connection = Arc::clone(connection);
                let ended = Arc::new(std::sync::Mutex::new(Some(ending)));
                let finished = Arc::clone(&ended);
                drop(slot);
                let opened = connection.block_on(async {
                    // The same deadline the awaited arm applies, for the same reason: a worker that
                    // accepts the head and then says nothing holds this slot for ever. Bridging
                    // through `block_on` does not make the wait bounded on its own.
                    match tokio::time::timeout(
                        self.spec.request_timeout,
                        connection.post_streamed_async(
                            head,
                            &request.body,
                            relay,
                            Box::new(move |done| {
                                if let Some(ending) =
                                    finished.lock().ok().and_then(|mut held| held.take())
                                {
                                    ending.finish(done);
                                }
                            }),
                        ),
                    )
                    .await
                    {
                        Ok(opened) => opened,
                        Err(_) => Err((
                            RequestStage::Reading,
                            WorkerError::Timeout(self.spec.request_timeout),
                        )),
                    }
                });
                return match opened {
                    Ok(crate::pool::Opened::Buffered(response)) => Ok(Delivery::Buffered(response)),
                    Ok(crate::pool::Opened::Relayed(opened)) => {
                        Ok(crate::pool::Delivery::Relayed(opened.relayed))
                    }
                    Err((stage, source)) => {
                        if source.is_fatal() {
                            self.repair_streamed_slot(index, &ended);
                        }
                        Err(FailedAttempt {
                            retryable: may_retry(stage, request),
                            source: ServerError::WorkerProtocol {
                                backend: self.name.clone(),
                                source,
                            },
                        })
                    }
                };
            }
            None => unreachable!("the exchange was checked immediately above"),
        };

        // The slot lock is released on **every** path before this returns: the ending re-acquires
        // it to make the recycling decision, and holding it across the body would deadlock against
        // its own callback the moment a call arrived on the exchange thread.
        drop(slot);

        match outcome {
            Ok(Ok(response)) => {
                if !response.metrics.is_empty() {
                    self.stash_metrics(response.metrics.to_vec());
                }
                Ok(Delivery::Buffered(render(response)))
            }
            // A streamed response. Its ending has already been reported to the pool on the exchange
            // thread, so there is nothing left to decide here.
            Ok(Err(opening)) => Ok(crate::pool::Delivery::Relayed(opening.relayed)),
            Err((stage, source)) => {
                // `owned` was moved into the ending, which has already run — `pump_streamed` calls
                // it on every path before returning — so the slot is back in the free list.
                if source.is_fatal() {
                    // The stream desynchronised, so the worker must not serve again until it is
                    // replaced. Done here rather than in the ending because only this side still
                    // has the evidence: `fatal` is about the frame that failed, not about whether
                    // the body ended.
                    if let Ok(mut slot) = self.slots[index].lock() {
                        if slot.exchange.is_some() {
                            replace(
                                &self.name,
                                &self.spec,
                                &self.guard,
                                self.call_handler.as_ref(),
                                &mut slot,
                            );
                        }
                    }
                    self.refresh_stream_capability(None);
                }
                Err(FailedAttempt {
                    retryable: may_retry(stage, request),
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                })
            }
        }
    }

    /// One try at a request, with the slot chosen here so a retry can pick a
    /// different one.
    fn attempt(&self, request: &Request) -> std::result::Result<Response, FailedAttempt> {
        // Timed from asking for a slot to holding one, which is now a single operation:
        // the lease is *taken* if a slot is free and *waited for* if the pool is full, so
        // this measures queueing and nothing else. There is no second acquisition to fold
        // in any more — the old path locked a slot in the scan and then locked the same
        // slot again to serve, and the wait lived in whichever of the two happened to
        // block.
        let queued_at = self.measure_wait.then(Instant::now);
        let lease = self.acquire().map_err(|source| FailedAttempt {
            source,
            // Nothing was sent, so nothing can be repeated: a full pool is a capacity
            // condition, not a lost request.
            retryable: false,
        })?;
        let index = lease.index();
        self.record_wait_us(index, queued_at);
        self.served.fetch_add(1, Ordering::Relaxed);

        // The lease is held for everything below and released when it drops, so this slot
        // cannot be handed to another request until this one is finished with it.
        let mut slot = self.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // A leased slot can still hold a dead worker: one that exited since its last
        // request, or that was killed, leaves its pipes at end-of-file and would look
        // healthy to anything that only inspected the exchange. The process is the only
        // thing that answers the question, which is why `is_available` asks it. The check
        // lives here rather than in the slot search now — the search is about *which* slot
        // to use, and whether its worker is alive is not something the caller can act on by
        // choosing a different one.
        if !slot.is_available() {
            tracing::warn!(backend = %self.name, slot = index, "a worker died; replacing it");
            let outcome = respawn(
                &self.name,
                &self.spec,
                index as u32,
                &self.guard,
                self.call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            self.refresh_stream_capability(None);
            // Always retryable, and for a different reason than `invoke`'s failures are:
            // nothing was sent to this worker, so a replay cannot run anything twice whatever
            // the method is. The request simply has to be offered to a slot with a live
            // worker in it, which is what the retry does. A `respawn` that failed is retried
            // for the same reason and may land on a slot that is healthy.
            return Err(FailedAttempt {
                source: match outcome {
                    Ok(()) => ServerError::NoWorker {
                        backend: self.name.clone(),
                    },
                    Err(source) => source,
                },
                retryable: true,
            });
        }

        let response = match invoke(&mut slot, request, self.spec.request_timeout) {
            Ok(response) => response,
            Err(AttemptError { source, retryable }) => {
                // `invoke` has already decided the worker's fate: a fatal
                // failure dropped its exchange, a recoverable one put it back. So
                // a slot without an exchange is a slot that needs a replacement.
                if slot.exchange.is_none() {
                    replace(
                        &self.name,
                        &self.spec,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    self.refresh_stream_capability(Some((index, &slot)));
                }
                return Err(FailedAttempt {
                    source: ServerError::WorkerProtocol {
                        backend: self.name.clone(),
                        source,
                    },
                    retryable,
                });
            }
        };

        // Whatever the worker said about itself on the way to answering, kept for the next scrape.
        // Taken here rather than at the scrape, because the response is about to be consumed by
        // `render` and the records live on it — and because a worker that is recycled before the next
        // scrape would otherwise take its samples with it, which is precisely when they are
        // interesting.
        if !response.metrics.is_empty() {
            self.stash_metrics(response.metrics.to_vec());
        }
        self.after_response(&mut slot, &response);
        Ok(render(response))
    }

    /// Move a consumer's telemetry into the pool's queue for the next scrape.
    ///
    /// The records are taken from the *exchange's* answer rather than read off a response, because a job
    /// has no response object to carry them: the request path finds its records on `WorkerResponse` and
    /// this one is handed them.
    ///
    /// **The one place samples enter the queue**, so it is where the cap is applied — a second push site
    /// that forgot to check would be a queue that grew past its bound while this one kept counting.
    /// Overflow is warned about from here as well as counted, on a rate, because a deployment with no
    /// `[status.metrics]` table never drains and would otherwise never learn that its samples were going
    /// nowhere. See [`MAX_PENDING_METRICS`].
    fn stash_metrics(&self, records: Vec<MetricRecord>) {
        if records.is_empty() {
            return;
        }
        let (dropped_now, total) = {
            let mut pending = self
                .pending_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dropped_now = pending.push(&records);
            (dropped_now, pending.dropped())
        };

        // Outside the lock, deliberately: a `tracing` subscriber that does any I/O would otherwise hold
        // the queue's mutex for the length of a write, on the thread every in-flight request shares.
        //
        // Rate-limited on the *total* rather than on each drop, so a full queue produces one line per
        // thousand samples rather than one per request — and the line carries the total, which is the
        // number an operator actually acts on.
        if dropped_now > 0
            && total / DROP_WARNING_INTERVAL > (total - dropped_now) / DROP_WARNING_INTERVAL
        {
            tracing::warn!(
                backend = %self.name,
                dropped = total,
                waiting = MAX_PENDING_METRICS,
                "the worker-metric queue is full; samples are being dropped",
            );
        }
    }

    /// How many worker-emitted samples this pool dropped, for the shutdown report.
    ///
    /// Every path that reports a number here is one a *particular* deployment has: only this one is
    /// reached by a deployment with no `[status.metrics]` table, which is exactly the deployment that could
    /// fill the queue without anyone noticing.
    pub fn dropped_metrics(&self) -> u64 {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .dropped()
    }

    /// How many worker-emitted samples are waiting for a scrape.
    ///
    /// Public because it is the honest answer to "is the queue backing up", and because a test that
    /// asserts the cap through this is asserting the *bound* rather than the drop counter's
    /// arithmetic.
    pub fn pending_metrics(&self) -> usize {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Every worker-emitted sample this pool ever took in, whether it fitted or not.
    ///
    /// The accounting identity a test can hold it to: `pending_metrics() + dropped_metrics()` is this,
    /// so a sample can be shown to have gone *somewhere* rather than merely to have not grown a queue.
    pub fn metrics_handled(&self) -> u64 {
        self.pending_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handled()
    }

    /// Replace the worker in a slot, for an operator or a test.
    ///
    /// The slot must be idle, which the lease is what establishes: taking it is the only way
    /// to know the slot is not mid-request, because the mutex that guards a slot is also held
    /// for the whole of a request. An operator asking to restart a worker that is currently
    /// working gets `AllBusy` rather than a hang or a replacement swapped out from under a
    /// live request.
    ///
    /// # This can be reached from a call, and it blocks for as long as a worker takes to boot
    ///
    /// `workers.reset` is a call, so this runs **on the exchange thread** of whichever worker asked —
    /// while that worker's request is in flight, and while its slot lock is held. `respawn` boots a PHP
    /// process and waits for its handshake, bounded by `HANDSHAKE_TIMEOUT` and in practice the
    /// application's boot time. So a worker that resets a sibling stalls its *own* request for that long,
    /// and if the stall outlasts the request's deadline the pool kills it — the concrete instance of the
    /// call-path hazard this module cannot fix.
    ///
    /// Not fixed here, and deliberately not papered over with a shorter timeout: what a call's deadline
    /// should be is still an open decision, and picking one here would decide the policy by accident. What
    /// *is* settled is that it cannot deadlock — `take_specific` only returns a slot that is in the free
    /// list, so the only lock taken below is one that no request holds.
    pub fn restart(&self, index: usize) -> std::result::Result<(), crate::calls::ResetRefusal> {
        let Some(slot) = self.slots.get(index) else {
            return Err(crate::calls::ResetRefusal::NoSuchWorker {
                index,
                workers: self.slots.len(),
            });
        };
        if self.take_specific(index).is_none() {
            return Err(crate::calls::ResetRefusal::Busy { index });
        }

        let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = respawn(
            &self.name,
            &self.spec,
            index as u32,
            &self.guard,
            self.call_handler.as_ref(),
            &mut slot,
        )
        .map_err(|err| crate::calls::ResetRefusal::Failed {
            index,
            reason: err.to_string(),
        });
        drop(slot);
        self.refresh_stream_capability(None);
        self.release(index);
        outcome
    }

    /// Replace every worker that is not serving a request, and report what was left behind.
    ///
    /// This is the mechanism behind a rolling restart of application code: new files on disk
    /// reach the application because the processes that loaded the old ones are replaced, and no
    /// request is lost because a slot that is serving is skipped rather than swapped.
    ///
    /// # Why a slot that might be busy is skipped
    ///
    /// The idleness test is deliberately conservative. A sweep that guessed wrong would replace a
    /// worker mid-request, and what the client sees is a truncated response, a 502, or both —
    /// indistinguishable from an application bug, and much harder to diagnose because it appears
    /// only during a deploy. Correctness over completeness: a busy slot is left for the next
    /// sweep, which is why [`RespawnReport`] reports `skipped_busy` rather than claiming success.
    ///
    /// A slot is *known* idle when it is on the free list, which is the same condition the request
    /// path uses — see [`WorkerPool::acquire`]. Taking it from the list is what makes the decision
    /// atomic: the list and the slot lock together are the pool's agreement about who may use a
    /// slot, so a sweep that holds both cannot be racing a request. A slot that is not on the list
    /// is skipped without locking it, so a sweep never waits for a request to finish.
    ///
    /// # The two probes, and which one does the work
    ///
    /// The free-list reservation is **the** idleness test, and the `try_lock` after it is a
    /// second, narrower check. That was verified rather than assumed: with the reservation in place
    /// the `try_lock` arm could not be reached at all — a request must hold the free-list lock to
    /// take a slot, so a slot that is off the list *and* locked is a state the reservation has
    /// already excluded. The arm is kept because it is the correct answer if the reservation is
    /// ever relaxed (a sweep that does not reserve, or a slot removed from the list by another
    /// path), and because removing it would make a future change to `acquire` silently unsafe.
    /// Removing the *reservation* makes [`RespawnReport::skipped_busy`] permanently empty, which
    /// the busy-slot test asserts.
    ///
    /// A slot that could **not** be replaced is reported in `failed` rather than retried here:
    /// retrying would make one sweep take as long as a broken application takes to fail, per slot,
    /// in series. The slot is left empty, and the next request through it repairs it.
    ///
    /// # Attached pools are swept by re-dialling, and report whether that changed anything
    ///
    /// An `attach` pool dials a relay somebody else opened, so there is no process of volucer's to
    /// replace. But a slot *is* a connection to a child, and closing and re-dialling it is exactly
    /// what `max_requests` recycling already does safely — the supervisor's child reads
    /// end-of-file, exits, and a replacement is forked for the next dial.
    ///
    /// Whether that deploys anything depends on the **master** the dial reaches, which is the whole
    /// difficulty: a child is a fork of a master that has already loaded the application, so
    /// re-dialling onto the *same* master replaces the child and changes nothing. That is why the
    /// two outcomes are distinguished by the `boot_id` the worker reports at handshake rather than
    /// assumed from the fact that a reconnect happened:
    ///
    /// | the slot's new `boot_id` | reported as |
    /// | --- | --- |
    /// | higher than the pool's, i.e. a new master | [`RespawnReport::replaced`] |
    /// | unchanged, i.e. the same master | [`RespawnReport::stale`] |
    /// | `0`, i.e. an SDK that cannot say | [`RespawnReport::stale`], with the reason |
    ///
    /// A pool whose master volucer does not start is still reported as unmanaged: a re-dial would
    /// reach the same master with certainty, so performing one and calling it a sweep would be
    /// work that cannot succeed dressed as work that might.
    pub fn respawn_idle(&self) -> RespawnReport {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to the slots a selector names.
    ///
    /// The `respawn_idle` above is this with [`RespawnSelector::all`], so the six triggers
    /// (a signal, a service control, the route, the CLI, a worker's own call, and a test) share one
    /// implementation of both "what is an idle slot" and "which slots were asked for".
    ///
    /// **Slots outside the selection are not skipped slots.** A sweep of `app.3` reports about slot
    /// 3 and says nothing about 0, 1 and 2 — the report's lists are indices this sweep *acted on*,
    /// and a slot nobody asked about is not a slot left behind. That is why the filter is applied
    /// here, per slot, rather than by the caller trimming the report afterwards: a report has to
    /// mean one thing, and `0 of 1 replaced` is only true if the one is the one asked for.
    pub fn respawn_idle_selected(&self, selector: &crate::RespawnSelector) -> RespawnReport {
        let mut report = RespawnReport::new(self.name.clone());
        if !selector.selects(&self.name, None) {
            return report;
        }

        if let Launch::Attach(attach) = &self.spec.launch {
            return match &attach.supervisor {
                Some(_) => self.redial_attached(report, selector),
                None => RespawnReport::unmanaged_by(
                    self.name.clone(),
                    self.slots.len(),
                    format!(
                        "volucer did not start the master behind {} (this backend uses `attach` \
                         with no `command`), so restarting it — and therefore deploying — is its \
                         own supervisor's job",
                        attach.relay
                    ),
                ),
            };
        }

        for index in 0..self.slots.len() {
            // **A slot nobody asked for is skipped before any work**, and before the reservation:
            // taking it off the free list to then put it back would be a window in which the pool
            // was smaller for no reason. `None` in the second argument means "the backend as a
            // whole", which is why a slot selector matches only its own index.
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            // Reserved from the free list *first*, and this is what makes the sweep safe rather than
            // the `try_lock` below. A slot on the list is one the request path may hand out, so
            // taking it off is what keeps a request from arriving between the idleness check and the
            // replacement and being served by a worker that is being killed. The slot goes back on
            // the list only after its replacement has booted.
            if self.take_specific(index).is_none() {
                report.skipped_busy.push(index);
                continue;
            }

            // `try_lock` rather than `lock`, and it is not a shortcut: a call is answered on the
            // exchange thread of a worker whose request is in flight, holding that worker's slot
            // lock — so a sweep reached from `workers.restart` could otherwise wait on the very
            // lock its own caller holds. A slot that is *reserved* but cannot be locked is one a
            // request was already on its way into; it is left alone and its reservation is returned.
            let outcome = match self.slots[index].try_lock() {
                Ok(mut slot) => respawn(
                    &self.name,
                    &self.spec,
                    index as u32,
                    &self.guard,
                    self.call_handler.as_ref(),
                    &mut slot,
                ),
                Err(_) => {
                    self.release(index);
                    report.skipped_busy.push(index);
                    continue;
                }
            };
            self.release(index);
            self.refresh_stream_capability(None);
            match outcome {
                Ok(()) => report.replaced.push(index),
                Err(err) => {
                    tracing::error!(
                        backend = %self.name,
                        slot = index,
                        %err,
                        "a worker could not be replaced during a rolling restart; the next \
                         request through this slot will retry"
                    );
                    report.failed.push(index);
                }
            }
        }
        report
    }

    /// Re-dial every idle attached slot and classify each by the master it reached.
    ///
    /// The comparison is against the **highest** `boot_id` in the pool after the sweep, not against
    /// the value a slot had before it: a supervisor that is restarted underneath a running pool
    /// leaves the slots migrated so far on the new master and the rest on the old one, and a
    /// per-slot comparison would report the *newly* deployed ones as stale on the next sweep.
    /// The pool's own maximum is what "current" means while the operation is in progress.
    fn redial_attached(
        &self,
        mut report: RespawnReport,
        selector: &crate::RespawnSelector,
    ) -> RespawnReport {
        let Launch::Attach(attach) = &self.spec.launch else {
            return report;
        };
        let Some(supervisor) = &attach.supervisor else {
            return report;
        };

        // **A targeted re-dial waits for its slot instead of giving up**, for the reason
        // [`Self::take_for_sweep`] gives: an operator who asked for `app.3` will not sweep again in a
        // loop, so "busy, try later" is not advice they are going to take. A whole-backend sweep
        // keeps the give-up-at-once rule so one saturated pass still reports quickly.
        let targeted = !selector.is_all();

        // **The successor is started before anything is re-dialled.** That ordering is what the whole
        // mechanism rests on: the successor boots and renames onto the relay while the predecessor is
        // still accepting, so the path is never unbound and no dial can fail with "no such file".
        // Starting it afterwards would leave the re-dials pointing at the old master, which is the
        // state this operation exists to leave.
        //
        // The gate's threshold is the predecessor's `boot_id`, because while the successor boots the
        // relay *still answers* — from the predecessor. A gate that accepted any handshake would
        // return immediately, the sweep would re-dial onto the old master, and every slot would
        // report `stale` for a hand-over that had not begun.
        //
        // **A sweep that follows a sweep continues the hand-over it started.**
        //
        // Starting a fresh successor on every pass looks harmless and is not: `handle.previous` is a
        // *single* slot, so a second sweep overwrites it with the master started by the first — and
        // overwriting a `Supervisor` drops it, which stops it. Under load the first pass cannot
        // migrate every slot (they are busy), so those slots still hold connections forked by the
        // master the second pass just killed.
        //
        // So the rule is: only start a successor when there is none waiting. A pool with a successor
        // and slots left on the predecessor needs the *re-dials* repeated, not another boot.
        //
        // `migrating_from` is the threshold, and it is taken from the handle rather than from the
        // pool for the same reason it is stored there: on a continuing pass the pool's own maximum is
        // already the successor's boot, so measuring against it would report the slots that had
        // already migrated as `stale` — a deploy that shipped, reported as one that did not.
        let (started, highest_before) = {
            let mut handle = supervisor.lock().unwrap_or_else(|p| p.into_inner());
            if handle.previous.is_some() {
                let threshold = handle.migrating_from.unwrap_or(0);
                tracing::debug!(
                    backend = %self.name,
                    boot_id = threshold,
                    "a successor master is already waiting; this pass re-dials onto it rather than \
                     starting another"
                );
                (true, threshold)
            } else {
                // The pool's current boot, taken before anything is started: a successor that
                // published the relay before this read would otherwise be measured against its own
                // value and judged "not newer".
                let before = self
                    .slots
                    .iter()
                    .map(|slot| slot.lock().map(|slot| slot.hello.boot_id).unwrap_or(0))
                    .max()
                    .unwrap_or(0);
                match handle.current.start_successor(before) {
                    Ok(successor) => {
                        // The predecessor is kept, not dropped: it is still serving the connections
                        // it already holds, and stopping it before the slots have migrated would
                        // truncate in-flight responses. It is retired once every slot has answered
                        // from the successor.
                        handle.previous = Some(std::mem::replace(&mut handle.current, successor));
                        handle.migrating_from = Some(before);
                        (true, before)
                    }
                    Err(err) => {
                        tracing::error!(
                            backend = %self.name,
                            %err,
                            "a rolling restart could not start a successor master; the pool is \
                             unchanged and still serves the previous one"
                        );
                        report.reason = Some(format!(
                            "could not start a successor master ({err}), so nothing was rolled; the \
                             deployment is exactly as it was"
                        ));
                        (false, before)
                    }
                }
            }
        };

        if !started {
            // Nothing was touched: reporting every slot as busy would send an operator looking for
            // load, which is not what went wrong.
            return report;
        }

        let mut unjudged = false;
        let mut dialled = Vec::new();

        for index in 0..self.slots.len() {
            if !selector.selects(&self.name, Some(index)) {
                continue;
            }
            let taken = if targeted {
                self.take_for_sweep(index)
            } else {
                self.take_specific(index).is_some()
            };
            if !taken {
                report.skipped_busy.push(index);
                continue;
            }

            let outcome = match self.slots[index].try_lock() {
                Ok(mut slot) => {
                    // The same `CONTROL drain` + close that `respawn` performs, and the same one a
                    // `max_requests` recycle performs: the far side's child sees end-of-file, exits,
                    // and its supervisor forks a replacement for this dial. Nothing here assumes
                    // the replacement is new code — that is what the `boot_id` below decides.
                    let outcome = respawn(
                        &self.name,
                        &self.spec,
                        index as u32,
                        &self.guard,
                        self.call_handler.as_ref(),
                        &mut slot,
                    );
                    // Recorded only on success: a failed re-dial has no slot to read a `boot_id`
                    // from, and it is reported in `failed` where its own error is logged.
                    if outcome.is_ok() {
                        if slot.hello.boot_id == 0 {
                            unjudged = true;
                        }
                        dialled.push((index, slot.hello.boot_id));
                    }
                    outcome
                }
                Err(_) => {
                    self.release(index);
                    report.skipped_busy.push(index);
                    continue;
                }
            };

            self.release(index);
            self.refresh_stream_capability(None);
            if let Err(err) = outcome {
                tracing::error!(
                    backend = %self.name,
                    slot = index,
                    %err,
                    "an attached slot could not be re-dialled during a rolling restart; the next \
                     request through this slot will retry"
                );
                report.failed.push(index);
            }
        }

        // One pass to decide, once every re-dial has an answer. The threshold is the master this
        // hand-over is migrating *away from* — `migrating_from`, which is the predecessor's boot and
        // is the same number for every pass of one hand-over, however many passes it takes.
        //
        // Deliberately not `max(dialled)`: that would be the successor's own boot once the first slot
        // reached it, so a slot that was slower would compare equal to a threshold derived from
        // itself and be called `stale`. The only question being asked is "is this a different, newer
        // master than the one I am replacing", and it has one answer per slot.
        for (index, boot_id) in dialled {
            if boot_id > highest_before {
                report.replaced.push(index);
            } else {
                report.stale.push(index);
            }
        }

        if unjudged {
            report.reason = Some(
                "the workers do not report a `boot_id`, so a re-dial cannot prove the master \
                 changed; upgrade sailantis/volucer-php-sdk to make a roll visible"
                    .to_string(),
            );
        } else if !report.stale.is_empty() {
            report.reason = Some(
                "the relay answered from the same master as before, so the children were replaced \
                 but the code was not; restart the supervisor to start a new master, then sweep \
                 again"
                    .to_string(),
            );
        }

        // **Retire the predecessor only once every slot has reached the successor.** Two things can
        // leave a slot behind, and both are the same fact: that slot's connection is still served by
        // a child the predecessor forked.
        //
        //  - `stale` or `failed`: the re-dial did not reach a new master;
        //  - `skipped_busy`: the slot was never re-dialled, so it is *still on the predecessor*.
        //
        // The second is the one that is easy to omit, because a sweep under load is *mostly* busy
        // slots. The rule lives in [`RespawnReport::hand_over_is_settled`] rather than here so that it
        // can be asserted directly: whether a given slot happens to be busy at the instant the sweep
        // looks is not something a test can control, but whether a *report* settles is.
        let mut retired = false;
        let settled = report.hand_over_is_settled();
        {
            let mut handle = supervisor.lock().unwrap_or_else(|p| p.into_inner());
            if settled {
                if let Some(mut previous) = handle.previous.take() {
                    previous.stop();
                    retired = true;
                }
            }
            // **Cleared whenever the hand-over is over, not only when it finished well.** This is the
            // counter that outlived its hand-over: a pass that migrated *everything it looked at* but
            // left slots busy reports no `stale`, which is not settled only because of the busy slots —
            // so a `settled`-only reset left the old threshold in place. The next deployment then
            // compared the new master's `boot_id` against the *previous* hand-over's predecessor, found
            // every slot `stale`, and retired nothing: a deploy that worked, reported as one that did
            // not, with the second master left running.
            //
            // The threshold means "the master this hand-over is migrating away from". It stops meaning
            // that the moment there is no predecessor, which is exactly when `previous` is empty —
            // whether it was retired, or never started because nothing migrated.
            if handle.previous.is_none() {
                handle.migrating_from = None;
            }
        }

        if retired {
            tracing::info!(
                backend = %self.name,
                "the hand-over is complete: every slot answered from the successor master, so the \
                 previous one has been drained and stopped"
            );
        } else if report.replaced.is_empty() {
            // Nothing migrated at all, so the successor that was started has nobody to serve. It is
            // kept rather than dropped: the next sweep re-dials onto it without paying a second
            // boot, and a `stale` sweep is the state this feature exists to make visible rather
            // than to paper over.
            tracing::debug!(
                backend = %self.name,
                "no slot migrated, so both masters are left running for the next sweep"
            );
        }

        report
    }

    /// Whether volucer may replace this pool's processes, or why it may not.
    ///
    /// Kept as one question with one answer for the pools that have a definitive one, and used by
    /// [`Self::shutdown`] to say why an attached pool's workers go with somebody else's process
    /// rather than with this one. An attached pool is deliberately *not* answered here for the
    /// sweep's purposes: "re-dial and see" is not a yes/no, and flattening it into one would lose
    /// the distinction [`RespawnReport::stale`] exists to carry.
    fn owns_processes(&self) -> std::result::Result<(), String> {
        match &self.spec.launch {
            Launch::Spawn { .. } => Ok(()),
            Launch::Attach(attach) => Err(format!(
                "volucer did not start the workers behind {} (this backend uses `attach`), so \
                 rolling them is its supervisor's job",
                attach.relay
            )),
        }
    }

    /// Stop every worker, waiting for each to exit.
    ///
    /// `&mut self` because stopping means emptying the pool, and only the owner
    /// may do that. Nothing on the request path needs it: the server drops the
    /// pool, and `Drop` calls this.
    ///
    /// The free list is cleared *before* the workers are stopped, so a lease dropped during
    /// the shutdown — there is none on a synchronous path, but a `Drop` must not be the
    /// thing that decides this — cannot push an index into a list whose slots no longer
    /// exist.
    pub fn shutdown(&mut self) {
        // **Said before the slots go, because afterwards there is nothing to ask.** An attached
        // pool's children are not this process's to kill: closing their connections makes each one
        // see end-of-file and exit, and the supervisor that forked them reaps them. That is the
        // honest teardown, and it is worth a line at shutdown rather than a reader inferring it from
        // a stop that returns instantly.
        if let Err(reason) = self.owns_processes() {
            tracing::debug!(
                backend = %self.name,
                "shutting an attached pool down; {reason} — closing each connection ends its child"
            );
        }

        self.free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ids
            .clear();
        for slot in &mut self.slots {
            // `get_mut`: the pool is exclusively borrowed, so there is nothing to
            // synchronise against.
            let slot = slot
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.stop();
        }
        self.slots.clear();
        // A stopped pool should not leave litter behind, and on Linux the unlinked file is
        // what releases the name for the next run. `php-cgi` unlinks a stale path before
        // binding, so a leftover is not fatal — but only for that backend, and the worker
        // transport has no such reclamation of its own.
        for path in std::mem::take(&mut self.socket_paths) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => tracing::warn!(
                    backend = %self.name,
                    path = %path.display(),
                    %err,
                    "could not remove a worker socket"
                ),
            }
        }
    }

    /// Take a slot, or refuse the request once `max_wait` is up.
    ///
    /// This is the whole slot-assignment mechanism, and it is a fair queue over a free list
    /// rather than a scan. The difference is not stylistic: the old scan asked each candidate
    /// slot whether its worker was *healthy*, which is not the same question as whether the
    /// slot was *free*, and it released the mutex before the caller took it again — so under
    /// load several threads were told the same slot was theirs and then raced for it,
    /// queueing behind one worker while others sat idle. A slot only leaves the free list
    /// when it is leased and only returns when that lease drops, so two requests cannot be
    /// given the same one, and a request waits for the slot it was given rather than for
    /// whichever worker the cursor happened to point at.
    ///
    /// The waiter's own lock is held across the whole wait loop, which is what makes a
    /// release and a wake-up one step rather than two: `release` cannot take the free list to
    /// push a slot until this thread is parked, so a slot cannot be pushed while the waiter is
    /// between checking and waiting, and no wake-up can be lost.
    fn acquire(&self) -> Result<Lease<'_>> {
        let index = self.acquire_index()?;
        Ok(Lease { pool: self, index })
    }

    /// Take a slot for a *streamed* request, as something that can outlive this call.
    ///
    /// Same acquisition as [`Self::acquire`] and deliberately not a second implementation: a streamed
    /// response keeps its slot until its last byte, which is read on the worker's exchange thread, so
    /// the token has to own a share of the pool. What must **not** happen is what a borrow-then-convert
    /// would do — dropping the borrowed lease to create the owned one releases the slot immediately,
    /// letting another request onto a worker that is mid-response.
    fn acquire_owned(self: &Arc<Self>) -> Result<OwnedLease> {
        let index = self.acquire_index()?;
        Ok(OwnedLease {
            pool: Arc::clone(self),
            index,
        })
    }

    /// Take a slot for an **awaited** request, without parking a runtime thread.
    ///
    /// The waiting counterpart of [`Self::acquire_index`], and it exists because the two waits are
    /// not interchangeable. `acquire_index` parks the calling thread on a `Condvar` when the pool is
    /// full, and on the HTTP front-end that thread is a runtime thread: at `c=100` with twelve
    /// workers, a hundred requests park twelve runtime threads and **nothing is left to run the code
    /// that releases a slot**. Measured as a hard stall — 35–50 rps with `too many connections`.
    ///
    /// The fairness rule is the same one, deliberately: `take_available` refuses while a waiter is
    /// counted, so a newcomer cannot barge into the gap between a release and a woken waiter
    /// re-acquiring. What differs is only how this request waits — a `tokio` notification rather
    /// than a parked thread — so the count is incremented before the first check and decremented on
    /// every exit.
    async fn acquire_owned_async(self: &Arc<Self>) -> Result<OwnedLease> {
        if let Some(index) = self.take_free() {
            return Ok(OwnedLease {
                pool: Arc::clone(self),
                index,
            });
        }
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }
        let Some(limit) = self.max_wait else {
            return Err(ServerError::AllBusy {
                backend: self.name.clone(),
            });
        };

        let deadline = tokio::time::Instant::now() + limit;
        {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free.waiters += 1;
            if let Some(index) = free.take_woken() {
                free.waiters -= 1;
                // Under the lock, so the keepalive cannot see this slot as free in the window
                // between the free list dropping it and the lease recording that it was taken.
                self.mark_leased(index);
                drop(free);
                return Ok(OwnedLease {
                    pool: Arc::clone(self),
                    index,
                });
            }
        }

        loop {
            // **Registered before the check**, which is what makes a release between the check and
            // the wait impossible to lose: `enable()` arms the notification, and the loop re-checks
            // after every wake, so a permit is never dropped on the floor.
            let notified = self.slot_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut free = self
                    .free
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(index) = free.take_woken() {
                    free.waiters -= 1;
                    // Under the lock, like every other take site: the keepalive must not be able to
                    // observe this slot as free between the free list dropping it and the lease
                    // recording the take. This is the path *every* queued awaited request takes when
                    // a release wakes it, so omitting it here left the flag false for the whole
                    // request — including the await on the worker, when the slot mutex is unlocked
                    // and the keepalive's only other test cannot see the request at all.
                    self.mark_leased(index);
                    drop(free);
                    return Ok(OwnedLease {
                        pool: Arc::clone(self),
                        index,
                    });
                }
            }

            match tokio::time::timeout_at(deadline, notified).await {
                Ok(()) => continue,
                Err(_) => {
                    let mut free = self
                        .free
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // The deadline can race a release, so the slot is taken if one appeared: a 503
                    // for a slot that was handed back is the one outcome worth avoiding here.
                    let index = free.take_woken();
                    free.waiters -= 1;
                    if let Some(index) = index {
                        self.mark_leased(index);
                    }
                    drop(free);
                    return match index {
                        Some(index) => Ok(OwnedLease {
                            pool: Arc::clone(self),
                            index,
                        }),
                        None => Err(ServerError::AllBusy {
                            backend: self.name.clone(),
                        }),
                    };
                }
            }
        }
    }

    /// The acquisition every lease form shares.
    fn acquire_index(&self) -> Result<usize> {
        if self.slots.is_empty() {
            return Err(ServerError::NoWorker {
                backend: self.name.clone(),
            });
        }

        // Fast path: take what is free, but only if no parked request is already owed it.
        // Without that condition a constant trickle of new arrivals would take every released
        // slot before a woken waiter could re-acquire the mutex, and the requests that queued
        // would be the ones starved — a tail kept alive by the fix itself.
        if let Some(index) = self.take_free() {
            return Ok(index);
        }

        // No slot is free, so this request is about to be charged for someone else's work.
        // That is unavoidable — twelve workers cannot serve thirty-two clients — and the only
        // question is how long it is allowed to be charged for.
        let Some(limit) = self.max_wait else {
            return Err(ServerError::AllBusy {
                backend: self.name.clone(),
            });
        };

        let deadline = Instant::now() + limit;
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        free.waiters += 1;
        loop {
            if let Some(index) = free.take_woken() {
                free.waiters -= 1;
                // Under the lock: the keepalive must not see this slot as free between the free list
                // dropping it and the lease recording the take.
                self.mark_leased(index);
                drop(free);
                return Ok(index);
            }
            let now = Instant::now();
            if now >= deadline {
                // Waiting has stopped being queueing and started being a leak. A 503 is the
                // honest answer, and it is what bounds the tail.
                free.waiters -= 1;
                return Err(ServerError::AllBusy {
                    backend: self.name.clone(),
                });
            }
            let (guard, _timeout) = self
                .released
                .wait_timeout(free, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            free = guard;
        }
    }

    /// Mark a slot leased, under the free list's lock so the two cannot be observed disagreeing.
    fn mark_leased(&self, index: usize) {
        if let Some(leased) = self.leased.get(index) {
            leased.store(true, Ordering::Release);
        }
    }

    /// Mark a slot free again, under the free list's lock.
    fn mark_free(&self, index: usize) {
        if let Some(leased) = self.leased.get(index) {
            leased.store(false, Ordering::Release);
        }
    }

    /// Take a free slot, if one is free *and* not already owed to a parked request.
    fn take_free(&self) -> Option<usize> {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = free.take_available()?;
        // Under the lock, so the keepalive cannot observe the slot as free in the window between
        // removing it and recording that it was taken.
        self.mark_leased(index);
        Some(index)
    }

    /// Take `index` if it is free, for [`WorkerPool::restart`].
    fn take_specific(&self, index: usize) -> Option<usize> {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let at = free.ids.iter().position(|free| *free == index)?;
        let index = free.ids.swap_remove(at);
        self.mark_leased(index);
        Some(index)
    }

    /// Take `index` for a **sweep**, waiting for the request on it to finish rather than giving up.
    ///
    /// The difference from [`Self::take_specific`] is the whole reason a rolling restart can finish on
    /// a saturated pool. A sweep behind real traffic finds every slot busy almost every time it looks,
    /// so a sweep that gave up on the first miss would report `0 replaced; 8 busy` pass after pass and
    /// never converge: measured on an eight-slot pool behind sixteen connections, it made *no*
    /// progress in thirty of forty passes and stalled at `2 replaced; 6 busy`.
    ///
    /// That is not a throughput problem, it is a correctness one. The hand-over is a state machine —
    /// the predecessor is retired only when every slot has migrated — so a sweep that cannot finish
    /// leaves two masters running for ever, and every later sweep inherits the same unfinished state.
    ///
    /// Waiting is safe here in a way it is not on the request path: a sweep is started by an operator or
    /// a deploy script, it runs off the request path, and the slot it is waiting for *is* being used
    /// productively. The bound is what keeps a wedged worker from holding it: a request that never
    /// finishes is a slot the pool has already given up on, and it is reported busy rather than waited
    /// for past the deadline.
    fn take_for_sweep(&self, index: usize) -> bool {
        let deadline = Instant::now() + SWEEP_SLOT_WAIT;
        loop {
            if self.take_specific(index).is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(SWEEP_SLOT_POLL);
        }
    }

    /// How long a request may wait for a slot, or `None` for "refuse at once".
    pub fn max_wait(&self) -> Option<Duration> {
        self.max_wait
    }

    /// How long a request may wait for a slot before it is refused, or `None` to refuse as
    /// soon as none is free.
    ///
    /// The queue is fair whatever this is set to; this decides only how deep it may get.
    /// `None` is the strict policy — a request that cannot be served now is answered `503`
    /// rather than made to wait — and a duration caps how much queueing latency a client can
    /// be charged for.
    pub fn set_max_wait(&mut self, limit: Option<Duration>) -> &mut Self {
        self.max_wait = limit;
        self
    }

    /// How many slots are free right now.
    ///
    /// For tests and diagnostics: it is the one number that says the free list agrees with
    /// reality, which is the invariant a leak would break.
    pub fn free_slots(&self) -> usize {
        self.free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ids
            .len()
    }

    /// Put a slot back, and wake one request waiting for one.
    ///
    /// Called from [`Lease::drop`] and from [`WorkerPool::restart`], and from nowhere else: the
    /// free list is the pool's invariant, and every path that returns a slot goes through here
    /// so the list cannot drift out of step with the slots that exist.
    ///
    /// The wake-up is unconditional once a slot is on the list, including when one *already*
    /// was — a released slot means any parked request can now be satisfied, and the one that
    /// wakes will find the list non-empty whether or not this release is the one it takes.
    fn release(&self, index: usize) {
        {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if free.contains(index) {
                // A slot released twice would be handed to two requests at once, which is the
                // exact failure this whole mechanism exists to prevent. Reported loudly rather
                // than silently doubled: it is a bug in the caller, not a condition to
                // tolerate.
                tracing::error!(backend = %self.name, slot = index, "a slot was released twice");
                return;
            }
            free.ids.push(index);
        }
        // Marked here rather than at the lease sites: this is the one function every path returns a
        // slot through, so the keepalive's "this slot has been used" and the free list's "may be
        // taken" are written at the same moment. A slot released twice returned above, so a double
        // release cannot be mistaken for a fresh use. `mark_used` states the direction and says why.
        mark_used(&self.used_since_sweep, index);
        // And the free-list mirror the keepalive reads instead of `try_lock`, for the reason
        // `is_leased` gives: an awaited slot is unlocked for the whole time its worker thinks.
        self.mark_free(index);
        self.released.notify_one();
        // And the awaited waiters, which are not parked on that `Condvar`. Both signals for one
        // release is deliberate: whichever kind of request is queued takes the slot, and the other
        // kind's `notify_one` finds nobody waiting and costs a lock-free no-op.
        self.slot_freed.notify_one();
    }

    /// Decide what a completed response means for the worker that produced it.
    ///
    /// A method rather than a free function because it needs six things that all live on the pool — the
    /// name, the spec, the guard, the call handler and both recycle thresholds — and passing them one by
    /// one is a signature a reader has to check against the call site rather than trust.
    fn after_response(&self, slot: &mut Slot, response: &WorkerResponse) {
        let name = self.name.as_str();
        slot.served += 1;
        slot.peak_memory_bytes = response.end.peak_memory_bytes;

        let mut recycle = if response.end.keep_alive {
            None
        } else {
            Some("the worker asked to be recycled")
        };

        if recycle.is_none() {
            if let Some(max) = self.max_requests {
                // `0` means "never", not "immediately" — php-fpm's `pm.max_requests = 0`
                // and RoadRunner's `max_jobs: 0` both mean a pool that never recycles, and
                // a bare `served >= max` comparison would instead destroy the worker after
                // every request. The tests cover the distinction directly.
                if max > 0 && slot.served >= max {
                    recycle = Some("max_requests");
                }
            }
        }

        if recycle.is_none() {
            if let Some(limit) = self.memory_limit_bytes {
                if slot.peak_memory_bytes > limit {
                    recycle = Some("memory_limit_mb");
                }
            }
        }
        if let Some(reason) = recycle {
            tracing::debug!(backend = %name, pid = slot.link.id(), reason, "recycling a worker");
            replace(
                name,
                &self.spec,
                &self.guard,
                self.call_handler.as_ref(),
                slot,
            );
            // The caller's guard is passed rather than re-locked: `after_response` and `after_job`
            // both run with the slot's `MutexGuard` held, and `refresh_stream_capability` would
            // otherwise deadlock on its own slot.
            self.refresh_stream_capability(Some((slot.index as usize, slot)));
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        // Woken before the slots are stopped, so the keepalive thread cannot be mid-sweep while the
        // workers it would ping are being torn down. The thread holds a `Weak`, so even an
        // unsignalled one could not reach this pool — this is about not making shutdown wait.
        if let Some(parker) = &self.keepalive_parker {
            parker.stop();
        }
        self.shutdown();
    }
}

/// What a streamed response owes the pool once its body has ended.
///
/// Runs on the worker's exchange thread, which is the only thread allowed to touch that worker's
/// pipe and the only one that knows the body is over. Two jobs, in this order:
///
/// 1. **Release the slot**, so the worker can serve again. A slot is not idle until its last
///    response byte has been read, which is exactly why this cannot happen at return time.
/// 2. **Decide whether the worker may be reused**, using the same three rules as
///    [`WorkerPool::after_response`]: the worker asked to be recycled, a count was reached, memory
///    went over a limit. Written as a second copy on purpose — an `END` is not a
///    [`WorkerResponse`](volucer_worker::codec::WorkerResponse), and inventing an empty one would
///    make [`WorkerPool::after_response`] read `keep_alive: false` from a default and recycle every
///    worker after every streamed response.
///
/// The spec is **its own shared handle**, cloned out of the pool rather than borrowed: a streamed
/// response outlives the call that started it, and its ending runs on the exchange thread after the
/// caller has returned. A borrow would tie that ending to a stack frame; a deep clone would be a
/// second owner of the attached pool's master. `Arc::clone` is the only one of the three that lives
/// as long as the response and still owns one process.
struct PoolEnding {
    pool: Arc<WorkerPool>,
    spec: Arc<Spec>,
    call_handler: Option<Arc<MethodRegistry>>,
    lease: OwnedLease,
    started: Instant,
}

impl PoolEnding {
    fn finish(self, mut done: crate::worker_pool::exchange::StreamDone) {
        let PoolEnding {
            pool,
            spec,
            call_handler,
            lease,
            started,
        } = self;
        let index = lease.index;

        // **The records a rendered answer would otherwise lose.** A buffered answer that reaches this
        // path — a relay the policy refused, or a body the worker measured — is rendered by the
        // caller, and rendering drops `WorkerResponse::metrics`. Taken here, before the slot is
        // handed back, so a refused relay is not silently metricless.
        if !done.metrics.is_empty() {
            pool.stash_metrics(std::mem::take(&mut done.metrics));
        }

        // **`lock`, not `try_lock`, and the difference matters.** The stream can finish before the
        // caller has returned from `request_streamed` — a one-chunk body does — and the caller still
        // holds this slot's lock at that moment. Treating that as "unobservable, leave it alone"
        // would leave a worker whose stream never ended *unreplaced*, which is the one case where
        // reusing the slot desynchronises the pipe. Waiting is safe in both directions: the only
        // lock holder is that caller, which is on its way out, and a `CALL` cannot arrive while this
        // runs because it is this same thread that would have to serve it.
        let mut slot = pool.slots[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !done.complete {
            // **An incomplete body means the worker's pipes are in an unknown position on the wire.**
            // Replaced rather than trusted: the next request through this slot would otherwise read
            // the rest of *this* body as its own response, which is the frame-desynchronisation
            // failure the whole pool is arranged to avoid.
            let why = done
                .failure
                .clone()
                .unwrap_or_else(|| "the worker did not end a streamed response".to_string());
            tracing::warn!(
                backend = %pool.name,
                slot = index,
                reason = %why,
                "a response did not complete; replacing the worker"
            );
            replace(
                &pool.name,
                &spec,
                &pool.guard,
                call_handler.as_ref(),
                &mut slot,
            );
            drop(slot);
            drop(lease);
            pool.refresh_stream_capability(None);
            return;
        }

        // Complete, so the worker may serve again. The count and the recycle thresholds are applied
        // only when there is a terminal frame to read them from: a **buffered** answer arrives here
        // with `end == None`, and it has already been through `after_response` on the caller's
        // thread — counting it twice would make `max_requests` fire at half the configured value.
        if let Some(end) = done.end {
            slot.served += 1;
            slot.peak_memory_bytes = end.peak_memory_bytes;
            let mut recycle = if end.keep_alive {
                None
            } else {
                Some("the worker asked to be recycled")
            };
            if recycle.is_none() {
                if let Some(max) = pool.max_requests {
                    if max > 0 && slot.served >= max {
                        recycle = Some("max_requests");
                    }
                }
            }
            if recycle.is_none() {
                if let Some(limit) = pool.memory_limit_bytes {
                    if slot.peak_memory_bytes > limit {
                        recycle = Some("memory_limit_mb");
                    }
                }
            }
            if let Some(reason) = recycle {
                tracing::debug!(
                    backend = %pool.name,
                    pid = slot.link.id(),
                    reason,
                    "recycling a worker after a streamed response"
                );
                replace(
                    &pool.name,
                    &spec,
                    &pool.guard,
                    call_handler.as_ref(),
                    &mut slot,
                );
                pool.refresh_stream_capability(Some((slot.index as usize, &slot)));
            }
        }

        drop(slot);
        // **Last, and after the lock.** A release notifies a waiter, and a waiter that woke to a
        // worker mid-respawn would be handed a slot whose process is being replaced.
        drop(lease);

        tracing::debug!(
            backend = %pool.name,
            slot = index,
            duration_us = started.elapsed().as_micros() as u64,
            "a streamed response ended"
        );
    }
}

/// Encode the request head for [`WorkerPool::attempt_relayed`].
///
/// Deliberately the same three statements as the inline version in [`invoke`], and kept as a
/// function because the *order* matters: the head borrows the CGI environment, so it must be encoded
/// while that environment is alive, and a caller that held a borrow across the send would not
/// compile. Two copies of three lines is the price of not threading a lifetime through a callback.
fn encode_relayed_head(request: &Request) -> Vec<u8> {
    let translated = borrowed_request(request);
    let draft = translated.draft(Some(request.body.len() as u64));
    encode_head(&draft)
}

/// A failed attempt at one request, and whether it may be made again.
#[derive(Debug)]
struct AttemptError {
    /// Why the attempt failed.
    source: WorkerError,
    /// Whether the request may be sent to the backend again.
    retryable: bool,
}

/// The same decision, at the boundary of one whole backend call.
///
/// Carried out of `attempt` so `request` can act on it without recomputing the
/// stage-and-verb rule, and so that a retry decision is made exactly once, in
/// `invoke`, where the failing exchange actually happened.
#[derive(Debug)]
struct FailedAttempt {
    /// The backend-level failure, reported if the retry is not made or also fails.
    source: ServerError,
    /// Whether the request may be sent to the backend again.
    retryable: bool,
}

/// Run one request on a worker, putting the slot back into rotation if the pipes
/// survived.
///
/// `timeout` is the pool's own `request_timeout_ms`, passed rather than read from the constant: the
/// deadline a pool enforces is a property of the pool this process built, and reading the
/// configuration here would let a reload change the deadline of workers that were started under the
/// old one.
fn invoke(
    slot: &mut Slot,
    request: &Request,
    timeout: Duration,
) -> std::result::Result<WorkerResponse, AttemptError> {
    let result = match slot.exchange.as_mut() {
        // The head is serialized here, while the CGI environment it borrows is alive: the exchange
        // thread cannot borrow it, because on a timeout that thread outlives this call. Encoding it
        // first is what lets the translation stay borrowed — nine `String`s became one buffer.
        //
        // The body length is stamped in here because the channel no longer sees the body before the
        // head: it takes bytes that are already framed, so the declared length and the bytes sent
        // are reconciled at the one place that holds both.
        Some(SlotExchange::Threaded(exchange)) => {
            // The head is encoded first, while the CGI environment it borrows is still alive.
            let head = {
                let translated = borrowed_request(request);
                let draft = translated.draft(Some(request.body.len() as u64));
                encode_head(&draft)
            };
            exchange.request(head, &request.body, timeout)
        }
        // The same exchange on an awaited connection, bridged to the pool's runtime: this function
        // is synchronous and is where the FastCGI front-end and the control plane arrive.
        Some(SlotExchange::Awaited(exchange)) => {
            let head = {
                let translated = borrowed_request(request);
                let draft = translated.draft(Some(request.body.len() as u64));
                encode_head(&draft)
            };
            let connection = Arc::clone(exchange);
            let waiting = Arc::clone(&connection);
            connection.block_on(async move {
                let mut track = |_stage| {};
                // **The deadline the threaded arm has and this one did not.** `request_encoded_tracked`
                // performs an unbounded read: a connected but silent worker would hold this slot for
                // the life of the process, whereas `ChannelExchange::request` is given `timeout` and
                // reports `WorkerError::Timeout` so the fatal-error handling above can replace it.
                // Applied here rather than inside the transport because the transport is shared with
                // the awaited request path, whose caller supplies its own bound.
                match tokio::time::timeout(
                    timeout,
                    waiting.request_encoded_tracked(head, &request.body, &mut track),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
                }
            })
        }
        // A slot is only chosen while it has an exchange, so this cannot happen;
        // it is reported rather than panicked because a panic here would take the
        // whole server down for one request.
        None => Err((
            RequestStage::Sending,
            WorkerError::Closed("the worker has no exchange".to_string()),
        )),
    };

    match result {
        Ok(response) => Ok(response),
        Err((stage, source)) => {
            if source.is_fatal() {
                // The stream has desynchronised, or the worker is gone. Either
                // way this slot must not serve again until it is replaced, and
                // `Slot::exchange` is what `pick_slot` and `request` read to
                // decide that.
                slot.terminate();
            }
            // Whether the request may be replayed is decided where both the
            // failure and the request are known: the stage says whether it was
            // delivered, the verb says whether delivering it twice would matter,
            // and neither alone is enough. See `may_retry`.
            Err(AttemptError {
                retryable: may_retry(stage, request),
                source,
            })
        }
    }
}

/// Run one job on a consumer, putting the slot back into rotation if the pipes survived.
///
/// The counterpart of [`invoke`], and it deliberately does not compute a `retryable` flag: a job has no
/// verb, so there is no "would running this twice matter?" to ask — see [`WorkerPool::job`] for why the
/// answer for a job belongs to the pipeline's lease rather than to this function.
fn invoke_job(
    slot: &mut Slot,
    pipeline: &str,
    job: &volucer_jobs::Job,
) -> std::result::Result<(Ack, Vec<MetricRecord>), AttemptError> {
    let head = JobHeader {
        pipeline: pipeline.to_string(),
        id: job.id.clone(),
        task: job.task.clone(),
        headers: job
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        attempts: job.attempts,
        // Stamped by the channel from the bytes it frames; this is the value it will overwrite.
        body_len: 0,
        traceparent: job.header("traceparent").map(str::to_string),
    };

    let result = match slot.exchange.as_mut() {
        Some(SlotExchange::Threaded(exchange)) => exchange.job(head, &job.payload, JOB_TIMEOUT),
        // A job on an awaited connection, bridged to the pool's runtime. A consumer pool is a
        // `[jobs.pool]` table, which is a spawned worker today, so this is for completeness — and it
        // exists because a connection with no way to answer a job would be a slot that silently
        // could not serve its own backend's kind.
        Some(SlotExchange::Awaited(exchange)) => {
            let payload = job.payload.clone();
            let connection = Arc::clone(exchange);
            connection.block_on(async {
                let waiting = Arc::clone(&connection);
                // **`JOB_TIMEOUT`, exactly as the threaded arm applies.** A consumer that accepts the
                // payload and never acknowledges would otherwise hold this slot for ever, and the
                // point of a job timeout is that an unacknowledged job is *requeued* rather than lost
                // to a slot that will never come back. Without this the awaited variant was the one
                // path a job could be lost on for good.
                match tokio::time::timeout(JOB_TIMEOUT, waiting.request_job(head, &payload)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(JOB_TIMEOUT))),
                }
            })
        }
        // A slot is only chosen while it has an exchange, so this cannot happen; reported rather than
        // panicked, for the same reason `invoke` reports it.
        None => Err((
            RequestStage::Sending,
            WorkerError::Closed("the consumer has no exchange".to_string()),
        )),
    };

    match result {
        Ok(answer) => Ok(answer),
        Err((stage, source)) => {
            if source.is_fatal() {
                // The stream has desynchronised, or the consumer is gone. Either way this slot must not
                // serve again until it is replaced, and `Slot::exchange` is what records that.
                slot.terminate();
            }
            Err(AttemptError {
                retryable: matches!(stage, RequestStage::Sending),
                source,
            })
        }
    }
}

/// Replace the worker in a slot, keeping the pool's shape.
///
/// `call_handler` is carried through so the replacement is the *same worker* in the only sense that
/// matters to an application: same configuration, same capability. A replacement booted without a
/// handler would answer every call with "no call handler is installed" and look healthy doing it.
fn respawn(
    name: &str,
    spec: &Spec,
    index: u32,
    guard: &LifecycleGuard,
    call_handler: Option<&Arc<MethodRegistry>>,
    slot: &mut Slot,
) -> Result<()> {
    slot.terminate();
    let ready = boot(name, spec, index, guard, call_handler)?;
    *slot = Slot::from_boot(ready, index);
    Ok(())
}

/// Replace the worker in a slot, reporting rather than propagating failure.
///
/// The caller is already handling a request that failed; a second error on the
/// same path would only hide the first. The slot is left without pipes, so
/// `pick_slot` tries again on the next request instead of handing out a worker
/// that is known to be dead.
fn replace(
    name: &str,
    spec: &Spec,
    guard: &LifecycleGuard,
    call_handler: Option<&Arc<MethodRegistry>>,
    slot: &mut Slot,
) {
    if let Err(err) = respawn(name, spec, slot.index, guard, call_handler, slot) {
        tracing::error!(
            backend = %name,
            pid = slot.link.id(),
            %err,
            "could not replace a worker"
        );
    }
}

/// One worker process and the pipes to talk to it on.
///
/// `exchange` is `None` whenever the worker must not be used: after a fatal
/// protocol failure, and after the worker has been stopped. A request in flight
/// leaves it `Some` — the exchange thread stays alive across requests, and the
/// slot's lock is what keeps two requests off one worker.
#[derive(Debug)]
struct Slot {
    /// This slot's position in the pool.
    ///
    /// Kept on the slot rather than passed to every replacement, because a replacement has to
    /// reach the *same* address: on a unix socket the index is part of the path, so a
    /// `respawn` that did not know it would bind a second socket and leave the pool dialling
    /// the first.
    index: u32,
    link: Link,
    exchange: Option<SlotExchange>,
    /// The handshake answer, kept so a diagnostic can say which PHP and SAPI the
    /// slot is actually running.
    hello: HelloAck,
    /// Requests this worker has served, for `max_requests`.
    served: u64,
    /// The peak resident set the worker last reported, in bytes.
    ///
    /// The peak, not the current usage, because a high-water mark is what a leak
    /// threshold wants: a transient spike during one request is the interesting
    /// event, and it is exactly what a spot check between requests would miss.
    ///
    /// `memory_get_peak_usage(true)` is itself monotonic from process start, so on
    /// its own it would make this a "has this worker *ever* peaked" flag — a worker
    /// that legitimately peaked once would be recycled after every subsequent
    /// request, one application boot per request. The SDK avoids that by calling
    /// `memory_reset_peak_usage()` after reading the figure (present from PHP 8.2,
    /// which is the SDK's floor; a version below it leaves the report monotonic
    /// rather than failing), so the number in `END` measures the request that just
    /// finished. Verified in the PHP source: `zend_memory_reset_peak_usage` sets
    /// `real_peak = real_size`.
    ///
    /// A worker that does not use the SDK, or speaks an older protocol revision,
    /// may still report a cumulative figure. The pool acts on what it is told.
    peak_memory_bytes: u64,
}

/// Where a slot gets a request, which is a property of *how the worker was reached* rather than of
/// the protocol.
///
/// Both variants speak the same wire format and obey the same one-request-at-a-time rule; what
/// differs is which thread owns the connection. A spawned worker's pipes are blocking and have no
/// portable read timeout, so a thread parks on them and can be given up on — the process is the
/// cancellation token. An attached worker's socket is awaitable, so the front-end's runtime drives
/// it and there is nothing to park.
///
/// **This is the whole of the optimisation.** Measured before it existed, an attach request cost
/// two cross-thread wakeups and ~13 µs of CPU per request in thread bookkeeping, while an
/// `upstream` backend — which awaits hyper's pooled client inline — cost none. The transport was
/// never the difference; the thread was.
#[derive(Debug)]
enum SlotExchange {
    /// A spawned worker's pipes, and the thread that owns them for the worker's whole life.
    Threaded(exchange::ChannelExchange),
    /// An attached worker's connection, driven by a runtime.
    Awaited(Arc<wire::AsyncExchange>),
}

impl SlotExchange {
    /// The awaited connection, when this slot has one.
    fn awaited(&self) -> Option<&Arc<wire::AsyncExchange>> {
        match self {
            SlotExchange::Awaited(exchange) => Some(exchange),
            SlotExchange::Threaded(_) => None,
        }
    }

    /// Ask this slot's worker for a `PONG`, whatever thread or runtime owns the connection.
    ///
    /// The one operation the pool performs on a slot it does not intend to serve a request with,
    /// so it is the one place the two variants are dispatched rather than chosen between. Both
    /// paths end in the same protocol exchange; only who is allowed to touch the connection
    /// differs, which is the whole content of [`SlotExchange`].
    ///
    /// `&mut self` for the threaded arm, which posts through a `&mut self` sender, and borrowed
    /// rather than taken so the caller keeps the slot it holds the lock for — moving the exchange
    /// out would make the slot look dead to [`Slot::is_available`].
    fn ping(&mut self, timeout: Duration) -> std::result::Result<(), (RequestStage, WorkerError)> {
        match self {
            SlotExchange::Threaded(exchange) => exchange.ping(timeout),
            // Bridged on the pool's own runtime, which is the runtime that owns the connection's
            // waker and therefore the only one that may poll it. Called from the keepalive thread,
            // which is not inside a runtime, so this takes `block_on`'s out-of-runtime path and
            // parks only itself for the length of one round trip.
            SlotExchange::Awaited(exchange) => {
                let connection = Arc::clone(exchange);
                exchange.block_on(async move {
                    match tokio::time::timeout(timeout, connection.ping()).await {
                        // A `PONG` that does not arrive is reported as a timeout and nothing more:
                        // whether it means "busy", "slow" or "gone" is the caller's decision, and the
                        // pool makes it from the worker's own advertised capability.
                        Err(_) => Err((RequestStage::Reading, WorkerError::Timeout(timeout))),
                        // Nothing was sent that could fail in the send phase, so every failure here
                        // belongs to the read — the same attribution `Exchange::Ping` makes on the
                        // threaded path.
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(source)) => Err((RequestStage::Reading, source)),
                    }
                })
            }
        }
    }
}

/// The runtime that drives an attached pool's connections.
///
/// # Why the pool owns a runtime
///
/// Because it cannot borrow the front-end's. A `WorkerPool` is built by `Dispatcher::from_config`,
/// which runs **before** any listener exists — the backends are started first so a misconfigured
/// one is reported before a port is occupied — so at the moment a worker is booted there is no
/// front-end runtime to adopt a socket into.
///
/// The consequence is a rule, not a preference: a connection's waker belongs to whichever runtime
/// first polls it, and that runtime must outlive the connection. A socket whose runtime was shut
/// down fails its next poll with *"a Tokio 1.x context was found, but it is being shutdown"*
/// (measured). So this runtime is held for the pool's whole life, and it is the one a *synchronous*
/// caller bridges to — the FastCGI front-end, the control plane, the tests.
///
/// The HTTP front-end does **not** bridge here: it awaits an attached slot's connection on its own
/// runtime, because that is the runtime that first polls it. Bridging would park one front-end
/// thread per in-flight request, and twelve of those is the whole runtime.
///
/// # Why there is exactly one of these
///
/// A pool with twelve attached slots costs one runtime with a small pool of threads, not twelve.
/// The connections are idle most of the time and the work is I/O-bound, so the thread count is what
/// decides whether this is cheap: a runtime sized to the slot count would rebuild, thread for
/// thread, the population the exchange threads already were — the cost this change removes.
pub struct AsyncRuntime {
    /// `Option` so the destructor can take it and shut it down without blocking.
    ///
    /// **A bare `Runtime` cannot be dropped inside a runtime.** Its destructor performs a blocking
    /// shutdown, and `tokio` panics on that: *"Cannot drop a runtime in a context where blocking is
    /// not allowed"*. A socket or `attach` pool's last reference can be released by a connection task
    /// on the listener's runtime — the ordinary case at shutdown, not an exotic one — so a bare field
    /// would turn a clean shutdown into a panic in the front-end.
    runtime: Option<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for AsyncRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.runtime {
            Some(runtime) => f
                .debug_struct("AsyncRuntime")
                .field("threads", &runtime.metrics().num_workers())
                .finish_non_exhaustive(),
            None => f
                .debug_struct("AsyncRuntime")
                .field("runtime", &"stopped")
                .finish(),
        }
    }
}

impl Drop for AsyncRuntime {
    fn drop(&mut self) {
        // `shutdown_background` never blocks, so it is legal from inside a runtime and is the only
        // teardown that is safe from both contexts. The consequence is that worker threads finish
        // whatever they are doing rather than being joined — which is why the slots are stopped
        // *before* the pool drops this: by then there is nothing left for a thread to be in the
        // middle of.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl AsyncRuntime {
    /// Start a runtime sized for `slots` attached connections.
    ///
    /// Two to four threads, not `slots`. The connections are readiness-driven rather than blocking,
    /// so one thread holds many; a pool that gave each connection a thread would be the design this
    /// replaces.
    ///
    /// `backend` only names the threads, and it is a parameter because more than one pool can own a
    /// runtime in one process — a `spawn_cgi` pool and a `worker` pool on the socket transport are
    /// both this type — so `volucer-attach` on all of them would make a profile or a `ps` unable to
    /// say which pool a thread belonged to.
    pub(crate) fn start(backend: &str, slots: usize) -> std::io::Result<Self> {
        let threads = slots.clamp(2, 4);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .thread_name(format!("volucer-b{backend}"))
            .build()?;
        Ok(AsyncRuntime {
            runtime: Some(runtime),
        })
    }

    /// The handle a synchronous caller bridges through, or `None` once the runtime is stopped.
    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        match &self.runtime {
            Some(runtime) => runtime.handle().clone(),
            // Unreachable while a pool exists: the `Option` is only emptied by `Drop`, which runs
            // after every slot has been stopped. Reported as its own runtime rather than panicked,
            // because a panic in a `Drop` chain aborts the process.
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        }
    }

    /// Run `self`'s context for the lifetime of the returned guard.
    ///
    /// For the one thing that needs a runtime *context* rather than a future: constructing a
    /// `tokio` connection, whose driver is resolved from the current handle at that moment and must
    /// outlive it. A `spawn_cgi` slot uses this to adopt a connection onto this runtime before
    /// storing it, because the socket will later be polled by whichever runtime asks next.
    ///
    /// **The guard must not be held across an `await`.** It is thread-local state, so a yield point
    /// inside it would leave this runtime entered for whatever unrelated task the thread ran next.
    #[cfg(unix)]
    pub(crate) fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        match &self.runtime {
            Some(runtime) => runtime.enter(),
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        }
    }

    /// Adopt a handshaken connection, so a runtime may drive it.
    ///
    /// The two calls that make adoption legal are in `Stream::prepare_for_async`, and the caller runs
    /// them first: **non-blocking**, or `tokio` refuses the descriptor outright, and **timeouts
    /// cleared**, or a pending operation against `SO_RCVTIMEO` is documented to panic.
    ///
    /// **The runtime entered here is the one that owns the socket's waker, for its whole life.**
    /// `from_std` resolves its driver from the *current* handle at the moment it is called; it does
    /// not defer registration to the first poll. Adopting under a runtime that is then dropped
    /// registers the socket against a dead driver, and every later poll on it fails with *"a Tokio
    /// 1.x context was found, but it is being shutdown"* even though the adoption itself succeeded.
    /// That is not a theory: it was 12 worker replacements per server start at 12 workers and 105 at
    /// 96, one per slot, because a failed replacement leaves the slot with no exchange.
    fn adopt(
        &self,
        reader: &volucer_fcgi::Stream,
        writer: &volucer_fcgi::Stream,
        fail: impl Fn(volucer_fcgi::FcgiError) -> ServerError,
    ) -> Result<(wire::AsyncStream, wire::AsyncStream)> {
        let _inside = match &self.runtime {
            Some(runtime) => runtime.handle().enter(),
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        };
        let to_async = |stream: &volucer_fcgi::Stream| -> Result<wire::AsyncStream> {
            wire::AsyncStream::from_std(stream)
                .map_err(|source| fail(volucer_fcgi::FcgiError::Io(source)))
        };
        Ok((to_async(reader)?, to_async(writer)?))
    }
}
impl Slot {
    fn from_boot(ready: Ready, index: u32) -> Self {
        Slot {
            index,
            link: ready.link,
            exchange: Some(ready.exchange),
            hello: ready.ack,
            served: 0,
            peak_memory_bytes: 0,
        }
    }

    /// Whether this worker can be handed a request.
    ///
    /// Two independent conditions: the pipes are still attached (a worker that
    /// failed to boot or was discarded has none) and the process has not exited.
    /// `try_wait` is the only portable way to ask the second question, and it
    /// matters: a worker that died leaves its pipes at end-of-file, so without it
    /// the pool would confidently hand out a worker that is already gone.
    ///
    /// An attached slot has no `try_wait`: see [`Link::is_alive`] for why the honest answer
    /// there is "the connection is still open", and why that is the same window a spawned
    /// worker has.
    ///
    /// **A connection whose exchange has ended is not available either**, and that is a third
    /// condition rather than a refinement of the first. [`wire::AsyncExchange::poison`] marks a
    /// connection whose position on the wire is unknown — an abandoned exchange — and `is_ended` is
    /// also set once a fatal read failure closes it. Both mean the *next* request cannot be served
    /// here, so treating the slot as available would answer that request with a protocol error and
    /// only then replace the worker: a client's failed `POST` in exchange for cleanup this could do
    /// first. Asked here so every caller — `attempt`, `attempt_async`, both relayed paths — repairs
    /// the slot before handing it out.
    fn is_available(&mut self) -> bool {
        self.exchange.is_some() && self.link.is_alive() && !self.connection_ended()
    }

    /// Whether this slot's awaited connection has been closed or abandoned.
    fn connection_ended(&self) -> bool {
        match &self.exchange {
            Some(SlotExchange::Awaited(exchange)) => exchange.is_ended(),
            // A threaded exchange has no such flag: its thread reports through the channel, and a
            // dead worker is what `link.is_alive` already covers.
            Some(SlotExchange::Threaded(_)) | None => false,
        }
    }
    /// Kill the worker and drop its pipes.
    fn terminate(&mut self) {
        // The exchange thread goes first, so nothing can read or write a
        // half-written frame while the process is being reaped.
        self.exchange = None;
        // The *group*, not the pid: a worker that forked children of its own — a prefork
        // supervisor — would otherwise leave them running with no configuration and no way to
        // be reached again. See `lifecycle::kill`. An attached worker has no process to kill,
        // and closing its connection here is the whole of that teardown.
        let _ = self.link.kill();
        let _ = self.link.wait();
    }

    /// Ask the worker to stop, and make sure that it does.
    ///
    /// Two signals go out, in this order: a `CONTROL drain` frame so the worker
    /// can flush and clean up, then the close of the connection, which is the
    /// shutdown mechanism that cannot fail — the worker's read loop returns and
    /// the process exits on its own. On the default transport the close is
    /// end-of-file on the worker's stdin; on the socket transport it is the socket
    /// closing, which the worker's read sees the same way. The frame is queued ahead
    /// of the close, so the worker sees both signals in order. Waiting for the
    /// acknowledgement would need a deadline for no gain. Killing is only the
    /// fallback for a worker that ignores both.
    fn stop(&mut self) {
        if let Some(exchange) = self.exchange.take() {
            match exchange {
                SlotExchange::Threaded(mut exchange) => {
                    // The control frame is unsolicited — no request id — and the exchange thread
                    // will not return an answer, because nothing reads it: the next thing to happen
                    // is the close below.
                    let payload =
                        <volucer_worker::Json as volucer_worker::Codec>::encode(&Control::Drain)
                            .expect("a unit enum serializes");
                    let _ = exchange.send(MessageType::Control, UNSOLICITED, &payload, 0);
                    exchange.close();
                }
                // The same frame and then the same close, on the connection's own runtime because
                // nobody else may poll it.
                SlotExchange::Awaited(exchange) => exchange.block_on(exchange.drain_and_close()),
            }
        }
        self.wait_or_kill(EXIT_TIMEOUT);
    }

    /// Wait for the process to exit, killing it if it does not.
    ///
    /// **An attached worker is not waited for at all**, and the skip is not an optimisation: there
    /// is nothing this process could observe. `waitpid` only works on a child, and `Link::is_alive`
    /// answers `true` for an attached slot by design, so entering the loop below could not
    /// terminate on the event it waits for — it would spend the whole `EXIT_TIMEOUT` per slot, in
    /// series. Sixteen attached slots therefore cost thirty-two seconds of shutdown, which is
    /// longer than the default `shutdown_timeout_ms`; the server's own drain expiry then abandoned
    /// in-flight requests and logged the count, which is precisely the truncation the drain exists
    /// to prevent. `Link::is_waitable` is the question, asked once, and the connection close in
    /// `stop` is already the whole of an attached slot's teardown.
    fn wait_or_kill(&mut self, timeout: Duration) {
        if !self.link.is_waitable() {
            return;
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !self.link.is_alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.link.kill();
        let _ = self.link.wait();
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // The safety net for the paths that return early: a worker whose slot is
        // dropped must not survive, whatever happened before.
        self.terminate();
    }
}

/// Whether a failed request may be sent to the backend again.
///
/// Two conditions, and both are needed. The stage decides what the failure proves
/// about whether the application ran; the verb decides whether running it twice
/// would matter. Neither alone is enough, and using the stage alone is the bug that
/// makes an application execute a `POST` twice.
pub(super) fn may_retry(stage: RequestStage, request: &Request) -> bool {
    match stage {
        // The bytes never left, so there is nothing to run twice.
        RequestStage::Sending => true,
        // The request was delivered. A replay is a second execution, which is only
        // acceptable for a method that means the same thing twice.
        RequestStage::Reading => is_idempotent(request),
    }
}

/// Whether replaying this request cannot cause a second write.
///
/// HTTP defines which methods are idempotent, and that is the criterion a pool
/// retry needs. `GET`, `HEAD`, `OPTIONS` and `TRACE` are safe by definition; `PUT`
/// and `DELETE` are idempotent by definition. `POST` and `PATCH` are neither, so a
/// retried one is a second write — and the pool deliberately does not make that
/// decision for an application.
///
/// The check reads the method from the CGI parameters, which is the same place
/// `request_header` reads it, so a retry cannot disagree with the frame that was
/// sent. An absent or unrecognised method is treated as not idempotent: the safe
/// answer is to report the failure rather than to guess.
pub(super) fn is_idempotent(request: &Request) -> bool {
    matches!(
        text_param(&request.params, "REQUEST_METHOD").as_deref(),
        Some("GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE")
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A keepalive is not started for a pool whose workers did not advertise the capability.
    ///
    /// # Why the negative direction needs a test of its own
    ///
    /// A worker that does not understand `PING` does not ignore the frame — it treats an unknown type
    /// as a protocol error and exits, because skipping a frame would misalign its reader. So the cost
    /// of getting this wrong is not a slower request; it is a pool that loses a worker on every idle
    /// period, forever, and discovers the capability by destroying it.
    ///
    /// The gate is therefore the *handshake*, not the key: `idle_ping_ms` asks for a keepalive, and a
    /// worker that does not advertise `answers_ping` means none is started. The predicate is exercised
    /// directly because the shipped SDK advertises the capability, so the case that matters cannot be
    /// produced by running one.
    #[test]
    fn a_keepalive_needs_the_capability_and_not_merely_the_key() {
        let advertised: Vec<bool> = vec![true, true];
        let mixed: Vec<bool> = vec![true, false];
        let absent: Vec<bool> = vec![false, false];

        assert!(every_slot_answers_ping(&advertised));
        assert!(
            !every_slot_answers_ping(&mixed),
            "one worker that cannot answer must veto the pool: pinging the others would leave the \
             pool pinging a worker that will never answer"
        );
        assert!(!every_slot_answers_ping(&absent));

        // A pool with no slots is not a pool to ping.
        assert!(!every_slot_answers_ping(&[]));

        // **And the default has to be the safe answer.** `HelloAck::default()` is what an SDK that
        // predates the field decodes to, so a default of `true` would turn every older worker into a
        // worker that gets pinged and exits.
        assert!(
            !HelloAck::default().answers_ping,
            "an absent `answers_ping` must decode as `false`, which is the whole reason the \
             capability is advertised rather than probed"
        );
    }

    /// **A worker that is replaced must be asked the same question as one that booted.**
    ///
    /// `keepalive_on` was computed once, from the pool that existed at construction, and a
    /// replacement never touched it. So a slot swapped for a worker on an older SDK — or a
    /// third-party one, which is the case this whole feature exists for — would be sent a `PING` it
    /// treats as an unknown frame type. A worker exits on that rather than ignoring it, so the pool
    /// would lose a healthy slot every period: the failure the keepalive was added to prevent,
    /// reached from the other direction.
    ///
    /// The gate is now read from the slot's own handshake inside the sweep, so the assertion is that
    /// the two helpers agree — `every_slot_answers_ping` is what construction uses and the sweep uses
    /// `hello.answers_ping` directly. A test that only exercised construction would pass with the
    /// replacement hole open, which is exactly what happened.
    #[test]
    fn a_replacement_worker_is_asked_whether_it_answers_ping() {
        // What a replacement on a fixed SDK advertises, and what one on an older SDK advertises.
        let fixed_sdk = HelloAck {
            answers_ping: true,
            ..HelloAck::default()
        };
        let old_sdk = HelloAck::default();

        // The sweep's own check, written the way the sweep writes it.
        let may_ping = |hello: &HelloAck| hello.answers_ping;

        assert!(may_ping(&fixed_sdk));
        assert!(
            !may_ping(&old_sdk),
            "a replaced worker that does not advertise `answers_ping` must not be pinged, because \
             it exits on a frame it does not understand"
        );

        // And construction's rule agrees with the sweep's, so a pool cannot be started under one
        // answer and continue under another.
        assert!(every_slot_answers_ping(&[may_ping(&fixed_sdk)]));
        assert!(!every_slot_answers_ping(&[may_ping(&old_sdk)]));
    }
    /// **A slot that was never inspected keeps its last answer, and a busy sibling is not a "no".**
    ///
    /// The cache is only rewritten on a replacement, so a wrong `false` is not a one-request cost:
    /// it advertises "this pool cannot stream request bodies" until the *next* replacement, which on
    /// a deployment that never recycles a worker may be never. Every upload in between would be
    /// buffered — and buffering is a whole-`Vec` allocation of the client's upload, on a path that
    /// was deliberately built to avoid it.
    ///
    /// The bug this test exists for: `refresh_stream_capability` folded `WouldBlock` in as `false`,
    /// so one replacement that happened while a sibling was serving silently downgraded a fully
    /// capable pool. The conservative *direction* was right; applying it to a slot nobody looked at
    /// was not.
    #[test]
    fn an_unobserved_slot_keeps_its_last_answer_rather_than_guessing() {
        let recorded = |values: &[bool]| -> Vec<AtomicBool> {
            values.iter().map(|value| AtomicBool::new(*value)).collect()
        };

        // Two capable slots, nothing observed yet: the pool streams.
        let known = recorded(&[true, true]);
        assert!(fold_stream_capability(&known, &[None, None]));
        assert!(known.iter().all(|flag| flag.load(Ordering::Relaxed)));

        // The genuine "no": a replacement observed to lack the capability vetoes the pool, which is
        // the direction the cache exists for.
        assert!(!fold_stream_capability(&known, &[Some(false), None]));
        assert!(!fold_stream_capability(&known, &[Some(false), Some(true)]));

        // And it stays recorded, so the next refresh with both slots observable does not resurrect
        // a `true` from nowhere.
        assert!(!fold_stream_capability(&known, &[None, None]));

        // A pool with no slots is not one that can stream, which is the case `all` would get wrong.
        assert!(!fold_stream_capability(&[], &[]));

        // A slot that was never recorded and cannot be observed contributes `false`: there is
        // nothing to stand on, and the safe answer for an unknown is this one.
        let empty: Vec<AtomicBool> = Vec::new();
        assert!(!fold_stream_capability(&empty, &[None]));
    }

    /// **A released slot is marked used, and the sweep is what clears it.**
    ///
    /// `release` stored `false` and the sweep skipped on `if used`. The flag therefore *never*
    /// became `true`, so "has this slot been quiet since I last looked" answered "yes" for a slot
    /// that had just finished a request — and the sweep pinged a worker whose read had only now
    /// returned to waiting. That is the exact case the flag was added for, inverted.
    ///
    /// The two halves are asserted together because either alone passes against the bug: a test that
    /// only checked `release` writes `true` would pass with the sweep skipping on `false`, and vice
    /// versa. What matters is that the pair composes into "one sweep, one ping per quiet slot".
    #[test]
    fn a_released_slot_is_used_until_a_sweep_clears_it() {
        // A pool that never pings holds no flags at all, and every slot then answers "not idle" —
        // there is nothing to decide.
        assert!(
            claim_idle(&[], 0),
            "an untracked slot has no evidence of idleness"
        );

        let flags: Vec<AtomicBool> = (0..2).map(|_| AtomicBool::new(false)).collect();

        // Seeded `false`, so a pool that has just booted is pinged by the first sweep — the case
        // the keepalive most needs to cover, because a server started and then left quiet is how
        // the pool lost every child in the measurement this feature came from.
        assert!(
            !claim_idle(&flags, 0),
            "a freshly booted pool is pinged on the first sweep"
        );

        // A release marks it used, and the next sweep leaves it alone.
        mark_used(&flags, 0);
        assert!(
            claim_idle(&flags, 0),
            "a slot that served a request must not be pinged by the very next sweep"
        );

        // And it is now quiet, so the following sweep pings it — exactly once.
        assert!(
            !claim_idle(&flags, 0),
            "a slot that has been quiet for a whole period is pinged exactly once"
        );

        // A slot used repeatedly is never pinged: the flag is set again before every sweep.
        for _ in 0..3 {
            mark_used(&flags, 0);
            assert!(claim_idle(&flags, 0), "a busy slot is never pinged");
        }

        // The flags are per slot, so one slot's traffic does not shelter its neighbour — which is
        // the whole reason this is a flag each rather than a counter on the pool.
        mark_used(&flags, 0);
        assert!(claim_idle(&flags, 0), "slot 0 is busy");
        assert!(
            !claim_idle(&flags, 1),
            "slot 1 is quiet and must still be pinged"
        );
    }

    /// **A lease, not a locked mutex, is what makes a slot busy.**
    ///
    /// `attempt_async` and the relayed paths post their exchange and then *release* the slot's
    /// `MutexGuard` before awaiting it — deliberately, because a `MutexGuard` across an `await` is
    /// `!Send` — so an awaited slot is unlocked for the entire time its worker is thinking. A sweep
    /// that used `try_lock` as its busy test would find such a slot "idle", take the lock, and write
    /// a `PING` into a connection whose request is still in flight, interleaving a health check with
    /// an answer the front-end is reading.
    ///
    /// That is not a theory about ordering: it is the difference between the two sources of truth,
    /// and this test pins it. `is_leased` is what the sweep now consults, and the mutex check stays
    /// only as a narrower check for the window a reservation cannot cover.
    #[test]
    fn a_lease_rather_than_a_locked_mutex_is_what_makes_a_slot_busy() {
        // A pool with no bookkeeping has no evidence, so the sweep leaves it alone. Answering "idle"
        // there would be a guess in the direction that corrupts a connection.
        assert!(
            is_leased(&[], 0),
            "an untracked slot must be treated as busy"
        );

        let leased: Vec<AtomicBool> = (0..2).map(|_| AtomicBool::new(false)).collect();

        // Freshly free: a sweep may ping it.
        assert!(!is_leased(&leased, 0));

        // Taken: a request holds it, whether or not that request still holds the slot's mutex. This
        // is the case `try_lock` got wrong — the guard is released across the await, so the mutex
        // says "free" while this says "busy", and this is the one that is right.
        leased[0].store(true, Ordering::Release);
        assert!(
            is_leased(&leased, 0),
            "a leased slot is busy even though its mutex is unlocked: pinging it would put a PING \
             into a connection whose answer is still being read"
        );

        // Returned: pingable again.
        leased[0].store(false, Ordering::Release);
        assert!(!is_leased(&leased, 0));

        // Per slot, so one request does not shelter its neighbour.
        leased[0].store(true, Ordering::Release);
        assert!(is_leased(&leased, 0));
        assert!(!is_leased(&leased, 1));
    }

    /// **An abandoned connection must not be handed to the next request.**
    ///
    /// `poison` marks a connection whose position on the wire is unknown — the request that owned it
    /// was cancelled between the request frame and the answer. The exchange is still `Some`, so
    /// without a third condition in `is_available` the slot would go to the next request, which would
    /// fail with a `Closed` protocol error and only *then* trigger the replacement: a client's failed
    /// `POST` in exchange for cleanup the pool could have done first. A `GET` would be retried and
    /// hide it; a `POST` would not.
    #[tokio::test]
    async fn an_abandoned_connection_reports_itself_ended() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let address = listener.local_addr().expect("an address");
        let accepted = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("a connection");
            let _ = stream.write_all(b"hello").await;
            stream
        });
        let client = tokio::net::TcpStream::connect(address)
            .await
            .expect("a connection to the listener");
        let server = accepted.await.expect("the accepted half");

        let exchange = std::sync::Arc::new(wire::AsyncExchange::start_for_test(
            wire::AsyncStream::Tcp(client),
            wire::AsyncStream::Tcp(server),
        ));
        assert!(
            !exchange.is_ended(),
            "a fresh connection has not ended, so its slot is available"
        );

        // What a cancelled request does to its connection.
        exchange.poison();
        assert!(
            exchange.is_ended(),
            "an abandoned exchange must report itself ended, because that is what makes \
             `is_available` refuse the slot and the pool replace the worker *before* the next \
             request is answered with a protocol error"
        );
    }

    /// A pool's queue keeps at most its bound, and counts what it refused.
    ///
    /// **The bug this test exists for was a leak, and it was described in the wrong direction.** The
    /// queue's own documentation said the drain bounded it, which is true only when a scrape happens —
    /// and `publish_metrics` has one caller, the scrape. A deployment with `[server.access_log]` and no
    /// `[status.metrics]` table therefore grew this for the process's life while reading as safe. So the bound
    /// is asserted where the samples are pushed, which is the site that does not depend on a scrape.
    #[test]
    fn the_pending_metric_queue_keeps_its_bound_rather_than_growing() {
        let mut pending = PendingMetrics::default();
        let record = |n: usize| MetricRecord {
            name: "app_samples_total".to_string(),
            value: n as f64,
            unit: String::new(),
        };

        // Half a bound, then the next batch overflows by all of it: the queue fills to exactly
        // `MAX_PENDING_METRICS` and the rest is counted rather than stored.
        let half = MAX_PENDING_METRICS / 2;
        assert_eq!(pending.push(&[record(1)]), 0, "there is room");
        let batch: Vec<MetricRecord> = (0..half).map(record).collect();
        assert_eq!(pending.push(&batch), 0, "still room");
        assert_eq!(pending.len(), half + 1);

        let rest = MAX_PENDING_METRICS;
        let dropped = pending.push(&(0..rest).map(record).collect::<Vec<_>>());
        assert_eq!(
            dropped as usize,
            (half + 1) + rest - MAX_PENDING_METRICS,
            "only what did not fit is refused"
        );
        assert_eq!(
            pending.len(),
            MAX_PENDING_METRICS,
            "the bound is the bound, however large the batch"
        );

        // And it keeps counting on subsequent pushes rather than resetting, because the number an
        // operator acts on is the total lost, not the last batch's.
        let more = pending.push(&[record(2), record(3)]);
        assert_eq!(more, 2);
        assert_eq!(pending.dropped(), dropped + 2);
    }

    /// A drain empties the queue and moves the drop count to the registry exactly once.
    #[test]
    fn the_drop_count_reaches_a_scrape_once_and_not_once_per_scrape() {
        // A `_total` counter that were re-set from the running total on every scrape would be a series
        // where `rate()` returns zero after the first scrape, which is the opposite of what an operator
        // graphs. The pool reports the *difference*, so two scrapes with nothing in between add
        // nothing.
        let record = MetricRecord {
            name: "app_total".to_string(),
            value: 1.0,
            unit: String::new(),
        };
        let mut pending = PendingMetrics::default();
        pending.push(&vec![record; 3]);
        // Force an overflow without a million-record fixture: the counter is what is under test here,
        // and `push` is where it moves.
        let mut pending = PendingMetrics {
            records: pending.records,
            dropped: 5,
            reported: 0,
        };

        assert_eq!(
            pending.take_unreported(),
            5,
            "everything since the last scrape"
        );
        assert_eq!(pending.take_unreported(), 0, "and nothing on the next one");
        assert_eq!(pending.dropped(), 5, "the total is not consumed");
    }

    /// A queue that was never drained still reports its total at shutdown.
    #[test]
    fn a_drop_count_survives_never_being_scraped() {
        // The deployment this is about: no `[status.metrics]` table, so `take_unreported` is never called and
        // `publish_metrics` never runs. `dropped_metrics` is read straight off the queue for the
        // shutdown line, which is the only report that deployment ever gets.
        let mut pending = PendingMetrics {
            dropped: 7,
            ..PendingMetrics::default()
        };
        assert_eq!(pending.dropped(), 7);
        assert_eq!(pending.take_unreported(), 7);
    }

    /// The concurrency guarantee, stated as a type-level fact.
    ///
    /// `WorkerPool` used to take `&mut self` on the request path, which meant the
    /// dispatcher had to hold a lock for the whole of `dispatch` and a pool of
    /// `n` workers served one request at a time — `workers` bought recycling but
    /// not parallelism. It now takes `&self`, with a lock per slot, so this
    /// compiles: a shared pool can be reached from several threads at once. If a
    /// future change reintroduces a pool-wide exclusive borrow, this test stops
    /// compiling, which is the earliest possible warning.
    #[test]
    fn a_pool_can_be_reached_from_several_threads_at_once() {
        fn assert_shareable<T: Send + Sync>() {}
        assert_shareable::<WorkerPool>();
        assert_shareable::<crate::pool::CgiPool>();

        // The shape that matters: the same pool, through a shared reference, from
        // more than one thread. `request` itself takes `&self` for the same
        // reason.
        fn reach_shared(pool: &WorkerPool) -> Vec<usize> {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..4).map(|_| scope.spawn(|| pool.len())).collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        }

        let _ = reach_shared;
    }

    /// The free list's two rules, which is where a fair queue is won or lost.
    #[test]
    fn a_free_slot_is_not_taken_from_a_request_that_is_waiting_for_it() {
        let mut free = FreeSlots {
            ids: vec![3, 2, 1, 0],
            waiters: 0,
        };

        // An idle pool with no waiters: a new request takes a slot.
        assert_eq!(free.take_available(), Some(0));
        assert_eq!(free.ids, vec![3, 2, 1]);

        // With a request parked, a newcomer gets nothing even though slots *are* free. This is the
        // barging rule: the parked request was woken for the next release, and handing that slot to
        // an arrival instead would leave the parked one waiting for a slot it was already promised.
        free.waiters = 1;
        assert_eq!(free.take_available(), None);
        assert_eq!(free.ids, vec![3, 2, 1], "nothing was taken");

        // The parked request takes it, and the rule lifts for the next arrival.
        assert_eq!(free.take_woken(), Some(1));
        free.waiters -= 1;
        assert_eq!(free.take_available(), Some(2));

        // A woken request can still find nothing, if the slot it was woken for went to another
        // waiter first. That is why the queue loop re-checks rather than assuming a wake-up means a
        // slot, and the last line is the state it must handle.
        free.waiters = 2;
        assert_eq!(free.take_woken(), Some(3));
        assert_eq!(free.take_woken(), None);
    }

    /// The histogram's bucket edges, which is where a percentile can go wrong quietly.
    #[test]
    fn wait_buckets_are_monotonic_and_cover_the_range_a_wait_can_occupy() {
        // Every bucket is reachable, so a wait of zero and a wait of a whole request are never
        // counted together: below a microsecond is measurement noise and belongs in the first
        // bucket, not in a discard the percentiles would then be computed without.
        assert_eq!(wait_bucket(0), 0);
        assert_eq!(wait_bucket(1), 0);
        assert_eq!(wait_bucket(2), 1);
        assert_eq!(wait_bucket(3), 1);
        assert_eq!(wait_bucket(1_000), 9);
        assert_ne!(wait_bucket(1_000), wait_bucket(2_000));

        // Monotonic, so the cumulative walk in `slot_wait_percentile_us` cannot see a larger
        // wait sorted into an earlier bucket and report a percentile that is too small.
        let mut previous = 0;
        for micros in 0..200_000u64 {
            let bucket = wait_bucket(micros);
            assert!(bucket >= previous, "{micros} us went backwards");
            previous = bucket;
        }

        // A wait past the last edge must saturate rather than index out of the array, and the
        // last edge is beyond the point at which the request timeout replaces the worker.
        assert_eq!(wait_bucket(1_000_000), WAIT_BUCKETS - 1);
        assert_eq!(wait_bucket(u64::MAX), WAIT_BUCKETS - 1);
        assert!(bucket_upper_edge(WAIT_BUCKETS - 1) > 1_000_000);
    }

    /// A connection adopted by the pool is driven by the pool's runtime, not by a throwaway.
    ///
    /// **This is the regression test for a bug that was invisible for four phases.** `from_std`
    /// resolves a socket's driver from the *current* runtime handle at the moment it is called, so
    /// adopting under a transient runtime registers the socket against a driver that is dropped
    /// moments later. Every subsequent poll then fails with *"a Tokio 1.x context was found, but it
    /// is being shutdown"* — which the pool reports as a failed worker and answers as a 502. One
    /// per slot, in the same millisecond, on the first request after startup: 12 replacements at 12
    /// workers, 105 at 96.
    ///
    /// The test proves both directions rather than only the fixed one, because a test that can
    /// only pass is not evidence. Adopting under the pool's runtime leaves a live driver that
    /// simply waits; adopting under a throwaway — which is what the bug did — leaves a driver that
    /// reports the shutdown. The second arm is why this file records the failure mode and not just
    /// the fix.
    ///
    /// The shape matters. It adopts from a thread with **no** runtime context, which is the
    /// production case (a pool is built on the main thread). A version written as `#[tokio::test]`
    /// would adopt under the test's own runtime, which outlives the connection, and would pass
    /// against the broken code too.
    #[cfg(unix)]
    #[test]
    fn a_connection_adopted_outside_a_runtime_is_driven_by_the_pools_own() {
        /// Adopt one end of a socket pair from **outside** a runtime, as a pool built on the main
        /// thread does. The caller supplies the context, because entering it is the whole question.
        fn adopt_pair() -> (volucer_fcgi::Stream, volucer_fcgi::Stream) {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
            // The peer is leaked deliberately: it must stay open and silent for the length of the
            // test, and a `tokio` socket dropped on one side would close it and turn the wait into
            // a readable EOF instead of the timeout this is looking for.
            std::mem::forget(theirs);
            let reader = ours
                .try_clone()
                .expect("a second handle on the same socket");
            ours.set_nonblocking(true)
                .expect("non-blocking, as adoption requires");
            reader
                .set_nonblocking(true)
                .expect("non-blocking, as adoption requires");
            let stream = volucer_fcgi::Stream::Unix(ours);
            let read_stream = volucer_fcgi::Stream::Unix(reader);
            stream.prepare_for_async().expect("prepared for a runtime");
            read_stream
                .prepare_for_async()
                .expect("prepared for a runtime");
            (stream, read_stream)
        }

        /// Wait for one byte that never comes, and classify what happened.
        fn poll_once(runtime: &tokio::runtime::Runtime, stream: &mut wire::AsyncStream) -> String {
            let mut one = [0u8; 1];
            let outcome = runtime.block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    tokio::io::AsyncReadExt::read(stream, &mut one),
                )
                .await
            });
            match outcome {
                // Alive and waiting on a silent peer: exactly what a live driver does.
                Err(_elapsed) => String::new(),
                Ok(Ok(read)) => format!("read {read} bytes from a silent peer"),
                Ok(Err(err)) => err.to_string(),
            }
        }

        let pool_runtime = AsyncRuntime::start("test", 2).expect("the pool runtime");
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the test must adopt from outside a runtime, or it cannot reproduce the bug"
        );
        // The runtime itself, borrowed once and used for both polls: `AsyncRuntime` gives out a
        // `Handle` for callers that bridge, but this test has to drive a raw future.
        let runtime = pool_runtime
            .runtime
            .as_ref()
            .expect("the pool runtime is live until it is dropped");
        let fail = |source: volucer_fcgi::FcgiError| ServerError::WorkerProtocol {
            backend: "test".to_string(),
            source: volucer_worker::WorkerError::Io(match source {
                volucer_fcgi::FcgiError::Io(err) => err,
                other => std::io::Error::other(other.to_string()),
            }),
        };

        // --- the pool's own runtime outlives the connection, so the driver stays live ---
        let (stream, read_stream) = adopt_pair();
        let (mut driver, _writer) = pool_runtime
            .adopt(&read_stream, &stream, fail)
            .expect("adoption");
        let complaint = poll_once(runtime, &mut driver);
        assert!(
            complaint.is_empty(),
            "a connection adopted by the pool must stay driven by it, but the wait failed: \
             {complaint}"
        );

        // --- a throwaway runtime does not, which is the bug this pins ---
        let (stream2, read_stream2) = adopt_pair();
        let throwaway = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a throwaway runtime");
        let (mut driver2, _writer2) = {
            let _inside = throwaway.handle().enter();
            (
                wire::AsyncStream::from_std(&read_stream2).expect("adopted"),
                wire::AsyncStream::from_std(&stream2).expect("adopted"),
            )
        };
        drop(throwaway);
        let verdict = poll_once(runtime, &mut driver2);
        assert!(
            verdict.contains("being shutdown"),
            "adopting under a runtime that is then dropped must be detectable, or this test \
             could not have caught the bug; got: {verdict:?}"
        );
    }
}
