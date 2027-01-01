//! The backend abstraction the dispatcher talks to.
//!
//! One enum covers every backend shape from the configuration, so the
//! dispatcher and both front-ends have exactly one thing to call.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use volucer_core::config::BackendConfig;
use volucer_fcgi::{Endpoint, Request, Response};

use crate::calls::MethodRegistry;
use crate::embedded::EmbeddedPool;
use crate::error::{Result, ServerError};
use crate::external_pool::ExternalSlots;
use crate::pair_state::{PairSideState, PairState};
use crate::pool::CgiPool;
use crate::upstream_pool::UpstreamSlots;
use crate::worker_pool::WorkerPool;
use volucer_core::config::PairSide;

/// How many idle connections to an external backend to hold open, **in total across both paths**.
///
/// Exactly one, which is not an arbitrary small number. `php-fpm` accepts a
/// connection *into a child* and then waits for the request on it, and a child
/// blocked in that read counts as **active** in php-fpm's own scoreboard — so
/// every connection parked there permanently removes one child from the set the
/// master is willing to dispatch to. Retaining more than one therefore costs
/// capacity in proportion to the cap, which is real and measurable: against a
/// 12-child pool, retaining 4 cost 7% of throughput at concurrency 32 (34,250 vs
/// 36,906 rps) and retaining 12 cost 26% (27,407 vs 36,906).
///
/// One is worth that single child, because the reconnect it saves is on the path
/// of *every* request: keeping a warm connection raised concurrency-1 throughput
/// from 2,986 to 3,598 rps, and cost nothing at concurrency 32 (36,497 vs 36,906,
/// inside the noise). More than one buys nothing further — 2 measured 3,578 at
/// concurrency 1, the same within noise as 1.
///
/// `nginx` retains *zero* upstream connections and reconnects for every request,
/// which is the correct default when the front-end is nginx and the connection is
/// a unix socket. volucer's front-end is not nginx, and the reconnect is
/// measurable, so one is kept.
///
/// **One in total, not one per mode.** The pool keeps two lists, because a
/// connection's mode is a property of the file description rather than of the
/// handle and cannot be changed back. That split is about *which* list a
/// connection may live in, not about how many may be parked: the cost above is
/// measured per **child**, and a deployment serving both the blocking and the
/// awaited path from one backend would park two children if each list kept its
/// own. Nothing asserts the combined total if the check is per list, so
/// [`ClientPool::retained`] counts both and [`ClientPool::release`] asks it.
const MAX_IDLE_CONNECTIONS: usize = 1;

/// Connections to one external backend, checked out per request.
///
/// One FastCGI connection carries one request at a time — it is a conversation,
/// and the codec has no request-id demultiplexer, so multiplexing is not an
/// option. A single connection therefore caps the whole backend at one request
/// at a time no matter how large its `pm.max_children` is, which is what
/// this type is the fix for: as many connections as
/// there are requests in flight, each reused when it comes back.
///
/// Connections are not limited *by volucer* unless [`ExternalConfig::max_connections`]
/// says so, because the number in flight is already bounded by the front-end's
/// connection limit and refusing to open a connection turns a busy backend into a
/// 503. The optional cap is back-pressure for a front-end that would otherwise
/// pile up faster than the pool can drain, not a declaration of the pool's size —
/// see `ExternalConfig` for why volucer does not try to discover that.
///
/// Only *retention* is capped unconditionally, at [`MAX_IDLE_CONNECTIONS`], which
/// see for why the number is one.
#[derive(Debug)]
pub struct ClientPool {
    endpoint: Endpoint,
    /// How long one request may take before volucer abandons it.
    ///
    /// Resolved at construction from `[backends.<n>].request_timeout_ms` — see
    /// [`ExternalConfig::request_timeout`], which refuses a zero rather than reading it as "no
    /// limit". **This backend needs it more than the other two, not less**: a `worker` or
    /// `spawn_cgi` slot that stops answering is eventually killed by the pool that owns it, and an
    /// `external` child belongs to `php-fpm`, so without a deadline here a hung request holds a
    /// connection, a permit and (on the awaited path) a runtime task for the life of the process.
    request_timeout: Duration,
    /// Warm connections, checked out by `acquire` and returned by `release`.
    idle: Mutex<Vec<volucer_fcgi::Client>>,
    /// Warm connections driven by a runtime, checked out by `acquire_async`.
    ///
    /// Separate from `idle` because the two are in different modes at the *file description* level:
    /// the awaited path needs `O_NONBLOCK` and no `SO_RCVTIMEO`, and neither can be undone for a
    /// socket a blocking read might touch. See [`ClientPool::acquire_async`].
    async_idle: Mutex<Vec<volucer_fcgi::AsyncClient>>,
    /// Connections parked across **both** lists, so [`MAX_IDLE_CONNECTIONS`] is a total.
    ///
    /// An atomic rather than `idle.len() + async_idle.len()` under one lock, because the two lists
    /// have to stay separate and there is no single lock that could answer the question without
    /// deadlocking against a release that already holds the other. Updated under the list's own lock
    /// and read without one, which is enough: the value only decides whether one more connection may
    /// be kept, and being off by one against a concurrent release is the same answer either way.
    ///
    /// **An `Arc`, so a blue/green pair shares one counter.** A pair is one backend, and two pools each
    /// parking a connection is two children of somebody else's `php-fpm` — exactly the doubling
    /// [`MAX_IDLE_CONNECTIONS`] was derived to prevent. Shared rather than per pool, because "one in
    /// total" has to stay true across a cut-over, when both sides have been active at least once.
    retained: Arc<AtomicUsize>,
    /// Requests in flight, when the operator asked for a ceiling.
    ///
    /// One counter for both paths, with a condvar for the blocking one and a `Notify` for the awaited
    /// one — see [`Limit`] for why a second counter would be a second limit rather than a detail.
    limit: Option<Arc<Limit>>,
}

impl ClientPool {
    /// A pool that shares its admission budget with another pool.
    ///
    /// **One budget for a pair, not one per side.** `max_connections` is a statement about the
    /// application — "no more than N requests inside php-fpm at once" — and two pools each holding N
    /// would double the number an operator wrote. The permit is taken from the shared `Limit` before a
    /// connection is chosen, so a request waiting for a slot on one side is counted against the other.
    pub(crate) fn with_shared_limit(
        endpoint: Endpoint,
        limit: Option<Arc<Limit>>,
        retained: Arc<AtomicUsize>,
        request_timeout: Duration,
    ) -> Self {
        ClientPool {
            endpoint,
            request_timeout,
            idle: Mutex::new(Vec::new()),
            async_idle: Mutex::new(Vec::new()),
            retained,
            limit,
        }
    }

    /// A pool with its own retention budget, for a caller that wants one pool and not a pair.
    ///
    /// **`ExternalSlots` is the only caller today**, and it uses `with_shared_limit` so both sides
    /// share one budget; this exists for a test that wants one side, and for the shape a future
    /// single-socket kind would use. Kept rather than inlined because the two `Arc`s it builds are
    /// exactly the pair of decisions a new call site must not get wrong silently.
    #[allow(dead_code)]
    pub(crate) fn new(
        endpoint: Endpoint,
        max_connections: Option<usize>,
        request_timeout: Duration,
    ) -> Self {
        Self::with_shared_limit(
            endpoint,
            max_connections.map(Limit::new),
            Arc::new(AtomicUsize::new(0)),
            request_timeout,
        )
    }

    fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// How many connections are parked warm right now, across both lists.
    ///
    /// The total [`MAX_IDLE_CONNECTIONS`] bounds. Exposed for the same reason [`Self::in_flight`] is
    /// — a test has to observe the number the constant is about, and "one per mode" and "one in
    /// total" are indistinguishable from a request's point of view: both serve every request, and
    /// only the number of children the backend has parked says which one happened.
    pub fn retained(&self) -> usize {
        self.retained.load(Ordering::Relaxed)
    }

    /// Whether another connection may be parked, given the ones already are.
    ///
    /// Consulted **after** the list's lock is taken and before a connection is pushed, so two
    /// releases cannot both decide there is room. See [`MAX_IDLE_CONNECTIONS`] for why the answer is
    /// a total rather than a count per list.
    fn may_retain(&self) -> bool {
        self.retained.load(Ordering::Relaxed) < MAX_IDLE_CONNECTIONS
    }

    /// The admission budget this pool holds, or `None` when it is uncapped.
    ///
    /// **Exists for one property**: that the two sides of a pair share one `Limit` rather than one
    /// each, which doubles the cap an operator wrote. That cannot be asserted from a duration — with
    /// two budgets the second request simply opens a second connection, so wall time is unchanged and
    /// the bug is invisible — which is the same reason `Backend::in_flight` is exposed.
    #[cfg(test)]
    pub(crate) fn limit_for_test(&self) -> Option<&Arc<Limit>> {
        self.limit.as_ref()
    }

    /// The retention budget this pool counts against, so a test can prove a pair shares one.
    ///
    /// The same argument as [`Self::limit_for_test`], for the *other* thing a pair must not double:
    /// two pools each parking a connection is two children of somebody else's `php-fpm`, and a report
    /// that read only the active side would hide it.
    #[cfg(test)]
    pub(crate) fn retained_for_test(&self) -> &Arc<AtomicUsize> {
        &self.retained
    }

    /// The deadline one request has, for a message that names the key rather than the socket.
    fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// How many requests are inside the `max_connections` cap right now, or `None` when the backend
    /// is uncapped or the count cannot be read without waiting.
    ///
    /// **The permit count, not the number of sockets.** A request waiting for admission is absent
    /// from it, which is exactly the distinction a "the two paths share one limit" test needs: two
    /// counters would each reach 1 and never 2.
    pub fn in_flight(&self) -> Option<usize> {
        self.limit.as_ref().and_then(|limit| limit.in_flight())
    }

    /// Take a connection, reusing a warm one when there is one.
    ///
    /// A connection taken from the pool is not proven alive: the backend may have
    /// closed it since it was returned, and there is no way to tell without
    /// sending something. `request_external` recovers from exactly that, so the
    /// pooled connection is handed out as-is rather than probed — a probe would
    /// cost the same round trip as the request it is trying to avoid.
    ///
    /// With a `max_connections` cap this waits for a permit first, and the returned
    /// [`BackendPermit`] gives it back. The permit is held for the whole request, including
    /// the reconnect a stale connection may need, because the cap is about how many requests
    /// the backend is asked to do at once — not about how many sockets happen to exist.
    pub(crate) fn acquire(
        &self,
        backend: &str,
    ) -> Result<(volucer_fcgi::Client, Option<BackendPermit>)> {
        let permit = match &self.limit {
            None => None,
            Some(limit) => Some(
                limit
                    .enter()
                    .map(|permit| BackendPermit { _permit: permit })?,
            ),
        };

        let pooled = {
            let mut idle = self
                .idle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let client = idle.pop();
            if client.is_some() {
                self.retained.fetch_sub(1, Ordering::Relaxed);
            }
            client
        };
        if let Some(client) = pooled {
            return Ok((client, permit));
        }

        volucer_fcgi::Client::connect(&self.endpoint, Some(self.request_timeout))
            .map(|client| (client, permit))
            .map_err(|source| ServerError::Worker {
                backend: backend.to_string(),
                source,
            })
    }

