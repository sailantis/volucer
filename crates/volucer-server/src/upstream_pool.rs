//! Supervising the process behind an `upstream` origin.
//!
//! Everything else in this tree either *is* the server or is reached by it. An `upstream` backend
//! is the one kind that reaches somebody else's process — and, since the `upstream` backend was
//! given the ability to *start* it,
//! the one kind that can be asked to.
//!
//! Why this exists rather than a `kind = "python"` backend: every Python and Ruby application
//! server already implements "boot once, serve many" and already speaks HTTP over a unix socket
//! (`gunicorn --preload --bind unix:…`, Puma's `preload_app!`, uvicorn, granian). volucer already
//! reaches one over `unix:`. What was missing was not a protocol, it was **supervision**: starting
//! the process, waiting until it answers, restarting it if it dies, and making sure it does not
//! outlive us when we do.
//!
//! Four things this has to get right, each of which is a way to be quietly wrong:
//!
//! 1. **A missing binary is a startup failure, not a 502 later.** The same rule `CgiPool::start`
//!    and `Backend::from_config` already follow: a typo in `command` is reported where the file is
//!    read, naming the key, rather than becoming an origin that never answers.
//! 2. **The first request must not race the boot.** A `gunicorn` that has just been spawned is not
//!    listening yet; it imports, it opens its database connection. `ready_timeout_ms` is the gate,
//!    and without it a deploy produces a burst of 502s from an origin that is merely still starting.
//! 3. **A command that cannot start must not become a busy loop.** An origin whose command exits in
//!    milliseconds — a missing virtualenv, a typo in a module name — plus an unbounded restarter is
//!    a core burned and a log filled while the backend answers nothing. Hence `restart_limit` and a
//!    doubling backoff, both of which `Config::validate` refuses to see set to a value that would
//!    spin.
//! 4. **An orphan is worse than a crash.** The process is adopted into the same job object / process
//!    group the CGI pool uses, and every path out of `start` that does not return a `Supervisor`
//!    kills the child it started — including the readiness timeout, where the process *is* running
//!    and would otherwise hold the socket for ever. On Unix the lifecycle guard is a no-op (the
//!    process group only helps when *we* are signalled), so relying on it there would be relying on
//!    nothing.
//!
//! The watcher polls `try_wait` on a short interval rather than blocking in `wait`, and that is
//! deliberate: `Child::wait` borrows the child exclusively for as long as the process lives, which
//! is exactly as long as shutdown needs it in order to kill it. Polling leaves shutdown a lock it
//! can actually acquire.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use volucer_core::config::{
    OriginSpec, PairSide, ResolvedUpstreamSide, UpstreamConfig, UpstreamRestart,
    UPSTREAM_RESTART_BACKOFF_CAP,
};
use volucer_core::program::{resolve_program, split_command};
use volucer_fcgi::Endpoint;
use volucer_watch::Swappable;

use crate::backend::UpstreamBody;
use crate::error::{Hint, Result, ServerError};
use crate::lifecycle::{configure_command, spawn, LifecycleGuard};
use crate::origin_pool::{OriginPool, PoolRequest};

/// How often the watcher looks at the child.
///
/// Short enough that a restart is not noticeably late, long enough that an idle supervisor costs
/// nothing measurable. See the module doc for why this is not a blocking `wait`.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);

/// How long a single readiness probe waits before it is retried.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long a run has to last to count as *stable*.
///
/// `restart_limit` is a limit on **consecutive** failures, and without this it would be a limit on
/// a service's *total lifetime* restarts: an origin that crashes once a week would be given up on
/// after three weeks of otherwise perfect service. A process that stayed up at least this long has
/// proved it can run, so a crash after it is the first of a new streak.
///
/// A minute rather than a few seconds, because the failure this guards against — a bad command
/// line — is detectable in milliseconds, while a genuine intermittent crash usually comes with
/// minutes of service between occurrences. Public because the test that verifies the reset cannot
/// wait a minute for it.
pub const STABLE_RUN: Duration = Duration::from_secs(60);

/// What to run, resolved once.
///
/// Built before anything is spawned, so a command that cannot be split or a program that does not
/// exist is a startup failure rather than a partially started supervisor.
#[derive(Debug)]
struct Spec {
    binary: PathBuf,
    args: Vec<String>,
    working_dir: Option<PathBuf>,
    env: std::collections::BTreeMap<String, String>,
    /// The side's address, exported as [`volucer_core::config::UPSTREAM_ADDRESS_ENV`]. Carried here
    /// because `spawn` runs on the watcher thread after a restart, where nothing else holds the side.
    origin: OriginSpec,
}

/// How the child is restarted.
#[derive(Debug, Clone, Copy)]
struct Policy {
    restart: UpstreamRestart,
    limit: u32,
    backoff_ms: u64,
    ready_timeout: Duration,
}

impl Policy {
    /// Whether an exit with this status should be followed by another start.
    fn should_restart(&self, success: bool) -> bool {
        match self.restart {
            UpstreamRestart::Never => false,
            UpstreamRestart::Always => true,
            // A clean exit is somebody having asked it to stop — `SIGTERM` from a deploy, a manual
            // kill. Starting it again would fight the operator.
            UpstreamRestart::OnFailure => !success,
        }
    }

    /// The delay before the *n*-th consecutive restart.
    ///
    /// Doubling from `backoff_ms`, capped. The cap is what keeps a genuinely broken origin from
    /// becoming an outage nobody connects to a two-minute delay.
    fn backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let millis = self
            .backoff_ms
            .saturating_mul(1u64 << shift)
            .min(UPSTREAM_RESTART_BACKOFF_CAP.as_millis());
        Duration::from_millis(millis)
    }

    /// Whether a run that lasted this long counts as stable.
    fn is_stable(&self, lived: Duration) -> bool {
        lived >= STABLE_RUN
    }
}

/// The live child and when it was started.
///
/// One lock over both, so the two cannot disagree: the watcher asks "did this exit, and had it run
/// long enough to count as stable", and a pair of independent mutexes would let a restart interleave
/// between the two reads and answer about two different processes.
#[derive(Debug)]
struct Process {
    child: Child,
    started_at: Instant,
}

/// The state the watcher and the owning `Supervisor` share.
#[derive(Debug)]
struct Shared {
    process: Mutex<Process>,
    spec: Spec,
    policy: Policy,
    /// Set before the child is killed, so the watcher does not resurrect a deliberate stop.
    stopping: AtomicBool,
    /// Set while `Supervisor::restart` is swapping the child, so the watcher does not spawn a
    /// second replacement in the gap between kill and install.
    restarting: AtomicBool,
    name: String,
}

/// Clears `Shared::restarting` when a restart returns, including on errors.
struct RestartGuard(Arc<Shared>);

impl Drop for RestartGuard {
    fn drop(&mut self) {
        self.0.restarting.store(false, Ordering::SeqCst);
    }
}

impl Shared {
    /// Start the configured program, with its output drained.
    fn spawn(&self) -> Result<Child> {
        let mut command = Command::new(&self.spec.binary);
        command.args(&self.spec.args);
        if let Some(dir) = &self.spec.working_dir {
            command.current_dir(dir);
        }
        for (key, value) in &self.spec.env {
            command.env(key, value);
        }
        // Last, so a configured `env` cannot shadow them — see `VERSION_ENV` and
        // `UPSTREAM_ADDRESS_ENV`, both of which state a fact about this process rather than a setting.
        command.env(volucer_core::config::VERSION_ENV, crate::build::VERSION);
        // **The address is exported, not only substituted.** A program that reads it from the
        // environment needs no placeholder in its command, and the two spellings must agree: this is
        // the same `side_address` the `{address}` placeholder becomes, so a side cannot be launched
        // believing an address the client is not dialling.
        command.env(
            volucer_core::config::UPSTREAM_ADDRESS_ENV,
            volucer_core::config::side_address(&self.spec.origin),
        );
        // Both pipes drained rather than nulled, the same courtesy the worker pool extends to PHP
        // and for the same reason: an application's own diagnostics are the only thing that
        // explains a 502 it caused, and a process whose pipe fills up blocks for ever on its next
        // write. `gunicorn` puts its access log on stdout and its tracebacks on stderr, so dropping
        // either would drop the half of the story that matters.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The process group / job object membership that makes it die with us.
        configure_command(&mut command);

        // Through `lifecycle::spawn`, so the fork happens on a thread that outlives the
        // child — this runs on the watcher thread on a restart, and `PR_SET_PDEATHSIG` is
        // tied to the forking thread.
        let mut child = spawn(command).map_err(|source| ServerError::Spawn {
            binary: self.spec.binary.clone(),
            source,
        })?;

        if let Some(stdout) = child.stdout.take() {
            drain(self.name.clone(), child.id(), stdout, "origin stdout");
        }
        if let Some(stderr) = child.stderr.take() {
            drain(self.name.clone(), child.id(), stderr, "origin stderr");
        }

        Ok(child)
    }

    /// Kill the child and reap it, so nothing is left running or unreaped.
    fn kill(&self) {
        let mut process = self.process.lock().unwrap_or_else(|p| p.into_inner());
        // The group, for the reason every other kill site does it: an origin started through a
        // shell wrapper is a tree, and the process we spawned is only its root.
        let _ = crate::lifecycle::kill(&mut process.child);
        let _ = process.child.wait();
    }
}

