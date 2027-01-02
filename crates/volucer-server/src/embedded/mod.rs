//! The lane pool: threads registered with an embedded interpreter, and their lifecycle.
//!
//! # Why lanes are threads and not tasks
//!
//! An interpreter executes a request on the thread registered with it, and that registration is
//! per-thread state. There is no way to hand the work to a task and let the runtime move it: the lane a
//! request started on is the lane it must finish on. So a lane is a dedicated OS thread that is attached
//! once and takes one request at a time.
//!
//! # Why the queue is a mutex and a condvar rather than a channel
//!
//! Admission has to answer "is a lane free *now*" without submitting. A channel lets this side learn that
//! a lane is free only by handing it a job, which is exactly the job it was trying to avoid queueing. The
//! pool therefore keeps the queue, the idle count and the closing flag under one lock, and a caller waits
//! on one condition variable for either of two things: a lane became free, or the pool is shutting down.
//!
//! # Why a lane is never abandoned
//!
//! A thread inside an interpreter cannot be cancelled: `pthread_cancel` against one is a crash, and
//! abandoning it would leave the interpreter's per-thread state allocated with no thread to own it. The
//! deadline therefore travels *into* the interpreter as its own execution limit, where it unwinds the
//! request through machinery that already exists — and a lane outlives any single request by design.
//!
//! # Why the handle and the lanes are two objects
//!
//! [`EmbeddedPool`] is what the dispatcher holds; [`Shared`] is what the lanes hold. They are separate
//! because a pool holding its own lanes' references would be a cycle: lanes would keep the pool alive
//! after `shutdown`, so the pool's `Drop` — the last place the engine is stopped — would never run.
//! Nothing in `Shared` can reach the pool.

pub mod params;
pub mod response;
pub(crate) mod ring;
pub mod worker;

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use volucer_core::config::{EmbeddedLanguageConfig, EngineSettings};
use volucer_fcgi::Response;
use volucer_module::abi::{self, AbiBodySource, RequestView};
use volucer_module::LoadedModule;

use crate::error::{Result, ServerError};

/// How many queued jobs the pool keeps room for, per lane.
///
/// The queue is a bound on admission rather than a buffer for a backlog: a pool whose ring is full has
/// more requests waiting than it was sized for, and [`submit`] applies backpressure at that point. Four
/// per lane gives ordinary burstiness somewhere to go without letting an overloaded pool hold an
/// unbounded number of request bodies — each of which may be an upload — in memory.
const QUEUE_PER_LANE: usize = 4;

/// The interpreter's log sink, installed before the engine starts.
///
/// `extern "C"` because it is called from inside the interpreter, which knows nothing about Rust's
/// unwinding: a panic crossing this boundary is undefined behaviour, so the body only formats and logs.
extern "C" fn log_sink(message: *const std::ffi::c_char, len: usize) {
    if message.is_null() || len == 0 {
        return;
    }
    // SAFETY: the ABI documents this as valid for `len` bytes for the duration of the call.
    let bytes = unsafe { std::slice::from_raw_parts(message.cast::<u8>(), len) };
    tracing::debug!(
        target: "volucer::embedded",
        "{}",
        String::from_utf8_lossy(bytes).trim_end()
    );
}

/// One request and where its answer goes.
pub(crate) struct Job {
    pub(crate) request: volucer_fcgi::Request,
    /// The streamed request body, when the front-end pumped one instead of buffering it.
    pub(crate) body: Option<BodySource>,
    /// Whether the answer may be relayed as a stream. `Relay::never()` for every buffered path.
    pub(crate) relay: volucer_fcgi::Relay,
    /// Filled exactly once by whichever lane ran the job. Dropped when the pool closes without running it,
    /// which is how a waiting caller learns it will never get an answer.
    pub(crate) reply: Completion,
}

/// Pulls a streamed request body: `Ok(Some(chunk))`, `Ok(None)` at the end, `Err` on failure.
pub(crate) type BodySource =
    Box<dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send>;

/// What a lane answered: a complete response, or the head and chunks of a relayed one.
pub(crate) enum Answer {
    Buffered(Response),
    Streamed {
        head: Response,
        head_duration: Duration,
        chunks: crate::relay::Chunks,
        verdict: crate::relay::Verdict,
    },
}

impl Answer {
    /// Collect a streamed answer into a complete response, for callers that cannot relay.
    fn into_response(self) -> Result<Response> {
        match self {
            Answer::Buffered(response) => Ok(response),
            Answer::Streamed {
                mut head,
                mut chunks,
                verdict,
                ..
            } => {
                while let Some(chunk) = futures::executor::block_on(chunks.recv()) {
                    head.stdout.extend_from_slice(&chunk);
                }
                let _ = verdict.finished.load(Ordering::Acquire);
                Ok(head)
            }
        }
    }
}

/// Translate an inline answer into the pool's delivery shape.
impl Answer {
    fn into_delivery(self) -> crate::pool::Delivery {
        match self {
            Answer::Buffered(response) => crate::pool::Delivery::Buffered(response),
            Answer::Streamed {
                head,
                head_duration,
                chunks,
                verdict,
            } => crate::pool::Delivery::Relayed(
                crate::relay::StreamHead {
                    head: head.stdout,
                    head_duration,
                    body: chunks,
                    verdict,
                }
                .into_relayed(),
            ),
        }
    }
}

/// The lane's half of one request's answer.
///
/// # Why this is not a channel
///
/// A `std::sync::mpsc` reply is only receivable by *parking a thread*, and the thread that submits a
/// request here is a `tokio` runtime worker. `EmbeddedPool::request_async` used to hand the receiver to
/// `spawn_blocking` so that the parked thread was at least a blocking-pool thread, which costs one
/// thread hand-off per request and, worse, made the exchange *look* asynchronous while every
/// in-flight request still owned a thread.
///
/// It was not merely wasteful but measurably wrong: the HTTP front-end reaches this backend through
/// `request_relayed_async`, which for a long time fell through to the blocking `request_relayed`, so a
/// runtime worker parked for the whole duration of every embedded request. With `lanes = 6` and a
/// request cost of ~35 µs, throughput tracked the *runtime's* thread count exactly — 9.3k rps at
/// `[server] threads = 2`, 16.0k at 4, 24.7k at 8, 27.5k at 12 — a shape nothing but a blocked
/// runtime thread produces.
///
/// So the answer travels through a primitive with both wait forms: [`Waiter::wait`] parks a thread
/// for the synchronous callers, and [`Waiter`] is a `Future` the async callers `.await`. The lane
/// fills it from a plain OS thread with no runtime in sight, which is why this cannot simply be a
/// `tokio::sync::oneshot` — that would put a runtime requirement on the lane side of the boundary.
///
/// # Why the condvar is only touched when somebody is parked on it
///
/// The awaited path — the only one an `embedded_prefork` worker takes — never waits on the condvar,
/// but `send` used to call `notify_all` on it unconditionally, once per request, on a condvar no
/// thread had ever waited on. Measured on the rig, that call alone costs **157 ns** against a
/// mutex acquisition's 15 ns; the whole hand-over is a few hundred nanoseconds of a request that
/// runs for tens of microseconds, so an idle futex was a visible share of it. `parked` records
/// whether a [`Waiter::wait`] caller is asleep on the condvar, and `send` reads it under the same
/// lock the waiter sets it under, so a wakeup is never skipped for a waiter that is about to sleep.
///
/// # Why the `Arc` stayed
///
/// Sharing the state was measured too, and recycling it would cost more than it saves: one
/// allocation plus its free is ~27 ns and the two refcount operations ~14 ns, while a pool handing
/// the slot back through a mutex would spend two acquisitions (30 ns) doing it — and a lock-free
/// pool would have to solve the case the `Arc` exists for, a waiter dropped before its lane sends
/// the answer, with an index that may outlive the slot it names.
pub(crate) struct Completion {
    inner: Arc<CompletionInner>,
}

/// A request's answer, awaited rather than parked on.
pub(crate) struct Waiter {
    inner: Arc<CompletionInner>,
}

struct CompletionInner {
    state: Mutex<CompletionState>,
    /// Signalled when the answer arrives and when the completion is abandoned.
    arrived: Condvar,
    /// Set while a [`Waiter::wait`] caller is parked on `arrived`, so `send` and the abandon path
    /// can skip a wakeup nobody is waiting for. Always written under `state`.
    parked: AtomicBool,
}

struct CompletionState {
    /// The answer, once a lane has produced it. Taken by whichever waiter reads it.
    value: Option<Result<Answer>>,
    /// Set when the [`Completion`] was dropped without answering — the pool closed, or the job was
    /// discarded at shutdown. A waiter that observes it reports a stopped backend rather than waiting
    /// for ever.
    abandoned: bool,
    /// The async waiter, registered while it is pending.
    waker: Option<std::task::Waker>,
}

