use super::keepalive::{every_slot_answers_ping, KeepaliveParker};
use super::metrics::PendingMetrics;
use super::slots::{FreeSlots, Slot};
use super::*;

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
        let websocket_capable: Box<[AtomicBool]> = slots
            .iter()
            .map(|slot| {
                AtomicBool::new(
                    slot.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .hello
                        .websocket,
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
            started_at: std::time::Instant::now(),
            no_free_workers: AtomicU64::new(0),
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
            websocket_capable,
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