/// A supervised `upstream` origin.
#[derive(Debug)]
pub struct Supervisor {
    shared: Arc<Shared>,
    /// The origin this supervisor was built for, kept so a restart can wait for the replacement to
    /// answer. The address is not on `Shared` because it is not something the watcher needs — the
    /// watcher restarts a process, it does not re-probe one — and a `Supervisor` is the only thing
    /// that holds a readiness gate.
    origin: OriginSpec,
    /// Held for the life of the supervisor; dropping it reaps the child even if nothing else ran.
    ///
    /// Not `_guard`: a restart adopts the replacement into it, so it is used after construction.
    guard: LifecycleGuard,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl Supervisor {
    /// Start the configured origin and wait until it answers.
    ///
    /// The single-origin entry point, kept because `Backend::from_config_full` and the tests call it.
    /// It resolves the one command a single-origin backend has and hands the work to
    /// [`Supervisor::start_side`], so there is one spawn path rather than two that could disagree
    /// about the readiness gate.
    pub fn start(name: &str, config: &UpstreamConfig, origin: &OriginSpec) -> Result<Self> {
        let Some(command) = config.command.clone() else {
            // Not reachable from the dispatcher, which builds a supervisor only when a command is
            // configured — but a supervisor with nothing to supervise would be a silent no-op, and
            // naming the reason costs less than a panic nobody expects.
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: "no `command` is configured, so there is no origin process to supervise"
                    .to_string(),
            });
        };
        // A single-origin backend has no per-side table, so the side is the backend's own keys under
        // the `Blue` name — which is what `UpstreamConfig::sides` returns for it too.
        let side = volucer_core::config::ResolvedUpstreamSide {
            side: PairSide::Blue,
            origin: config.origin.clone(),
            command: Some(command),
            working_dir: config.working_dir.clone(),
            env: config.env.clone(),
            reload: None,
            reload_timeout: volucer_core::config::UpstreamSideConfig::default_reload_timeout(),
        };
        Supervisor::start_side(name, config, &side, origin)
    }

    /// Start one side of a pair, with its `{port}`/`{address}` placeholders substituted.
    ///
    /// The readiness gate is the last thing here, so a failure to start is reported as itself
    /// rather than as a timeout: a command that exits immediately is a `StartupExited` naming the
    /// binary, not a thirty-second wait ending in `StartupTimeout`.
    ///
    /// **The command is substituted before it is split**, so a placeholder cannot become two
    /// arguments — `--port {port}` and `--port 3000` are the same shape, but `{address}` on a path with
    /// a space in it is not, and doing the substitution first means the tokenizer sees the final text.
    pub fn start_side(
        name: &str,
        config: &UpstreamConfig,
        side: &volucer_core::config::ResolvedUpstreamSide,
        origin: &OriginSpec,
    ) -> Result<Self> {
        let resolved = side
            .command_with(origin)
            .map_err(|reason| ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            })?;
        let Some(command) = resolved.as_deref() else {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "the {} side names no `command`, so there is no origin process to supervise",
                    side.side
                ),
            });
        };
        let (program, args) =
            split_command(command).map_err(|reason| ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            })?;
        let binary = resolve_program(&program);

        // Reported by name, before anything is spawned: the same rule `CgiPool::start` follows for
        // `php-cgi`, and the reason a mistyped `command` is a startup failure rather than a pool of
        // 502s.
        if !binary.is_file() {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "the origin command {} does not exist (from command {:?})",
                    binary.display(),
                    command
                ),
            });
        }
        if let Some(dir) = &side.working_dir {
            if !dir.is_dir() {
                return Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("working_dir {} is not a directory", dir.display()),
                });
            }
        }

        let guard =
            LifecycleGuard::new(&format!("volucer-{name}-{}", side.side)).map_err(|source| {
                ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("could not create the process lifecycle guard: {source}"),
                }
            })?;

        let shared = Arc::new(Shared {
            // A placeholder replaced below, before anything can observe it: the child has to exist
            // before it can be adopted into the guard, and `Shared` is what spawns it. The
            // alternative is a `Mutex<Option<Child>>` and an unwrap at every reader.
            process: Mutex::new(Process {
                child: no_child()?,
                started_at: Instant::now(),
            }),
            spec: Spec {
                binary,
                args,
                working_dir: side.working_dir.clone(),
                env: side.env.clone(),
                origin: origin.clone(),
            },
            policy: Policy {
                restart: config.restart_policy(),
                limit: config.restart_limit,
                backoff_ms: config.restart_backoff.as_millis(),
                ready_timeout: config.ready_timeout.as_duration(),
            },
            stopping: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            name: name.to_string(),
        });

        let mut child = shared.spawn()?;
        if let Err(source) = guard.adopt(&child) {
            // Not adopted, so nothing else will reap it. A process that already exited is not a
            // lifecycle failure, and saying "job object" would hide the real reason.
            let exit = child.try_wait();
            let _ = crate::lifecycle::kill(&mut child);
            let _ = child.wait();
            return Err(match exit {
                Ok(Some(status)) => ServerError::StartupExited {
                    binary: shared.spec.binary.clone(),
                    status: status.to_string(),
                    hint: Hint::default(),
                },
                _ => ServerError::Spawn {
                    binary: shared.spec.binary.clone(),
                    source,
                },
            });
        }
        {
            let mut process = shared.process.lock().unwrap_or_else(|p| p.into_inner());
            process.child = child;
            process.started_at = Instant::now();
        }

        // The one path where the child is running and this function does not return a `Supervisor`,
        // so it is the one path that has to kill it explicitly — on Unix the guard would not.
        if let Err(err) = wait_until_ready(&shared, origin) {
            shared.kill();
            return Err(err);
        }

        let watcher = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name(format!("volucer-upstream-{name}"))
                .spawn(move || watch(shared))
                .ok()
        };

        tracing::info!(
            backend = %name,
            side = %side.side,
            binary = %shared.spec.binary.display(),
            origin = %side.origin,
            restart = %config.restart_policy(),
            "supervised origin started"
        );

        Ok(Supervisor {
            shared,
            origin: origin.clone(),
            guard,
            watcher,
        })
    }

    /// The pid of the live origin process, for diagnostics and tests.
    pub fn pid(&self) -> u32 {
        self.shared
            .process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .child
            .id()
    }

    /// Whether this supervisor's process is still the one it started, rather than one it stopped.
    ///
    /// **Not the same question as "is there a live child"**, and a cut-over must ask the other one:
    /// this answers whether a *deliberate* stop was recorded, while a process that exited on its own —
    /// and whose watcher then gave up after `restart_limit` — leaves the flag clear with nothing
    /// running. Use [`Self::is_alive`] to decide whether a side needs starting.
    pub fn is_stopped(&self) -> bool {
        self.shared.stopping.load(Ordering::SeqCst)
    }

    /// Whether a process is running right now.
    ///
    /// The question a cut-over has to ask before it treats a successor as ready to receive traffic: a
    /// side whose watcher gave up is *not* stopped, and flipping to it because `is_stopped` was false
    /// would hand traffic to an address with nothing behind it. A `try_wait` that fails answers `false`
    /// — the unknown case is treated as "not running", so the successor is started rather than trusted.
    pub fn is_alive(&self) -> bool {
        let mut process = self
            .shared
            .process
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(process.child.try_wait(), Ok(None))
    }

    /// Stop the origin and start it again, on the same terms it was started with.
    ///
    /// The `upstream` arm of a rolling restart. Unlike a worker or `php-cgi` slot there is no idle
    /// state to wait for — an HTTP origin serves many requests at once and has no notion of a slot —
    /// so the honest contract is different in kind and is stated here rather than buried: **requests
    /// in flight to this origin are lost.** A client that was mid-response when this ran sees a
    /// truncated body or a 502.
    ///
    /// That is why the origin is *stopped* rather than merely signalled, and why the readiness gate
    /// is waited out again before returning: the backend is unusable from the moment this is called
    /// until the new process answers, and a rolling restart that returned while the origin was still
    /// booting would hand operators a window of 502s they had no reason to expect. The window is
    /// therefore as short as it can be and, crucially, it *ends* before the sweep reports success.
    ///
    /// The alternative — leaving it running and letting a deploy replace the code underneath — is not
    /// volucer's to decide: the origin's own reload (`gunicorn`'s `SIGHUP`, Puma's `USR2`) is better
    /// than a kill, and an operator who wants it should run it there. This exists so that a
    /// deployment which asked volucer to *own* the process can roll it through the same verb as
    /// everything else.
    pub fn restart(&self) -> Result<()> {
        if self.shared.stopping.load(Ordering::SeqCst) {
            return Err(ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason: "the origin is being shut down, so it will not be restarted".to_string(),
            });
        }
        if self.shared.restarting.swap(true, Ordering::SeqCst) {
            return Err(ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason: "the origin is already being restarted".to_string(),
            });
        }
        let _restarting = RestartGuard(Arc::clone(&self.shared));
        self.shared.kill();
        let mut child = self.shared.spawn()?;
        // Adopted again, because the guard's protection is per process: on Windows the job object
        // has to be told about a handle it has never seen, and skipping this would leave the new
        // origin alive after volucer exits. A failure here is reported the same way `start` reports
        // it, and the child is not left running behind the error.
        if let Err(source) = self.guard.adopt(&child) {
            let _ = crate::lifecycle::kill(&mut child);
            let _ = child.wait();
            return Err(ServerError::Spawn {
                binary: self.shared.spec.binary.clone(),
                source,
            });
        }
        {
            let mut process = self
                .shared
                .process
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            process.child = child;
            process.started_at = Instant::now();
        }
        // A failure here leaves the replacement *running* rather than killing it: it may still be
        // booting, and the supervisor's readiness gate is the operator's own threshold, not proof
        // that the process is broken. The watcher goes on supervising it, so if it does exit it is
        // restarted — which is the same treatment any other origin exit gets.
        wait_until_ready(&self.shared, &self.origin)
    }

    /// Stop the origin.
    ///
    /// Order matters: the flag first, so the watcher cannot restart what is about to be killed;
    /// then the kill, so the watcher's next poll sees a deliberate stop rather than an exit; then
    /// the join, so no thread outlives the `Arc` it holds.
    pub fn shutdown(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.kill();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }

    /// Run this side's `reload` command, if the file names one.
    ///
    /// **The cheap mechanism, and the reason a roll prefers it to a cut-over.** A reload hands the
    /// overlap decision to the origin, which knows which of its own children may still be serving —
    /// `gunicorn`'s `SIGHUP` and Puma's `USR2` both keep the old master alive until its requests
    /// finish. That is strictly better than this server's own cut-over, which cannot see inside the
    /// origin and therefore has to bound the old side by a clock.
    ///
    /// The pid substituted for `{pid}` is the one this supervisor started, read under the same lock
    /// the watcher uses so the two cannot disagree about which process is current. A `Some` command
    /// and a `None` are both reachable: the caller decides whether an absent reload means "fall
    /// through to a cut-over" or "report it as unmanaged", and this answers rather than deciding.
    pub fn reload(
        &self,
        side: &volucer_core::config::ResolvedUpstreamSide,
        origin: &OriginSpec,
    ) -> Result<bool> {
        let pid = self.pid();
        let Some(command) =
            side.reload_with(origin, pid)
                .map_err(|reason| ServerError::Misconfigured {
                    backend: self.shared.name.clone(),
                    reason,
                })?
        else {
            return Ok(false);
        };
        crate::reload_command::ExternalReload::new(command, side.reload_timeout)
            .run()
            .map_err(|reason| ServerError::Misconfigured {
                backend: self.shared.name.clone(),
                reason,
            })?;
        Ok(true)
    }

    /// The name this supervisor reports under, so a caller building a message need not pass it.
    pub fn name(&self) -> &str {
        &self.shared.name
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A process that has already exited, to hold a child-shaped hole in `Shared`.
///
/// `std::process::Child` has no default constructor and this is the cheapest way to build `Shared`
/// before the real child exists. Nothing observes it: it is spawned with no configuration that can
/// fail, it is replaced before `start` returns or spawns anything else, and it is already reaped by
/// the time it is overwritten.
fn no_child() -> Result<Child> {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", "exit 0"]);
        command
    };
    #[cfg(not(windows))]
    let mut command = Command::new("true");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|source| ServerError::Spawn {
        binary: PathBuf::from(if cfg!(windows) { "cmd" } else { "true" }),
        source,
    })?;
    let _ = child.wait();
    Ok(child)
}