    /// Give a connection back, or drop it when it cannot serve another request.
    pub(crate) fn release(&self, client: volucer_fcgi::Client) {
        if !client.is_reusable() {
            // Dropping closes the socket, which is the correct end for a
            // connection the backend refused to keep. Checked before taking the
            // lock so a busy pool is not locked for a connection it will not keep.
            return;
        }

        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Both the room check and the increment happen under this list's lock, so a blocking and an
        // awaited release cannot both conclude there is room for their own connection.
        if idle.is_empty() && self.may_retain() {
            idle.push(client);
            self.retained.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Take a connection for an awaited request.
    ///
    /// **A separate list from `idle`, and it has to be.** Driving a socket from a runtime requires
    /// `O_NONBLOCK` and no `SO_RCVTIMEO`, and both are properties of the *file description* rather
    /// than of the handle — so a blocking `Client` adopted by the runtime could never be handed back
    /// to the blocking path. Keeping two pools is what makes each connection's mode a property of
    /// the list it lives in, instead of something a caller has to remember.
    ///
    /// The retention cap is the same constant, for the same measured reason.
    ///
    /// The place in the cap is taken with [`Limit::enter_async`] rather than on the condvar the
    /// blocking path uses. **Calling `enter` here would park a runtime thread**, which is the exact
    /// defect the `spawn_cgi` slot permits were given a second wake-up to avoid — and it is worse
    /// here, because a queued `external` request has no pool of its own to notice and no supervisor
    /// to kill anything.
    async fn acquire_async(
        &self,
        backend: &str,
    ) -> Result<(volucer_fcgi::AsyncClient, Option<BackendPermit>)> {
        let permit = match &self.limit {
            None => None,
            Some(limit) => Some(
                limit
                    .enter_async()
                    .await
                    .map(|permit| BackendPermit { _permit: permit })?,
            ),
        };

        let pooled = {
            let mut idle = self
                .async_idle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let client = idle.pop();
            if client.is_some() {
                self.retained.fetch_sub(1, Ordering::Relaxed);
            }
            client
        };
        if let Some(client) = pooled {
            return Ok((client, permit));
        }

        volucer_fcgi::AsyncClient::connect(&self.endpoint, Some(self.request_timeout))
            .await
            .map(|client| (client, permit))
            .map_err(|source| ServerError::Worker {
                backend: backend.to_string(),
                source,
            })
    }

    /// Give an awaited request's connection back, or drop it.
    fn release_async(&self, client: volucer_fcgi::AsyncClient) {
        if !client.is_reusable() {
            return;
        }
        let mut idle = self
            .async_idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The same total as the blocking half — see [`MAX_IDLE_CONNECTIONS`]. Taking this list's lock
        // before asking is what keeps a release from each path from both finding room.
        if idle.is_empty() && self.may_retain() {
            idle.push(client);
            self.retained.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Close every idle connection.
    ///
    /// **`&self`, not `&mut self`**, and that is what makes it reachable at all from a pair: the pool
    /// is inside an `Arc` held by both `ExternalSlots::pools` and the live `Swappable` target, so
    /// `Arc::get_mut` can never succeed and a `&mut` version would silently do nothing. Emptying the
    /// two idle lists needs the two mutexes and nothing else — no field of the pool moves.
    pub fn clear(&self) {
        self.idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // The awaited pool too. A connection driven by a runtime holds the same backend's child, so
        // closing only the blocking half would leave a request's worth of children parked.
        self.async_idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // Both emptied together, so the total is the truth rather than the sum of two histories.
        self.retained.store(0, Ordering::Relaxed);
    }
}

/// One request's claim on the backend's `max_connections` budget.
///
/// Held for the life of the request and dropped at the end of it, which is what returns the
/// permit — there is no `release` to forget to call.
#[derive(Debug)]
pub(crate) struct BackendPermit {
    _permit: LimitPermit,
}

/// A ceiling on how many requests reach one backend at once.
///
/// A counter with two wake-ups rather than an async semaphore, because **both paths share the one
/// count and they wait differently**. The blocking path has to *block* — that is its whole nature —
/// and the awaited path must not: parking a runtime thread is the defect this whole change exists to
/// remove, and the `spawn_cgi` pool's slot permits have the same two-way shape for the same reason.
/// [`Limit`], wrapped so a blue/green pair can build **one** budget and share it between two pools.
///
/// A newtype rather than exposing `Limit` itself, because the fields and the two wait mechanisms are
/// this module's business; what a pair needs is the ability to construct one budget and hand out clones
/// of it. The inner `Arc` stays private, and [`Self::shared`] is how a second pool gets the same budget.
#[derive(Debug)]
pub struct ConnectionLimit {
    inner: Arc<Limit>,
}

impl ConnectionLimit {
    /// One budget of `max` concurrent requests.
    ///
    /// `max` is `[backends.<n>].max_connections`, which validation refuses as `0` — so this is never
    /// built from a value that would admit nothing.
    pub fn new(max: usize) -> Self {
        ConnectionLimit {
            inner: Limit::new(max),
        }
    }

    /// A clone of the budget, for another pool or for a side that is being replaced.
    pub(crate) fn shared(&self) -> Arc<Limit> {
        Arc::clone(&self.inner)
    }
}

/// One counter, two ways to wait on it, and which one a caller uses is a property of the path it
/// took — never of the limit.
///
/// **One counter rather than one per kind, and that is a correctness requirement.** `max_connections`
/// is a statement about how many requests the backend sees at once; two counters would make a cap of
/// 1 admit one request of each kind simultaneously, which is two. It is also what
/// [`Backend::in_flight`] reads, so a test can prove the two paths contend rather than assert it from
/// a duration.
#[derive(Debug)]
pub(crate) struct Limit {
    state: Mutex<LimitState>,
    /// Blocking waiters. Signalled on every release, whether or not one is waiting.
    changed: Condvar,
    /// Awaited waiters. Signalled on every release for the same reason, and a signal nobody is
    /// waiting for is a lock-free no-op.
    released_async: tokio::sync::Notify,
}

#[derive(Debug)]
struct LimitState {
    in_flight: usize,
    max: usize,
}

impl Limit {
    fn new(max: usize) -> Arc<Self> {
        Arc::new(Limit {
            state: Mutex::new(LimitState { in_flight: 0, max }),
            changed: Condvar::new(),
            released_async: tokio::sync::Notify::new(),
        })
    }

    /// Wait until a request is under the cap, then count it.
    ///
    /// A poisoned lock is recovered rather than propagated: a panic in one request must not
    /// wedge every later one behind a condvar nobody will signal again.
    fn enter(self: &Arc<Self>) -> std::result::Result<LimitPermit, volucer_fcgi::FcgiError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.in_flight >= state.max {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.in_flight += 1;
        Ok(LimitPermit {
            limit: Arc::clone(self),
        })
    }

    /// [`Self::enter`], without parking the calling thread.
    ///
    /// **The awaited path used to call `enter`, which is a `Condvar::wait` inside an `async fn`.** A
    /// runtime worker that blocks in a condvar is not yielding — the task it was running stays on
    /// that thread and the driver cannot make progress on it — so with the cap reached, every queued
    /// awaited request parked a runtime thread, on a runtime sized at a handful. That is the same
    /// defect the `spawn_cgi` pool had, and it is why this method exists at all.
    ///
    /// The notification is registered **before** the check, so a release that lands between the two
    /// cannot be lost: `enable()` arms it and the loop re-tests after every wake. That ordering is
    /// load-bearing rather than stylistic — a request that missed the wake would wait for a release
    /// that has already happened, for the life of the process.
    async fn enter_async(
        self: &Arc<Self>,
    ) -> std::result::Result<LimitPermit, volucer_fcgi::FcgiError> {
        loop {
            let released = self.released_async.notified();
            tokio::pin!(released);
            released.as_mut().enable();

            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.in_flight < state.max {
                    state.in_flight += 1;
                    return Ok(LimitPermit {
                        limit: Arc::clone(self),
                    });
                }
            }

            released.await;
        }
    }

    /// How many requests are inside the cap right now.
    ///
    /// `try_lock`, because the only caller is a test asking whether a permit was taken, and a
    /// diagnostic that waited for the lock would be waiting for the request it is reporting on.
    /// `None` means "not knowable from here", which a caller treats as "not yet".
    fn in_flight(&self) -> Option<usize> {
        self.state.try_lock().ok().map(|state| state.in_flight)
    }
}

/// Releases its place on drop, which is the only way the budget comes back.
#[derive(Debug)]
struct LimitPermit {
    limit: Arc<Limit>,
}

impl Drop for LimitPermit {
    fn drop(&mut self) {
        let mut state = self
            .limit
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight -= 1;
        // Both signals for one release, so whichever kind of waiter is queued takes the place and
        // the other kind's signal finds nobody waiting. Outside the lock, so the woken request does
        // not immediately contend with the releaser for the value it was just told had changed.
        self.limit.changed.notify_one();
        self.limit.released_async.notify_one();
    }
}

/// Slot contention in a worker pool, gathered for the shutdown report.
///
/// Every worker pool accumulates what its slot mutexes cost, but a library has no
/// business deciding where that goes, so it is surfaced here and the *program*
/// prints it. A server that logs its own diagnostics is a server whose embedder
/// cannot; the CLI has one place to say it and this is the data for that place.
#[derive(Debug, Clone)]
pub struct Contention {
    pub backend: String,
    pub workers: usize,
    /// Requests this pool served. A request replayed on a second slot counts twice.
    pub served: u64,
    /// Mean time a request waited for a slot, in microseconds.
    ///
    /// **`None` when the pool is not measuring**, which is the default: the figures are
    /// read once, at shutdown, so a deployment that never looks must not pay two clock
    /// reads per request to produce them (see `WorkerPool::wait_us`). `None` and `Some(0)`
    /// are different answers — the first is "nothing was measured", the second is "the
    /// pool was not contended" — and reporting the first as the second would make a pool
    /// that was never instrumented look like a pool that was never busy.
    pub mean_us: Option<u64>,
    /// The wait only one request in a hundred exceeded, and the median, in microseconds.
    ///
    /// The pair is the point: a mean says how much waiting there was, and these say how it
    /// was spread. A pool whose p99 is far above its p50 is queueing unfairly - most
    /// requests are served at once and a few wait for whole requests - which a mean cannot
    /// show and which is exactly the shape of a latency tail.
    /// `None` for the same reason [`Self::mean_us`] is.
    pub p50_us: Option<u64>,
    pub p99_us: Option<u64>,
    /// The slot that took the most wait, and how much. `None` when not measuring.
    pub busiest: Option<usize>,
    pub busiest_us: Option<u64>,
    /// Worker-emitted samples this pool refused because its queue was full.
    ///
    /// **The only report of this that a deployment without `[status.metrics]` ever gets.** The counter in the
    /// registry is reachable only by a scrape, and a deployment that was never scraped is exactly the
    /// one whose queue could fill unnoticed — so the figure rides here, to be printed once at
    /// shutdown, rather than being left to a graph nobody was drawing.
    ///
    /// Zero on a healthy pool, which is why the line is only printed when something was lost.
    pub dropped_metrics: u64,
}

/// A backend, ready to serve requests.
#[derive(Debug)]
pub enum Backend {
    /// An already-running FastCGI server, reached over its socket.
    ///
    /// volucer does not manage this pool: systemd and the server itself do, including
    /// `pm.max_requests` and per-pool users. We only speak FastCGI to it. Nothing about the
    /// variant is PHP-specific — a WSGI or Rack server speaking FastCGI is the same shape, and
    /// only the two doc comments below name `php-fpm` because it is the common case.
    External {
        name: String,
        /// One pool per side, which side is answering, and the lever that moves it.
        ///
        /// **Boxed, and that is a size decision rather than a stylistic one**: a blue/green pair gave
        /// this variant two pools plus a `Swappable` target, which took it past `SpawnCgi`'s width and
        /// made `clippy::large_enum_variant` fire on the enum every other kind lives in — the same
        /// thing that boxed `BackendConfig::Upstream`. A box is one indirection on a value reached once
        /// per request, where every field of it is already behind an `Arc`.
        ///
        /// **An `Arc` inside**, because a relayed response outlives the request that opened it: the task
        /// pumping its body returns the connection to the pool after the last byte, so it needs a handle
        /// rather than a borrow. `ExternalSlots::active_pool` is that handle, and it is taken once per
        /// request so a concurrent cut-over cannot move it mid-exchange.
        slots: Box<ExternalSlots>,
    },
    /// A pool of FastCGI processes that volucer starts and supervises: `php-cgi`, or any
    /// command that serves FastCGI on the address it is given.
    ///
    /// The pool is boxed, and that is a measurement rather than a preference: inline it is the
    /// largest variant by a wide margin — `CgiPool` carries a `Vec<Mutex<Slot>>`, a
    /// `Vec<SlotPermits>`, a `BTreeMap` environment and a `LifecycleGuard`, which is a `HANDLE` on
    /// Windows and empty elsewhere. That last difference is why the box is not cosmetic: on Windows
    /// the variant is 304 bytes against `External`'s 96, and `clippy::large_enum_variant` fires
    /// there while a Linux CI run stays quiet. Boxing makes the size the same everywhere and drops
    /// the enum to `External`'s width. A `Backend` is reached through `&self` on the request path,
    /// so the box is one indirection on a path that then does a syscall.
    SpawnCgi {
        name: String,
        /// Behind an `Arc` for the same two reasons the box was: it keeps the enum narrow, and it lets
        /// the pool be published to [`PoolDirectory`](crate::PoolDirectory) weakly so `workers.list`,
        /// `workers.reset` and a sweep can reach its slots — which a `Box` owned by the enum could not
        /// offer without handing out a borrow of the dispatcher.
        pool: Arc<CgiPool>,
    },
    /// A pool of persistent PHP workers speaking volucer's own protocol.
    ///
    /// The application boots once and stays resident, so PHP does *not* reset
    /// state between requests — the application clears its own request scope.
    ///
    /// Behind an `Arc` because the call plane needs to *find* this pool later: `workers.reset` is answered
    /// by the very pool whose workers are asking, and the dispatcher keeps a [`Weak`](std::sync::Weak)
    /// handle to it rather than a strong one. The `Arc` is not about sharing — nothing else holds it —
    /// and everything above this line would work with the pool inline.
    ///
    /// **`attach` uses this variant too**, and shares it deliberately: from a request's point of view
    /// the two are the same thing — a persistent application, reached over the worker protocol, with a
    /// per-slot exchange — and the only difference is that volucer dialled rather than forked. A
    /// second variant would make every `match` above this line ask the same question twice and get
    /// two answers that had to be kept in agreement.
    Worker { name: String, pool: Arc<WorkerPool> },
    /// An HTTP origin volucer proxies to.
    ///
    /// The client is built in [`Backend::from_config`], because a CA that cannot be read is a
    /// startup failure rather than a 502 on the first request. It is cheap to clone — the pool,
    /// the connector and the configuration are behind `Arc` inside `hyper-util`'s `Client` — and
    /// it is `Send + Sync` without its body being `Sync`, so it fits the `&self` contract the
    /// dispatcher needs.
    Upstream {
        name: String,
        /// Every side this origin owns, and which one is answering now.
        ///
        /// Boxed, and that is a measurement rather than a preference: on Linux the unboxed client made
        /// this variant the largest in the enum and `clippy::large_enum_variant` fired — a warning that
        /// was **already** present before this variant grew a `supervisor` field, so the fix belongs
        /// here rather than in the new field. One indirection per request, and the thing behind it is a
        /// pool of connections where per-request cost is a syscall anyway.
        ///
        /// **The live target lives in here rather than on the enum**, because a cut-over has to move
        /// it while requests are in flight: a plain field would need `&mut self`, and the dispatcher is
        /// shared. `UpstreamSlots::target` is an `ArcSwap` read, so the request path is one atomic load
        /// and a flip never blocks it.
        slots: Box<UpstreamSlots>,
        /// How long the origin has to produce a response head, resolved from
        /// `request_timeout_ms`.
        ///
        /// Resolved at construction rather than read per request for the reason every other
        /// deadline in this tree is: the value cannot change without a restart, and turning a
        /// `Option<u64>` into a `Duration` on the request path would put arithmetic in front of a
        /// decision that is otherwise one field read.
        request_timeout: Option<std::time::Duration>,
        /// How long a response body may stall, resolved from `stream_idle_timeout_ms`.
        ///
        /// Separate from `request_timeout` because the two bound different things and a deployment
        /// routinely wants one without the other: an SSE stream needs no body deadline at all and
        /// still wants to fail fast against a wedged origin.
        stream_idle_timeout: Option<std::time::Duration>,
    },
    /// An interpreter loaded into this process as a native module.
    ///
    /// The only backend here that removes the transport hop: a request is handed to a shared library
    /// through a versioned C ABI and its answer comes back in memory.
    ///
    /// Behind an `Arc` for the same reason the two pool variants are: the request path takes a borrow and
    /// releases it, so N lanes really do run N requests at once. Holding a lock across a request instead
    /// would serialize the whole backend behind one mutex — measured, and it is why `shutdown` takes
    /// `&self` and does its own one-shot arbitration rather than needing exclusive access.
    Embedded {
        name: String,
        pool: Arc<EmbeddedPool>,
    },
    /// An NTS interpreter in a forked worker process: the `embedded_prefork` backend.
    EmbeddedPrefork {
        name: String,
        pool: Arc<EmbeddedPool>,
    },
}

/// A `reload` command for an `external` backend, re-exported from the shared module.
///
/// `external` was its only user when the type was written; an `upstream` side now names the same key,
/// and both need the same drain-and-bound discipline. Re-exported rather than renamed so every call
/// site and doc link that says `ExternalReload` still resolves.
pub use crate::reload_command::ExternalReload;

/// The body an inbound HTTP request carries on its way to an origin.
///
/// `hyper::body::Incoming`, boxed by the listener. Boxed rather than generic because a `Backend`
/// is one type for every configured backend, and making the *dispatcher* generic over a body type
/// to accommodate this one arm would drag the type parameter through every CGI call site that has
/// nothing to do with it.
///
/// The error is `io::Error` because that is what the listener already produces for a body it
/// failed to read — see `volucer_http::UnsyncBoxBody`, which the front-end builds for exactly this
/// parameter.
pub type UpstreamBody = volucer_upstream::UpstreamBody;

impl Backend {
    /// Build a backend from its configuration.
    ///
    /// A worker backend's workers may call nothing: this is [`Backend::from_config_with`] and a
    /// `None` registry, which is what a backend whose configuration names no `services` gets.
    pub fn from_config(name: &str, config: &BackendConfig) -> Result<Self> {
        Self::from_config_with(name, config, None)
    }

    /// Build a backend from its configuration, resolving relative paths against the configuration's own
    /// directory.
    ///
    /// A second entry point rather than an added parameter on [`Self::from_config_with`], for the reason
    /// the dispatcher's own `from_config_in` gives: the parameter has one production caller and dozens of
    /// test callers, and a `Path::new("")` written into sixty tests is how a test comes to assert that a
    /// module lives in the process's working directory.
    ///
    /// # Errors
    ///
    /// As [`Self::from_config_with`], plus everything an `embedded_language` backend can fail at while
    /// loading its module and starting its interpreter.
    pub fn from_config_in(
        name: &str,
        config: &BackendConfig,
        config_dir: &std::path::Path,
    ) -> Result<Self> {
        Self::from_config_full(name, config, None, config_dir)
    }

    /// Whether this backend's pool is keeping its idle workers alive.
    ///
    /// `false` for every backend that is not a worker pool, and for a pool with no `idle_ping_ms`,
    /// one whose workers did not advertise the capability, or one whose keepalive switched itself
    /// off after a failed probe. One answer for all of them, because the question an operator is
    /// asking is "is anything pinging my workers", and the startup and failure log lines say which
    /// case it is.
    pub fn keepalive_running(&self) -> bool {
        match self {
            Backend::Worker { pool, .. } => pool.keepalive_running(),
            _ => false,
        }
    }

    /// Build a backend from its configuration, with a method registry for its workers if it is a pool.
    ///
    /// `registry` is ignored for the kinds that have no channel to install a handler on, and is
    /// passed to the pool for the one that does — the pool installs it on every worker's channel before
    /// that worker's handshake, and again on every replacement.
    pub fn from_config_with(
        name: &str,
        config: &BackendConfig,
        registry: Option<Arc<MethodRegistry>>,
    ) -> Result<Self> {
        Self::from_config_full(name, config, registry, std::path::Path::new(""))
    }

    pub fn from_config_full(
        name: &str,
        config: &BackendConfig,
        registry: Option<Arc<MethodRegistry>>,
        config_dir: &std::path::Path,
    ) -> Result<Self> {
        Self::from_config_with_engine(name, config, registry, config_dir, None)
    }

    /// [`Self::from_config_full`], optionally over an already-started shared engine.
    ///
    /// The dispatcher starts one [`crate::embedded::Engine`] per `[modules.<name>]` and hands the
    /// same handle to every `embedded_language` backend referencing it; each backend still gets its
    /// own lane pool here.
    pub(crate) fn from_config_with_engine(
        name: &str,
        config: &BackendConfig,
        registry: Option<Arc<MethodRegistry>>,
        config_dir: &std::path::Path,
        embedded_engine: Option<Arc<crate::embedded::Engine>>,
    ) -> Result<Self> {
        match config {
            BackendConfig::External(external) => Ok(Backend::External {
                name: name.to_string(),
                // **Every side's pool is built here**, and a socket that cannot parse is a startup
                // failure rather than a 502 on the first request — the rule `ClientPool::new` followed
                // for the single-socket shape, now inside `ExternalSlots::start`. `Config::validate`
                // refuses one too, but a `Backend` can be built from a configuration that never went
                // through it.
                slots: Box::new(ExternalSlots::start(name, external)?),
            }),
            BackendConfig::SpawnCgi(cgi) => {
                let pool = Arc::new(CgiPool::start(name, cgi)?);
                // The janitor reaps a drained generation on a quiet host, where no request arrives to
                // notice it — see `CgiPool::watch`.
                pool.watch();
                Ok(Backend::SpawnCgi {
                    name: name.to_string(),
                    pool,
                })
            }
            BackendConfig::Worker(worker) => Ok(Backend::Worker {
                name: name.to_string(),
                pool: crate::worker_pool::shared(WorkerPool::start_with(name, worker, registry)?),
            }),
            BackendConfig::Attach(attach) => Ok(Backend::Worker {
                name: name.to_string(),
                pool: crate::worker_pool::shared(WorkerPool::start_attached(
                    name, attach, registry,
                )?),
            }),
            BackendConfig::Upstream(upstream) => {
                // **Every side is built here, and the active one is started last.** Validated rather
                // than accepted on faith: `Config::validate` refuses a bad origin, but a `Backend` can
                // be built from a `BackendConfig` that never went through it, and an origin that
                // cannot parse would otherwise become a 502 on every request for a reason the log does
                // not name. `UpstreamSlots::start` also builds one client per side, so a CA that
                // cannot be read is a startup failure rather than a 502 on the first request — the
                // same rule `ClientPool::new` follows for a php-fpm socket.
                //
                // Pooled, and that is the default because an HTTP origin expects `keep-alive`:
                // reconnecting per request throws away a handshake the origin has already paid for.
                // Measured on a hello-world page with 12 Fastify origins, 73,476 rps pooled against
                // 18,073 with pooling off. `idle_timeout = 0` restores the dial-per-request behaviour
                // for an origin that closes connections itself.
                let slots = Box::new(UpstreamSlots::start(name, upstream)?);
                Ok(Backend::Upstream {
                    name: name.to_string(),
                    slots,
                    request_timeout: upstream.request_timeout(),
                    stream_idle_timeout: upstream.stream_idle_timeout(),
                })
            }
            BackendConfig::EmbeddedLanguage(embedded) => {
                let pool = match embedded_engine {
                    Some(engine) => {
                        EmbeddedPool::start_with_engine(name, embedded, config_dir, engine)?
                    }
                    None => EmbeddedPool::start(name, embedded, config_dir)?,
                };
                Ok(Backend::Embedded {
                    name: name.to_string(),
                    pool: Arc::new(pool),
                })
            }
            BackendConfig::EmbeddedPrefork(_) => Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason:
                    "embedded_prefork starts its engine in the manager and builds this backend \
                         in each forked worker; it cannot be constructed in a process that did not \
                         fork"
                        .to_string(),
            }),
        }
    }

    /// Build a prefork backend in a worker that inherited its engine from the manager.
    pub fn from_prefork_in(
        name: &str,
        config: &volucer_core::config::EmbeddedPreforkConfig,
        settings: volucer_core::config::EngineSettings<'_>,
        config_dir: &std::path::Path,
    ) -> Result<Self> {
        Ok(Backend::EmbeddedPrefork {
            name: name.to_string(),
            pool: Arc::new(EmbeddedPool::start_prefork(
                name, config, settings, config_dir,
            )?),
        })
    }

    /// Install the runtime a prefork `worker` pool drives while PHP waits in `take_request`.
    ///
    /// A no-op for every other backend: only a forked worker pool has an inline reactor, and it is
    /// the worker's own main thread that will drive it.
    pub fn install_inline_reactor(
        &self,
        runtime: Arc<tokio::runtime::Runtime>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<(), String> {
        match self {
            Backend::EmbeddedPrefork { pool, .. } => pool.install_inline_reactor(runtime, stop),
            _ => Ok(()),
        }
    }

    /// Run a prefork backend's resident worker loop on this thread.
    ///
    /// `Ok(())` for a backend that is not a prefork pool, which is what lets the caller use one
    /// method for the whole configuration rather than probing for one.
    pub fn run_prefork_worker(&self) -> Result<()> {
        match self {
            Backend::EmbeddedPrefork { pool, .. } => pool.run_prefork_worker(),
            _ => Ok(()),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Backend::External { name, .. }
            | Backend::SpawnCgi { name, .. }
            | Backend::Worker { name, .. }
            | Backend::Upstream { name, .. }
            | Backend::Embedded { name, .. }
            | Backend::EmbeddedPrefork { name, .. } => name,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Backend::External { .. } => "external",
            Backend::SpawnCgi { .. } => "spawn_cgi",
            Backend::Worker { .. } => "worker",
            Backend::Upstream { .. } => "upstream",
            Backend::Embedded { .. } => "embedded_language",
            Backend::EmbeddedPrefork { .. } => "embedded_prefork",
        }
    }

    /// How many lanes this backend still has, for an embedded one; `None` for every other kind.
    ///
    /// Exposed on the backend rather than only on the pool because a test and a status reader both hold
    /// a `Backend`, and neither should have to match on the variant to ask a question this backend asks
    /// itself.
    #[must_use]
    pub fn embedded_lanes_live(&self) -> Option<usize> {
        match self {
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                Some(pool.lanes_live())
            }
            _ => None,
        }
    }

    /// How many lanes an embedded backend has lost to a loop that ended, replacement included.
    ///
    /// Non-zero on a healthy pool is normal in worker mode — a lane that drains or bails out is replaced,
    /// and this is the record of it. What it must not do is keep climbing while `embedded_lanes_live`
    /// stays below the configured count, which is a pool that cannot rebuild a lane.
    #[must_use]
    pub fn embedded_lanes_lost(&self) -> Option<usize> {
        match self {
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                Some(pool.lanes_lost())
            }
            _ => None,
        }
    }