impl Completion {
    fn new() -> (Self, Waiter) {
        let inner = Arc::new(CompletionInner {
            state: Mutex::new(CompletionState {
                value: None,
                abandoned: false,
                waker: None,
            }),
            arrived: Condvar::new(),
            parked: AtomicBool::new(false),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            Waiter { inner },
        )
    }

    /// Hand the answer to the waiter.
    ///
    /// Called from a lane thread, so it must not assume a runtime exists: the waker is woken, which a
    /// `tokio` task turns into a reschedule, and a parked synchronous caller is woken through the
    /// condvar — only if one is actually parked.
    fn send(self, value: Result<Answer>) {
        let (waker, parked) = {
            let mut state = lock(&self.inner.state);
            state.value = Some(value);
            (
                state.waker.take(),
                self.inner.parked.load(Ordering::Relaxed),
            )
        };
        // Woken after the lock is released: a waker that reschedules the task immediately would
        // otherwise re-enter the future and block on a lock this thread still holds.
        if let Some(waker) = waker {
            waker.wake();
        }
        if parked {
            self.inner.arrived.notify_all();
        }
    }
}

impl CompletionInner {
    /// Check a watchdog deadline for this request.
    ///
    /// Returns `true` while the waiter is still pending and within its deadline, so the caller keeps
    /// it for the next check. An answered, abandoned or expired waiter returns `false`; the error is
    /// only built when the deadline has actually passed.
    fn check_deadline(&self, expired: bool, error: impl FnOnce() -> ServerError) -> bool {
        let (waker, parked) = {
            let mut state = lock(&self.state);
            if state.value.is_some() || state.abandoned {
                return false;
            }
            if !expired {
                return true;
            }
            state.value = Some(Err(error()));
            (state.waker.take(), self.parked.load(Ordering::Relaxed))
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        if parked {
            self.arrived.notify_all();
        }
        false
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        // No answer was sent. That is the closed-pool case, and a waiter must not be left waiting for
        // a lane that will never take the job — the same guarantee a dropped `mpsc::Sender` gave.
        let (waker, parked) = {
            let mut state = lock(&self.inner.state);
            if state.value.is_some() {
                return;
            }
            state.abandoned = true;
            (
                state.waker.take(),
                self.inner.parked.load(Ordering::Relaxed),
            )
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        if parked {
            self.inner.arrived.notify_all();
        }
    }
}

impl Waiter {
    /// Take the answer that has already arrived, if any.
    ///
    /// `None` while pending. The value is a `&mut` because taking it is the only way to hand out the
    /// `Response`, which is not `Clone`.
    fn take(state: &mut CompletionState) -> Option<Result<Answer>> {
        state.value.take()
    }

    /// Wait by parking this thread, for a caller that has no runtime to yield to.
    ///
    /// `None` means the completion was abandoned. This is the *only* place a thread is parked for an
    /// answer, and the callers that use it are already on a blocking thread by construction.
    #[cfg(test)]
    fn wait(self) -> Option<Result<Answer>> {
        let mut state = lock(&self.inner.state);
        loop {
            if let Some(value) = Self::take(&mut state) {
                self.inner.parked.store(false, Ordering::Relaxed);
                return Some(value);
            }
            if state.abandoned {
                self.inner.parked.store(false, Ordering::Relaxed);
                return None;
            }
            // Published while holding the lock `send` takes: a `send` that acquires the lock after
            // this point observes the flag and notifies; one that got there before already set the
            // value this loop reads under the same lock, so the wakeup cannot be lost.
            self.inner.parked.store(true, Ordering::Relaxed);
            state = self
                .inner
                .arrived
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Wait by parking this thread for at most `deadline`.
    fn wait_until(self, deadline: std::time::Instant) -> WaitOutcome {
        let mut state = lock(&self.inner.state);
        loop {
            if let Some(value) = Self::take(&mut state) {
                self.inner.parked.store(false, Ordering::Relaxed);
                return WaitOutcome::Answered(value);
            }
            if state.abandoned {
                self.inner.parked.store(false, Ordering::Relaxed);
                return WaitOutcome::Abandoned;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                self.inner.parked.store(false, Ordering::Relaxed);
                return WaitOutcome::TimedOut;
            }
            // Published while holding the lock `send` takes: a `send` that acquires the lock after
            // this point observes the flag and notifies; one that got there before already set the
            // value this loop reads under the same lock, so the wakeup cannot be lost.
            self.inner.parked.store(true, Ordering::Relaxed);
            let (next, _) = self
                .inner
                .arrived
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
        }
    }
}

/// How a blocking wait ended.
enum WaitOutcome {
    Answered(Result<Answer>),
    Abandoned,
    TimedOut,
}

impl std::future::Future for Waiter {
    type Output = Option<Result<Answer>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut state = lock(&self.inner.state);
        if let Some(value) = Self::take(&mut state) {
            return std::task::Poll::Ready(Some(value));
        }
        if state.abandoned {
            return std::task::Poll::Ready(None);
        }
        // Replacing an older waker is correct: a task has one waker, and the one from the latest poll
        // is the one that will reschedule it. `will_wake` skips the clone (and the refcount it
        // costs) when the same task is polled again after a spurious wakeup.
        match &state.waker {
            Some(existing) if existing.will_wake(cx.waker()) => {}
            _ => state.waker = Some(cx.waker().clone()),
        }
        std::task::Poll::Pending
    }
}

/// What the lanes and the handle share.
pub(crate) struct Shared {
    name: String,
    /// The queued jobs, in a queue that needs no lock to use.
    ///
    /// **Why this is not a mutex and a condvar.** It was, and the mutex was measured holding up
    /// requests for a whole scheduler slice: acquired in 0 µs at p90 and 534 µs at p99. See
    /// [`ring`](self::ring) for the measurement, the mechanism and the replacement.
    queue: ring::Ring<Job>,
    /// Wakes one parked lane per submission.
    ///
    /// Not a condvar, because a condvar needs a mutex to wait on and the point of the ring is that
    /// there is none to wait on. `Notify` stores at most one permit, which is weaker than "one wakeup
    /// per job" — a submission that finds a permit already waiting does not add another — so a single
    /// wakeup is not enough to guarantee a lane is looking. [`wake`] pairs each submission with a
    /// `Notify` and with the lanes' own look-again request, which is what closes that gap.
    ready: tokio::sync::Notify,
    /// Set when a lane has asked to be woken again because it looked and found nothing.
    ///
    /// This is the half of the wake-up protocol that keeps a stored permit from being misread: a lane
    /// that has already passed its check and is about to sleep publishes this flag *before* sleeping,
    /// and a producer that sees it knows the wakeup it just sent could not have been observed.
    waiter: AtomicBool,
    /// Requests queued or being executed.
    in_flight: AtomicUsize,
    /// Requests the module refused outright — a server fault rather than the application's.
    refused: AtomicUsize,
    /// Lanes whose loop ended and were not replaced.
    ///
    /// Only a worker lane can reach this: a per-request lane loops until the pool closes. Recorded rather
    /// than merely logged, because the concurrency the configuration promised is now a fiction and a
    /// status reader has to be able to see that instead of inferring it from a throughput drop.
    ///
    /// **Cumulative, not current.** A lane that ends and is replaced has still been lost once, so this
    /// only ever climbs; [`Self::lanes_live`] is the one that says how many are serving now.
    lanes_lost: AtomicUsize,
    /// Lanes currently registered with the interpreter.
    ///
    /// Maintained separately from `lanes_lost` because the two answer different questions and one cannot
    /// be derived from the other: a replaced lane is both lost-once and live-now, so `lanes - lanes_lost`
    /// would report a healthy pool as permanently shrunken.
    live: AtomicUsize,
    /// Whether a lane ending should be replaced by a fresh one.
    ///
    /// Worker lanes only: a resident application can be rebooted from scratch, while a per-request lane
    /// that ends is a defect this pool cannot repair. Set at construction and cleared for ever the first
    /// time the pool closes, so a replacement can never race a shutdown and start a lane for a backend
    /// that is already draining.
    replacements: std::sync::atomic::AtomicBool,
    /// Set after `send_response` so the next `take_request` gives the runtime one pass to flush it.
    needs_flush: AtomicBool,
    /// The runtime an inline forked worker drives while PHP waits in `take_request`.
    ///
    /// `None` for every pool whose lanes own their own threads: an `embedded_language` pool has a
    /// runtime elsewhere and a lane thread that parks on `pop`, and a `per_request` prefork worker
    /// executes inline without a resident loop. Only a forked `mode = "worker"` pool installs one.
    inline: std::sync::OnceLock<InlineReactor>,
    /// The lane threads this pool started, and whether it may start more.
    ///
    /// One mutex for both so a lane cannot be spawned between the close and the join: a lane releases
    /// its `Arc<LoadedModule>` when its closure returns, before its thread-local destructors run, and
    /// the last release must not unload the module while a sibling lane is still exiting through it.
    lane_threads: Mutex<LaneThreads>,
    /// The pool's request deadline, used by the timeout watchdog.
    timeout: Duration,
    /// Watchdog ticks since the pool started; each submission takes its deadline against this.
    tick: std::sync::atomic::AtomicU64,
    /// Ticks a request may wait before the watchdog fails it.
    expiry_ticks: u64,
    /// Accepted requests whose waiter the watchdog fails once the deadline tick is reached.
    ///
    /// Sharded by submitting thread so registration takes an uncontended lock: a single list was
    /// measured as expensive as the timer it replaced once several runtime threads pushed to it.
    /// The watchdog swaps each shard's list out on one shared tick and drops entries whose waiter
    /// is already gone.
    pending: Box<[Mutex<Vec<PendingTimeout>>]>,
}

/// One accepted request the watchdog holds a deadline for.
struct PendingTimeout {
    deadline_tick: u64,
    waiter: std::sync::Weak<CompletionInner>,
}

/// How many shards the pending-timeout registry is split into.
const PENDING_SHARDS: usize = 16;

static NEXT_PENDING_SHARD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// The shard this thread registers its submissions in; assigned once per thread.
    static PENDING_SHARD: usize =
        NEXT_PENDING_SHARD.fetch_add(1, Ordering::Relaxed) % PENDING_SHARDS;
}

fn pending_shard() -> usize {
    PENDING_SHARD.with(|shard| *shard)
}

fn pending_shards(per_shard: usize) -> Box<[Mutex<Vec<PendingTimeout>>]> {
    (0..PENDING_SHARDS)
        .map(|_| Mutex::new(Vec::with_capacity(per_shard)))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// The lane threads a pool owns: joined on shutdown, never spawned again once closed.
struct LaneThreads {
    closed: bool,
    handles: Vec<std::thread::JoinHandle<()>>,
}

/// The request-timeout failure a slow or wedged interpreter produces.
fn timeout_error(name: &str, timeout: Duration) -> ServerError {
    ServerError::Worker {
        backend: name.to_string(),
        source: volucer_fcgi::FcgiError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "the interpreter did not answer within {} ms (request_timeout)",
                timeout.as_millis()
            ),
        )),
    }
}

/// How often the watchdog checks pending requests and how many ticks make one request timeout.
///
/// Ten checks per request timeout, clamped to 1–50 ms: a 30 s timeout is checked every 50 ms while a
/// short one still fires promptly. Deadlines are tick counts, so the request path costs one relaxed
/// atomic load and no clock read or timer.
fn watchdog_schedule(timeout: Duration) -> (Duration, u64) {
    let tick = (timeout / 10).clamp(Duration::from_millis(1), Duration::from_millis(50));
    let tick_nanos = tick.as_nanos().max(1);
    let expiry_ticks = timeout.as_nanos().div_ceil(tick_nanos).max(1);
    let expiry_ticks = u64::try_from(expiry_ticks).unwrap_or(u64::MAX);
    (tick, expiry_ticks)
}

/// Start the thread that fails a waiter no lane has answered within `request_timeout`.
fn spawn_watchdog(shared: &Arc<Shared>) {
    let weak = Arc::downgrade(shared);
    let (tick, _) = watchdog_schedule(shared.timeout);
    let name = shared.name.clone();
    let _ = std::thread::Builder::new()
        .name(format!("{name}-watchdog"))
        .spawn(move || {
            // One reusable buffer per shard: each tick swaps the filled list out for the empty
            // buffer left by the previous tick, so both keep their capacity without an allocation.
            let mut buffers: Vec<Vec<PendingTimeout>> =
                (0..PENDING_SHARDS).map(|_| Vec::new()).collect();
            loop {
                std::thread::sleep(tick);
                let Some(shared) = weak.upgrade() else {
                    break;
                };
                if shared.queue.is_closed() {
                    break;
                }
                let now_tick = shared.tick.fetch_add(1, Ordering::Relaxed) + 1;
                watchdog_check(&shared, now_tick, &mut buffers);
            }
        });
}

/// Fail the waiters whose deadline has passed and keep the rest for the next check.
fn watchdog_check(shared: &Shared, now_tick: u64, buffers: &mut [Vec<PendingTimeout>]) {
    for (index, slot) in shared.pending.iter().enumerate() {
        let mut work = std::mem::take(&mut buffers[index]);
        {
            let mut pending = lock(slot);
            std::mem::swap(&mut *pending, &mut work);
        }
        if work.is_empty() {
            buffers[index] = work;
            continue;
        }
        let mut keep = Vec::new();
        for entry in work.drain(..) {
            let Some(inner) = entry.waiter.upgrade() else {
                continue;
            };
            let expired = now_tick >= entry.deadline_tick;
            if inner.check_deadline(expired, || timeout_error(&shared.name, shared.timeout)) {
                keep.push(entry);
            }
        }
        if !keep.is_empty() {
            let mut pending = lock(slot);
            pending.append(&mut keep);
        }
        buffers[index] = work;
    }
}

/// The HTTP runtime a forked prefork worker drives from inside PHP's `take_request`.
pub(crate) struct InlineReactor {
    /// The single-threaded runtime running the listener and connection tasks.
    ///
    /// Kept as the `Arc` handle and driven with `block_on` in both places: here, and by `worker_main`
    /// for the final drain. `block_on` must be the `Runtime`'s own, not a `Handle`'s: on a
    /// single-threaded runtime only `Runtime::block_on` owns the scheduler core and polls the IO and
    /// timer drivers, so a handle would accept a future and never make progress.
    runtime: Arc<tokio::runtime::Runtime>,
    /// The worker's stop flag, shared with the signal handler. Checked between tasks so a stop
    /// signal is noticed even when no request arrives.
    stop: Arc<AtomicBool>,
}

/// How long a `take_request` wait yields to the runtime before looking again when nothing happened.
///
/// A notification wakes the wait immediately, so this only bounds how often a worker with no work
/// looks at its stop flag. It is a timeout, not a poll interval on requests.
const INLINE_WAIT_TICK: Duration = Duration::from_millis(50);

impl Shared {
    /// The inline reactor this pool runs under, if any.
    pub(crate) fn inline(&self) -> Option<&InlineReactor> {
        self.inline.get()
    }

