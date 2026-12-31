use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use volucer_core::config::{SpawnCgiConfig, FCGI_ADDRESS_ENV};

use crate::error::{Hint, Result, ServerError};
use crate::lifecycle::{configure_command, spawn, LifecycleGuard};

use super::address::{port_is_free, slot_index_of, versioned_address, SlotAddress, UnixPath};
use super::launch::{drain, request_timeout_of, SlotLaunch};
use super::permits::SlotPermits;
use super::slot::Slot;
use super::*;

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
        // happened to finish first. Every slot that did start is stopped if any other failed, so a
        // failed pool start leaves no child processes or sockets behind.
        let mut slots = Vec::with_capacity(addresses.len());
        let mut failure: Option<ServerError> = None;
        for (index, result) in spawned.drain(..).enumerate() {
            match result {
                Ok(slot) => {
                    if let SlotAddress::Socket(path) = &addresses[index] {
                        self.socket_paths.push(path.clone());
                    }
                    slots.push(Mutex::new(slot));
                }
                Err(err) => {
                    if failure.is_none() {
                        failure = Some(err);
                    }
                }
            }
        }
        if let Some(err) = failure {
            for slot in slots {
                let mut slot = slot.into_inner().unwrap_or_else(|p| p.into_inner());
                let _ = crate::lifecycle::kill(&mut slot.child);
                let _ = slot.child.wait();
                if let Some(path) = slot.endpoint.unix_path() {
                    let _ = std::fs::remove_file(path);
                }
            }
            self.socket_paths.clear();
            return Err(err);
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

    pub(super) fn spawn_slot(&self, address: &SlotAddress) -> Result<Slot> {
        // Resolved before anything is spawned, so a bad address cannot strand a child.
        let endpoint = address.endpoint(&self.bind_host, &self.name)?;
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
        if let Err(source) = self._guard.adopt(&child) {
            let mut child = child;
            let _ = crate::lifecycle::kill(&mut child);
            let _ = child.wait();
            return Err(ServerError::Spawn {
                binary: self.launch.binary().to_path_buf(),
                source,
            });
        }

        let mut slot = Slot {
            child,
            index: slot_index_of(address),
            endpoint,
            served: Arc::new(AtomicU64::new(0)),
            clients: Vec::new(),
            recycle_due: false,
            replacing: false,
            generation: 0,
            retiring: Vec::new(),
        };
        if let Err(err) = wait_until_listening(&mut slot, self.launch.binary(), STARTUP_TIMEOUT) {
            // `Slot` has no `Drop` (a replacement moves its fields out), so the child is stopped
            // here: on Unix the lifecycle guard adopts nothing and a dropped `Child` keeps running.
            let _ = crate::lifecycle::kill(&mut slot.child);
            let _ = slot.child.wait();
            return Err(err);
        }
        Ok(slot)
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
}

impl Drop for CgiPool {
    fn drop(&mut self) {
        self.shutdown();
    }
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
pub(super) fn wait_until_listening(
    slot: &mut Slot,
    binary: &Path,
    timeout: Duration,
) -> Result<()> {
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
pub(super) fn wait_until_listening_with(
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