    /// Which interpreter an embedded backend is actually running, for a status reader.
    ///
    /// `None` for every other kind. This is the module's *own* answer, not the configuration's: the
    /// `expect_*` keys state what was asked for, and this states what answered. A reader that shows
    /// both can tell a package swapped underneath a configuration from a configuration that never
    /// named one, which is the difference between a rollback and a mistake.
    #[must_use]
    pub fn embedded_identity(&self) -> Option<&volucer_module::Identified> {
        match self {
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                Some(pool.identity())
            }
            _ => None,
        }
    }

    /// Whether this backend runs the application rather than interpreting a path.
    ///
    /// A worker is told the request's `script_filename` but does not switch file on it:
    /// it routes on `REQUEST_URI`, and the path is metadata. That is what makes a route
    /// to a worker able to skip resolving the path to a script at all.
    ///
    /// An embedded backend in `worker` mode is the same: its entrypoint is fixed by the configuration,
    /// so the request's path selects a route rather than a file. In `per_request` mode it is not — there
    /// the path *is* the script, and `scripts`/`try_files` resolution applies exactly as it does for
    /// `php-fpm`.
    pub fn is_worker(&self) -> bool {
        match self {
            Backend::Worker { .. } => true,
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.is_application_scoped()
            }
            _ => false,
        }
    }

    /// Whether this backend reads the path as a file to execute.
    ///
    /// The question the route table's `stat` turns on, and the reason it is not `!is_worker()`: an
    /// upstream does not interpret the path either, for a different reason — it is an HTTP peer
    /// that routes on the URL itself, so volucer stat-ing the path first would check a file the
    /// origin never reads. See [`BackendConfig::interprets_path`], which is where the rule and its
    /// reasoning live; this is the same answer for the built backend.
    pub fn interprets_path(&self) -> bool {
        match self {
            Backend::External { .. } | Backend::SpawnCgi { .. } => true,
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                !pool.is_application_scoped()
            }
            Backend::Worker { .. } | Backend::Upstream { .. } => false,
        }
    }

    /// Whether this backend resets state between requests.
    ///
    /// **Only meaningful for the CGI-shaped kinds.** An upstream is somebody else's runtime
    /// and this cannot answer for it — which is why it is not the question the front-end asks.
    /// [`BackendConfig::request_scope`] owns the three-answer version and the text `check` prints;
    /// this is the two-answer version, kept for the callers that genuinely mean "is this a
    /// per-request process".
    ///
    /// Both FastCGI shapes answer `true`: `php-fpm` resets through PHP's SAPI and a `spawn_cgi`
    /// slot through whatever the configured command is. Which mechanism it is has no bearing on
    /// the answer.
    ///
    /// **An embedded backend answers from its mode**, and that is not a detail: in `worker` mode the
    /// entrypoint is resident and the application clears its own request state, so answering `true`
    /// would tell a caller that state is reset for it when it is not — the one answer here that could
    /// cause a data leak rather than a misreport.
    pub fn resets_per_request(&self) -> bool {
        match self {
            Backend::External { .. } | Backend::SpawnCgi { .. } => true,
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                !pool.is_application_scoped()
            }
            Backend::Worker { .. } | Backend::Upstream { .. } => false,
        }
    }

    /// Send a request to this backend.
    ///
    /// `&self`: a backend is shared between the two front-ends and across
    /// request threads, so it must not need exclusive access. Each pool does its
    /// own synchronisation, and only around the work that actually needs it.
    ///
    /// **Takes the request by value**, so the embedded pool can move it into its job queue instead of
    /// cloning it. The clone was measured at 40 allocations and 1,225 ns for a twenty-entry request;
    /// the arms that cannot take ownership (`external` and `spawn_cgi` both write to a socket or a pipe
    /// and only borrow) are handed `&request`, which costs a reborrow and nothing else.
    pub fn request(&self, request: Request) -> Result<Response> {
        match self {
            Backend::External { .. } => self.request_external(&request),
            Backend::SpawnCgi { pool, .. } => pool.request(&request),
            Backend::Worker { pool, .. } => pool.request(&request),
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.request(request)
            }
            Backend::Upstream { name, .. } => Err(ServerError::WrongProtocol {
                backend: name.clone(),
            }),
        }
    }

    /// [`Backend::request`], without parking the calling thread while the worker thinks.
    ///
    /// **Takes the request by value.** The embedded pool's job queue owns it, and cloning one costs 40
    /// allocations and 1,225 ns for a twenty-entry request — the largest single stage of host work around
    /// the interpreter. The caller is the dispatcher, which built the request and has nothing left to read
    /// from it, so the move is free. The arms that cannot take ownership (a socket client and a pipe write
    /// both borrow) get `&request`, which is what they always had.
    pub async fn request_async(&self, request: Request) -> Result<Response> {
        match self {
            Backend::Worker { pool, .. } => pool.request_async(&request).await,
            // An embedded interpreter serves through `&self` without parking a runtime thread: the
            // exchange crosses to the blocking pool inside the embedded backend, which is the same
            // boundary the CGI kinds cross and for the same reason — the call blocks on a condvar and
            // then inside the interpreter, and neither has an `async` form.
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.request_async(request).await
            }
            // `external` is awaited too. It used to fall through to `request` on the grounds that
            // `volucer-fcgi` had no `async fn` — which was true, and cost a blocking-pool thread
            // per in-flight request: measured at 185 threads against nginx's 5 at concurrency 100,
            // and 78.9 us of front-end CPU per request against 46.3 for the awaited worker path.
            // `volucer_fcgi::AsyncClient` is that `async fn`.
            Backend::External { name, slots } => {
                let pool = slots.active_pool();
                Self::external_async(name, &pool, &request).await
            }
            // **`spawn_cgi` is awaited too, and it took a change to the slot lifecycle rather than to
            // a socket.** Its permit used to be taken with a `Condvar`, which parks whichever thread
            // asked — a runtime thread, on this path, twelve of which is the whole runtime. That one
            // count now has a second way to wait on it (`tokio::sync::Notify`) used when the request
            // is awaited, and the pool drives the connections it already owned from a runtime of its
            // own, so the same request is answered without parking anything. See
            // `CgiPool::request_async` and `CgiPool::drives_connections`.
            //
            // The guard is not enough on its own: `request_async` is unix-only, because a Windows slot
            // address may be a named pipe, which no runtime can drive. On that platform the `other`
            // arm answers it and `drives_connections` is `false`, so both statements are true and the
            // blocking path is the one that runs.
            #[cfg(unix)]
            Backend::SpawnCgi { pool, .. } if pool.drives_connections() => {
                pool.request_async(&request).await
            }
            other => other.request(request),
        }
    }

    /// Ask an `external` backend for a response, across an `await`.
    ///
    /// The same sequence as [`Backend::request_external`] — take a connection, send, retry once on a
    /// reused connection the backend closed, give it back — with the socket driven by the runtime
    /// instead of a parked thread. The retry rule is identical because it is a property of the
    /// backend (php-fpm closes idle connections), not of the transport.
    ///
    /// # The deadline is enforced here, by `tokio::time::timeout`
    ///
    /// **It has to be, because this path has no socket timeout at all.** The blocking client's
    /// deadline is its `SO_RCVTIMEO`, set by `Endpoint::connect`; `prepare_for_async` *clears* it,
    /// since a pending `epoll` operation against a receive timeout is documented to panic. So
    /// `request_timeout` reaches this function as a connect budget and a number to quote in the
    /// error, and without the wrapper a backend that accepts the request and never answers would
    /// hold this future — and the `max_connections` permit — for ever, shrinking the pool one
    /// request at a time until nothing is admitted. `volucer_fcgi::AsyncClient::connect`'s own doc
    /// says as much: *"reads are bounded by the caller's own deadline"*, and before this existed
    /// there was no caller deadline on this backend to bound them with.
    ///
    /// Nothing is retried after an expiry: a timed-out request has already been waited for once,
    /// and spending a second budget on a server that is plainly not answering is what
    /// [`is_deadline_expired`] exists to prevent.
    async fn external_async(name: &str, pool: &ClientPool, request: &Request) -> Result<Response> {
        let timeout = pool.request_timeout();
        let (mut client, _permit) = pool.acquire_async(name).await?;
        let reused = client.is_reusable();

        for attempt in 0..2 {
            match tokio::time::timeout(timeout, client.request(request)).await {
                Ok(Ok(response)) => {
                    pool.release_async(client);
                    return Ok(response);
                }
                // **The connection is not returned after an expiry.** It is mid-exchange with a
                // server that did not answer, so the pool must not find it in `async_idle`: it is
                // dropped with `client`, which closes the socket and hands the child back.
                Ok(Err(source))
                    if reused
                        && attempt == 0
                        && is_transport_error(&source)
                        && request_is_idempotent(request)
                        && !is_deadline_expired(&source) =>
                {
                    tracing::debug!(
                        backend = %name,
                        "the backend closed a reused connection; reconnecting"
                    );
                    client = volucer_fcgi::AsyncClient::connect(pool.endpoint(), Some(timeout))
                        .await
                        .map_err(|source| ServerError::Worker {
                            backend: name.to_string(),
                            source,
                        })?;
                }
                Ok(Err(source)) => return Err(deadline_or_worker(name, timeout, source)),
                Err(_) => return Err(deadline_expired(name, timeout)),
            }
        }

        Err(ServerError::Worker {
            backend: name.to_string(),
            source: volucer_fcgi::FcgiError::IncompleteResponse {
                request_id: volucer_fcgi::REQUEST_ID,
                complete: false,
            },
        })
    }

    /// [`Backend::request_relayed`], without parking the calling thread while the worker thinks.
    ///
    /// A worker answers this way; everything else is answered by the synchronous relayed path, which
    /// is correct for a CGI process (its body is relayed by a thread this crate owns either way) and
    /// for an upstream (there is nothing to relay — it is already an HTTP response).
    pub async fn request_relayed_async(
        &self,
        request: Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self {
            Backend::Worker { pool, .. } => pool.request_relayed_async(&request, relay).await,
            Backend::External { name, slots } => {
                let pool = slots.active_pool();
                Self::external_relayed_async(name, &pool, &request, buffer, relay).await
            }
            // **A `spawn_cgi` slot is awaited too, when its own address is one a runtime can drive.**
            // It is a change to the slot lifecycle rather than to a socket — the permit used to be
            // taken with a `Condvar` that parks whichever thread asked — so one admission count now
            // has a `Notify` for awaited requests as well; see `CgiPool::request_relayed_async`.
            //
            // The `false` arm is a Windows named-pipe slot, which no runtime can register. It keeps
            // the blocking path, and that is a correctness fallback rather than a performance one.
            #[cfg(unix)]
            Backend::SpawnCgi { pool, .. } if pool.drives_connections() => {
                pool.request_relayed_async(&request, buffer, relay).await
            }
            // **The embedded backend is awaited too, and this arm is a fix rather than a new
            // capability.** Without it this fell through to `request_relayed` below, which is
            // synchronous — so every embedded request parked a `tokio` runtime worker for its whole
            // duration. The front-end's `answers_asynchronously` gate said `true` for this kind, the
            // request was therefore routed into the async branch, and it then blocked on a condvar
            // inside it.
            //
            // The shape that gave it away: with `lanes = 6` and ~35 µs per request, throughput tracked
            // the runtime's thread count and nothing else — 9.3k rps at `[server] threads = 2`, 16.0k at
            // 4, 24.7k at 8, 27.5k at 12, with the lane count fixed. A backend that is genuinely
            // asynchronous cannot care how many runtime threads exist.
            //
            // A module's answer is already whole — the ABI hands back one body buffer — so there is
            // nothing to relay and `Buffered` is the honest shape, which is what `request_relayed`
            // answered for this kind before. Only *where it waits* changes.
            //
            // This is the arm the HTTP front-end's hot path reaches, which is why the request is
            // *moved* into it: the clone it used to take here was the whole of the 40-allocation,
            // 1,225 ns hand-in cost.
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.request_relayed_async(request, relay).await
            }
            other => other.request_relayed(&request, buffer, relay),
        }
    }

    /// Ask this backend for a response to a request whose body is still arriving.
    ///
    /// Only a worker pool can take one. A CGI process cannot: its environment declares the body's
    /// length in `CONTENT_LENGTH` before `STDIN` is written, and the process will not read a byte
    /// until it has it. An `upstream` never reaches here because the front-end streams to an origin
    /// on its own path, before any of this is asked.
    pub fn request_streaming(
        &self,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> Result<Response> {
        match self {
            Backend::Worker { pool, .. } => pool.request_streaming(request, chunks),
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.request_streaming(request.clone(), chunks)
            }
            Backend::External { name, .. } | Backend::SpawnCgi { name, .. } => {
                Err(ServerError::WrongProtocol {
                    backend: name.clone(),
                })
            }
            Backend::Upstream { name, .. } => Err(ServerError::WrongProtocol {
                backend: name.clone(),
            }),
        }
    }

    /// Whether this backend accepts a request body whose length it is not told.
    pub fn streams_request_bodies(&self) -> bool {
        match self {
            Backend::Worker { pool, .. } => pool.streams_request_bodies(),
            // A CGI process needs `CONTENT_LENGTH` before it reads `STDIN`, so there is no way to
            // hand it a body of unknown length. `false` is not a limitation being reported, it is
            // the protocol.
            Backend::External { .. } | Backend::SpawnCgi { .. } => false,
            // An origin is streamed to on its own path, never through this question.
            Backend::Upstream { .. } => false,
            // A module that exports the streaming surface pulls request bodies in chunks; one that
            // does not keeps the buffered path.
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.streams_request_bodies()
            }
        }
    }

    /// Ask this backend for a response, relaying the body when it does not fit in `buffer`.
    ///
    /// **All three CGI-shaped kinds relay; an upstream says so by returning a whole response.** A
    /// worker's answer is framed by volucer's own protocol, and since `flags::STREAMED` exists the
    /// worker itself decides whether to stream — so this asks for a stream and answers `Buffered`
    /// when the worker measured its response or the policy refuses to relay it. An upstream already
    /// streams and needs nothing here, so `Buffered` from it is the honest answer rather than a
    /// missing feature.
    pub fn request_relayed(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        match self {
            Backend::SpawnCgi { pool, .. } => pool.request_relayed(request, buffer, relay),
            Backend::External { name, slots } => {
                let pool = slots.active_pool();
                Self::external_relayed(name, &pool, request, buffer, relay)
            }
            Backend::Worker { pool, .. } => pool.request_relayed(request, relay),
            Backend::Upstream { .. } => self
                .request(request.clone())
                .map(crate::pool::Delivery::Buffered),
            // A module's answer is already whole: the ABI hands back one body buffer, so there is
            // nothing left to relay. `Buffered` is the honest answer rather than a missing feature —
            // the same one an upstream gives for the opposite reason (it has already streamed).
            //
            // A *clone* rather than a move, and this is the one place in the synchronous relayed path
            // where a copy is unavoidable: `request_relayed` borrows the request, so the caller keeps
            // it and the backend needs an owned one. The HTTP front-end does not come through here —
            // it uses `request_relayed_async`, which moves.
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                pool.request_relayed(request.clone(), relay)
            }
        }
    }

    /// Whether this backend is the kind a gRPC call can be delivered to.
    ///
    /// **Only a `worker` (or an `attach`, which is a worker reached differently) answers.** The
    /// other three kinds are not gRPC handlers for three different reasons rather than one: an
    /// `external` or `spawn_cgi` backend is a CGI process with no channel the server could hand
    /// method bytes to and a request scope that resets underneath it, and an `upstream` speaks gRPC
    /// itself — it is tier A, and the server is a proxy for it rather than its handler.
    ///
    /// This is only half the question. *Which* services are granted is a reloadable answer and lives
    /// in the configuration generation a request is served under, not in the backend — see
    /// `volucer_watch::Reloaded::grpc_grants`. Keeping the two apart is what makes a grant
    /// changeable without rebuilding a pool, because nothing here is a property of a running process.
    pub fn accepts_grpc(&self) -> bool {
        matches!(self, Backend::Worker { .. })
    }

    /// Whether this backend can serve a request right now.    ///
    /// **False for a worker pool with no free slot, and true for everything else**, which is the
    /// asymmetry a readiness probe needs rather than a general statement about health. A pool whose
    /// workers are all busy is ready in the sense that matters — it will answer, possibly after a
    /// wait — while a pool whose workers are still handshaking will not answer at all. The
    /// distinction is drawn by the pool itself; see [`WorkerPool::is_ready`].
    ///
    /// The three CGI-shaped kinds that are not worker pools answer `true` unconditionally, because
    /// volucer does not own their boot: an `external` server is already running and supervised by
    /// systemd, and a `spawn_cgi` pool's processes are up before the pool is built — the
    /// constructor waits for the port. A server that made a readiness probe wait for a process it did
    /// not start would be reporting on somebody else's runtime.
    pub fn is_ready(&self) -> bool {
        match self {
            Backend::Worker { pool, .. } => pool.is_ready(),
            // **Not unconditionally true, unlike the CGI kinds**, and the difference is worth the arm:
            // the lanes are started by the pool's constructor and every one of them reports its
            // registration before `start` returns, so a constructed pool is ready — but a pool that has
            // been shut down is not, and this server can reach that state when a backend is drained.
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                !pool.is_stopped()
            }
            Backend::External { .. } | Backend::SpawnCgi { .. } | Backend::Upstream { .. } => true,
        }
    }

    /// Why this backend cannot serve yet, or `None` when it can.
    pub fn readiness_reason(&self) -> Option<String> {
        match self {
            Backend::Worker { name, pool } if !pool.is_ready() => Some(format!(
                "{name}: {} of {} workers ready",
                pool.free_slots(),
                pool.len()
            )),
            _ => None,
        }
    }

    /// Publish this backend's gauges, when it has any to publish.
    ///
    /// Only a worker pool has numbers worth graphing: an `external` pool is somebody else's to
    /// report on, and a `spawn_cgi` pool has no per-worker telemetry because a FastCGI process has
    /// no channel
    /// to send any. A backend that published zeroes for those would make `rr_http_total_workers`
    /// claim a number nobody counted.
    pub fn publish_metrics(&self, registry: &volucer_metrics::Registry) {
        match self {
            Backend::Worker { pool, .. } => pool.publish_metrics(registry),
            // An interpreter's own numbers are worth graphing and are the one thing this backend can
            // report that nothing else can: how many lanes exist, and how many requests the module
            // itself refused. Both are per-process, which is exactly what a gauge is for.
            Backend::Embedded { name, pool } | Backend::EmbeddedPrefork { name, pool } => {
                registry.gauge_set(
                    "rr_http_embedded_lanes",
                    &[("backend", name.as_str())],
                    pool.lanes() as f64,
                );
                // The promise and the fact, as two gauges rather than one: a pool that lost a lane and
                // could not replace it would otherwise look healthy on the only lane gauge there is.
                registry.gauge_set(
                    "rr_http_embedded_lanes_live",
                    &[("backend", name.as_str())],
                    pool.lanes_live() as f64,
                );
                // A cumulative total from the pool, so it is set rather than added: adding it on
                // every scrape would multiply it by the number of scrapes.
                registry.counter_set(
                    "rr_http_embedded_refused_total",
                    &[("backend", name.as_str())],
                    pool.refused() as u64,
                );
                // The module's identity, as a label rather than as a set of gauges: a version is not a
                // number to chart, it is the fact that explains why every other number on this backend
                // has the shape it does. Two labels rather than one joined string, so a query can select
                // by version without parsing.
                let identity = pool.identity();
                registry.gauge_set(
                    "rr_http_embedded_module_api",
                    &[
                        ("backend", name.as_str()),
                        ("language", identity.language.as_str()),
                        ("version", identity.version.as_str()),
                    ],
                    f64::from(identity.module_api),
                );
            }
            Backend::External { .. } | Backend::SpawnCgi { .. } | Backend::Upstream { .. } => {}
        }
    }

    /// Replace the processes that run this backend's application, where that is possible without
    /// dropping a request.
    ///
    /// The one implementation of a rolling restart's *per-backend* half, so that a `SIGUSR2`, a
    /// `workers.restart` call and the `volucer workers restart` command cannot disagree about what
    /// a sweep is. What differs between the four kinds is genuinely different, and is stated here
    /// rather than left for a caller to discover:
    ///
    /// | Kind | What a sweep does |
    /// |---|---|
    /// | `worker` / `attach` | each idle slot is respawned in place; `attach` is refused as unmanaged |
    /// | `spawn_cgi` | each idle slot's process is replaced on its own address |
    /// | `external` (`php-fpm`) | nothing — reported as unmanaged, with the reason |
    /// | `upstream` | the origin is restarted if volucer supervises it; in-flight requests are lost |
    ///
    /// The `upstream` arm is the one that is not a slot sweep and does not pretend to be: an HTTP
    /// origin has no slots, so there is no idle state to wait for, and the report says one process
    /// was replaced rather than inventing a slot index. An origin volucer does not supervise is
    /// unmanaged like `php-fpm` — the process is somebody else's, which is the default shape of an
    /// `upstream`.
    pub fn respawn_idle(&self) -> crate::respawn::RespawnReport {
        self.respawn_idle_selected(&crate::RespawnSelector::all())
    }

    /// The sweep, restricted to the slots a selector names.
    ///
    /// Every arm applies the selector to **itself**, by name, so a sweep of `app.3` produces a report
    /// for `app` alone: an unmanaged backend nobody asked about must not appear in the answer, or a
    /// targeted roll would read as incomplete because `php-fpm` owns a pool it was never asked to
    /// touch. The per-kind behaviour is [`Self::respawn_idle`]'s, unchanged.
    pub fn respawn_idle_selected(
        &self,
        selector: &crate::respawn::RespawnSelector,
    ) -> crate::respawn::RespawnReport {
        let name = self.name();
        if !selector.selects(name, None) {
            return crate::respawn::RespawnReport::new(name.to_string());
        }
        match self {
            Backend::Worker { pool, .. } => pool.respawn_idle_selected(selector),
            Backend::SpawnCgi { pool, .. } => pool.respawn_idle_selected(selector),
            // There is no process to replace and no lane to recycle: a lane is a thread in this process,
            // and the *application* is a script that is read again on the next request — so a roll of an
            // embedded interpreter is already done by the time it is asked for. Reported as unmanaged
            // rather than as a silent success, with the sentence that says why, because an operator
            // running a deploy expecting a drain should be told there is nothing here that drains.
            Backend::Embedded { name, .. } | Backend::EmbeddedPrefork { name, .. } => {
                crate::respawn::RespawnReport::unmanaged_by(
                    name.clone(),
                    0,
                    "this backend runs the interpreter inside volucer's own process, so there is no \
                     process to replace and its lanes recycle a request at a time; a code change is picked \
                     up by the next request that reads the script"
                        .to_string(),
                )
            }
            Backend::External { name, slots } => {
                if !selector.is_all() && !selector.selects(name, Some(0)) {
                    return crate::respawn::RespawnReport::new(name.clone());
                }
                let mut report = crate::respawn::RespawnReport::new(name.clone());

                // **The ladder, and the first rung is the only one that can deploy.**
                //
                // 1. A `reload` command, which is the operator having told volucer how to make this
                //    server hand over. `php-fpm`'s own `SIGUSR2` is exactly that, and it drains its
                //    children — so this is the only mechanism here that both ships new code *and*
                //    loses nothing.
                // 2. A pair, which **cannot deploy** and must not pretend to: volucer starts neither
                //    server, so cutting over puts traffic on whatever the other pool is already
                //    running. Documented, and logged below in the operator's own terms, because a roll
                //    that reported success without moving new code is the worst answer available.
                // 3. Neither, which is today's answer: unmanaged, with the sentence saying why.
                //
                // **The reload rung only applies when the *active* side names one.** `reloads()` is
                // the backend-wide question ("would any side reload"), and gating the rung on it alone
                // made a mixed pair unreachable: a pair where only the inactive side has a `reload`
                // would take the rung, find nothing to run for the active side, and then return — so
                // the cut-over rung below could never be reached, and a roll of that pair did nothing
                // at all. A `reload` is the *active* generation handing over; when it does not exist,
                // the next rung is what the deployment has instead.
                if slots.reloads() {
                    match slots.reload_active() {
                        Ok(true) => {
                            tracing::info!(
                                backend = %name,
                                side = %slots.active(),
                                "rolling restart: ran this side's `reload` command; php-fpm's own \
                                 hand-over is what drains the children, which is why this is \
                                 preferred to a cut-over"
                            );
                            report.replaced.push(0);
                            return report;
                        }
                        Ok(false) if !slots.is_pair() => {
                            // A single-address backend whose `reload` is blank: `reloads()` answered
                            // true on the same field, so this is a hand-built configuration rather
                            // than a refusal `validate` would have allowed. Named rather than silent.
                            tracing::warn!(
                                backend = %name,
                                side = %slots.active(),
                                "the reload command is blank, so there was nothing to run and no other \
                                 side to cut over to"
                            );
                            report.failed.push(0);
                            return report;
                        }
                        Ok(false) => {
                            // A pair with a reload on the *other* side: fall through to the cut-over
                            // rather than stopping here, which is what makes a mixed pair rollable.
                            tracing::info!(
                                backend = %name,
                                side = %slots.active(),
                                "the active side names no `reload` command, so this roll falls through \
                                 to a cut-over; the reload on the other side applies when it is the \
                                 active one"
                            );
                        }
                        Err(err) => {
                            // **A reload that failed does not fall through.** Falling through would cut
                            // over to a side the command had just declined to hand over, and report
                            // success for the operation that failed.
                            tracing::error!(backend = %name, %err, "the reload command failed");
                            report.failed.push(0);
                            return report;
                        }
                    }
                }

                if slots.is_pair() {
                    match slots.switch() {
                        Ok(next) => {
                            // **`stale`, not `replaced`.** A cut-over of an `external` pair genuinely
                            // does something — the next request reaches the other pool — and can still
                            // have deployed nothing at all, because Volucer starts neither server and
                            // the successor serves whatever systemd already had running. That is
                            // precisely the case `RespawnReport::stale` exists for: reporting it as
                            // `replaced` would be the lie `is_complete` refuses, because a pipeline
                            // would read "1 replaced" and exit 0 for a release that never landed.
                            //
                            // Concretely: `is_complete()` stays false, so `POST /workers/restart`
                            // answers `202` and `volucer workers restart` exits non-zero with the
                            // reason below. `POST /external/switch` is unaffected — an operator asking
                            // for a cut-over explicitly gets a `200`, because that is what they asked
                            // for and it did happen.
                            tracing::warn!(
                                backend = %name,
                                side = %next,
                                "rolling restart: cut a blue/green `external` pair over, and that is \
                                 all this backend can do — volucer starts neither FastCGI server, so \
                                 the successor serves whatever systemd started. Restart the side \
                                 yourself, or name a `reload` command, for a roll that deploys code"
                            );
                            report.stale.push(0);
                            report.reason = Some(format!(
                                "traffic was cut over to the {next} side, but no code was deployed: \
                                 volucer does not start either FastCGI server, so the successor serves \
                                 whatever systemd already has running. Restart that side's unit and \
                                 switch again, or give the side a `reload` command"
                            ));
                        }
                        Err(err) => {
                            tracing::error!(backend = %name, %err, "the cut-over could not be made");
                            report.failed.push(0);
                        }
                    }
                    return report;
                }

                // One side, no reload, nobody to cut over to: today's answer, unchanged.
                let address = slots
                    .sides()
                    .first()
                    .map(|side| side.socket.as_str())
                    .unwrap_or("<no socket>");
                crate::respawn::RespawnReport::unmanaged_by(
                    name.clone(),
                    0,
                    format!(
                        "this backend points at an already-running FastCGI server ({address}), which \
                         volucer does not start, so it has no process to replace; reload it with \
                         php-fpm's own `kill -USR2`, restart its service, name a `reload` command on \
                         this backend to have a roll run it, or declare a blue/green pair to cut over"
                    ),
                )
            }
            Backend::Upstream { name, slots, .. } => {
                // An origin has no slots, so its only index is 0 — which is the number the report
                // uses for it. Asking for `origin.0` is how a script targets exactly one origin.
                if !selector.is_all() && !selector.selects(name, Some(0)) {
                    return crate::respawn::RespawnReport::new(name.clone());
                }
                let mut report = crate::respawn::RespawnReport::new(name.clone());

                // **The ladder, cheapest first.** Each rung is a mechanism the deployment has
                // explicitly made available, and the order is the order of what it costs to use:
                //
                // 1. A `reload` command, which hands the overlap to the origin. Strictly better than
                //    anything below it because the origin knows which of its own children may still be
                //    serving — the reason `external`'s key exists at all.
                // 2. A blue/green pair, which boots a successor on its own address and flips. Nothing
                //    in flight is lost *by the flip*; only the stop of the retired side can reach it.
                // 3. A restart, which is today's answer and does lose in-flight requests.
                //
                // An operator with a reload command *and* a pair gets the reload, which is stated in
                // the log below rather than left to be inferred: the two are one key apart, and a
                // deploy that silently took the other path would be a surprise at the worst moment.
                if slots.reloads() {
                    match slots.reload_active() {
                        Ok(true) => {
                            tracing::info!(
                                backend = %name,
                                side = %slots.active(),
                                "rolling restart: ran this side's `reload` command; in-flight \
                                 requests are the origin's to drain, which is why this is preferred \
                                 to a restart"
                            );
                            report.replaced.push(0);
                        }
                        Ok(false) => {
                            // Unreachable: `reloads()` answered true, so the active side names one —
                            // unless the *inactive* side does and the active one does not, which is a
                            // pair where only one successor is reloadable. Named rather than silent.
                            tracing::warn!(
                                backend = %name,
                                side = %slots.active(),
                                "the active {} names no `reload` command; a roll of this backend \
                                 needs one on every side, or no `reload` at all so it can cut over",
                                if slots.is_pair() { "side" } else { "origin" }
                            );
                            report.failed.push(0);
                        }
                        Err(err) => {
                            tracing::error!(backend = %name, %err, "the reload command failed");
                            report.failed.push(0);
                        }
                    }
                    return report;
                }

                if slots.is_pair() {
                    // **`roll`, not `switch`.** A roll exists to put new code live; flipping to a
                    // successor that has been running since startup would deploy nothing while
                    // reporting success. `roll` restarts the inactive side from the file first, so a
                    // pair behaves like every other backend under `workers restart`.
                    match slots.roll() {
                        Ok(next) => {
                            tracing::info!(
                                backend = %name,
                                side = %next,
                                "rolling restart: restarted the inactive side and cut over to it; the \
                                 retired side was stopped after the flip"
                            );
                            report.replaced.push(0);
                        }
                        // A successor that could not boot leaves the active side serving, which is
                        // the property that makes this worth doing: the deploy fails, the site does
                        // not. Reported as `failed` so a pipeline stops rather than retries.
                        Err(err) => {
                            tracing::error!(backend = %name, %err, "the cut-over could not be made");
                            report.failed.push(0);
                        }
                    }
                    return report;
                }

                // One side, one process, and volucer owns it: today's answer.
                if slots.supervises(slots.active()) {
                    // **Loud, because this arm is the one that loses work.** A `worker`, `attach` or
                    // `spawn_cgi` sweep replaces processes that have an idle state; an HTTP origin has
                    // none, so its restart truncates whatever is in flight. An operator who sent
                    // `SIGUSR2` expecting "no request dropped" — which is what the documentation
                    // promises for the other kinds — has to be told that this backend is different,
                    // at the moment it happens rather than in a table they may not have read.
                    tracing::warn!(
                        backend = %name,
                        "rolling restart: this `upstream` origin is being restarted and its in-flight \
                         requests will be lost; an HTTP origin has no idle state to wait for. Add a \
                         `reload` command or a blue/green pair to avoid that"
                    );
                    match slots.restart_active() {
                        Ok(()) => report.replaced.push(0),
                        Err(err) => {
                            tracing::error!(backend = %name, %err, "could not restart the origin");
                            report.failed.push(0);
                        }
                    }
                    return report;
                }

                crate::respawn::RespawnReport::unmanaged_by(
                    name.clone(),
                    0,
                    if slots.is_pool() {
                        "this backend proxies to an origin pool volucer did not start (a pool has \
                         no `command`), so there is nothing here to restart; redeploy the origins \
                         yourself"
                            .to_string()
                    } else if slots.is_pair() {
                        "this backend proxies to a blue/green pair volucer did not start (neither \
                         side names a `command`), so there is nothing here to restart; add a \
                         `command` to a side to have a roll boot the successor, or redeploy the \
                         origin yourself and switch with `volucer upstream switch`"
                            .to_string()
                    } else {
                        "this backend proxies to an origin volucer did not start (no `command` is \
                         configured), so restarting it is the origin's own deploy's job"
                            .to_string()
                    },
                )
            }
        }
    }

    /// Cut this backend over to its other side, if it declares a blue/green pair.
    ///
    /// The runtime verb behind `POST /upstream/switch` and `volucer upstream switch`, and the only way
    /// to move a live target that is not a roll. A roll uses the same call through
    /// [`UpstreamSlots::switch`], so the route and `SIGUSR2` cannot disagree about what a cut-over is —
    /// the rule the worker sweep already follows for [`Backend::respawn_idle`].
    ///
    /// `Err` for a backend that is not a pair, and the message says so rather than pretending a
    /// single-origin backend has an other side.
    pub fn switch_pair(&self) -> std::result::Result<PairSide, String> {
        match self {
            Backend::Upstream { slots, .. } => slots.switch(),
            Backend::External { slots, .. } => slots.switch(),
            other => Err(format!(
                "backend {:?} is a `{}`, which declares no second address to switch to; a pair is \
                 declared with two sides on an `upstream` or an `external` backend",
                other.name(),
                other.kind()
            )),
        }
    }

    /// Which kind of pair this backend is, if it can be one.
    ///
    /// `None` for the four kinds that cannot: a worker pool, an attached pool, a `spawn_cgi` pool and an
    /// embedded interpreter all replace *processes*, not addresses, so there is no second address for a
    /// request to be moved to. The three are not missing a feature — see `02-BACKENDS.md`, whose table
    /// says what each one uses instead.
    pub fn pair_kind(&self) -> Option<volucer_core::config::PairKind> {
        match self {
            Backend::Upstream { .. } => Some(volucer_core::config::PairKind::Upstream),
            Backend::External { .. } => Some(volucer_core::config::PairKind::External),
            _ => None,
        }
    }

    /// Cut this backend over to its other side, replacing the successor's process first.
    ///
    /// What a **roll** means for a pair, as distinct from [`Self::switch_pair`]: a deploy's job is
    /// to put new code live, and a successor that is already running is still serving whatever it
    /// booted with. Restarting it from the file before the flip is what makes a roll deploy anything.
    pub fn roll_upstream(&self) -> std::result::Result<PairSide, String> {
        match self {
            Backend::Upstream { slots, .. } => slots.roll(),
            other => Err(format!(
                "backend {:?} is a `{}` and not an `upstream`, so it has no side to switch to",
                other.name(),
                other.kind()
            )),
        }
    }

    /// This backend's blue/green state, for the status route and the CLI.
    ///
    /// `None` for every kind that cannot be a pair. The `Option` is the answer to "is this backend
    /// even a candidate", which is a different question from "is it a pair" — a single-address backend
    /// reports one side, and the pair flag is a field.
    pub fn pair_state(&self) -> Option<PairState> {
        match self {
            // **An origin pool has no blue/green state to report.** Its members are balanced per
            // request, not switched between, so there is no active side or cut-over for the status
            // route or `volucer upstream list` to describe; `volucer check` prints its origins and
            // health settings from the configuration.
            Backend::Upstream { slots, .. } if slots.is_pool() => None,
            Backend::Upstream { name, slots, .. } => Some(PairState {
                backend: name.clone(),
                kind: volucer_core::config::PairKind::Upstream,
                pair: slots.is_pair(),
                active: slots.active(),
                sides: slots
                    .sides()
                    .iter()
                    .map(|side| {
                        let origin = slots.origin_of(side.side);
                        PairSideState {
                            side: side.side,
                            address: side.origin.clone(),
                            active: side.side == slots.active(),
                            supervised: slots.supervises(side.side),
                            pid: slots.pid_of(side.side),
                            reloads: side.reloads(),
                            port: origin.and_then(|origin| origin.port()),
                        }
                    })
                    .collect(),
            }),
            Backend::External { slots, .. } => Some(slots.state()),
            _ => None,
        }
    }

    /// Serve a request from an externally managed FastCGI server.
    ///
    /// A connection is taken from the pool for the duration of one request, so
    /// the backend serves as many requests at once as it has workers rather than
    /// as many as it has *sockets*.
    ///
    /// The retry is not belt-and-braces: `FCGI_KEEP_CONN` is only a *request*,
    /// and `php-cgi` in particular closes the connection after each response
    /// even when keep-alive was asked for. Verified against php-cgi 8.3.31: the
    /// second request on a reused connection fails with a connection reset. So a
    /// reused connection that fails at the transport level is re-established
    /// once, which is indistinguishable from the client's point of view and
    /// immune to the backend's choice.
    fn request_external(&self, request: &Request) -> Result<Response> {
        let Backend::External { name, slots } = self else {
            unreachable!("only called for the external backend")
        };
        let pool = slots.active_pool();

        let (mut client, _permit) = pool.acquire(name)?;
        let reused = client.is_reusable();
        let timeout = pool.request_timeout();

        for attempt in 0..2 {
            match client.request(request) {
                Ok(response) => {
                    pool.release(client);
                    return Ok(response);
                }
                Err(source)
                    if reused
                        && attempt == 0
                        && is_transport_error(&source)
                        && request_is_idempotent(request)
                        && !is_deadline_expired(&source) =>
                {
                    // The backend closed a connection it had agreed to keep; ask
                    // for a fresh one. The failed client is dropped here, so a
                    // connection that cannot be trusted never goes back in.
                    tracing::debug!(
                        backend = %name,
                        "the backend closed a reused connection; reconnecting"
                    );
                    // **The replacement carries the deadline too.** A reconnect with `None` would
                    // hand the retry — and every later read on that connection — no `SO_RCVTIMEO`,
                    // so one stale-socket recovery would quietly exempt the connection from
                    // `request_timeout_ms` for the rest of its life.
                    client = volucer_fcgi::Client::connect(pool.endpoint(), Some(timeout))
                        .map_err(|source| ServerError::Worker {
                            backend: name.clone(),
                            source,
                        })?;
                }
                Err(source) => return Err(deadline_or_worker(name, timeout, source)),
            }
        }

        Err(ServerError::Worker {
            backend: name.clone(),
            source: volucer_fcgi::FcgiError::IncompleteResponse {
                request_id: volucer_fcgi::REQUEST_ID,
                complete: false,
            },
        })
    }

    /// Ask an `external` backend for a response, relaying the body when it does not fit in `buffer`.
    ///
    /// # Why the connection is not returned to the pool when it relays
    ///
    /// The client is mid-response: the pool would hand it to the next request with the previous
    /// response's records still in front of it. So a relayed response *takes* the connection for its
    /// duration, and the retention cap means the pool simply opens another one afterwards — which is
    /// exactly what `MAX_IDLE_CONNECTIONS` and the `max_connections` permit already model, because the
    /// permit is held for the whole request rather than for the head.
    ///
    /// The permit therefore has to outlive this function, which is why it moves into the reader
    /// thread. Dropping it here would let the pool exceed `max_connections` for as long as a download
    /// takes.
    ///
    /// **`on_end` sees the client and deliberately drops it, while its awaited twin returns it, and
    /// the asymmetry is not an oversight — it is the transport.** `spawn_reader` drains the response
    /// on the reader thread, so by the time `on_end` runs the client *is* reusable and the awaited
    /// path hands it to `release_async`. The blocking path could do the same, and does not: the
    /// reader thread is a `std::thread`, and putting a `Mutex<Vec<Client>>` push on it means the
    /// blocking pool's lock is taken from a thread that is not a request thread — a lock held across
    /// the end of a download rather than the start of one. It costs one reconnect for a streamed
    /// response on this path only, which is the trade `MAX_IDLE_CONNECTIONS` already made for the
    /// buffered one.
    fn external_relayed(
        name: &str,
        pool: &ClientPool,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        let (mut client, permit) = pool.acquire(name)?;
        let reused = client.is_reusable();
        let timeout = pool.request_timeout();

        // One retry, on the same rule as `request_external`: a reused connection the backend has
        // closed is indistinguishable from a working one until it is written to, and re-establishing
        // it costs one connect instead of a 502.
        let mut attempt = 0;
        let delivery = loop {
            match client.request_streaming(request, buffer, relay) {
                Ok(delivery) => break delivery,
                Err(source)
                    if reused
                        && attempt == 0
                        && is_transport_error(&source)
                        && request_is_idempotent(request)
                        && !is_deadline_expired(&source) =>
                {
                    attempt += 1;
                    tracing::debug!(
                        backend = %name,
                        "the backend closed a reused connection; reconnecting"
                    );
                    client = volucer_fcgi::Client::connect(pool.endpoint(), Some(timeout))
                        .map_err(|source| ServerError::Worker {
                            backend: name.to_string(),
                            source,
                        })?;
                }
                Err(source) => return Err(deadline_or_worker(name, timeout, source)),
            }
        };

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                pool.release(client);
                drop(permit);
                Ok(crate::pool::Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let report = crate::relay::spawn_reader(
                    name.to_string(),
                    client,
                    stream,
                    move |_client, _stream| {
                        // The client is dropped rather than returned — see this function's own note
                        // on why the blocking arm and its awaited twin differ. The permit, which is
                        // what `max_connections` actually bounds, is given back here and only here,
                        // because a relayed response holds its place for as long as the download
                        // takes.
                        drop(permit);
                    },
                )
                .map_err(|source| ServerError::Spawn {
                    binary: std::path::PathBuf::from("volucer-relay"),
                    source,
                })?;
                Ok(crate::pool::Delivery::Relayed(report))
            }
        }
    }

    /// Ask an `external` backend for a response, relaying the body when it does not fit in `buffer`.
    ///
    /// The awaited twin of [`Backend::external_relayed`]. The *rules* are identical — the connection
    /// is taken out of the pool, never returned mid-response, the permit is held until the body has
    /// been drained, and a reused connection the backend closed is retried once. What differs is what
    /// pumps the body: a `tokio` task that `await`s each chunk, instead of a thread that blocks on it.
    ///
    /// This is the case that made the async work necessary rather than optional. Before it existed,
    /// `request_relayed_async` fell through to the synchronous relayed path for `external`, so the
    /// blocking FastCGI read ran *on a runtime worker* — the exact stall the original comment on
    /// `awaits_its_backend` warned about. It showed up as throughput going **down** (44.4k to 39.0k)
    /// while front-end CPU went down too (78.9 to 54.4 us), which is what a serialised runtime looks
    /// like from the outside.
    ///
    /// # The deadline is per chunk, not per body
    ///
    /// A large response legitimately takes longer than `request_timeout_ms`, so what that number
    /// means here is "the backend stopped producing", which is exactly one read. Without it a body
    /// that stalls half way through parks this task — and the permit, and a connection from
    /// `php-fpm` — for the life of the process, and unlike a `spawn_cgi` slot there is no supervisor
    /// here to notice.
    async fn external_relayed_async(
        name: &str,
        pool: &Arc<ClientPool>,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        let timeout = pool.request_timeout();
        let (mut client, permit) = pool.acquire_async(name).await?;
        let reused = client.is_reusable();

        let mut attempt = 0;
        let delivery = loop {
            match tokio::time::timeout(timeout, client.request_streaming(request, buffer, relay))
                .await
            {
                Ok(Ok(delivery)) => break delivery,
                Ok(Err(source))
                    if reused
                        && attempt == 0
                        && is_transport_error(&source)
                        && request_is_idempotent(request)
                        && !is_deadline_expired(&source) =>
                {
                    attempt += 1;
                    tracing::debug!(
                        backend = %name,
                        "the backend closed a reused connection; reconnecting"
                    );
                    client = volucer_fcgi::AsyncClient::connect(pool.endpoint(), Some(timeout))
                        .await
                        .map_err(|source| ServerError::Worker {
                            backend: name.to_string(),
                            source,
                        })?;
                }
                Ok(Err(source)) => return Err(deadline_or_worker(name, timeout, source)),
                Err(_) => return Err(deadline_expired(name, timeout)),
            }
        };

        match delivery {
            volucer_fcgi::Delivery::Buffered(response) => {
                pool.release_async(client);
                drop(permit);
                Ok(crate::pool::Delivery::Buffered(response))
            }
            volucer_fcgi::Delivery::Streamed(stream) => {
                let head = stream.head().to_vec();
                let head_duration = stream.head_duration();
                let verdict = crate::relay::Verdict::new();
                // The pump publishes through its own clone of the handles. `Verdict` clones the two
                // `Arc`s and never the answer, so there is one verdict either way.
                let published = verdict.clone();
                let (sender, receiver) = crate::relay::channel();
                let backend = name.to_string();
                let pool = Arc::clone(pool);

                tokio::spawn(async move {
                    let mut stream = stream;
                    let mut failed = false;
                    loop {
                        // Every chunk is bounded by the same deadline as the head — see this
                        // function's own note. A per-chunk budget rather than a whole-body one,
                        // because a large response legitimately takes longer than
                        // `request_timeout_ms`; what the number means here is "the backend stopped
                        // producing", which is exactly one read.
                        match tokio::time::timeout(timeout, client.next_chunk(&mut stream)).await {
                            Ok(Ok(Some(chunk))) => {
                                if sender.send(bytes::Bytes::from(chunk)).await.is_err() {
                                    // The client went away: drain rather than abandon, so the
                                    // connection is not left half-read and can go back to the
                                    // pool. Each read is bounded for the same reason as the loop
                                    // above — a backend that stalls mid-drain must not park this
                                    // task for ever either.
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
                                tracing::warn!(backend = %backend, %err, "a streamed response failed part way through");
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
                    // The permit is what `max_connections` actually bounds, so it is given back
                    // exactly here — after the body, never before.
                    drop(permit);
                    pool.release_async(client);
                });

                Ok(crate::pool::Delivery::Relayed(crate::relay::Relayed::new(
                    head,
                    receiver,
                    head_duration,
                    verdict,
                )))
            }
        }
    }

    /// Whether this backend is a worker pool whose slot contention should be
    /// reported when the server stops. `None` for every other shape.
    pub fn worker_contention(&self) -> Option<Contention> {
        let Backend::Worker { name, pool } = self else {
            return None;
        };
        let busiest = pool.busiest_slot_wait_us();
        Some(Contention {
            backend: name.clone(),
            workers: pool.len(),
            served: pool.requests_served(),
            mean_us: pool.mean_slot_wait_us(),
            p50_us: pool.slot_wait_percentile_us(0.50),
            p99_us: pool.slot_wait_percentile_us(0.99),
            busiest: busiest.map(|(slot, _)| slot),
            busiest_us: busiest.map(|(_, us)| us),
            dropped_metrics: pool.dropped_metrics(),
        })
    }

    /// Requests this backend is admitting right now, or `None` when it has no counter to report.
    ///
    /// **Exists for one test and one property**: that a blocking and an awaited request to the same
    /// `external` backend contend for *one* `max_connections` budget rather than one each. That
    /// cannot be asserted from a duration — with two counters the second request simply opens a
    /// second connection, so the wall time is unchanged and the bug is invisible — and it cannot be
    /// asserted from the connection count either, because a connection is what the cap is *about*
    /// rather than what it *is*. The admission count is the thing itself, so it is the thing
    /// exposed. Reported as the count and not as a bool, so a test can also say the cap is being
    /// reached rather than merely shared.
    ///
    /// `None` for every other kind: a worker pool counts slot contention instead, and a CGI slot
    /// publishes [`CgiPool::in_flight`](crate::CgiPool::in_flight) per slot.
    pub fn in_flight(&self) -> Option<usize> {
        match self {
            Backend::External { slots, .. } => slots.active_pool().in_flight(),
            _ => None,
        }
    }

    /// Warm connections this backend is holding open, or `None` when it holds none by design.
    ///
    /// See [`ClientPool::retained`] for why the number is exposed: [`MAX_IDLE_CONNECTIONS`] is a
    /// **total**, and a per-mode check would park one connection on each path — two children of
    /// somebody else's `php-fpm` for a deployment that serves both front-ends from one backend, which
    /// is twice the cost the constant was derived to avoid.
    pub fn retained(&self) -> Option<usize> {
        match self {
            // **The pair's total, not the active side's.** The two sides share one counter (see
            // `ClientPool::retained`), so reading the active pool answers for both — which is what
            // makes the number `MAX_IDLE_CONNECTIONS` is about observable rather than flipping sides
            // at every cut-over.
            Backend::External { slots, .. } => Some(slots.active_pool().retained()),
            _ => None,
        }
    }

    /// Stop the backend and everything it started.
    ///
    /// `&mut self`, and only reachable by the owner: `Drop` is what actually
    /// reaps the processes, so nothing on the request path calls this.
    pub fn shutdown(&mut self) {
        match self {
            // `get_mut`, for the same reason the `Worker` arm below gives: the pool is behind an
            // `Arc` so the directory can reach its slots, and nothing but this enum holds a strong
            // handle. A failure here is a graceful stop that did not happen rather than a leaked
            // process, since `Drop` still terminates every slot.
            Backend::SpawnCgi { pool, .. } => match Arc::get_mut(pool) {
                Some(pool) => pool.shutdown(),
                None => tracing::warn!(
                    "a FastCGI pool could not be stopped gracefully because it is still shared; its \
                     processes will be reaped by the lifecycle guard instead"
                ),
            },
            Backend::Worker { pool, .. } => {
                // `get_mut` because the pool is now behind an `Arc`: the dispatcher keeps a *weak*
                // handle to it so that `workers.reset` can find it, and `get_mut` fails only if
                // something holds a strong one — which nothing but this enum does. A failure here
                // would be a leaked graceful stop rather than a leaked process, since `Drop` still
                // terminates every worker; it is logged rather than ignored so that a future clone
                // somewhere else is visible instead of silent.
                match Arc::get_mut(pool) {
                    Some(pool) => pool.shutdown(),
                    None => tracing::warn!(
                        "a worker pool could not be stopped gracefully because it is still shared; \
                         its workers will be killed rather than drained"
                    ),
                }
            }
            Backend::Upstream { slots, .. } => {
                // Nothing was started unless a `command` asked for it, and then what was started is
                // ours to stop: the readiness gate has already been passed, so the process is
                // running and would otherwise hold the socket until the machine rebooted on a
                // platform where the lifecycle guard does nothing (which is every Unix).
                //
                // **Every side, not only the active one.** A cut-over that retired a side and was
                // interrupted can leave a successor running, and a pair whose inactive side was
                // started on demand has a process of its own.
                slots.shutdown();
            }
            Backend::External { slots, .. } => {
                // Nothing was started, so there is nothing to stop; closing the connections is the
                // whole cleanup, **for every side** — a pair whose inactive side was parked a warm
                // connection would otherwise leave a child of somebody else's fpm holding it.
                slots.shutdown();
            }
            Backend::Embedded { pool, .. } | Backend::EmbeddedPrefork { pool, .. } => {
                // Lanes first, then the engine, on the thread that started it — `EmbeddedPool::shutdown`
                // is that order, and it is idempotent because this is not the only path that reaches it:
                // the pool's own `Drop` calls it too, and both must stop the engine exactly once.
                pool.shutdown();
            }
        }
    }
}

/// Whether a failure means the connection is gone rather than the request being
/// refused.
///
/// Whether a failure is the *deadline expiring* rather than a dropped connection.
///
/// **Separate from [`is_transport_error`], and the distinction has to exist.** A timed-out request
/// has already been waited for once; retrying it spends a second whole budget on a worker that is
/// plainly not answering, so `request_timeout_ms = 1000` would take two seconds to fail and
/// `30000` would take a minute. Measured against the built binary: a request to a fixture that
/// sleeps three seconds, with the deadline set to one, answered `504` after 2.1 s — the deadline
/// plus the retry — and the message named a socket timeout rather than the deadline the operator
/// configured.
///
/// A `Broken pipe` or a reset, by contrast, is what a reconnecting retry is *for*: the backend
/// closed a connection it had agreed to keep, and one more attempt against a fresh connection is
/// the ordinary fix.
pub fn is_deadline_expired(err: &volucer_fcgi::FcgiError) -> bool {
    match err {
        volucer_fcgi::FcgiError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

///
/// Whether replaying `request` cannot cause a second write.
///
/// A retry after the request may have been delivered is a second execution, so the FastCGI retry
/// paths ask this before sending again. `GET`, `HEAD`, `OPTIONS`, `TRACE`, `PUT` and `DELETE` mean
/// the same thing twice; `POST` and `PATCH` do not. An absent or unrecognised method is treated as
/// not idempotent, which is the safe direction.
pub(crate) fn request_is_idempotent(request: &volucer_fcgi::Request) -> bool {
    request
        .params
        .iter()
        .find(|(name, _)| name.as_slice() == b"REQUEST_METHOD")
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .is_some_and(|method| {
            matches!(
                method,
                "GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE"
            )
        })
}

/// Shared so both backends treat a dropped connection the same way.
///
/// **A deadline is not a dropped connection**, and it used to be treated as one: `TimedOut` and
/// `WouldBlock` were in this list, so the one retry spent a *second* full budget on a worker that
/// had already proved it was not answering. [`is_deadline_expired`] is the predicate that answer
/// belongs to, and the two pools ask it first.
pub fn is_transport_error(err: &volucer_fcgi::FcgiError) -> bool {
    match err {
        volucer_fcgi::FcgiError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
        ),
        volucer_fcgi::FcgiError::IncompleteResponse { .. } => true,
        _ => false,
    }
}

/// Report a failed exchange the way `request_timeout_ms` would describe it.
///
/// **A deadline is named as a deadline.** `os error 10060` and "a connection attempt failed" are what
/// the OS says when a read times out; the operator configured `request_timeout_ms`, and a message that
/// does not say so sends them looking for a network problem that does not exist. Shared by every
/// backend that has the key, because one sentence with three copies in it is three chances to drift.
pub(crate) fn deadline_or_worker(
    backend: &str,
    timeout: Duration,
    source: volucer_fcgi::FcgiError,
) -> ServerError {
    if is_deadline_expired(&source) {
        return ServerError::Worker {
            backend: backend.to_string(),
            source: volucer_fcgi::FcgiError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "the backend did not answer within {} ms — that is the deadline \
                     `request_timeout_ms` sets for this backend, not a network timeout",
                    timeout.as_millis()
                ),
            )),
        };
    }
    ServerError::Worker {
        backend: backend.to_string(),
        source,
    }
}

/// The error for an awaited exchange that `tokio::time::timeout` cut off.
///
/// The same sentence [`deadline_or_worker`] produces for a socket-level timeout, because to an
/// operator the two are one fact: the backend did not answer inside `request_timeout_ms`. The source
/// is a `TimedOut` `FcgiError` rather than a `tokio` elapsed error so that every layer above —
/// [`is_deadline_expired`], the status mapping, the log line — treats it as the deadline it is.
pub(crate) fn deadline_expired(backend: &str, timeout: Duration) -> ServerError {
    deadline_or_worker(
        backend,
        timeout,
        volucer_fcgi::FcgiError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the exchange did not complete",
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use volucer_core::config::{ExternalConfig, WorkerConfig};

    #[test]
    fn an_external_backend_parses_its_socket() {
        let backend = Backend::from_config(
            "fpm",
            &BackendConfig::External(ExternalConfig {
                active: None,
                blue: None,
                green: None,
                socket: "127.0.0.1:9000".to_string(),
                max_connections: None,
                request_timeout: None,
                services: Vec::new(),
                reload: None,
                reload_timeout: None,
                strip_headers: Vec::new(),
            }),
        )
        .unwrap();
        assert_eq!(backend.kind(), "external");
        assert!(backend.resets_per_request());
        assert_eq!(backend.name(), "fpm");
    }

    #[test]
    fn a_bad_socket_is_a_misconfiguration() {
        #[cfg(not(unix))]
        let socket = "unix:/run/php.sock";
        #[cfg(unix)]
        let socket = "unix:";

        let err = Backend::from_config(
            "fpm",
            &BackendConfig::External(ExternalConfig {
                active: None,
                blue: None,
                green: None,
                socket: socket.to_string(),
                max_connections: None,
                request_timeout: None,
                services: Vec::new(),
                reload: None,
                reload_timeout: None,
                strip_headers: Vec::new(),
            }),
        )
        .unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
    }

    #[test]
    fn a_worker_backend_without_a_real_command_is_reported_at_startup() {
        // The pool boots its workers in `from_config`, so a command that cannot
        // start is a startup error rather than a surprise on the first request.
        let err = Backend::from_config(
            "app",
            &BackendConfig::Worker(WorkerConfig {
                command: "definitely-not-a-php-binary worker.php".to_string(),
                workers: 1,
                memory_limit: None,
                max_requests: None,
                working_dir: None,
                request_timeout: None,
                idle_ping: None,
                env: Default::default(),
                checksum: Default::default(),
                services: Vec::new(),
                grpc_services: Vec::new(),
                grpc_serve_any: false,
                grpc_proto: Vec::new(),
                grpc_proto_services: Vec::new(),
                measure_wait: false,
                transport: Default::default(),
                socket: None,
                strip_headers: Vec::new(),
            }),
        )
        .unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn spawn_fpm_is_no_longer_a_backend_shape() {
        // It was accepted by the parser and then refused by `Backend::from_config`, so the
        // failure arrived at startup rather than where the file was read. Now that the
        // variant is gone the file cannot be written at all, which is the point of a
        // removed key: it should be noticed by whoever wrote it.
        let text = r#"
[server]
default_backend = "own"
http = "127.0.0.1:8080"
[backends.own]
kind = "spawn_fpm"
binary = "/usr/sbin/php-fpm"
"#;
        assert!(
            volucer_core::config::Config::from_toml(text).is_err(),
            "spawn_fpm must not parse"
        );
    }
}