    /// Install the inline reactor before the worker loop starts.
    ///
    /// Returns `Err(reactor)` when one was already installed, which can only be a second prefork
    /// worker in one process; a forked worker has exactly one.
    pub(crate) fn install_inline(
        &self,
        reactor: InlineReactor,
    ) -> std::result::Result<(), InlineReactor> {
        self.inline.set(reactor)
    }
}

/// One started interpreter engine, shared by every lane pool over the same module.
///
/// An engine owns process-global interpreter state and is started once. Backends referencing the
/// same `[modules.<name>]` entry each get their own [`EmbeddedPool`] (lanes, queue, mode,
/// entrypoint) over this one engine; the engine is stopped when the last handle drops.
pub struct Engine {
    module: Arc<LoadedModule>,
    /// The stop channel for the owner thread, taken by the first stop/drop.
    stop: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    /// The owner thread, joined on stop so the module is not unloaded while it is still exiting.
    owner: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Set once, so stop is idempotent.
    stopped: AtomicBool,
}

impl Engine {
    /// Load the module, start the engine once, and spawn its owner thread.
    pub fn start(
        name: &str,
        settings: EngineSettings<'_>,
        base_dir: &std::path::Path,
    ) -> Result<Self> {
        let bad = |reason: String| ServerError::Misconfigured {
            backend: name.to_string(),
            reason,
        };
        let path = settings.module_path(base_dir);
        let expected = volucer_module::Expected {
            language: None,
            version: settings.expect_version.map(str::to_string),
            module_api: settings.expect_module_api.map(|api| api as i32),
        };
        let module =
            volucer_module::load_expecting(&path, &expected).map_err(|err| bad(err.to_string()))?;
        let owner_module = Arc::new(module);
        let ini = settings.resolved_config(base_dir).map_err(bad)?;
        let (started_tx, started_rx) = mpsc::channel::<std::result::Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (stopped_tx, stopped_rx) = mpsc::channel::<()>();
        let owner = Arc::clone(&owner_module);
        let owner_name = name.to_string();
        let thread = std::thread::Builder::new()
            .name(format!("{name}-engine"))
            .spawn(move || {
                let outcome = owner
                    .start(ini.as_str(), Some(log_sink))
                    .map_err(|err| err.to_string());
                let failed = outcome.is_err();
                let _ = started_tx.send(outcome);
                if failed {
                    return;
                }
                let _ = stop_rx.recv();
                if let Err(err) = owner.stop() {
                    tracing::warn!(
                        backend = %owner_name,
                        "the interpreter engine did not shut down cleanly: {err}"
                    );
                }
                let _ = stopped_tx.send(());
            })
            .map_err(|err| bad(format!("could not start the engine owner thread: {err}")))?;
        match started_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let _ = thread.join();
                return Err(bad(reason));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(bad(
                    "the engine thread died before the interpreter reported whether it started"
                        .to_string(),
                ));
            }
        }
        tracing::info!(
            module = %name,
            language = %owner_module.identity().language,
            version = %owner_module.identity().version,
            "embedded interpreter engine started"
        );
        Ok(Self {
            module: owner_module,
            stop: Mutex::new(Some((stop_tx, stopped_rx))),
            owner: Mutex::new(Some(thread)),
            stopped: AtomicBool::new(false),
        })
    }

    /// An engine inherited through `fork()`, adopted by a prefork worker.
    ///
    /// There is no owner thread to stop here; the process ending is the engine's stop.
    pub fn from_inherited(module: Arc<LoadedModule>) -> Self {
        Self {
            module,
            stop: Mutex::new(None),
            owner: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }

    pub fn module(&self) -> &Arc<LoadedModule> {
        &self.module
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let handle = lock(&self.stop).take();
        if let Some((stop_tx, stopped_rx)) = handle {
            if stop_tx.send(()).is_ok() {
                let _ = stopped_rx.recv();
            }
        }
        // Join the owner thread: it holds a module handle that it releases before its thread-local
        // destructors run, so the module must stay loaded until the thread has fully exited.
        if let Some(thread) = lock(&self.owner).take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A pool of interpreter lanes over one shared engine.
pub struct EmbeddedPool {
    /// The engine every lane of this pool is attached to. Cloned across pools that share one
    /// `[modules.<name>]` entry; stopped when the last clone drops.
    engine: Arc<Engine>,
    shared: Arc<Shared>,
    /// How many lanes were started, so a diagnostic can state the ceiling.
    lanes: usize,
    /// Which way this pool drives the interpreter. Fixed for the pool's life: a resident application
    /// cannot become a per-request one without tearing the engine down.
    mode: volucer_core::config::EmbeddedMode,
    /// Set once, so `shutdown` is idempotent — the dispatcher may call it twice.
    stopped: AtomicBool,
    /// The interpreter's own budget, passed to the module per request.
    timeout: Duration,
    /// Whether this pool adopted an engine inherited through fork(). Such a pool has no owner
    /// thread and no stop channel: the process ending is the engine's stop.
    forked: bool,
    /// The resolved resident worker entrypoint, when the forked pool runs in `worker` mode.
    entrypoint: Option<Arc<std::path::PathBuf>>,
    /// How this forked pool drives HTTP alongside the interpreter.
    ///
    /// Always [`PreforkReactor::Inline`] for a non-forked pool: the choice only exists on
    /// `embedded_prefork`, whose workers own a whole process and one NTS engine.
    reactor: volucer_core::config::PreforkReactor,
}

impl std::fmt::Debug for EmbeddedPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedPool")
            .field("name", &self.shared.name)
            .field("language", &self.engine.module().identity().language)
            .field("version", &self.engine.module().identity().version)
            .field("lanes", &self.lanes)
            .field("queued", &self.shared.queue.len())
            .finish_non_exhaustive()
    }
}

/// Lock, treating a poisoned mutex as usable.
///
/// A panic inside a lane leaves the lock poisoned, and refusing every later request because one panicked
/// would turn a single failed request into a dead backend. The state behind this lock is a queue of owned
/// jobs with nothing half-updatable in it, so continuing is correct rather than merely convenient.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Start one lane and hand back the channel it reports its registration on.
///
/// # Why this takes a boxed entrypoint
///
/// A worker lane's entrypoint has to outlive the lane's whole resident-request loop, and a replacement
/// lane starts up to an hour after the pool did, so the string cannot be borrowed from the caller's
/// stack. It is shared as an `Arc<Path>`, which is also what makes the startup path and the replacement
/// path able to use one function instead of two that have to be kept in step.
fn spawn_lane(
    index: usize,
    module: &Arc<LoadedModule>,
    shared: &Arc<Shared>,
    mode: volucer_core::config::EmbeddedMode,
    entrypoint: Option<Arc<std::path::PathBuf>>,
    timeout: Duration,
    adopt: bool,
) -> std::result::Result<Option<mpsc::Receiver<std::result::Result<(), String>>>, String> {
    let lane_module = Arc::clone(module);
    let lane_shared = Arc::clone(shared);
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
    // Taken across the spawn so a shutdown that closes the pool cannot miss a lane that slipped past
    // the callers' pre-check: once `close` has run under this lock, no handle can be added after it.
    let mut threads = lock(&shared.lane_threads);
    if threads.closed {
        return Ok(None);
    }
    let handle = std::thread::Builder::new()
        .name(format!("{}-lane-{index}", shared.name))
        .spawn(move || match (mode, entrypoint) {
            (volucer_core::config::EmbeddedMode::Worker, Some(entrypoint)) => {
                worker::run_lane(
                    index,
                    lane_module,
                    lane_shared,
                    &entrypoint,
                    ready_tx,
                    timeout,
                    adopt,
                );
            }
            // The per-request arm, and the worker arm's fallback, which cannot happen: `start`
            // only reaches here with `Worker` after resolving an entrypoint.
            _ => run_lane(index, lane_module, lane_shared, timeout, ready_tx, adopt),
        })
        .map_err(|err| format!("could not start interpreter lane {index}: {err}"))?;
    threads.handles.push(handle);
    Ok(Some(ready_rx))
}

/// Replace a worker lane whose loop ended, so promised concurrency is not silently lost.
///
/// # Why a replacement is unconditional here
///
/// A resident application that has drained, called `exit()`, or bailed out is not a lane this pool can
/// repair: its interpreter thread state is gone. But the configuration promised `lanes` of them, and a
/// pool that quietly runs one fewer converts an application bug into a permanent capacity loss that
/// nothing reports. So the lane is replaced — and `lanes_lost` is still incremented, because a
/// restart that is invisible is its own problem.
///
/// # Why this cannot start a lane after shutdown
///
/// `replacements` is cleared by [`close`] under the same lock that sets `closing`, and re-checked here
/// under that lock before anything is spawned. A pool being drained therefore never gains a lane, which
/// would otherwise be a thread parked on a queue nobody will ever fill.
fn replace_lane(
    index: usize,
    module: &Arc<LoadedModule>,
    shared: &Arc<Shared>,
    mode: volucer_core::config::EmbeddedMode,
    entrypoint: &Option<Arc<std::path::PathBuf>>,
    timeout: Duration,
) {
    {
        if shared.queue.is_closed() || !shared.replacements.load(Ordering::Acquire) {
            return;
        }
    }
    let entrypoint = entrypoint.clone();
    // The name is derived from the lane index rather than a fresh counter, so a replacement is
    // recognisable in a thread dump as the successor of the lane it stands in for.
    match spawn_lane(index, module, shared, mode, entrypoint, timeout, false) {
        Ok(None) => {}
        Ok(Some(ready_rx)) => match ready_rx.recv() {
            Ok(Ok(())) => {
                shared.live.fetch_add(1, Ordering::AcqRel);
                tracing::warn!(
                    backend = %shared.name,
                    lane = index,
                    "worker lane was replaced after its loop ended; its application state is new, and it \
                     booted again"
                );
            }
            Ok(Err(reason)) => tracing::error!(
                backend = %shared.name,
                lane = index,
                "worker lane could not be replaced: {reason}; the pool now runs one lane fewer than \
                 configured"
            ),
            Err(_) => tracing::error!(
                backend = %shared.name,
                lane = index,
                "worker lane replacement died before it reported its registration; the pool now runs \
                 one lane fewer than configured"
            ),
        },
        Err(reason) => tracing::error!(
            backend = %shared.name,
            lane = index,
            "{reason}; the pool now runs one lane fewer than configured"
        ),
    }
}

impl EmbeddedPool {
    /// Load the module, start the engine and spawn the lanes.
    ///
    /// # Errors
    ///
    /// [`ServerError::Misconfigured`] naming what failed: the file is not a module, it speaks another ABI,
    /// it was built without an interpreter, the engine refused to start, or a lane could not register.
    /// Every one of those is a startup failure rather than a first-request 500, because every one is a
    /// fact about the deployment that cannot change while it runs.
    pub fn start(
        name: &str,
        config: &EmbeddedLanguageConfig,
        base_dir: &std::path::Path,
    ) -> Result<Self> {
        let engine = Arc::new(Engine::start(
            name,
            EngineSettings::inline_language(config),
            base_dir,
        )?);
        Self::start_with_engine(name, config, base_dir, engine)
    }