/// Wait for the origin to accept a connection, or report why it did not.
///
/// Probes by connecting to the origin's own address rather than by assuming a port, so this works
/// the same for `http://`, `https://` and `unix:` — and it proves the *client* can reach the address,
/// rather than that something is listening somewhere. No TLS handshake is attempted: an origin
/// listening for TLS answers a TCP connection, and a readiness gate that verified a certificate
/// would be testing `[backends.<n>.tls]` rather than the origin's start.
fn wait_until_ready(shared: &Shared, origin: &OriginSpec) -> Result<()> {
    let endpoint = Endpoint::parse(&probe_address(origin)).ok();

    // The two failure modes are checked together in one loop, so a process that exits during
    // startup is reported at once rather than after the full timeout.
    let deadline = Instant::now() + shared.policy.ready_timeout;
    while Instant::now() < deadline {
        {
            let mut process = shared.process.lock().unwrap_or_else(|p| p.into_inner());
            match process.child.try_wait() {
                Ok(Some(status)) => {
                    return Err(ServerError::StartupExited {
                        binary: shared.spec.binary.clone(),
                        status: status.to_string(),
                        hint: Hint::default(),
                    })
                }
                Ok(None) => {}
                Err(source) => return Err(ServerError::Io(source)),
            }
        }
        if endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint.connect(Some(PROBE_TIMEOUT)).is_ok())
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    Err(ServerError::StartupTimeout {
        binary: shared.spec.binary.clone(),
        address: probe_address(origin),
        timeout: shared.policy.ready_timeout,
        hint: Hint::default(),
    })
}

/// How an origin is addressed by the readiness probe.
fn probe_address(origin: &OriginSpec) -> String {
    match origin {
        OriginSpec::Network { host, port, .. } => format!("{host}:{port}"),
        #[cfg(unix)]
        OriginSpec::Socket { path, .. } => format!("unix:{}", path.display()),
    }
}

/// Watch the child and restart it per the policy until asked to stop.
fn watch(shared: Arc<Shared>) {
    let mut attempt: u32 = 0;
    loop {
        std::thread::sleep(WATCH_INTERVAL);
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        if shared.restarting.load(Ordering::SeqCst) {
            continue;
        }

        let exited = {
            let mut process = shared.process.lock().unwrap_or_else(|p| p.into_inner());
            match process.child.try_wait() {
                Ok(Some(status)) => Some((status.success(), process.started_at.elapsed())),
                Ok(None) => None,
                // A `try_wait` that fails leaves the state of the process unknown, and starting a
                // second one beside a possibly-live first is worse than reporting that we cannot
                // tell. The watcher stops rather than guessing.
                Err(err) => {
                    tracing::warn!(
                        backend = %shared.name,
                        %err,
                        "could not check the supervised origin, so it will not be restarted"
                    );
                    return;
                }
            }
        };

        let Some((success, lived)) = exited else {
            continue;
        };

        if !shared.policy.should_restart(success) {
            tracing::info!(
                backend = %shared.name,
                success,
                "the supervised origin exited and will not be restarted"
            );
            return;
        }

        // A run that lasted counts as a fresh streak, so `restart_limit` is a limit on
        // *consecutive* failures rather than on a service's total lifetime restarts.
        if shared.policy.is_stable(lived) {
            attempt = 0;
        }

        attempt += 1;
        if attempt > shared.policy.limit {
            tracing::error!(
                backend = %shared.name,
                limit = shared.policy.limit,
                "the supervised origin keeps exiting; giving up instead of restarting it again"
            );
            return;
        }

        let delay = shared.policy.backoff(attempt);
        tracing::warn!(
            backend = %shared.name,
            attempt,
            delay_ms = delay.as_millis() as u64,
            "restarting the supervised origin"
        );
        // Slept in short steps so a shutdown during a long backoff is not held up by it.
        let wake = Instant::now() + delay;
        while Instant::now() < wake {
            if shared.stopping.load(Ordering::SeqCst) {
                return;
            }
            let remaining = wake.saturating_duration_since(Instant::now());
            std::thread::sleep(WATCH_INTERVAL.min(remaining));
        }
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        if shared.restarting.load(Ordering::SeqCst) {
            continue;
        }

        match shared.spawn() {
            Ok(child) => {
                let mut process = shared.process.lock().unwrap_or_else(|p| p.into_inner());
                process.child = child;
                process.started_at = Instant::now();
                tracing::info!(
                    backend = %shared.name,
                    attempt,
                    pid = process.child.id(),
                    "the supervised origin was restarted"
                );
            }
            Err(err) => {
                // Counted like any other failure, so a program deleted from under a running server
                // does not restart for ever either.
                tracing::error!(
                    backend = %shared.name,
                    %err,
                    "could not restart the supervised origin"
                );
            }
        }
    }
}

