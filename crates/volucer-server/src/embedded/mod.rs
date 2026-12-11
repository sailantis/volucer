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
struct Job {
    request: volucer_fcgi::Request,
    /// Sent exactly once by whichever lane ran the job. Dropped when the pool closes without running it,
    /// which is how a waiting caller learns it will never get an answer.
    reply: mpsc::Sender<Result<Response>>,
}

/// What the lanes and the handle share.
struct Shared {
    name: String,
    /// The queue and the counters a caller decides on.
    queue: Mutex<Queue>,
    /// Signalled when a lane becomes idle, and when the pool closes.
    ready: Condvar,
    /// Requests queued or being executed.
    in_flight: AtomicUsize,
    /// Requests the module refused outright — a server fault rather than the application's.
    refused: AtomicUsize,
}

struct Queue {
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
        });

        // **Lanes last, and every one reports before a request can be admitted.** A lane that cannot
        // register is a deployment whose first request would fail, so it fails here — carrying the
        // module's own explanation of which registration was refused.
        let mut spawned = 0;
        for index in 0..lanes {
            let lane_module = Arc::clone(&owner_module);
            let lane_shared = Arc::clone(&shared);
            let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
            let handle = std::thread::Builder::new()
                .name(format!("{name}-lane-{index}"))
                .spawn(move || run_lane(index, lane_module, lane_shared, timeout, ready_tx));
            if let Err(err) = handle {
                close(&shared);
                let _ = stop_tx.send(());
                return Err(bad(format!(
                    "could not start interpreter lane {index}: {err}"
                )));
            }
            spawned += 1;
            match ready_rx.recv() {
                Ok(Ok(())) => {}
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
            }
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
            .recv()
            .unwrap_or_else(|_| Err(self.stopped_error()))
    }

    fn stopped_error(&self) -> ServerError {
        ServerError::Misconfigured {
            backend: self.shared.name.clone(),
            reason: "the interpreter pool stopped before this request ran".to_string(),
        }
    }

    /// Execute one request from a runtime thread without parking it.
    ///
    /// # Why this is `spawn_blocking` and not a task
    ///
    /// The call blocks on a condvar and then inside the module, and neither has an `async` form. Moving
    /// only the *waiting* onto the runtime — by making the reply a oneshot the caller awaits — would leave
    /// the blocking call somewhere, and the place it belongs is the lane. So the whole exchange crosses to
    /// the blocking pool, which is what the CGI backends do for the same reason, and no runtime thread
    /// ever enters an interpreter.
    ///
    /// The alternative considered and rejected: a runtime-owned channel per lane so a completion wakes a
    /// task directly. It saves one thread hop and adds a second scheduling path for the same request, on a
    /// backend whose purpose is to have fewer layers rather than a different set of them.
    pub async fn request_async(&self, request: &volucer_fcgi::Request) -> Result<Response> {
        let reply = submit(&self.shared, self.timeout, request.clone())?;
        let name = self.shared.name.clone();
        tokio::task::spawn_blocking(move || {
            reply.recv().unwrap_or_else(|_| {
                Err(ServerError::Misconfigured {
                    backend: name,
                    reason: "the interpreter pool stopped before this request ran".to_string(),
                })
            })
        })
        .await
        .map_err(|err| ServerError::Misconfigured {
            backend: self.shared.name.clone(),
            reason: format!("the interpreter task was cancelled: {err}"),
        })?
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
    // A waiting caller gets a closed channel, which it reports as a stopped backend rather than as a
    // timeout — the two are different operator problems.
    queue.jobs.clear();
    shared.ready.notify_all();
}

/// Queue one request, or say why it cannot be queued.
fn submit(
    shared: &Shared,
    _timeout: Duration,
    request: volucer_fcgi::Request,
) -> Result<mpsc::Receiver<Result<Response>>> {
    let (reply_tx, reply_rx) = mpsc::channel();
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
            reply: reply_tx,
        });
        shared.ready.notify_one();
    }
    Ok(reply_rx)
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
        let job = {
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
        };

        let Some(job) = job else {
            break;
        };

        let outcome = execute(&shared.name, &module, timeout, &job.request);
        if outcome.is_err() {
            shared.refused.fetch_add(1, Ordering::Relaxed);
        }
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        // A dropped receiver means the caller gave up, which is not worth logging once per request.
        let _ = job.reply.send(outcome);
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