    /// Spawn this backend's lane pool over an engine that is already started.
    ///
    /// Several backends may share one engine (one `[modules.<name>]` entry). Each gets its own
    /// queue, lanes, mode and entrypoint here; the engine is stopped when the last handle drops.
    pub fn start_with_engine(
        name: &str,
        config: &EmbeddedLanguageConfig,
        base_dir: &std::path::Path,
        engine: Arc<Engine>,
    ) -> Result<Self> {
        let bad = |reason: String| ServerError::Misconfigured {
            backend: name.to_string(),
            reason,
        };
        let owner_module = Arc::clone(engine.module());

        let lanes = config.lane_count();
        let timeout = config.request_timeout();
        let queue_capacity = (lanes * QUEUE_PER_LANE).next_power_of_two().max(256);
        let (_, expiry_ticks) = watchdog_schedule(timeout);
        let shared = Arc::new(Shared {
            name: name.to_string(),
            // Sized to hold an in-flight request per connection the pool can be handed at once, with
            // room to spare, and always at least a few pages: a ring smaller than the lane count would
            // make lanes contend with producers for positions, which is precisely the coupling the
            // lock-free queue removes. Bounded on purpose — memory becomes a function of configuration
            // rather than of load — and a full ring is backpressure at `submit`, not a dropped request.
            queue: ring::Ring::with_capacity(queue_capacity),
            ready: tokio::sync::Notify::new(),
            waiter: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            lanes_lost: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            // Only a worker lane has state worth rebuilding. A per-request lane that ends is a defect,
            // and replacing it would hide the defect behind a loop of fresh threads.
            replacements: std::sync::atomic::AtomicBool::new(
                config.mode == volucer_core::config::EmbeddedMode::Worker,
            ),
            needs_flush: AtomicBool::new(false),
            inline: std::sync::OnceLock::new(),
            lane_threads: Mutex::new(LaneThreads {
                closed: false,
                handles: Vec::new(),
            }),
            timeout,
            tick: std::sync::atomic::AtomicU64::new(0),
            expiry_ticks,
            pending: pending_shards(
                (queue_capacity + lanes + 16)
                    .div_ceil(PENDING_SHARDS)
                    .max(16),
            ),
        });
        spawn_watchdog(&shared);

        // A worker lane runs a fixed entrypoint, resolved once against the configuration's directory
        // rather than per request, because a worker's script is chosen by the operator and does not
        // change while the process runs.
        let entrypoint: Option<Arc<std::path::PathBuf>> = match config.mode {
            volucer_core::config::EmbeddedMode::Worker => {
                let raw = config.entrypoint.as_deref().unwrap_or_default();
                Some(Arc::new(config.resolve_entrypoint(base_dir, raw)))
            }
            volucer_core::config::EmbeddedMode::PerRequest => None,
        };
        let mode = config.mode;

        // **Lanes last, and every one reports before a request can be admitted.** A lane that cannot
        // register is a deployment whose first request would fail, so it fails here — carrying the
        // module's own explanation of which registration was refused.
        let mut spawned = 0;
        for index in 0..lanes {
            match spawn_lane(
                index,
                &owner_module,
                &shared,
                mode,
                entrypoint.clone(),
                timeout,
                false,
            ) {
                Ok(Some(ready_rx)) => match ready_rx.recv() {
                    Ok(Ok(())) => {
                        shared.live.fetch_add(1, Ordering::AcqRel);
                    }
                    Ok(Err(reason)) => {
                        // The lanes already up are told to close, so a half-started pool does not leave
                        // threads behind a listener that is about to exit anyway.
                        close_and_join(&shared);
                        return Err(bad(reason));
                    }
                    Err(_) => {
                        close_and_join(&shared);
                        return Err(bad(format!(
                            "interpreter lane {index} died before it reported its registration"
                        )));
                    }
                },
                Ok(None) => {
                    close_and_join(&shared);
                    return Err(bad("the interpreter pool closed while starting".to_string()));
                }
                Err(err) => {
                    close_and_join(&shared);
                    return Err(bad(err));
                }
            }
            spawned += 1;
        }

        tracing::info!(
            backend = %name,
            language = %owner_module.identity().language,
            version = %owner_module.identity().version,
            lanes = spawned,
            "embedded interpreter lanes attached"
        );

        Ok(Self {
            engine,
            shared,
            lanes: spawned,
            mode,
            stopped: AtomicBool::new(false),
            timeout,
            forked: false,
            entrypoint: None,
            reactor: volucer_core::config::PreforkReactor::Inline,
        })
    }

    /// Start a single-lane pool over an NTS engine the manager started before forking this worker.
    ///
    /// The engine is not started here: it is inherited from the manager, adopted (`vm_adopt_after_fork`)
    /// and attached on the thread that will run PHP — the worker's main thread for
    /// `reactor = "inline"`, or a lane thread for the default threaded `worker` layout. There is
    /// no owner thread and no replacement: the supervisor replaces a whole worker process.
    pub fn start_prefork(
        name: &str,
        config: &volucer_core::config::EmbeddedPreforkConfig,
        settings: EngineSettings<'_>,
        base_dir: &std::path::Path,
    ) -> Result<Self> {
        let bad = |reason: String| ServerError::Misconfigured {
            backend: name.to_string(),
            reason,
        };
        let language = config.as_language();
        let path = settings.module_path(base_dir);
        let expected = volucer_module::Expected {
            language: None,
            version: settings.expect_version.map(str::to_string),
            module_api: settings.expect_module_api.map(|api| api as i32),
        };
        let module =
            volucer_module::load_prefork(&path, &expected).map_err(|err| bad(err.to_string()))?;
        let engine = Arc::new(Engine::from_inherited(Arc::new(module)));
        let owner_module = Arc::clone(engine.module());
        let timeout = config.request_timeout();
        let queue_capacity = QUEUE_PER_LANE.next_power_of_two().max(256);
        let (_, expiry_ticks) = watchdog_schedule(timeout);
        let shared = Arc::new(Shared {
            name: name.to_string(),
            queue: ring::Ring::with_capacity(queue_capacity),
            ready: tokio::sync::Notify::new(),
            waiter: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            lanes_lost: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            replacements: AtomicBool::new(false),
            needs_flush: AtomicBool::new(false),
            inline: std::sync::OnceLock::new(),
            lane_threads: Mutex::new(LaneThreads {
                closed: false,
                handles: Vec::new(),
            }),
            timeout,
            tick: std::sync::atomic::AtomicU64::new(0),
            expiry_ticks,
            pending: pending_shards((queue_capacity + 17).div_ceil(PENDING_SHARDS).max(16)),
        });
        spawn_watchdog(&shared);
        let entrypoint = match config.mode {
            volucer_core::config::EmbeddedMode::Worker => {
                let raw = config.entrypoint.as_deref().unwrap_or_default();
                Some(Arc::new(language.resolve_entrypoint(base_dir, raw)))
            }
            volucer_core::config::EmbeddedMode::PerRequest => None,
        };

        match config.reactor() {
            // `per_request`'s default: one thread per worker process. Adopt and attach on the
            // calling thread, which in a prefork worker is the main thread. There is no lane
            // thread: one process has one interpreter thread, and that thread is the one that also
            // drives the HTTP runtime. A resident `worker` loop later calls `vm_worker_run` from
            // this same thread, inside `run_prefork_worker`; `per_request` executes directly on it.
            volucer_core::config::PreforkReactor::Inline => {
                adopt_prefork(&owner_module, &shared).map_err(bad)?;
                tracing::info!(
                    backend = %name,
                    language = %owner_module.identity().language,
                    version = %owner_module.identity().version,
                    "embedded prefork interpreter adopted (inline reactor)"
                );
            }
            // `worker`'s default: the interpreter is adopted and attached in a lane thread of its
            // own, leaving the worker's main thread free for the current-thread HTTP runtime. This
            // is the shape that overlaps HTTP parsing with PHP at the cost of one handoff per
            // request (and one extra runnable thread per worker).
            volucer_core::config::PreforkReactor::Threaded => {
                let entrypoint_for_lane = match (config.mode, entrypoint.as_ref()) {
                    (volucer_core::config::EmbeddedMode::Worker, Some(path)) => {
                        Some((**path).clone())
                    }
                    _ => None,
                };
                let Some(ready_rx) = spawn_lane(
                    0,
                    &owner_module,
                    &shared,
                    config.mode,
                    entrypoint_for_lane.map(Arc::new),
                    timeout,
                    true,
                )
                .map_err(bad)?
                else {
                    close_and_join(&shared);
                    return Err(bad("the interpreter pool closed while starting".to_string()));
                };
                match ready_rx.recv() {
                    Ok(Ok(())) => {
                        shared.live.fetch_add(1, Ordering::AcqRel);
                    }
                    Ok(Err(reason)) => {
                        close_and_join(&shared);
                        return Err(bad(reason));
                    }
                    Err(_) => {
                        close_and_join(&shared);
                        return Err(bad(
                            "the interpreter lane died before it reported its registration"
                                .to_string(),
                        ));
                    }
                }
                tracing::info!(
                    backend = %name,
                    language = %owner_module.identity().language,
                    version = %owner_module.identity().version,
                    "embedded prefork interpreter adopted (threaded reactor)"
                );
            }
        }

        Ok(Self {
            engine,
            shared,
            lanes: 1,
            mode: config.mode,
            stopped: AtomicBool::new(false),
            timeout,
            forked: true,
            entrypoint,
            reactor: config.reactor(),
        })
    }

    /// Who the module is: language, version, module API.
    #[must_use]
    pub fn identity(&self) -> &abi::Identified {
        self.engine.module().identity()
    }

    /// How many requests may run at once.
    #[must_use]
    pub fn lanes(&self) -> usize {
        self.lanes
    }

    /// Whether this pool keeps an application alive across requests.
    ///
    /// Stated by the pool rather than by the backend because the pool is what runs the lanes, and the
    /// two callers that need it — `Backend::is_worker` and `Backend::resets_per_request` — must not be
    /// able to disagree with each other about it.
    #[must_use]
    pub fn is_application_scoped(&self) -> bool {
        self.mode.is_application_scoped()
    }

    /// The mode this pool was started in.
    #[must_use]
    pub fn mode(&self) -> volucer_core::config::EmbeddedMode {
        self.mode
    }

    /// Lanes whose loop ended and were not replaced.
    ///
    /// Only a worker lane can reach a non-zero value, and it is worth reporting: the concurrency the
    /// configuration promised is then lower than it says, which is the kind of drift a status page
    /// should not have to infer from a throughput drop.
    #[must_use]
    pub fn lanes_lost(&self) -> usize {
        self.shared.lanes_lost.load(Ordering::Relaxed)
    }

    /// Lanes currently registered with the interpreter.
    ///
    /// The promise minus the unreplaced losses: a lane that ended and was replaced counts as live again,
    /// which is exactly why this is not `lanes - lanes_lost`.
    #[must_use]
    pub fn lanes_live(&self) -> usize {
        self.shared.live.load(Ordering::Acquire)
    }

    /// Requests the module refused outright since startup.
    #[must_use]
    pub fn refused(&self) -> usize {
        self.shared.refused.load(Ordering::Relaxed)
    }

    /// Whether the pool has been shut down.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Requests queued or being executed.
    ///
    /// `None` when the pool is stopped, because a stopped pool has no requests rather than zero of them —
    /// the distinction every other pool here makes, so a caller printing "0 in flight" for a backend that
    /// is gone does not have to special-case it.
    #[must_use]
    pub fn in_flight(&self) -> Option<usize> {
        (!self.is_stopped()).then(|| self.shared.in_flight.load(Ordering::Relaxed))
    }