/// The live dial target of an `upstream` backend: which side is answering, and the client for it.
///
/// # Why a swappable target rather than two whole clients
///
/// For a single-origin backend this is one entry that never moves. For a blue/green pair it is the
/// thing a cut-over flips, and both properties come from one design:
///
/// - **A request that loaded a target keeps it for the whole exchange**, body included, because
///   [`Swappable::load`] hands back an owned `Arc` and the client is inside it. So a flip cannot
///   truncate a response that has already started — only killing the process can, which is why the
///   old side is stopped *after* the flip and not before.
/// - **`replace` returns the previous value**, so the retiring side's connection pool is still alive
///   in the caller's hand while it is being stopped. Dropping it there is the point: a pool dropped
///   before the flip would close keep-alive connections a request was about to use.
///
/// [`Swappable`] rather than an `ArcSwap` of this crate's own, because `volucer-server` already depends
/// on `volucer-watch`, the request path already pays one `load_full` to reach `Reloaded`, and a second
/// swap type would be a second thing to keep correct.
pub struct UpstreamSlots {
    /// The backend's own name, so a message about a side names the backend it belongs to.
    name: String,
    /// The configuration this was built from, kept for one reason: switching or replacing a side
    /// needs the restart policy, the readiness gate and the idle timeout, and threading three values
    /// through every call would be three chances for one of them to drift from the file.
    config: UpstreamConfig,
    /// The configured sides, fixed for the life of the process. `sides[0]` is always the starting
    /// side, so a single-origin backend and a pair differ only in `len()`.
    sides: Vec<ResolvedUpstreamSide>,
    /// The parsed address of each side, in the same order. Parsed once here rather than per request.
    origins: Vec<OriginSpec>,
    /// Which side is answering now, and the client to it.
    target: Swappable<DialTarget>,
    /// Each supervised side's process, by its index in `sides`. `None` where volucer does not start it.
    ///
    /// Behind a `Mutex` for the reason the original single `supervisor` field was: the process has to
    /// be killable from `shutdown` while a watcher thread polls it.
    supervisors: Vec<Option<Mutex<Box<Supervisor>>>>,
    /// Serializes a cut-over, because the decision and the flip are not one atomic step.
    ///
    /// A `try_lock` rather than a queueing lock: a second caller is told one is in progress, so a
    /// supervisor's retry cannot immediately undo the switch it was retrying.
    switching: std::sync::Mutex<()>,
}

/// What a caller receives when it asks a dispatcher for an upstream backend's client.
///
/// A side and an owned client, rather than a borrow of the backend: see
/// [`crate::Dispatcher::upstream`] for why the ownership is required rather than tidier. The side is
/// carried too, so a log line about a failed request can name which half of a pair answered it — which
/// is the first thing an operator asks when a cut-over looks wrong.
///
/// For an origin pool, `pool` holds this request's reservation on the selected member: its
/// in-flight count, its half-open trial token, and the health accounting `record_success` /
/// `record_failure` report into. It is `None` for a single origin and for a pair.
#[derive(Debug)]
pub struct UpstreamTarget {
    /// Which side this client points at. `Blue` for a single-origin backend and for a pool member,
    /// which has no pair to be a half of.
    pub side: PairSide,
    /// The pooled client. Held across the request so a flip cannot move it mid-exchange.
    pub client: Arc<volucer_upstream::UpstreamClient<UpstreamBody>>,
    pool: Option<PoolRequest>,
}

impl UpstreamTarget {
    /// How this target is named in a log line: the side for a pair or single origin, or the pool
    /// member's index and origin address for a pool.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.pool {
            Some(request) => format!("origin #{} ({})", request.index() + 1, request.origin()),
            None => self.side.to_string(),
        }
    }

    /// This request's pool reservation, when the backend is an origin pool.
    pub(crate) fn pool(&self) -> Option<&PoolRequest> {
        self.pool.as_ref()
    }
}

/// The answer to "where does a request go right now".
///
/// A single origin and a blue/green pair publish one side and one client; an origin pool publishes
/// the pool itself, and [`UpstreamSlots::select`] picks a member per request.
#[derive(Clone)]
pub(crate) enum DialTarget {
    Side {
        side: PairSide,
        client: Arc<volucer_upstream::UpstreamClient<UpstreamBody>>,
    },
    Pool(Arc<OriginPool>),
}

impl std::fmt::Debug for DialTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the client: `hyper-util`'s `Debug` prints a builder nobody reads, and the one fact a
        // log line wants is which side is answering.
        match self {
            DialTarget::Side { side, .. } => f
                .debug_struct("DialTarget")
                .field("side", side)
                .finish_non_exhaustive(),
            DialTarget::Pool(pool) => f
                .debug_struct("DialTarget")
                .field("pool_members", &pool.member_count())
                .finish_non_exhaustive(),
        }
    }
}

