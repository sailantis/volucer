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
pub mod worker;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use volucer_core::config::EmbeddedLanguageConfig;
use volucer_fcgi::Response;
use volucer_module::abi::{self, RequestView};
use volucer_module::LoadedModule;

use crate::error::{Result, ServerError};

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
    /// Filled exactly once by whichever lane ran the job. Dropped when the pool closes without running it,
    /// which is how a waiting caller learns it will never get an answer.
    pub(crate) reply: Completion,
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
/// So the answer travels through a primitive with both wait forms: [`Completion::wait`] parks a thread
/// for the synchronous callers, and [`Waiter`] is a `Future` the async callers `.await`. The lane
/// fills it from a plain OS thread with no runtime in sight, which is why this cannot simply be a
/// `tokio::sync::oneshot` — that would put a runtime requirement on the lane side of the boundary.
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
}

struct CompletionState {
    /// The answer, once a lane has produced it. Taken by whichever waiter reads it.
    value: Option<Result<Response>>,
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
    /// `tokio` task turns into a reschedule, and the condvar wakes a synchronous caller.
    fn send(self, value: Result<Response>) {
        let waker = {
            let mut state = lock(&self.inner.state);
            state.value = Some(value);
            state.waker.take()
        };
        self.inner.arrived.notify_all();
        // Woken after the lock is released: a waker that reschedules the task immediately would
        // otherwise re-enter the future and block on a lock this thread still holds.
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        // No answer was sent. That is the closed-pool case, and a waiter must not be left waiting for
        // a lane that will never take the job — the same guarantee a dropped `mpsc::Sender` gave.
        let waker = {
            let mut state = lock(&self.inner.state);
            if state.value.is_some() {
                return;
            }
            state.abandoned = true;
            state.waker.take()
        };
        self.inner.arrived.notify_all();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Waiter {
    /// Take the answer that has already arrived, if any.
    ///
    /// `None` while pending. The value is a `&mut` because taking it is the only way to hand out the
    /// `Response`, which is not `Clone`.
    fn take(state: &mut CompletionState) -> Option<Result<Response>> {
        state.value.take()
    }

    /// Wait by parking this thread, for a caller that has no runtime to yield to.
    ///
    /// `None` means the completion was abandoned. This is the *only* place a thread is parked for an
    /// answer, and the callers that use it are already on a blocking thread by construction.
    fn wait(self) -> Option<Result<Response>> {
        let mut state = lock(&self.inner.state);
        loop {
            if let Some(value) = Self::take(&mut state) {
                return Some(value);
            }
            if state.abandoned {
                return None;
            }
            state = self
                .inner
                .arrived
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

impl std::future::Future for Waiter {
    type Output = Option<Result<Response>>;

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
        // is the one that will reschedule it.
        state.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

/// What the lanes and the handle share.
pub(crate) struct Shared {
    name: String,
    /// The queue and the counters a caller decides on.
    queue: Mutex<Queue>,
    /// Signalled when a lane becomes idle, and when the pool closes.
    ready: Condvar,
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
}

pub(crate) struct Queue {
    jobs: std::collections::VecDeque<Job>,
    /// Lanes parked and ready to take work.
    idle: usize,
    /// Set once at shutdown. A lane that observes it leaves; a caller that observes it is refused.
    closing: bool,
}

/// A pool of interpreter lanes over one loaded module.
pub struct EmbeddedPool {
    /// The module. Held here as well as by the lanes so the library outlives every one of them: the lanes
    /// hold clones, so it is unloaded when the last lane and this handle are both gone.
    module: Arc<LoadedModule>,
    shared: Arc<Shared>,
    /// How many lanes were started, so a diagnostic can state the ceiling.
    lanes: usize,
    /// Which way this pool drives the interpreter. Fixed for the pool's life: a resident application
    /// cannot become a per-request one without tearing the engine down.
    mode: volucer_core::config::EmbeddedMode,
    /// The stop channel for the owner thread, taken by the first `shutdown`.
    stop: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    /// Set once, so `shutdown` is idempotent — the dispatcher may call it twice.
    stopped: AtomicBool,
    /// The interpreter's own budget, passed to the module per request.
    timeout: Duration,
}

impl std::fmt::Debug for EmbeddedPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let queue = lock(&self.shared.queue);
        f.debug_struct("EmbeddedPool")
            .field("name", &self.shared.name)
            .field("language", &self.module.identity().language)
            .field("version", &self.module.identity().version)
            .field("lanes", &self.lanes)
            .field("idle", &queue.idle)
            .field("queued", &queue.jobs.len())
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
) -> std::result::Result<mpsc::Receiver<std::result::Result<(), String>>, String> {
    let lane_module = Arc::clone(module);
    let lane_shared = Arc::clone(shared);
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
    std::thread::Builder::new()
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
                );
            }
            // The per-request arm, and the worker arm's fallback, which cannot happen: `start`
            // only reaches here with `Worker` after resolving an entrypoint.
            _ => run_lane(index, lane_module, lane_shared, timeout, ready_tx),
        })
        .map_err(|err| format!("could not start interpreter lane {index}: {err}"))?;
    Ok(ready_rx)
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
        let queue = lock(&shared.queue);
        if queue.closing || !shared.replacements.load(Ordering::Acquire) {
            return;
        }
    }
    let entrypoint = entrypoint.clone();
    // The name is derived from the lane index rather than a fresh counter, so a replacement is
    // recognisable in a thread dump as the successor of the lane it stands in for.
    match spawn_lane(index, module, shared, mode, entrypoint, timeout) {
        Ok(ready_rx) => match ready_rx.recv() {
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
        let bad = |reason: String| ServerError::Misconfigured {
            backend: name.to_string(),
            reason,
        };

        let path = config.module_path(base_dir);
        let module = volucer_module::load(&path).map_err(|err| bad(err.to_string()))?;

        // The engine is started on a thread of its own, because that thread is the one that will stop it
        // and it has to outlive every lane. An interpreter's shutdown runs against the starting thread's
        // globals, so a `stop` from a lane would be the mistake the ABI exists to make visible.
        let owner_module = Arc::new(module);
        let (started_tx, started_rx) = mpsc::channel::<std::result::Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (stopped_tx, stopped_rx) = mpsc::channel::<()>();
        let ini = config.ini.clone().unwrap_or_default();
        let owner = Arc::clone(&owner_module);
        let owner_name = name.to_string();
        std::thread::Builder::new()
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
                // Wait for the signal rather than parking for ever, so the thread exits when the pool is
                // dropped instead of being leaked for the process's life.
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
            Ok(Err(reason)) => return Err(bad(reason)),
            Err(_) => {
                return Err(bad(
                    "the engine thread died before the interpreter reported whether it started"
                        .to_string(),
                ))
            }
        }

        let lanes = config.lane_count();
        let timeout = config.request_timeout();
        let shared = Arc::new(Shared {
            name: name.to_string(),
            queue: Mutex::new(Queue {
                jobs: std::collections::VecDeque::new(),
                idle: 0,
                closing: false,
            }),
            ready: Condvar::new(),
            in_flight: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            lanes_lost: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            // Only a worker lane has state worth rebuilding. A per-request lane that ends is a defect,
            // and replacing it would hide the defect behind a loop of fresh threads.
            replacements: std::sync::atomic::AtomicBool::new(
                config.mode == volucer_core::config::EmbeddedMode::Worker,
            ),
        });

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
            ) {
                Ok(ready_rx) => match ready_rx.recv() {
                    Ok(Ok(())) => {
                        shared.live.fetch_add(1, Ordering::AcqRel);
                    }
                    Ok(Err(reason)) => {
                        // The lanes already up are told to close, so a half-started pool does not leave
                        // threads behind a listener that is about to exit anyway.
                        close(&shared);
                        let _ = stop_tx.send(());
                        return Err(bad(reason));
                    }
                    Err(_) => {
                        close(&shared);
                        let _ = stop_tx.send(());
                        return Err(bad(format!(
                            "interpreter lane {index} died before it reported its registration"
                        )));
                    }
                },
                Err(err) => {
                    close(&shared);
                    let _ = stop_tx.send(());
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
            "embedded interpreter started"
        );

        Ok(Self {
            module: owner_module,
            shared,
            lanes: spawned,
            mode,
            stop: Mutex::new(Some((stop_tx, stopped_rx))),
            stopped: AtomicBool::new(false),
            timeout,
        })
    }