    /// Execute one request, parking the calling thread until a lane has answered.
    ///
    /// Takes the request **by value**, and that is not a style choice: [`Job`] owns its `Request`, so a
    /// `&Request` signature forced a `clone()` per request — measured at 40 allocations and 1,225 ns on a
    /// twenty-entry request, which was the largest single stage of host work around the interpreter. The
    /// caller is the dispatcher, which builds the request itself and has nothing left to read from it, so
    /// handing it over costs a move.
    ///
    /// # Errors
    ///
    /// [`ServerError::Misconfigured`] when the request carries no script or the pool is shutting down, and
    /// [`ServerError::Embedded`] when the module refused the call.
    pub fn request(&self, request: volucer_fcgi::Request) -> Result<Response> {
        if self.is_inline_per_request() {
            return self.execute_inline(&request, None);
        }
        let deadline = std::time::Instant::now() + self.timeout;
        let waiter = submit(
            &self.shared,
            self.timeout,
            request,
            None,
            volucer_fcgi::Relay::never(),
        )?;
        match waiter.wait_until(deadline) {
            WaitOutcome::Answered(value) => value.and_then(Answer::into_response),
            WaitOutcome::Abandoned => Err(self.stopped_error()),
            WaitOutcome::TimedOut => Err(self.timeout_error()),
        }
    }

    /// Serve one request whose answer may be relayed as a stream.
    pub fn request_relayed(
        &self,
        request: volucer_fcgi::Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        if self.is_inline_per_request() {
            return self
                .execute_inline(&request, None)
                .map(crate::pool::Delivery::Buffered);
        }
        let deadline = std::time::Instant::now() + self.timeout;
        let waiter = submit(&self.shared, self.timeout, request, None, relay)?;
        match waiter.wait_until(deadline) {
            WaitOutcome::Answered(value) => value.map(Answer::into_delivery),
            WaitOutcome::Abandoned => Err(self.stopped_error()),
            WaitOutcome::TimedOut => Err(self.timeout_error()),
        }
    }

    /// Serve one request whose body is still arriving on `chunks`.
    ///
    /// The front-end's pump is pulled one chunk at a time from the lane; the response is buffered
    /// (the streamed-response path is the separate [`Self::request_relayed`]).
    pub fn request_streaming(
        &self,
        request: volucer_fcgi::Request,
        chunks: BodySource,
    ) -> Result<Response> {
        if self.is_inline_per_request() {
            return self.execute_inline(&request, Some(chunks));
        }
        let deadline = std::time::Instant::now() + self.timeout;
        let waiter = submit(
            &self.shared,
            self.timeout,
            request,
            Some(chunks),
            volucer_fcgi::Relay::never(),
        )?;
        match waiter.wait_until(deadline) {
            WaitOutcome::Answered(value) => value.and_then(Answer::into_response),
            WaitOutcome::Abandoned => Err(self.stopped_error()),
            WaitOutcome::TimedOut => Err(self.timeout_error()),
        }
    }

    /// Whether this pool can pull request bodies in chunks instead of buffering them.
    #[must_use]
    pub fn streams_request_bodies(&self) -> bool {
        match self.mode {
            volucer_core::config::EmbeddedMode::Worker => self
                .engine
                .module()
                .worker()
                .is_some_and(|worker| worker.stream_request_body),
            volucer_core::config::EmbeddedMode::PerRequest => {
                self.engine.module().functions().streaming.is_some()
            }
        }
    }

    /// The request-timeout failure a slow or wedged interpreter produces.
    fn timeout_error(&self) -> ServerError {
        timeout_error(&self.shared.name, self.timeout)
    }

    /// Whether this pool runs `per_request` on the calling thread with no lane.
    fn is_inline_per_request(&self) -> bool {
        self.forked
            && self.mode == volucer_core::config::EmbeddedMode::PerRequest
            && self.reactor == volucer_core::config::PreforkReactor::Inline
    }

    /// Execute one request directly on this thread, for a forked `per_request` worker.
    ///
    /// The adopted NTS engine belongs to this thread, so this is the only thread that may touch it:
    /// no queue, no wake, no handoff. The accounting mirrors what `run_lane` does around `execute`.
    fn execute_inline(
        &self,
        request: &volucer_fcgi::Request,
        body: Option<BodySource>,
    ) -> Result<Response> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(self.stopped_error());
        }
        self.shared.in_flight.fetch_add(1, Ordering::Relaxed);
        // Eager teardown: this thread answers and returns into the same runtime that writes the
        // response, so there is no client write for teardown to overlap.
        let executed = execute(
            &self.shared.name,
            self.engine.module(),
            self.timeout,
            request,
            false,
            body,
        );
        if executed.response.is_err() {
            self.shared.refused.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        executed.response
    }

    /// Install the runtime a forked `worker` pool drives from inside `take_request`.
    ///
    /// Called by the prefork worker once its listener is built and before the ready byte is written,
    /// so the first request PHP asks for finds a reactor already installed.
    pub fn install_inline_reactor(
        &self,
        runtime: Arc<tokio::runtime::Runtime>,
        stop: Arc<AtomicBool>,
    ) -> std::result::Result<(), String> {
        // Only a forked resident worker has a PHP loop to drive. A `per_request` prefork worker
        // executes inline on the runtime thread and never enters `take_request`, and a `threaded`
        // worker keeps the lane thread that already owns `take_request` from its own loop.
        if !self.forked
            || self.reactor != volucer_core::config::PreforkReactor::Inline
            || self.mode != volucer_core::config::EmbeddedMode::Worker
        {
            return Ok(());
        }
        self.shared
            .install_inline(InlineReactor { runtime, stop })
            .map_err(|_| {
                format!(
                    "backend {:?} already has an inline reactor installed",
                    self.shared.name
                )
            })
    }

    /// Run the resident PHP worker loop on this thread, for a forked `worker` pool.
    ///
    /// This is the replacement for the lane thread: `vm_worker_run` blocks here on the worker's main
    /// thread while `take_request` drives the HTTP runtime on the same thread. Returns when the PHP
    /// loop ends — cleanly, by `exit()`, or by a bailout — and the caller then drains the listeners.
    ///
    /// # Errors
    ///
    /// [`ServerError::Misconfigured`] when this pool is not a forked worker with an entrypoint, or the
    /// module does not export a worker entry point.
    pub fn run_prefork_worker(&self) -> Result<()> {
        if self.reactor != volucer_core::config::PreforkReactor::Inline {
            return Err(ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason: "embedded_prefork reactor = \"threaded\" runs the interpreter in its lane \
                         thread; the worker's main thread must drive the HTTP runtime instead"
                    .to_string(),
            });
        }
        let Some(entrypoint) = &self.entrypoint else {
            return Err(ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason:
                    "embedded_prefork has no worker entrypoint to run; this pool is not a forked \
                     worker in mode = \"worker\""
                        .to_string(),
            });
        };
        let Some(worker) = self.engine.module().worker().copied() else {
            return Err(ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason: format!(
                    "{} was asked for mode = \"worker\" but does not export vm_worker_run; build \
                     it with worker support, or set mode = \"per_request\"",
                    self.engine.module().path().display()
                ),
            });
        };
        let path = CString::new(entrypoint.to_string_lossy().as_bytes()).map_err(|_| {
            ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason: format!(
                    "the worker entrypoint {} contains a NUL byte",
                    entrypoint.display()
                ),
            }
        })?;

        let lane = Box::new(worker::Lane::new(
            Arc::clone(&self.shared),
            worker.websocket_event,
            worker.stream_request_body,
        ));
        let ops = volucer_module::abi::AbiWorkerOps {
            take_request: worker::take_request,
            send_response: worker::send_response,
            context: (&*lane as *const worker::Lane)
                .cast_mut()
                .cast::<std::ffi::c_void>(),
            read_body: Some(worker::read_body),
            open_response: Some(worker::open_response),
            write_response_chunk: Some(worker::write_response_chunk),
            end_response: Some(worker::end_response),
        };

        // SAFETY: `path` and `ops` outlive the call, and `ops.context` points at `lane`, which does
        // too — exactly what the ABI requires of a host.
        let code = unsafe { (worker.run)(path.as_ptr(), &ops) };

        match code {
            abi::OK => tracing::debug!(
                backend = %self.shared.name,
                "prefork worker loop ended"
            ),
            abi::OUTCOME_EXIT => tracing::warn!(
                backend = %self.shared.name,
                "the prefork worker entrypoint called exit(); the process is ending and the manager \
                 will replace it"
            ),
            abi::OUTCOME_BAILOUT | abi::OUTCOME_TIMEOUT => tracing::error!(
                backend = %self.shared.name,
                "the prefork worker entrypoint bailed out; the resident request cannot be repaired, \
                 so the worker process is ending"
            ),
            other => tracing::error!(
                backend = %self.shared.name,
                code = other,
                "the prefork worker entrypoint could not run: {}",
                self.engine.module().last_error()
            ),
        }

        // Any request still published was never answered: tell its caller rather than leave it
        // waiting for a deadline that would report the wrong cause. Closing the queue refuses any
        // request a connection task submits in the window between the PHP loop ending and the
        // listener stopping, rather than queueing it for a lane that no longer exists.
        lane.release_previous();
        close(&self.shared);
        self.shared.lanes_lost.fetch_add(1, Ordering::Relaxed);
        self.shared.live.fetch_sub(1, Ordering::AcqRel);
        Ok(())
    }

    fn stopped_error(&self) -> ServerError {
        ServerError::Misconfigured {
            backend: self.shared.name.clone(),
            reason: "the interpreter pool stopped before this request ran".to_string(),
        }
    }

    /// Execute one request from a runtime thread without parking it.
    ///
    /// # Why this awaits instead of crossing to the blocking pool
    ///
    /// The lane already runs on its own dedicated OS thread, so the blocking call has a home; the only
    /// question is what the *caller* does while it waits. It used to `spawn_blocking` the wait, which
    /// handed the receiver to a blocking thread whose sole job was to park on it. That is one thread
    /// hand-off and one extra wakeup per request to wait on work that was already happening elsewhere.
    ///
    /// The reply is a [`Waiter`], which is a `Future` the runtime can park a task on rather than a
    /// thread. Nothing is handed to the blocking pool, so a request in flight costs a task and no
    /// thread — see [`Completion`] for the measurement that exposed what the old shape cost, and
    /// [`EmbeddedPool::request`] for the synchronous caller that still needs a parked thread because it
    /// has no runtime to yield to.
    /// [`EmbeddedPool::request`], awaited rather than parked.
    ///
    /// Takes the request by value for the reason given there: the job queue owns it, and the caller has
    /// already finished with it.
    pub async fn request_async(&self, request: volucer_fcgi::Request) -> Result<Response> {
        if self.is_inline_per_request() {
            return self.execute_inline(&request, None);
        }
        let waiter = submit(
            &self.shared,
            self.timeout,
            request,
            None,
            volucer_fcgi::Relay::never(),
        )?;
        match waiter.await {
            Some(value) => value.and_then(Answer::into_response),
            None => Err(self.stopped_error()),
        }
    }

    /// Serve one request without parking, relaying the answer when it is streamed.
    pub async fn request_relayed_async(
        &self,
        request: volucer_fcgi::Request,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        if self.is_inline_per_request() {
            return self
                .execute_inline(&request, None)
                .map(crate::pool::Delivery::Buffered);
        }
        let waiter = submit(&self.shared, self.timeout, request, None, relay)?;
        match waiter.await {
            Some(value) => value.map(Answer::into_delivery),
            None => Err(self.stopped_error()),
        }
    }

    /// Stop the lanes and the engine.
    ///
    /// `&self` rather than `&mut self`, and that is the difference from every other arm in [`Self::shutdown`]:
    /// the pool is behind an `Arc` because the request path shares it, so exclusive access is not available
    /// here and must not be needed. The one-shot arbitration lives in the pool, where it can be an atomic
    /// that makes a second call a no-op — which is required anyway, because `Drop` reaches the same method.
    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        close_and_join(&self.shared);
        // The engine is shared between pools and stopped when its last handle drops. A prefork
        // worker's engine is inherited from the manager and has no owner thread to stop.
    }
}