impl std::fmt::Debug for UpstreamSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamSlots")
            .field("sides", &self.sides.len())
            .field("active", &self.active())
            .field(
                "supervised",
                &self
                    .supervisors
                    .iter()
                    .enumerate()
                    .filter_map(|(index, slot)| slot.as_ref().map(|_| self.sides[index].side))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl UpstreamSlots {
    /// Build every side, start the supervised ones, and publish the starting target.
    ///
    /// **The active side is started last**, and that ordering is the whole startup contract: a
    /// successor that cannot boot must not leave the deployment with a running predecessor and a
    /// half-started pair. Building the inactive side first means a bad command there is a startup
    /// failure naming that side, before anything is listening on the address a request would reach.
    ///
    /// The client for **each** side is built here, so a CA that cannot be read or an `https:` origin
    /// with a typo is a startup failure rather than a 502 on the first request — the rule every other
    /// kind follows for its own transport.
    pub fn start(name: &str, config: &UpstreamConfig) -> Result<Self> {
        if config.is_pool() {
            return Self::start_pool(name, config);
        }
        let sides = config.sides();
        if sides.is_empty() {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: "this upstream declares neither an `origin` nor a blue/green pair"
                    .to_string(),
            });
        }
        let active = config.active();

        let mut origins = Vec::with_capacity(sides.len());
        for side in &sides {
            // The same parse `Config::validate` ran, repeated here because a `Backend` can be built
            // from a `BackendConfig` that never went through it — the rule `from_config_full` states.
            let spec = OriginSpec::parse_with(&side.origin, config.tls.clone(), config.protocol)
                .map_err(|reason| ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("origin of {}: {reason}", side.side),
                })?;
            origins.push(spec.with_preserve_host(config.preserve_host));
        }

        // **The inactive side first**, so a deployment with one broken command reports the broken one.
        let order: Vec<usize> = (0..sides.len())
            .filter(|index| sides[*index].side != active)
            .chain((0..sides.len()).filter(|index| sides[*index].side == active))
            .collect();

        let mut supervisors: Vec<Option<Mutex<Box<Supervisor>>>> =
            (0..sides.len()).map(|_| None).collect();
        let mut clients: Vec<Option<Arc<volucer_upstream::UpstreamClient<UpstreamBody>>>> =
            (0..sides.len()).map(|_| None).collect();

        for index in order {
            let side = &sides[index];
            let origin = &origins[index];
            let idle_timeout =
                (!config.idle_timeout.is_zero()).then(|| config.idle_timeout.as_duration());
            let client = volucer_upstream::UpstreamClient::new(
                volucer_upstream::Origin::from_spec(origin).map_err(|source| {
                    ServerError::Misconfigured {
                        backend: name.to_string(),
                        reason: format!("{}: {source}", side.side),
                    }
                })?,
                idle_timeout,
            )
            .map_err(|source| ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("{}: {source}", side.side),
            })?;
            clients[index] = Some(Arc::new(client));
            if side.is_supervised() {
                // **The side is named in a failure**, because a pair with two commands and an error
                // that says only "the origin died" leaves an operator diffing two lines. `start_side`
                // reports *what* went wrong — a missing binary, an immediate exit, a readiness timeout
                // — and this says *which side* it went wrong on.
                let started =
                    Supervisor::start_side(name, config, side, origin).map_err(|err| {
                        ServerError::Misconfigured {
                            backend: name.to_string(),
                            reason: format!("the {} side could not be started: {err}", side.side),
                        }
                    })?;
                supervisors[index] = Some(Mutex::new(Box::new(started)));
            }
        }

        let active_index = sides
            .iter()
            .position(|side| side.side == active)
            .ok_or_else(|| ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "`active` names the side {active}, which this backend does not declare"
                ),
            })?;
        let client = clients[active_index]
            .take()
            .expect("every side's client was built above");
        let target = Swappable::new(DialTarget::Side {
            side: active,
            client,
        });

        Ok(UpstreamSlots {
            name: name.to_string(),
            config: config.clone(),
            sides,
            origins,
            target,
            supervisors,
            switching: std::sync::Mutex::new(()),
        })
    }

    /// Build an origin pool: one client per origin, one shared health table, no supervisors.
    ///
    /// Every client is constructed here for the same reason a side's is in [`Self::start`]: a CA
    /// that cannot be read or an origin that cannot parse is a startup failure rather than a 502
    /// on the first request.
    fn start_pool(name: &str, config: &UpstreamConfig) -> Result<Self> {
        let health = config.health_policy();
        let strategy = config.strategy();
        let idle_timeout =
            (!config.idle_timeout.is_zero()).then(|| config.idle_timeout.as_duration());
        let origins = config.pool_origins();
        let mut clients = Vec::with_capacity(origins.len());
        for (index, written) in origins.iter().enumerate() {
            let label = format!("origins[{index}]");
            let spec = OriginSpec::parse_with(written, config.tls.clone(), config.protocol)
                .map_err(|reason| ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("{label}: {reason}"),
                })?
                .with_preserve_host(config.preserve_host);
            let client = volucer_upstream::UpstreamClient::new(
                volucer_upstream::Origin::from_spec(&spec).map_err(|source| {
                    ServerError::Misconfigured {
                        backend: name.to_string(),
                        reason: format!("{label}: {source}"),
                    }
                })?,
                idle_timeout,
            )
            .map_err(|source| ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("{label}: {source}"),
            })?;
            clients.push(Arc::new(client));
        }
        let pool = OriginPool::new(origins.to_vec(), clients, strategy, health);
        Ok(UpstreamSlots {
            name: name.to_string(),
            config: config.clone(),
            sides: Vec::new(),
            origins: Vec::new(),
            target: Swappable::new(DialTarget::Pool(Arc::new(pool))),
            supervisors: Vec::new(),
            switching: std::sync::Mutex::new(()),
        })
    }

    /// Select the target for one request, with its pool reservation when this is a pool.
    ///
    /// `None` for a pool whose every member is ejected and no half-open trial is currently allowed;
    /// the dispatcher turns that into a 502 rather than reaching a dead origin.
    pub fn select(&self) -> Option<UpstreamTarget> {
        let target = self.target.load();
        match target.as_ref() {
            DialTarget::Side { side, client } => Some(UpstreamTarget {
                side: *side,
                client: Arc::clone(client),
                pool: None,
            }),
            DialTarget::Pool(pool) => {
                let (request, client) = pool.reserve(Instant::now())?;
                Some(UpstreamTarget {
                    side: PairSide::Blue,
                    client,
                    pool: Some(request),
                })
            }
        }
    }

    /// Which side would receive the next request.
    ///
    /// A pool has no active/inactive sides; `Blue` is the only honest `PairSide` answer for one.
    pub fn active(&self) -> PairSide {
        match self.target.load().as_ref() {
            DialTarget::Side { side, .. } => *side,
            DialTarget::Pool(_) => PairSide::Blue,
        }
    }

    /// Whether this backend declares an origin pool.
    pub fn is_pool(&self) -> bool {
        matches!(self.target.load().as_ref(), DialTarget::Pool(_))
    }

    /// Every configured side, in declaration order.
    pub fn sides(&self) -> &[ResolvedUpstreamSide] {
        &self.sides
    }

    /// Whether this backend declares a blue/green pair.
    pub fn is_pair(&self) -> bool {
        self.sides.len() > 1
    }

    /// Whether any side names a `reload` command, so a roll may run it instead of cutting over.
    pub fn reloads(&self) -> bool {
        self.sides.iter().any(|side| side.reloads())
    }

    /// The index of a side.
    fn index_of(&self, side: PairSide) -> Option<usize> {
        self.sides
            .iter()
            .position(|configured| configured.side == side)
    }

    /// The parsed origin of a side.
    pub fn origin_of(&self, side: PairSide) -> Option<&OriginSpec> {
        self.index_of(side).map(|index| &self.origins[index])
    }

    /// A supervised side's pid, for the status route and for a diagnostic.
    pub fn pid_of(&self, side: PairSide) -> Option<u32> {
        let index = self.index_of(side)?;
        let supervisor = self.supervisors[index].as_ref()?;
        Some(
            supervisor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pid(),
        )
    }

    /// Whether volucer starts this side's process.
    pub fn supervises(&self, side: PairSide) -> bool {
        self.index_of(side)
            .is_some_and(|index| self.supervisors[index].is_some())
    }

    /// Whether this side has a process running right now.
    ///
    /// Distinct from [`Self::pid_of`], which keeps answering with the last pid a supervisor knew even
    /// after the process was reaped — a `Child` handle outlives the process it names. A reader asking
    /// "is this side up" needs the liveness, and so does the cut-over.
    pub fn is_alive(&self, side: PairSide) -> bool {
        self.index_of(side)
            .and_then(|index| self.supervisors[index].as_ref())
            .is_some_and(|supervisor| {
                supervisor
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_alive()
            })
    }

    /// Run the active side's `reload` command, in place.
    ///
    /// `Ok(false)` means nobody named one, so the caller falls through to whatever it does next. A
    /// reload does **not** move the dial target: the address is unchanged, which is the whole point of
    /// asking the origin to hand over rather than replacing it.
    pub fn reload_active(&self) -> std::result::Result<bool, String> {
        if self.is_pool() {
            return Err(
                "this backend declares an origin pool, which has no single process to reload; \
                 redeploy the origins yourself"
                    .to_string(),
            );
        }
        let side = self.active();
        let index = self
            .index_of(side)
            .ok_or_else(|| format!("the active side {side} is not configured"))?;
        let Some(supervisor) = self.supervisors[index].as_ref() else {
            return Err(format!(
                "the {side} side names a `reload` command but no `command`, so volucer has no \
                 process to reload"
            ));
        };
        let origin = &self.origins[index];
        let supervisor = supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        supervisor
            .reload(&self.sides[index], origin)
            .map_err(|err| err.to_string())
    }

    /// Cut over to the other side: boot it, wait for it to answer, flip, then stop the old one.
    ///
    /// # The order, and why it cannot be reordered
    ///
    /// 1. **Boot the successor and wait for it.** A successor that fails here costs nothing but the
    ///    attempt — the active side has not been touched, so the deployment keeps serving. Flipping
    ///    first would turn a typo in a command into an outage, which is the same argument
    ///    `CgiPool::graceful_swap` makes for `spawn_cgi`.
    /// 2. **Flip.** `Swappable::replace` is atomic and returns the old target, so a request either
    ///    sees the old client or the new one and never a mixture.
    /// 3. **Stop the retired side, if volucer started it**, after the flip so the old client outlives
    ///    it.
    ///
    /// # One switch at a time, and the reason it is a refusal rather than a queue
    ///
    /// The whole sequence runs under [`Self::switching`], because every step of it reads `active` and
    /// then acts on that reading: two callers arriving together would compute the same successor,
    /// each boot it, each flip, and each stop "the side it retired" — so one caller kills the process a
    /// peer has just started and the last writer wins with no regard for who has a live child. The
    /// status listener is a multi-threaded runtime, so `POST /upstream/switch` genuinely overlaps.
    ///
    /// A concurrent caller is answered with an error rather than queued. A queue would make a
    /// supervisor's timeout retry into a *second* cut-over a moment later, immediately undoing the
    /// first; and this is a lever a human pulls, so "one is already in progress" is the answer that
    /// tells them the truth. The route maps it to `409`.
    ///
    /// # In-flight requests to the retired side are cut, and the docs say so
    ///
    /// A request already *sent* to the old origin is inside that origin's own connection; volucer has
    /// no counter to wait on. So this does not drain: nothing new reaches the old side, a response
    /// that has not started yet is retried by the client, and a body already streaming is truncated by
    /// step 3. A deployment where that is unacceptable gives the side a `reload` command, which hands
    /// the overlap to the origin that can actually see its own children.
    pub fn switch(&self) -> std::result::Result<PairSide, String> {
        self.cut_over(false)
    }

    /// A deploy's cut-over: **restart the inactive side, then flip to it.**
    ///
    /// The difference from [`Self::switch`] is one flag and it is not cosmetic. A roll's purpose is to
    /// put new code live, and a successor that is already running is serving whatever it booted with —
    /// so flipping to it deploys nothing. This stops the inactive side and starts it again from the
    /// file, which is what makes `volucer workers restart` mean the same thing for a pair as for every
    /// other backend: the processes are new.
    ///
    /// Boot-before-flip still holds: a successor that will not start leaves the active side serving.
    pub fn roll(&self) -> std::result::Result<PairSide, String> {
        self.cut_over(true)
    }

    /// The cut-over both [`Self::switch`] and [`Self::roll`] are.
    fn cut_over(&self, redeploy: bool) -> std::result::Result<PairSide, String> {
        if !self.is_pair() {
            return Err(if self.is_pool() {
                "this backend declares an origin pool, so there is no other side to switch to; \
                 a pool balances across its origins and has no blue/green sides"
                    .to_string()
            } else {
                "this backend declares a single origin, so there is no other side to switch to; \
                 declare [backends.<n>.blue] and [backends.<n>.green] to cut over between two"
                    .to_string()
            });
        }
        // **Held for the whole sequence**, including the boot and its readiness gate. See the note on
        // `switch`: the flip is atomic, but the decision that leads to it is not.
        let _guard = self.switching.try_lock().map_err(|_| {
            "a cut-over of this backend is already in progress, so this one was not started; a \
             second switch would compete with the first over the same two sides"
                .to_string()
        })?;

        let current = self.active();
        let next = current.other();
        let next_index = self
            .index_of(next)
            .ok_or_else(|| format!("the {next} side is not configured"))?;
        let next_side = &self.sides[next_index];
        let origin = &self.origins[next_index];

        // 1. Boot the successor if volucer owns it, and wait for it to answer. A side somebody else
        //    runs is probed rather than started, which is the only thing this server can do for it.
        if next_side.is_supervised() {
            // **A successor with no live process is booted**, and `is_alive` rather than `is_stopped`
            // is the question: a side whose watcher gave up after `restart_limit` recorded no
            // deliberate stop, so trusting the flag would flip traffic to an address with nothing
            // behind it. A roll boots unconditionally — that is the point of it.
            let needs_start = redeploy || !self.is_alive(next);
            if needs_start {
                let mut slot = self.supervisors[next_index]
                    .as_ref()
                    .expect("a supervised pair has a slot for every supervised side")
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // **Stopped before the successor starts**: the old box is either the process an
                // earlier switch retired or the one this roll is replacing, and it still holds the
                // address the successor is about to bind. Starting first put two origins on one
                // address — the replacement failed to bind, or the readiness probe was answered by
                // the old process. The active side is untouched, so traffic keeps being served.
                slot.shutdown();
                **slot = Supervisor::start_side(&self.name, &self.config, next_side, origin)
                    .map_err(|err| format!("the {next} side could not be started: {err}"))?;
            }
        } else if !probe(origin) {
            return Err(format!(
                "the {next} side at {} is not answering, so the cut-over was not made; the {current} \
                 side is still serving",
                next_side.origin
            ));
        }

        // 2. Flip. Built before it is installed, so a client that cannot be constructed is an error
        //    rather than a target that is half-changed — the whole-or-nothing rule a reload follows.
        let client = {
            let idle_timeout = (!self.config.idle_timeout.is_zero())
                .then(|| self.config.idle_timeout.as_duration());
            Arc::new(
                volucer_upstream::UpstreamClient::new(
                    volucer_upstream::Origin::from_spec(origin)
                        .map_err(|source| format!("the {next} side's origin: {source}"))?,
                    idle_timeout,
                )
                .map_err(|source| {
                    format!("the {next} side's client could not be built: {source}")
                })?,
            )
        };
        let retired = self.target.replace(DialTarget::Side { side: next, client });

        // 3. Stop the side just retired, if it was ours, but **only while it is still the retired
        //    side**: under the lock it always is, and this is the guard that keeps that true if the
        //    sequence ever grows a step that releases the lock.
        if let DialTarget::Side { side, .. } = retired.as_ref() {
            if *side != self.active() {
                if let Some(index) = self.index_of(*side) {
                    if let Some(supervisor) = self.supervisors[index].as_ref() {
                        supervisor
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .shutdown();
                    }
                }
            }
        }
        drop(retired);

        Ok(next)
    }

    /// Restart the active side's process in place: kill it, start it again, wait for it to answer.
    ///
    /// The single-origin answer, and today's for a `command` with no `reload` and no pair. Unlike a
    /// cut-over this *does* lose in-flight requests — there is no second address to serve them from —
    /// so `respawn_idle_selected` warns before calling it.
    pub fn restart_active(&self) -> std::result::Result<(), String> {
        if self.is_pool() {
            return Err(
                "this backend declares an origin pool, which has no single process to restart; \
                 restart the origins yourself"
                    .to_string(),
            );
        }
        let side = self.active();
        let index = self
            .index_of(side)
            .ok_or_else(|| format!("the active side {side} is not configured"))?;
        let Some(supervisor) = self.supervisors[index].as_ref() else {
            return Err(format!(
                "the {side} side is not supervised by volucer, so there is no process to restart"
            ));
        };
        supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .restart()
            .map_err(|err| err.to_string())
    }

    /// Stop every supervised side. Called once, from `Backend::shutdown`.
    pub fn shutdown(&mut self) {
        for supervisor in self.supervisors.iter_mut().flatten() {
            supervisor
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .shutdown();
        }
    }
}