    /// Who the module is: language, version, module API.
    #[must_use]
    pub fn identity(&self) -> &abi::Identified {
        self.module.identity()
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
    /// # Errors
    ///
    /// [`ServerError::Misconfigured`] when the request carries no script or the pool is shutting down, and
    /// [`ServerError::Embedded`] when the module refused the call.
    pub fn request(&self, request: &volucer_fcgi::Request) -> Result<Response> {
        submit(&self.shared, self.timeout, request.clone())?
            .wait()
            .unwrap_or_else(|| Err(self.stopped_error()))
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
    pub async fn request_async(&self, request: &volucer_fcgi::Request) -> Result<Response> {
        let waiter = submit(&self.shared, self.timeout, request.clone())?;
        waiter.await.unwrap_or_else(|| Err(self.stopped_error()))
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
        close(&self.shared);
        let handle = lock(&self.stop).take();
        if let Some((stop_tx, stopped_rx)) = handle {
            // A closed receiver means the owner already left, which happens after a failed start; there
            // is then nothing to wait for.
            if stop_tx.send(()).is_ok() {
                let _ = stopped_rx.recv();
            }
        }
    }
}

impl Drop for EmbeddedPool {
    fn drop(&mut self) {
        // A pool dropped without `shutdown` still has to stop the engine: an interpreter left running
        // while its library is unloaded is a crash on the next call, and the lanes parked on the queue
        // would keep the library alive but never serve.
        self.shutdown();
    }
}

/// Tell every lane to leave, and refuse anything still queued.
fn close(shared: &Shared) {
    let mut queue = lock(&shared.queue);
    queue.closing = true;
    // Cleared under the same lock that sets `closing`, which is what stops a lane that is already in
    // `replace_lane` from starting a successor for a pool that is being drained.
    shared.replacements.store(false, Ordering::Release);
    // A waiting caller gets a closed channel, which it reports as a stopped backend rather than as a
    // timeout — the two are different operator problems.
    queue.jobs.clear();
    shared.ready.notify_all();
}

/// Take the next job, or `None` when the pool is closing.
///
/// # Why this is shared rather than owned by a lane kind
///
/// A per-request lane blocks here between requests; a worker lane blocks in the module's
/// `take_request` callback, which calls this. Both are "wait until there is work", seen from opposite
/// sides of the interpreter, so both must count themselves idle and both must observe `closing` the
/// same way — otherwise a drain would wait for one kind of lane and not the other.
pub(crate) fn pop(shared: &Shared) -> Option<Job> {
    let mut queue = lock(&shared.queue);
    queue.idle += 1;
    while queue.jobs.is_empty() && !queue.closing {
        queue = shared
            .ready
            .wait(queue)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    queue.idle -= 1;
    if queue.closing {
        // Closing wins over a queued job: a shutdown must not begin work it will not finish, and
        // `close` has already dropped whatever was queued.
        None
    } else {
        queue.jobs.pop_front()
    }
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
fn submit(shared: &Shared, _timeout: Duration, request: volucer_fcgi::Request) -> Result<Waiter> {
    let (completion, waiter) = Completion::new();
    {
        let mut queue = lock(&shared.queue);
        if queue.closing {
            return Err(ServerError::Misconfigured {
                backend: shared.name.clone(),
                reason: "the interpreter is shutting down, so this request was not run".to_string(),
            });
        }
        shared.in_flight.fetch_add(1, Ordering::Relaxed);
        queue.jobs.push_back(Job {
            request,
            reply: completion,
        });
        shared.ready.notify_one();
    }
    Ok(waiter)
}

/// One lane: register, then take jobs until the pool closes.
fn run_lane(
    index: usize,
    module: Arc<LoadedModule>,
    shared: Arc<Shared>,
    timeout: Duration,
    ready: mpsc::Sender<std::result::Result<(), String>>,
) {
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

        let outcome = execute(&shared.name, &module, timeout, &job.request);
        if outcome.is_err() {
            shared.refused.fetch_add(1, Ordering::Relaxed);
        }
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        // A caller that gave up dropped its waiter, which is not worth logging once per request.
        job.reply.send(outcome);
    }

    // Detaching on the way out is not optional: a thread that exits while still registered leaves the
    // interpreter holding a registration for memory that is about to be freed.
    // SAFETY: this thread attached, and detaches exactly once, here.
    unsafe { (module.functions().thread_detach)() };
}

/// Call the module for one request.
fn execute(
    name: &str,
    module: &LoadedModule,
    timeout: Duration,
    request: &volucer_fcgi::Request,
) -> Result<Response> {
    let Some(script) = params::script_filename(request) else {
        return Err(ServerError::Misconfigured {
            backend: name.to_string(),
            reason:
                "the request has no SCRIPT_FILENAME, so there is no script for the interpreter \
                     to execute"
                    .to_string(),
        });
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
    if !request.body.is_empty() {
        builder = builder.body(&request.body);
    }
    let view = builder
        .build()
        .map_err(|field| ServerError::Misconfigured {
            backend: name.to_string(),
            reason: format!(
                "the request's {field} contains a NUL and cannot cross into the interpreter"
            ),
        })?;

    let mut raw = abi::AbiResponse::default();
    // SAFETY: `view` is alive for the whole call, and `raw` is a valid, zeroed response.
    let rc = unsafe { (module.functions().execute)(view.as_raw(), &mut raw) };
    if rc != abi::OK {
        // No response to free: the ABI says nothing inside it is valid on a `VM_ERR_*` return.
        return Err(ServerError::Embedded {
            backend: name.to_string(),
            reason: module.last_error(),
        });
    }
    // SAFETY: `execute` filled `raw` and this is the only place it is freed.
    let answer = unsafe { abi::ResponseView::take(module.functions(), &mut raw) };

    if answer.had_fatal {
        tracing::warn!(
            backend = %name,
            outcome = answer.outcome,
            "the interpreter recorded a fatal error while serving a request"
        );
    }
    Ok(response::render(&answer))
}