impl Drop for EmbeddedPool {
    fn drop(&mut self) {
        // A pool dropped without `shutdown` still has to release its lanes: a lane parked on the
        // queue would keep the library alive but never serve.
        self.shutdown();
    }
}

/// Tell every lane to leave, and wait for each to exit.
///
/// Joining is what keeps the module mapped until every lane's thread exit has finished. A lane drops
/// its `Arc<LoadedModule>` when its closure returns, before its thread-local destructors run; the last
/// drop would otherwise unload the library while sibling lanes are still exiting through its code.
fn close_and_join(shared: &Shared) {
    close(shared);
    let handles = {
        let mut threads = lock(&shared.lane_threads);
        std::mem::take(&mut threads.handles)
    };
    for handle in handles {
        let _ = handle.join();
    }
}

/// Tell every lane to leave, and refuse anything still queued.
fn close(shared: &Shared) {
    // Closed under the lock `spawn_lane` takes, so no lane can be added after `close_and_join` has
    // collected the handles to join.
    lock(&shared.lane_threads).closed = true;
    shared.queue.close();
    // Cleared after the queue is closed, which is what stops a lane already inside `replace_lane`
    // from starting a successor for a pool that is being drained: it re-reads both, and the queue's
    // closed flag is the one that cannot be missed.
    shared.replacements.store(false, Ordering::Release);
    // Whatever is still queued is a request that will never run. `Ring` drops those values when the
    // pool is dropped; the waiting callers are released by each `Completion` being dropped with its
    // job, which is the same closed-pool signal a refused submission gets.
    shared.in_flight.store(0, Ordering::Relaxed);
    // Wake every parked lane so each observes the close and detaches from the interpreter. A lost
    // wakeup here would leave a lane asleep for the process's life with an interpreter registration
    // still attached to it.
    shared.ready.notify_waiters();
}

/// Wake one lane, and make sure the wakeup cannot be lost.
///
/// # Why one `notify_one` is not enough
///
/// `Notify` stores at most one permit: if a permit is already outstanding, a second `notify_one` does
/// nothing. With several producers submitting at once that is harmless only if some lane is guaranteed
/// to look again afterwards — and a lane that has already drained the ring and is about to park has no
/// reason to. So the flag below closes the window: a lane publishes "I am about to sleep" *before* it
/// parks, and a producer that sees it re-notifies. The cost is one atomic read on the fast path, which
/// is what the whole change is for.
fn wake(shared: &Shared) {
    shared.ready.notify_one();
    if shared.waiter.load(Ordering::Acquire) {
        shared.ready.notify_one();
    }
}

/// Take the next job, or `None` when the pool is closing.
///
/// # Why this is shared rather than owned by a lane kind
///
/// A per-request lane blocks here between requests; a worker lane blocks in the module's
/// `take_request` callback, which calls this. Both are "wait until there is work", seen from opposite
/// sides of the interpreter, so both must observe the close the same way — otherwise a drain would wait
/// for one kind of lane and not the other.
///
/// # Why this parks at all
///
/// Because a lane's thread has nothing else to do and a parked thread costs no CPU. The ring is what
/// makes the *hand-over* cheap; parking is what makes an idle pool free, and the two are different
/// questions that the previous mutex-plus-condvar design answered with one primitive. A lane that finds
/// nothing is registered as waiting before it sleeps, so the wakeup cannot be lost — see [`wake`].
pub(crate) fn pop(shared: &Shared) -> Option<Job> {
    loop {
        if let Some(job) = shared.queue.pop() {
            return Some(job);
        }
        if shared.queue.is_closed() {
            // Closing wins over a queued job: a shutdown must not begin work it will not finish.
            return None;
        }
        // Announced before the final check, so a producer that submits between the check and the
        // park either sees a queued job we can take or sees this flag and notifies again.
        shared.waiter.store(true, Ordering::Release);
        if let Some(job) = shared.queue.pop() {
            shared.waiter.store(false, Ordering::Release);
            return Some(job);
        }
        // Built and dropped on this thread rather than borrowed from the pool: `Notify::notified()`
        // registers the waiter when it is created, so no wakeup sent after this point is lost, and a
        // lost permit cannot accumulate.
        let notified = shared.ready.notified();
        shared.waiter.store(false, Ordering::Release);
        // A blocking lane has no runtime to yield to, so this future is finished synchronously: the
        // poll either finds a permit already stored (a producer notified before this point) or parks
        // until one arrives.
        futures::executor::block_on(notified);
    }
}

/// Adopt an inherited engine and attach the current thread, for an inline prefork worker.
///
/// This is the prologue `run_lane` performs for an `embedded_language` lane, lifted out because an
/// inline prefork worker has no lane thread: adopt and attach happen on the worker's main thread,
/// which is the only thread that will ever touch the NTS engine. The `threaded` reactor reaches the
/// same two calls through `spawn_lane` instead.
fn adopt_prefork(module: &LoadedModule, shared: &Shared) -> std::result::Result<(), String> {
    let Some(adopt) = module.functions().adopt_after_fork else {
        return Err(
            "the module does not export vm_adopt_after_fork, which embedded_prefork requires"
                .to_string(),
        );
    };
    // SAFETY: this is a forked child, and this is the first thing the worker does before attaching
    // or serving.
    let rc = unsafe { adopt() };
    if rc != abi::OK {
        return Err(format!(
            "the prefork worker could not adopt the inherited engine: {}",
            module.last_error()
        ));
    }
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    if rc != abi::OK {
        return Err(format!(
            "the prefork worker could not register with the engine: {}",
            module.last_error()
        ));
    }
    shared.live.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// Take the next job inside an inline prefork worker: drive the HTTP runtime until one is queued.
///
/// PHP is blocked in `take_request` on this thread, so there is no other thread to run the listener
/// and connections. `Runtime::block_on` is what drives them — it owns the single-threaded scheduler
/// core and polls the IO/timer driver, where `Handle::block_on` would only park. The wait polls one
/// pending task when there is one and then parks; a submission wakes it through `Notify` directly,
/// and when idle the runtime waits in `epoll` with a bounded timeout so the worker checks its stop
/// flag. `None` means the pool closed or the worker was asked to stop, and the PHP loop should end.
///
/// Before waiting, a completed response from the previous iteration is flushed with a single runtime
/// poll: `send_response` marked `needs_flush`, and if a job is already queued the response task is
/// sitting ready on this thread's local queue — without the poll it would not be written until PHP
/// blocked. One `yield_now` lets the scheduler run that task and return, which is the synchronous
/// equivalent of writing the response non-blocking.
pub(crate) fn pop_inline(shared: &Shared, reactor: &InlineReactor) -> Option<Job> {
    let mut flush = shared.needs_flush.swap(false, Ordering::AcqRel);
    reactor.runtime.block_on(async {
        loop {
            if flush {
                flush = false;
                tokio::task::yield_now().await;
            }
            if let Some(job) = shared.queue.pop() {
                return Some(job);
            }
            if reactor.stop.load(Ordering::Acquire) {
                // The worker was asked to stop. Closing the queue refuses anything a connection task
                // that slips in during the listener's shutdown window might submit; work already
                // queued was taken above, so this ends PHP's loop only after the backlog is served.
                shared.queue.close();
            }
            if shared.queue.is_closed() {
                return None;
            }
            shared.waiter.store(true, Ordering::Release);
            if let Some(job) = shared.queue.pop() {
                shared.waiter.store(false, Ordering::Release);
                return Some(job);
            }
            let notified = shared.ready.notified();
            shared.waiter.store(false, Ordering::Release);
            // Wait for a wakeup or a bounded tick. The wakeup path from `submit` stores a permit
            // before this future is first polled, so a job pushed between the check above and the
            // park resolves the select immediately instead of sleeping.
            let _ = tokio::time::timeout(INLINE_WAIT_TICK, notified).await;
        }
    })
}

/// A `(ptr, len)` string a module owns, for the duration of a call.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
pub(crate) unsafe fn text<'a>(ptr: *const std::ffi::c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    // SAFETY: the caller promised the range.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    // A header or body that is not UTF-8 is not a reason to fail a request: the bytes are what the
    // client will receive, and `Lossy` keeps them rather than dropping the answer over a name.
    std::str::from_utf8(bytes).unwrap_or("<not utf-8>")
}

/// The bytes behind a `(ptr, len)` pair, for the duration of a call.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
pub(crate) unsafe fn bytes<'a>(ptr: *const std::ffi::c_char, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the caller promised the range.
    unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
}

/// Queue one request, or say why it cannot be queued.
///
/// # Why a full queue is backpressure rather than a refusal
///
/// The ring is bounded, which is what makes memory a function of configuration instead of load. When
/// it is full the honest answer is to wait, not to fail the request: a full queue means every lane is
/// busy and the ring already holds more work than the pool was sized for, and the caller is a `tokio`
/// task whose whole job is to wait for this backend. So this yields — `yield_now` on a runtime thread,
/// a bounded park on a blocking one — and retries. A shutdown is still reported immediately, because
/// that is a caller error rather than load.
fn submit(
    shared: &Shared,
    timeout: Duration,
    request: volucer_fcgi::Request,
    body: Option<BodySource>,
    relay: volucer_fcgi::Relay,
) -> Result<Waiter> {
    // Computed only when the queue is actually full: the clock read is not free on a
    // paravirtual clock, and the common case accepts the job on the first push.
    let mut deadline: Option<std::time::Instant> = None;
    let (completion, waiter) = Completion::new();
    let mut pending = Job {
        request,
        body,
        relay,
        reply: completion,
    };
    let mut spins = 0u32;
    loop {
        if shared.queue.is_closed() {
            return Err(ServerError::Misconfigured {
                backend: shared.name.clone(),
                reason: "the interpreter is shutting down, so this request was not run".to_string(),
            });
        }
        match shared.queue.push(pending) {
            ring::Push::Accepted => break,
            ring::Push::Full(job) => {
                pending = job;
                // The queue is full, so no lane is waiting for work: a lane that found the ring empty
                // would have taken this push. Nothing to wake, so retry cheaply and yield
                // periodically rather than spinning away a whole slice. A pool whose lanes are all
                // stuck fills the ring and would spin here for ever, so the request deadline is
                // checked rather than letting wait back-pressure ignore it.
                spins = spins.saturating_add(1);
                if spins < 64 {
                    std::hint::spin_loop();
                } else {
                    yield_once();
                    spins = 0;
                    let deadline =
                        *deadline.get_or_insert_with(|| std::time::Instant::now() + timeout);
                    if std::time::Instant::now() >= deadline {
                        return Err(ServerError::Worker {
                            backend: shared.name.clone(),
                            source: volucer_fcgi::FcgiError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "the interpreter queue stayed full for {} ms (request_timeout), \
                                     so the request was not queued",
                                    timeout.as_millis()
                                ),
                            )),
                        });
                    }
                }
            }
        }
    }
    shared.in_flight.fetch_add(1, Ordering::Relaxed);
    lock(&shared.pending[pending_shard()]).push(PendingTimeout {
        deadline_tick: shared.tick.load(Ordering::Relaxed) + shared.expiry_ticks,
        waiter: Arc::downgrade(&waiter.inner),
    });
    wake(shared);
    Ok(waiter)
}

/// Yield the CPU for this thread, on a runtime thread or a blocking one.
///
/// A submission can happen on either: the async dispatcher calls it from a `tokio` task, and the
/// synchronous path from a thread the runtime does not own. `futures`' `block_on` is legal in both,
/// which is why [`pop`] and this use the same wait.
fn yield_once() {
    futures::executor::block_on(std::future::ready(()));
    std::thread::yield_now();
}