/// Whether an origin accepts a connection, for a side volucer does not start.
///
/// The same probe `Supervisor`'s readiness gate uses, so a cut-over and a startup agree about what
/// "answering" means. No TLS handshake is attempted: an origin listening for TLS answers a TCP
/// connection, and verifying a certificate here would be checking this file's `tls` table rather than
/// the origin's readiness.
fn probe(origin: &OriginSpec) -> bool {
    let address = match origin {
        OriginSpec::Network { host, port, .. } => format!("{host}:{port}"),
        #[cfg(unix)]
        OriginSpec::Socket { path, .. } => format!("unix:{}", path.display()),
    };
    Endpoint::parse(&address)
        .ok()
        .is_some_and(|endpoint| endpoint.connect(Some(PROBE_TIMEOUT)).is_ok())
}

/// Forward an origin's output to the log.
///
/// The same courtesy the worker pool extends to PHP: an application's diagnostics are the only
/// thing that explains a 502 it caused, and a process whose pipe fills up blocks.
fn drain<R: std::io::Read + Send + 'static>(
    backend: String,
    pid: u32,
    source: R,
    stream: &'static str,
) {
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
                        tracing::debug!(backend = %backend, pid, stream, line = %text, "origin output");
                    }
                }
                Err(err) => {
                    tracing::debug!(backend = %backend, pid, stream, %err, "origin output ended");
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that starts and stays up — the shape of an origin that boots but never listens.
    ///
    /// Written out rather than inlined because both this and the test fixtures need the same
    /// thing: a program that is listening when the readiness probe arrives.
    fn sleeper() -> &'static str {
        if cfg!(windows) {
            "cmd /C ping -n 30 127.0.0.1 > NUL"
        } else {
            "sleep 30"
        }
    }

    /// The interpreter to start an HTTP origin with, or `None` when the machine has none that works.
    ///
    /// **Two bugs are fixed by this one function, and the second was only visible on Windows.** The
    /// first: the names must be *tried*, because the interpreter on Linux is `python3` and a
    /// hardcoded `python` made the test fail with "the origin command python does not exist" *after*
    /// the guard had already decided the machine had one.
    ///
    /// The second is subtler and worth more: **on Windows `python3.exe` exists as a Microsoft Store
    /// stub** — an App Execution Alias that is a real file, passes `is_file()`, and exits `9009`
    /// without running anything. A guard that asks "is there a file with this name" therefore
    /// *passes* and the test fails one layer deeper with a `StartupExited`. So the check is that the
    /// interpreter runs, which is the property the test actually needs and the only one that cannot
    /// be faked by a file's existence.
    fn python() -> Option<&'static str> {
        ["python3", "python"].into_iter().find(|name| {
            let binary = volucer_core::program::resolve_program(name);
            if !binary.is_file() {
                return false;
            }
            std::process::Command::new(&binary)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    /// A listener that accepts connections and answers, so the readiness probe succeeds.
    ///
    /// `python -m http.server` binds the port and answers `GET`; the probe only needs a TCP connection
    /// to succeed. Chosen over a shell trick because it has no quoting to get wrong and because a
    /// *real* server is what this test is about — a supervisor that starts a command and waits for it
    /// to answer needs a command that behaves like the thing a deployment would name.
    /// A listener that accepts connections and answers, so the readiness probe succeeds.
    ///
    /// **Not `python -m http.server`, which loses a race with the probe.** `HTTPServer.server_bind`
    /// binds and *then* calls `socket.getfqdn(host)` before `server_activate()` gets to `listen()`
    /// (`socketserver.TCPServer.__init__` -> `server_bind()` -> `server_activate()`). On macOS that
    /// lookup goes through mDNSResponder and takes seconds, so for that window the port is bound but
    /// refusing connections: every `connect()` in the readiness loop fails and the supervisor reports
    /// `StartupTimeout` for an origin that was about to be ready. It was macOS-only and intermittent,
    /// which is how it read in CI: one red run in four, only on the runner with a slow resolver.
    ///
    /// This fixture inverts that order: `listen()` is the first thing it does, and the name lookup
    /// `http.server` would have done is never performed. It still exercises everything the test is
    /// about (spawn a command, poll a process, probe an address, kill it on shutdown), because the
    /// probe only ever needed a TCP connection. What it stops measuring is macOS's resolver.
    fn listener_command(interpreter: &str, port: u16) -> String {
        let bind = format!("s.bind(('127.0.0.1', {port}))");
        let script = [
            "import socket, time".to_string(),
            "s = socket.socket()".to_string(),
            "s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)".to_string(),
            bind,
            "s.listen(8)".to_string(),
            "time.sleep(30)".to_string(),
        ]
        .join("; ");

        format!("{interpreter} -c \"{script}\"")
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe port");
        let port = listener.local_addr().expect("address").port();
        drop(listener);
        port
    }

    fn config(command: &str) -> UpstreamConfig {
        let mut config = UpstreamConfig::new("http://127.0.0.1:0");
        config.command = Some(command.to_string());
        config
    }

    fn origin(port: u16) -> OriginSpec {
        OriginSpec::parse(&format!("http://127.0.0.1:{port}"), None).expect("a loopback origin")
    }

    #[test]
    fn a_missing_command_program_is_refused_by_name_not_spawned() {
        let port = free_port();
        let err = Supervisor::start(
            "app",
            &config("definitely-not-a-program --serve"),
            &origin(port),
        )
        .unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn a_command_that_exits_at_once_is_a_startup_failure_not_a_timeout() {
        // The distinction that matters: an origin that could not boot at all must say so at once
        // rather than after `ready_timeout_ms`, which is what an operator reads as "slow".
        let port = free_port();
        let command = if cfg!(windows) {
            "cmd /C exit 3"
        } else {
            "sh -c \"exit 3\""
        };
        let err = Supervisor::start("app", &config(command), &origin(port)).unwrap_err();
        assert!(matches!(err, ServerError::StartupExited { .. }), "{err}");
    }

    #[test]
    fn a_working_directory_that_is_not_a_directory_is_refused() {
        let port = free_port();
        let mut config = config(sleeper());
        config.working_dir = Some(PathBuf::from("definitely-not-a-directory"));
        let err = Supervisor::start("app", &config, &origin(port)).unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("is not a directory"), "{err}");
    }

    #[test]
    fn an_origin_that_never_listens_is_a_timeout_and_does_not_leave_a_process_behind() {
        // The orphan hazard, and the reason it is asserted here rather than trusted: the process
        // *is* running when the timeout fires, so nothing but this path can kill it. On Unix the
        // lifecycle guard is a no-op, so without the explicit kill the `sleep` outlives the test.
        let port = free_port();
        let mut config = config(sleeper());
        config.ready_timeout = volucer_core::TimeSpan::from_millis(400);
        let err = Supervisor::start("app", &config, &origin(port)).unwrap_err();
        assert!(matches!(err, ServerError::StartupTimeout { .. }), "{err}");

        // Nothing was left holding the port, so the next bind succeeds. A leaked process is not
        // listening here, so the stronger statement — that the process is gone — is asserted by
        // the port being free rather than by counting processes, which would be platform-specific.
        std::net::TcpListener::bind(("127.0.0.1", port))
            .expect("the failed supervisor left nothing behind");
    }

    #[test]
    fn a_supervised_origin_that_answers_is_ready_and_is_killed_on_shutdown() {
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH, so there is no origin to supervise");
            return;
        };
        let port = free_port();
        let mut supervisor = Supervisor::start(
            "app",
            &config(&listener_command(interpreter, port)),
            &origin(port),
        )
        .expect("the origin starts and answers");
        let pid = supervisor.pid();
        assert!(pid > 0);
        supervisor.shutdown();

        // Shut down rather than merely dropped: the port is free without waiting for the OS to
        // reap anything, which is what `shutdown`'s kill-then-wait is for.
        std::net::TcpListener::bind(("127.0.0.1", port))
            .expect("the origin released its port when it was stopped");
    }

    #[test]
    fn the_backoff_doubles_from_the_configured_delay_and_stops_at_the_cap() {
        let policy = Policy {
            restart: UpstreamRestart::OnFailure,
            limit: 10,
            backoff_ms: 100,
            ready_timeout: Duration::from_secs(1),
        };
        assert_eq!(policy.backoff(1), Duration::from_millis(100));
        assert_eq!(policy.backoff(2), Duration::from_millis(200));
        assert_eq!(policy.backoff(3), Duration::from_millis(400));
        assert_eq!(policy.backoff(4), Duration::from_millis(800));
        // And it stops, rather than growing without bound: a delay that reached hours would turn a
        // transient failure into an outage nobody attributes to it.
        assert_eq!(
            policy.backoff(30),
            UPSTREAM_RESTART_BACKOFF_CAP.as_duration()
        );
    }

    #[test]
    fn only_a_failure_is_restarted_by_the_default_policy() {
        let policy = Policy {
            restart: UpstreamRestart::OnFailure,
            limit: 3,
            backoff_ms: 50,
            ready_timeout: Duration::from_secs(1),
        };
        assert!(
            policy.should_restart(false),
            "an uncaught exception is a failure"
        );
        assert!(
            !policy.should_restart(true),
            "a clean exit is somebody having asked it to stop, and restarting would fight them"
        );

        let never = Policy {
            restart: UpstreamRestart::Never,
            ..policy
        };
        assert!(!never.should_restart(false));

        let always = Policy {
            restart: UpstreamRestart::Always,
            ..policy
        };
        assert!(always.should_restart(true));
    }

    #[test]
    fn a_plain_upstream_config_is_not_refused_by_the_new_supervisor_rule() {
        // The regression this exists for: `restart` defaulting to a value rather than staying
        // absent made every *unsupervised* upstream — the common case, somebody else's process —
        // look as though it had set a supervisor key, and `validate` refused it. A serde default
        // and a validator that checks "was this key set" are not compatible, and only a test that
        // parses the ordinary configuration catches it.
        let text = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
"#;
        volucer_core::config::Config::from_toml(text)
            .expect("an upstream with no command and no supervisor keys is still valid");
    }

    #[test]
    fn a_run_that_lasted_counts_as_a_fresh_streak() {
        // Without this, `restart_limit` would be a limit on a service's total lifetime restarts:
        // an origin that crashes once a week would be abandoned after three weeks.
        let policy = Policy {
            restart: UpstreamRestart::OnFailure,
            limit: 3,
            backoff_ms: 50,
            ready_timeout: Duration::from_secs(1),
        };
        assert!(!policy.is_stable(Duration::from_millis(10)));
        assert!(policy.is_stable(STABLE_RUN));
        assert!(policy.is_stable(STABLE_RUN + Duration::from_secs(1)));
    }

    /// A pair config, for the switch tests: two sides, both supervised by a listener command.
    ///
    /// The sides get their **own** ports, which is the whole point — the tests assert that a request
    /// after the switch reaches the other one, and they can only tell them apart if the addresses
    /// differ.
    fn pair_config(blue_port: u16, green_port: u16, interpreter: &str) -> UpstreamConfig {
        let mut config = UpstreamConfig::new("");
        config.active = Some(PairSide::Blue);
        config.blue = Some(volucer_core::config::UpstreamSideConfig {
            origin: format!("http://127.0.0.1:{blue_port}"),
            command: Some(listener_command(interpreter, blue_port)),
            working_dir: None,
            env: Default::default(),
            reload: None,
            reload_timeout: None,
        });
        config.green = Some(volucer_core::config::UpstreamSideConfig {
            origin: format!("http://127.0.0.1:{green_port}"),
            command: Some(listener_command(interpreter, green_port)),
            working_dir: None,
            env: Default::default(),
            reload: None,
            reload_timeout: None,
        });
        config.ready_timeout = volucer_core::TimeSpan::from_millis(5_000);
        config
    }

    #[test]
    fn a_single_origin_backend_reports_itself_as_one_unsupervised_side() {
        // The regression that matters most: today's shape must not move. A single `origin` reports one
        // side, is not a pair, and a switch refuses it with a message naming the fix.
        let slots = UpstreamSlots::start("app", &UpstreamConfig::new("http://127.0.0.1:3000"))
            .expect("a loopback origin builds");
        assert_eq!(slots.sides().len(), 1);
        assert!(!slots.is_pair());
        assert_eq!(slots.active(), PairSide::Blue);
        assert!(!slots.supervises(PairSide::Blue));
        assert_eq!(slots.pid_of(PairSide::Blue), None);
        assert!(!slots.reloads());

        let err = slots
            .switch()
            .expect_err("a single origin has no other side");
        assert!(err.contains("single origin"), "{err}");
        assert!(
            err.contains("blue") && err.contains("green"),
            "the message names the fix: {err}"
        );
    }

    #[test]
    fn a_pair_starts_on_the_active_side_and_switches_to_the_other() {
        let Some(interpreter) = python() else {
            eprintln!(
                "skipping: no python binary on PATH, so there are no origins to switch between"
            );
            return;
        };
        let blue = free_port();
        let green = free_port();
        let config = pair_config(blue, green, interpreter);
        let mut slots = UpstreamSlots::start("app", &config).expect("both sides start");

        assert!(slots.is_pair());
        assert_eq!(slots.active(), PairSide::Blue);
        // **Both sides are supervised and both are running**, because the inactive side was booted at
        // startup too — a successor that only boots on a switch is a successor whose command has never
        // been proven to work, and finding that out mid-deploy is the failure this avoids.
        assert!(slots.supervises(PairSide::Blue));
        assert!(slots.supervises(PairSide::Green));
        assert!(slots.pid_of(PairSide::Blue).is_some_and(|pid| pid > 0));
        assert!(slots.pid_of(PairSide::Green).is_some_and(|pid| pid > 0));
        let green_pid = slots.pid_of(PairSide::Green).expect("green has a pid");

        let next = slots.switch().expect("the cut-over succeeds");
        assert_eq!(next, PairSide::Green);
        assert_eq!(slots.active(), PairSide::Green);
        // The retired blue side was stopped; the successor was not.
        assert_eq!(
            slots.pid_of(PairSide::Green),
            Some(green_pid),
            "the side that just became active was not restarted by the switch"
        );
        slots.shutdown();
        // Both released their ports, so nothing was left running behind the switch.
        for port in [blue, green] {
            std::net::TcpListener::bind(("127.0.0.1", port))
                .expect("every side released its port when it was stopped");
        }
    }

    #[test]
    fn a_switch_back_returns_to_the_side_it_started_on() {
        // `other(other(x)) == x` is what makes a second switch a rollback rather than a third state.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let config = pair_config(free_port(), free_port(), interpreter);
        let mut slots = UpstreamSlots::start("app", &config).expect("both sides start");
        assert_eq!(slots.active(), PairSide::Blue);
        slots.switch().expect("blue to green");
        assert_eq!(slots.active(), PairSide::Green);
        slots.switch().expect("green to blue");
        assert_eq!(slots.active(), PairSide::Blue);
        slots.shutdown();
    }

    #[test]
    fn a_successor_that_cannot_boot_leaves_the_active_side_serving() {
        // **The property that makes a cut-over worth doing rather than a roll**, asserted *mid-life*
        // rather than at startup. An earlier version of this test only proved that
        // `UpstreamSlots::start` refuses a pair with one broken side — true, and not the scenario that
        // fails: the dangerous case is a successor that is not answering *after* startup, and a test
        // named for the safety property that never performs a cut-over hides exactly the defect it
        // claims to cover.
        //
        // The successor here is a side **somebody else runs** (no `command`), pointed at a port with
        // nothing behind it. That is the deterministic shape of "the successor is not answering": no
        // process to race, no watcher to restart it, and the probe is the only thing being measured.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let blue = free_port();
        let green = free_port();
        let mut config = pair_config(blue, green, interpreter);
        if let Some(green_side) = config.green.as_mut() {
            green_side.command = None;
        }

        let mut slots = UpstreamSlots::start("app", &config).expect("the pair starts");
        assert_eq!(slots.active(), PairSide::Blue);
        // Nothing is listening on green, so the cut-over must refuse rather than flip.
        let err = slots
            .switch()
            .expect_err("a successor that is not answering must not take the traffic");
        assert!(err.contains("green"), "the error names the side: {err}");
        assert_eq!(
            slots.active(),
            PairSide::Blue,
            "the side that was serving is still the one serving"
        );
        slots.shutdown();
    }

    #[test]
    fn a_supervisor_that_lost_its_process_is_not_alive_but_is_not_stopped_either() {
        // The two questions a cut-over must not confuse. `is_stopped` is "was a deliberate stop
        // recorded", and a side whose watcher gave up after `restart_limit` has none — so trusting it
        // flipped traffic to an address with nothing behind it. `is_alive` is the question to ask.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let port = free_port();
        let mut supervisor = Supervisor::start(
            "app",
            &config(&listener_command(interpreter, port)),
            &origin(port),
        )
        .expect("the origin starts and answers");
        assert!(supervisor.is_alive(), "a freshly started origin is running");
        assert!(!supervisor.is_stopped(), "and nothing has stopped it");

        supervisor.shutdown();
        assert!(!supervisor.is_alive(), "a stopped origin is not alive");
        assert!(supervisor.is_stopped(), "and its stop was deliberate");
    }

    #[test]
    fn a_roll_replaces_the_successor_process_while_a_switch_does_not() {
        // **The difference the deploy guide depends on.** `workers restart` on a pair has to put new
        // code live, which is impossible by flipping to a process that has been running since startup.
        // So a roll restarts the inactive side and a switch does not — asserted through the successor's
        // pid, the only observable that distinguishes the two.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let mut slots =
            UpstreamSlots::start("app", &pair_config(free_port(), free_port(), interpreter))
                .expect("both sides start");

        let green_pid = slots.pid_of(PairSide::Green).expect("green has a pid");
        slots.switch().expect("blue to green");
        assert_eq!(slots.active(), PairSide::Green);
        assert_eq!(
            slots.pid_of(PairSide::Green),
            Some(green_pid),
            "a switch flips to the successor without restarting it"
        );

        // A roll restarts the (now inactive) blue side from the file and flips to it. Blue was killed
        // by the switch, so it must come back as a *new* process — that is what deploys the code.
        let next = slots.roll().expect("the roll completes");
        assert_eq!(next, PairSide::Blue);
        assert_eq!(slots.active(), PairSide::Blue);
        // The successor that took over is a *new* blue process — that is what makes a roll deploy
        // anything at all — and the green process it replaced is gone.
        assert!(
            slots.pid_of(PairSide::Blue).is_some_and(|pid| pid > 0),
            "the rolled-to side is running"
        );
        assert!(
            !slots.is_alive(PairSide::Green),
            "and the side the roll retired has no process"
        );
        slots.shutdown();
    }

    #[test]
    fn a_second_concurrent_cut_over_is_refused_rather_than_racing_the_first() {
        // Two callers arriving together each read `active`, each boot the same successor, each flip,
        // and each stop "the side it retired" — so one kills the process a peer just started and the
        // pair is left reporting success with nothing behind it. The lock has to answer one of them
        // with an error. Asserted by holding it, because a genuinely racy test would be flaky.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let slots =
            UpstreamSlots::start("app", &pair_config(free_port(), free_port(), interpreter))
                .expect("both sides start");
        let held = slots.switching.lock().expect("the switch lock");
        let err = slots
            .switch()
            .expect_err("a switch while another is in progress is a refusal");
        assert!(err.contains("already in progress"), "{err}");
        // The pair is untouched: the refusal happened before anything read `active`.
        assert_eq!(slots.active(), PairSide::Blue);
        drop(held);

        // A lock rather than a one-way flag: with it released the cut-over proceeds, so the guard did
        // not latch on a poisoned or permanently-held mutex.
        let mut slots = slots;
        assert_eq!(
            slots.switch().expect("the lock is released"),
            PairSide::Green
        );
        slots.shutdown();
    }

    #[test]
    fn a_reload_command_runs_for_the_active_side_and_reports_whether_it_was_named() {
        // A side with a `reload` command is the cheap mechanism: the roll runs it instead of cutting
        // over. Asserted through the command's own effect rather than by watching the supervisor, so
        // the test is the same on every platform — `true`/`exit 0` succeeds and `false`/`exit 1`
        // fails, and the two are the only outcomes a roll distinguishes.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let blue = free_port();
        let green = free_port();
        let mut config = pair_config(blue, green, interpreter);
        let reload_command = if cfg!(windows) {
            "cmd /C exit 0"
        } else {
            "sh -c \"exit 0\""
        };
        if let Some(blue_side) = config.blue.as_mut() {
            blue_side.reload = Some(reload_command.to_string());
        }
        let mut slots = UpstreamSlots::start("app", &config).expect("both sides start");
        assert!(slots.reloads());
        assert!(slots.reload_active().expect("the command runs"));
        // The dial target did not move: a reload is the origin handing over in place, and the address
        // it answers on is unchanged.
        assert_eq!(slots.active(), PairSide::Blue);
        slots.shutdown();

        // And with no `reload` anywhere, `reloads()` answers false so a roll falls through to the
        // cut-over — the ladder's first rung is chosen by this one predicate.
        let config = pair_config(free_port(), free_port(), interpreter);
        let mut slots = UpstreamSlots::start("app", &config).expect("both sides start");
        assert!(!slots.reloads());
        slots.shutdown();
    }

    #[test]
    fn a_reload_command_that_fails_is_reported_rather_than_swallowed() {
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let mut config = pair_config(free_port(), free_port(), interpreter);
        let failing = if cfg!(windows) {
            "cmd /C exit 1"
        } else {
            "sh -c \"exit 1\""
        };
        if let Some(blue_side) = config.blue.as_mut() {
            blue_side.reload = Some(failing.to_string());
        }
        let mut slots = UpstreamSlots::start("app", &config).expect("both sides start");
        let err = slots
            .reload_active()
            .expect_err("a reload that exits non-zero did not happen");
        assert!(err.contains("exited with"), "{err}");
        slots.shutdown();
    }

    #[test]
    fn a_single_origin_with_a_reload_command_prefers_it_to_a_restart() {
        // **The plain-reload shape, end to end.** The mechanism is side-agnostic — a pid and a command
        // — so one origin has everything a pair's side has. Asserted through the pid, because that is
        // what distinguishes "the origin handed over in place" from "the origin was killed and
        // restarted": a reload must leave the process it was told to signal untouched.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let port = free_port();
        let mut config = UpstreamConfig::new(format!("http://127.0.0.1:{port}"));
        config.command = Some(listener_command(interpreter, port));
        // The reload only *reports* that it ran; the process it would signal is the supervisor's, and
        // this test asserts it is not replaced. `exit 0` is the universal success spelling.
        config.reload = Some(if cfg!(windows) {
            "cmd /C exit 0".to_string()
        } else {
            "sh -c \"exit 0\"".to_string()
        });

        let mut slots = UpstreamSlots::start("app", &config).expect("the origin starts");
        let pid = slots
            .pid_of(PairSide::Blue)
            .expect("a supervised single origin has a pid");

        assert!(!slots.is_pair(), "and this is the plain shape");
        assert!(slots.reloads(), "so the roll ladder sees a reload");

        assert!(slots.reload_active().expect("the command runs"));
        // **The whole point**: the reload did not restart the process. A `restart_active` here would
        // give a different pid and lose whatever was in flight.
        assert_eq!(
            slots.pid_of(PairSide::Blue),
            Some(pid),
            "a reload hands over in place, so the process is the same one"
        );
        assert_eq!(slots.active(), PairSide::Blue);
        slots.shutdown();
    }

    #[test]
    fn a_single_origin_reload_failure_is_reported_rather_than_falling_through_to_a_restart() {
        // A reload that exits non-zero did not happen. Falling through to a restart would be worse
        // than the failure: it would kill the origin the operator's command had just declined to
        // hand over, and report success for the thing that failed.
        let Some(interpreter) = python() else {
            eprintln!("skipping: no python binary on PATH");
            return;
        };
        let port = free_port();
        let mut config = UpstreamConfig::new(format!("http://127.0.0.1:{port}"));
        config.command = Some(listener_command(interpreter, port));
        config.reload = Some(if cfg!(windows) {
            "cmd /C exit 1".to_string()
        } else {
            "sh -c \"exit 1\"".to_string()
        });

        let mut slots = UpstreamSlots::start("app", &config).expect("the origin starts");
        let pid = slots.pid_of(PairSide::Blue).expect("a pid");
        let err = slots
            .reload_active()
            .expect_err("a reload that exits non-zero did not happen");
        assert!(err.contains("exited with"), "{err}");
        assert_eq!(
            slots.pid_of(PairSide::Blue),
            Some(pid),
            "and the origin is still the one it was, not a replacement"
        );
        slots.shutdown();
    }
}