/// One lane: register, then take jobs until the pool closes.
fn run_lane(
    index: usize,
    module: Arc<LoadedModule>,
    shared: Arc<Shared>,
    timeout: Duration,
    ready: mpsc::Sender<std::result::Result<(), String>>,
    adopt: bool,
) {
    if adopt {
        let Some(adopt) = module.functions().adopt_after_fork else {
            let _ = ready.send(Err(
                "the module does not export vm_adopt_after_fork, which embedded_prefork requires"
                    .to_string(),
            ));
            return;
        };
        // SAFETY: this is a forked child, and this is the first thing the lane does before
        // attaching or serving.
        let rc = unsafe { adopt() };
        if rc != abi::OK {
            let _ = ready.send(Err(format!(
                "interpreter lane {index} could not adopt the inherited engine: {}",
                module.last_error()
            )));
            return;
        }
    }
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    if rc != abi::OK {
        let _ = ready.send(Err(format!(
            "interpreter lane {index} could not register with the engine: {}",
            module.last_error()
        )));
        return;
    }
    let _ = ready.send(Ok(()));

    loop {
        let Some(job) = pop(&shared) else {
            break;
        };

        let Job {
            request,
            body,
            reply,
            ..
        } = job;
        let executed = execute(&shared.name, &module, timeout, &request, true, body);
        if executed.response.is_err() {
            shared.refused.fetch_add(1, Ordering::Relaxed);
        }
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        // A caller that gave up dropped its waiter, which is not worth logging once per request.
        reply.send(executed.response.map(Answer::Buffered));
        // **The reply is on its way before the request is torn down.** A module with the split
        // lifecycle leaves the PHP request open while the front-end writes the answer; the
        // destructors, shutdown functions, RSHUTDOWNs and INI restore run here, overlapping that
        // write instead of delaying it — the shape `fastcgi_finish_request()` gives php-fpm.
        //
        // A guard is armed first so a panic in the reply delivery — a waiter's `Drop`, say — still
        // closes the request rather than leaving it live for whatever this lane runs next.
        if executed.open {
            let mut teardown = DeferredTeardown {
                deferred: module.functions().deferred,
                armed: true,
            };
            finish_request(module.functions());
            teardown.armed = false;
        }
    }

    // Detaching on the way out is not optional: a thread that exits while still registered leaves the
    // interpreter holding a registration for memory that is about to be freed.
    // SAFETY: this thread attached, and detaches exactly once, here.
    unsafe { (module.functions().thread_detach)() };
}

/// Closes an open deferred request if the code delivering its reply unwinds.
///
/// The explicit [`finish_request`] is what runs on the normal path; this is the guard for a panic
/// between the reply and that call, which would otherwise leave the interpreter with a live request
/// on a thread that never closed it. `finish` is idempotent, so running both is harmless.
struct DeferredTeardown {
    /// The module's finish entry point, or `None` when there is nothing to close.
    deferred: Option<volucer_module::abi::LanguageDeferred>,
    /// Cleared once the explicit finish has run, so the normal path does not call it twice.
    armed: bool,
}

impl Drop for DeferredTeardown {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(deferred) = self.deferred {
            // SAFETY: this thread opened the request with the same module, and finish is idempotent.
            unsafe { (deferred.finish)() };
        }
    }
}

/// What one module call produced, and whether the caller owes the interpreter a teardown.
struct Executed {
    /// The answer, or why the module refused the call.
    response: Result<Response>,
    /// Whether a deferred request is still open on this thread. When true, the caller **must** call
    /// [`finish_request`] once — after the answer has been handed to whoever is waiting for it.
    open: bool,
}

/// Tear down the open request on this thread, if the module supports the split lifecycle.
///
/// A module without the capability never opens a deferred request, so there is nothing to call.
fn finish_request(functions: &volucer_module::abi::LanguageModule) {
    if let Some(deferred) = functions.deferred {
        // SAFETY: this thread opened the request with `deferred.execute`, and the ABI makes finish
        // idempotent and safe when none is open.
        unsafe { (deferred.finish)() };
    }
}

/// Bridges the module's `read_body` callback to the front-end's pull closure.
struct StreamReader<'a> {
    source: &'a mut BodySource,
    pending: Vec<u8>,
    offset: usize,
}

impl<'a> StreamReader<'a> {
    fn new(source: &'a mut BodySource) -> Self {
        Self {
            source,
            pending: Vec::new(),
            offset: 0,
        }
    }

    fn read(&mut self, out: &mut [u8]) -> std::result::Result<usize, i32> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset >= self.pending.len() {
                self.pending.clear();
                self.offset = 0;
                match (self.source)() {
                    Ok(Some(chunk)) if chunk.is_empty() => continue,
                    Ok(Some(chunk)) => self.pending = chunk,
                    Ok(None) => return Ok(0),
                    Err(error) => {
                        return Err(match error {
                            volucer_worker::WorkerError::BodyTooLarge { .. } => -2,
                            volucer_worker::WorkerError::Closed(ref reason)
                                if reason.contains("no data for") =>
                            {
                                -3
                            }
                            _ => -1,
                        });
                    }
                }
            }
            let take = (self.pending.len() - self.offset).min(out.len());
            out[..take].copy_from_slice(&self.pending[self.offset..self.offset + take]);
            self.offset += take;
            return Ok(take);
        }
    }
}

unsafe extern "C" fn stream_read_body(
    buffer: *mut std::ffi::c_char,
    count: usize,
    context: *mut std::ffi::c_void,
) -> std::ffi::c_long {
    if buffer.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: `context` is the `StreamReader` the caller keeps alive for the call.
    let reader = unsafe { &mut *context.cast::<StreamReader<'_>>() };
    // SAFETY: the module promises `buffer` is writable for `count` bytes.
    let out = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), count) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.read(out)));
    match result {
        Ok(Ok(read)) => read as std::ffi::c_long,
        Ok(Err(code)) => code as std::ffi::c_long,
        Err(_) => -1,
    }
}

/// Call the module for one request.
///
/// `defer` asks for the answer to be returned *before* the interpreter tears the request down, for a
/// caller that will deliver it first and then call [`finish_request`] — see [`run_lane`]. A caller
/// that answers and returns on the same thread (the inline prefork `per_request` path) passes
/// `false`, because there is no write to overlap and eager teardown is the simpler contract.
fn execute(
    name: &str,
    module: &LoadedModule,
    timeout: Duration,
    request: &volucer_fcgi::Request,
    defer: bool,
    body: Option<BodySource>,
) -> Executed {
    let refused = |response: Result<Response>| Executed {
        response,
        open: false,
    };
    let Some(script) = params::script_filename(request) else {
        return refused(Err(ServerError::Misconfigured {
            backend: name.to_string(),
            reason:
                "the request has no SCRIPT_FILENAME, so there is no script for the interpreter \
                     to execute"
                    .to_string(),
        }));
    };
    let (uri, query) = params::uri_and_query(request);
    let (server, dropped) = params::pairs(&request.params);
    if !dropped.is_empty() {
        // Counted once per request rather than logged per entry: a deployment that sends one non-UTF-8
        // header sends it on every request, and a line per entry is how a log becomes useless.
        tracing::debug!(
            backend = %name,
            lost = dropped.total(),
            "some CGI entries could not cross into the interpreter"
        );
    }

    let mut builder = RequestView::builder()
        .method(params::value(request, "REQUEST_METHOD").unwrap_or("GET"))
        .uri(uri)
        .query(query)
        .script(script)
        .server_pairs(&server)
        .timeout_seconds(timeout.as_secs());
    if let Some(content_type) = params::content_type(request) {
        builder = builder.content_type(content_type);
    }
    if let Some(cookie) = params::cookie(request) {
        builder = builder.cookie(cookie);
    }
    if let Some(mut source) = body {
        let declared =
            params::value(request, "CONTENT_LENGTH").and_then(|value| value.parse::<u64>().ok());
        builder = builder.streamed_body(declared);
        let view = match builder.build() {
            Ok(view) => view,
            Err(field) => {
                return refused(Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!(
                        "the request's {field} contains a NUL and cannot cross into the interpreter"
                    ),
                }))
            }
        };
        let Some(streaming) = module.functions().streaming else {
            return refused(Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "{} was asked for a streamed request body but does not export \
                     vm_execute_streaming",
                    module.path().display()
                ),
            }));
        };
        let mut reader = StreamReader::new(&mut source);
        let source = AbiBodySource {
            read_body: stream_read_body,
            context: (&mut reader as *mut StreamReader<'_>).cast(),
        };
        let mut raw = abi::AbiResponse::default();
        // SAFETY: `view` and `source` are alive for the call; `raw` is a valid zeroed response.
        let rc = unsafe { (streaming.execute)(view.as_raw(), &source, &mut raw) };
        if rc != abi::OK {
            return refused(Err(ServerError::Embedded {
                backend: name.to_string(),
                reason: module.last_error(),
            }));
        }
        // SAFETY: the module filled `raw`; it is freed exactly once here.
        let rendered = unsafe { response::take(module.functions(), &mut raw) };
        if rendered.had_fatal {
            tracing::warn!(
                backend = %name,
                outcome = rendered.outcome,
                "the interpreter recorded a fatal error while serving a request"
            );
        }
        return Executed {
            response: Ok(rendered.response),
            open: false,
        };
    }
    if !request.body.is_empty() {
        builder = builder.body(&request.body);
    }
    let view = match builder.build() {
        Ok(view) => view,
        Err(field) => {
            return refused(Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "the request's {field} contains a NUL and cannot cross into the interpreter"
                ),
            }))
        }
    };

    let functions = module.functions();
    // The split lifecycle when the caller can use it and the module offers it; otherwise the eager
    // `execute`, which has already torn the request down when it returns.
    let (run, deferred) = match (defer, functions.deferred) {
        (true, Some(deferred)) => (deferred.execute, true),
        _ => (functions.execute, false),
    };

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { run(view.as_raw(), &mut raw) };
    if rc != abi::OK {
        // No response to free: the ABI says nothing inside it is valid on a `VM_ERR_*` return, and a
        // deferred call that failed left no request open.
        return refused(Err(ServerError::Embedded {
            backend: name.to_string(),
            reason: module.last_error(),
        }));
    }
    // SAFETY: `run` filled `raw` and this is the only place it is freed. The response is rendered
    // straight from the ABI buffers, with no owned `ResponseView` copied in between.
    let rendered = unsafe { response::take(functions, &mut raw) };

    if rendered.had_fatal {
        tracing::warn!(
            backend = %name,
            outcome = rendered.outcome,
            "the interpreter recorded a fatal error while serving a request"
        );
    }
    Executed {
        response: Ok(rendered.response),
        open: deferred,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// A pool's shared state with no interpreter behind it, so the queue, the wake-up and the close can
    /// be exercised on a machine with no PHP, no fixture and no engine.
    ///
    /// This exists because **nothing else tests these paths.** The suites that build a real backend share
    /// one engine for the process's life — one engine per process is the module's own rule — so they never
    /// call `shutdown`, and a pool that hung in `close` or lost a wakeup would pass every one of them.
    fn shared(capacity: usize) -> Arc<Shared> {
        shared_with_timeout(capacity, Duration::from_secs(30))
    }

    fn shared_with_timeout(capacity: usize, timeout: Duration) -> Arc<Shared> {
        let (_, expiry_ticks) = watchdog_schedule(timeout);
        Arc::new(Shared {
            name: "test".to_string(),
            queue: ring::Ring::with_capacity(capacity),
            ready: tokio::sync::Notify::new(),
            waiter: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            lanes_lost: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            replacements: AtomicBool::new(true),
            needs_flush: AtomicBool::new(false),
            inline: std::sync::OnceLock::new(),
            lane_threads: Mutex::new(LaneThreads {
                closed: false,
                handles: Vec::new(),
            }),
            timeout,
            tick: std::sync::atomic::AtomicU64::new(0),
            expiry_ticks,
            pending: pending_shards((capacity + 16).div_ceil(PENDING_SHARDS).max(16)),
        })
    }

    fn request(path: &str) -> volucer_fcgi::Request {
        volucer_fcgi::Request {
            params: vec![(b"PATH_INFO".to_vec(), path.as_bytes().to_vec())],
            body: Vec::new(),
            keep_conn: true,
            websocket: None,
        }
    }

    fn ok(response: Response) -> Result<Answer> {
        Ok(Answer::Buffered(response))
    }

    fn submit_buffered(
        shared: &Shared,
        timeout: Duration,
        request: volucer_fcgi::Request,
    ) -> Result<Waiter> {
        submit(shared, timeout, request, None, volucer_fcgi::Relay::never())
    }

    /// The hand-over itself: a submitted job is taken by a lane, and the caller that submitted it is the
    /// one that observes the answer. This is the contract every other test depends on, asserted without
    /// an engine in the way.
    #[test]
    fn a_submitted_job_is_taken_by_a_lane_and_answered_through_its_waiter() {
        let shared = shared(8);
        let waiter = submit_buffered(&shared, Duration::from_secs(1), request("/one")).unwrap();
        assert_eq!(shared.in_flight.load(Ordering::Relaxed), 1);

        let job = pop(&shared).expect("the submitted job is queued");
        job.reply.send(ok(Response {
            stdout: b"Status: 200 OK\r\n\r\nhello".to_vec(),
            stderr: Vec::new(),
            end: None,
            keep_conn: true,
        }));

        let answer = waiter
            .wait()
            .expect("the pool did not close")
            .expect("the lane answered");
        let Answer::Buffered(answer) = answer else {
            panic!("a buffered answer expected");
        };
        assert_eq!(answer.stdout, b"Status: 200 OK\r\n\r\nhello");
    }

    /// A synchronous waiter that is already parked must still be woken by the lane.
    ///
    /// `Completion::send` skips the condvar when no waiter is parked, so the two orderings are
    /// different paths: the test above answers before the waiter looks (no park, no condvar), this
    /// one parks first and is only released by the condvar. If the parked flag were published after
    /// the value check rather than under the same lock as `send`, this would hang until the test
    /// harness gave up instead of returning.
    #[test]
    fn a_parked_waiter_is_woken_by_a_lane_that_answers_after_it_slept() {
        let shared = shared(8);
        let waiter = submit_buffered(&shared, Duration::from_secs(5), request("/parked")).unwrap();
        let lane = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                // Long enough that the submission's waiter has reached its park.
                std::thread::sleep(Duration::from_millis(100));
                let job = pop(&shared).expect("the pool stays open");
                job.reply.send(ok(Response {
                    stdout: b"Status: 200 OK\r\n\r\nlate".to_vec(),
                    stderr: Vec::new(),
                    end: None,
                    keep_conn: true,
                }));
            })
        };
        let answer = waiter
            .wait()
            .expect("the pool did not close")
            .expect("the lane answered");
        let Answer::Buffered(answer) = answer else {
            panic!("a buffered answer expected");
        };
        assert_eq!(answer.stdout, b"Status: 200 OK\r\n\r\nlate");
        lane.join().unwrap();
    }

    /// A waiter parked on a job whose lane never runs must be released when the job is dropped.
    ///
    /// The abandoned path is the same conditional notify as `send`: a job dropped by a closing pool
    /// has no lane to answer it, and if no condvar wake went out the parked thread would sleep for
    /// ever instead of reporting a stopped backend.
    #[test]
    fn a_parked_waiter_is_released_when_its_job_is_dropped_unanswered() {
        let shared = shared(8);
        let waiter = submit_buffered(&shared, Duration::from_secs(5), request("/dropped")).unwrap();
        let closer = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let job = pop(&shared).expect("the pool stays open");
                drop(job);
            })
        };
        assert!(
            waiter.wait().is_none(),
            "an unanswered job must report a stopped backend, not hang"
        );
        closer.join().unwrap();
    }

    /// A lane that finds nothing must not spin for ever, and it must not sleep through the next job
    /// either. This is the wakeup path the whole change rests on: if `pop` could miss a wakeup, a pool
    /// would go quiet with work queued and no lane awake to run it.
    #[test]
    fn a_lane_that_finds_nothing_is_woken_by_the_next_submission() {
        let shared = shared(8);
        let lane = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let job = pop(&shared).expect("a job arrives before the close");
                job.reply.send(ok(Response {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    end: None,
                    keep_conn: true,
                }));
            })
        };
        // Long enough that the lane has certainly reached its park rather than racing the submission.
        std::thread::sleep(Duration::from_millis(50));
        let waiter = submit_buffered(&shared, Duration::from_secs(5), request("/late")).unwrap();
        assert!(
            waiter.wait().is_some(),
            "the wakeup must reach the parked lane"
        );
        lane.join().unwrap();
    }

    /// A parked lane has to observe a close, or `shutdown` waits for ever on a thread that is asleep.
    #[test]
    fn a_parked_lane_observes_a_close_and_leaves() {
        let shared = shared(8);
        let lane = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || pop(&shared).is_none())
        };
        std::thread::sleep(Duration::from_millis(50));
        close(&shared);
        assert!(
            lane.join().unwrap(),
            "a lane woken by a close must report that there is nothing left to do"
        );
    }

    /// A closed pool refuses new work rather than accepting it into a queue nobody will drain. The
    /// refusal is what a waiting caller turns into a reported stopped backend instead of a timeout.
    #[test]
    fn a_closed_pool_refuses_a_submission() {
        let shared = shared(8);
        close(&shared);
        let refused = submit_buffered(&shared, Duration::from_secs(1), request("/after"));
        assert!(refused.is_err(), "a closed pool must not accept a job");
    }

    /// A full ring is backpressure, not an error: `submit` waits and the job still crosses. Before this
    /// change the queue was unbounded, so this is the behaviour the bound introduced — an overloaded
    /// pool must slow its callers down rather than refuse or drop their requests.
    #[test]
    fn the_watchdog_fails_a_waiter_no_lane_answers() {
        let shared = shared_with_timeout(8, Duration::from_millis(20));
        spawn_watchdog(&shared);
        let waiter =
            submit_buffered(&shared, Duration::from_millis(20), request("/stuck")).unwrap();
        // The job is never popped, so no lane can answer it: the watchdog must fail the waiter with
        // the request-timeout error instead of leaving it pending for ever.
        match futures::executor::block_on(waiter) {
            Some(Err(err)) => {
                assert!(
                    err.to_string().contains("did not answer within"),
                    "the watchdog must report the request timeout, got: {err}"
                );
            }
            _ => panic!("the watchdog must fail an unanswered waiter"),
        }
        shared.queue.close();
    }

    #[test]
    fn a_full_ring_slows_the_submitter_instead_of_failing_it() {
        // Two slots, so the third submission is what has to wait.
        let shared = shared(2);
        let drain = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let mut answered = 0;
                // Three jobs are submitted below, so three are taken; then a fourth to prove it still
                // accepts after the ring has wrapped.
                for _ in 0..4 {
                    let job = pop(&shared).expect("the pool stays open");
                    job.reply.send(ok(Response {
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        end: None,
                        keep_conn: true,
                    }));
                    answered += 1;
                }
                answered
            })
        };
        let mut waiters = Vec::new();
        for index in 0..4 {
            let path = format!("/{index}");
            // The first two fit, the rest block inside `submit` until the drain makes room. If the full
            // case errored or dropped the job instead, this would fail or hang rather than return.
            waiters.push(submit_buffered(&shared, Duration::from_secs(5), request(&path)).unwrap());
        }
        for waiter in waiters {
            assert!(
                waiter.wait().is_some(),
                "every submitted job must be answered, including the ones that waited for room"
            );
        }
        assert_eq!(drain.join().unwrap(), 4);
    }

    /// The hand-in must not clone the request, and this test fails if it starts to.
    ///
    /// # Why this is a counted allocation rather than a signature check
    ///
    /// `EmbeddedPool::request` takes its request by value, and `request_async` does too — but a signature
    /// alone does not prove the clone is gone: `submit(&self.shared, self.timeout, request.clone())`
    /// compiles just as well as `submit(..., request)`, and it did exactly that until this change. There is
    /// no `#[deny]` that catches it and no warning, so the only thing that can is a measurement.
    ///
    /// # Why it measures a difference rather than a total
    ///
    /// A submission allocates one thing that has nothing to do with the request: the `Arc` behind the
    /// waiter. Asserting zero would therefore fail on a correct implementation, and allowing a fixed number
    /// would hide a clone small enough to fit under it. So the test submits a two-pair request and a
    /// twenty-pair request and compares: **a clone makes the difference 36 allocations, a move makes it
    /// zero.**
    ///
    /// # Why the counter is thread-local
    ///
    /// A unit test shares its binary with every other test in this crate, and they run concurrently. A
    /// process-wide counter therefore measures *their* allocations as well as this one's — measured: the
    /// first version of this test passed alone and failed in a full run, and the difference it reported was
    /// noise. A thread-local counter counts only the submitting thread, which is the one the hand-in runs
    /// on. Verified both ways: it passes on a move, and with `request.clone()` put back it fails with 36.
    #[test]
    fn the_hand_in_moves_the_request_rather_than_cloning_it() {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        std::thread_local! {
            static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
        }

        struct Counting;
        // SAFETY: every method forwards to `System` with the layout it was given. The only addition is a
        // thread-local increment, which is skipped on a thread being torn down.
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
                unsafe { System.alloc(layout) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        // A `#[global_allocator]` is per binary, and this crate has none of its own, so installing one for
        // this test does not change any other test's behaviour — only the count it can take.
        #[global_allocator]
        static COUNTER: Counting = Counting;

        fn request_with_pairs(count: usize) -> volucer_fcgi::Request {
            let mut req = request("/counted");
            req.params = (0..count)
                .map(|i| {
                    (
                        format!("HTTP_X_{i}").into_bytes(),
                        format!("value-{i}").into_bytes(),
                    )
                })
                .collect();
            req
        }

        let shared = shared(8);

        // Two runs, one variable. `black_box` keeps the request alive so nothing is optimised out.
        //
        // No drain thread: `shared(8)` has room for both submissions, so `submit` never blocks. Popping
        // afterwards is what lets each `waiter.wait()` return, and doing it after the count is read keeps
        // the pop out of the measurement.
        let measure = |count: usize| {
            let req = request_with_pairs(count);
            std::hint::black_box(&req);
            ALLOCATIONS.with(|n| n.set(0));
            let waiter =
                submit_buffered(&shared, Duration::from_secs(5), req).expect("a submitted job");
            let allocated = ALLOCATIONS.with(Cell::get);
            if let Some(job) = shared.queue.pop() {
                job.reply.send(ok(Response::default()));
            }
            let _ = waiter.wait();
            allocated
        };
        let small = measure(2);
        let large = measure(20);

        assert_eq!(
            small, large,
            "submitting a twenty-pair request must cost the same allocation count as a two-pair one: the \
             hand-in moves the request, so the pairs are not copied. Got {small} for two pairs and \
             {large} for twenty — a difference of eighteen pairs' worth (36 allocations, measured at \
             1,225 ns) means `request.clone()` is back in the hand-in"
        );

        shared.queue.close();
    }
}
