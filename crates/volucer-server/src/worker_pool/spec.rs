//! What a worker is started from — or, for an attached pool, dialled at. The resolved
//! program, its arguments, its environment, and the checks that make a typo a startup error
//! by name rather than a confusing `CreateProcess` / `execvp` failure later. **No process is
//! created and no socket is opened here** — this module only decides *what* to reach.

use crate::error::{Result, ServerError};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use volucer_core::config::{
    AttachConfig, ChecksumMode, JobsPoolConfig, WorkerConfig, WorkerTransport,
};
use volucer_core::program::{resolve_program, split_command};
use volucer_worker::Checksum;

/// How a pool's slots are obtained: a process per slot, or a connection per slot.
///
/// The two are one type rather than two pools because everything above them is identical —
/// handshake, exchange thread, slot locking, recycling, metrics, calls, shutdown — and only the
/// first and last step differ: who creates the far end, and what "kill it" means. An attached
/// slot has no process to kill: closing its connection is the whole of the teardown, and the
/// supervisor that forked it decides what happens next.
///
/// Not `Clone`, for the reason [`Spec`] is not: the `Attach` arm owns the master it started, and a
/// copy would be a second owner of one process.
#[derive(Debug)]
pub(super) enum Launch {
    /// volucer starts the process itself.
    Spawn {
        /// The resolved program, so a missing interpreter is a startup error rather than a
        /// confusing `CreateProcess` / `execvp` failure later.
        binary: PathBuf,
        args: Vec<String>,
        working_dir: Option<PathBuf>,
        env: BTreeMap<String, String>,
        /// How to connect to the worker. See [`WorkerTransport`].
        transport: WorkerTransport,
        /// A `unix:` path **prefix** when the socket transport is on a unix socket.
        ///
        /// `None` means the loopback ephemeral port, which is what every configuration written
        /// before this key existed means. The slot index is appended to make one address per
        /// worker; the pool does that, not this struct, because the index is the pool's knowledge.
        ///
        /// On the spec rather than passed to `boot` for the same reason `checksum` is: a
        /// *replaced* worker must be reached the same way as the one it replaces, and a slot that
        /// respawned onto a different address would be a slot whose connection had moved.
        socket: Option<String>,
    },
    /// Somebody else started the process; volucer connects to it.
    Attach(AttachSpec),
}

/// The relay an `attach` backend connects to, and the master behind it when volucer starts one.
#[derive(Debug)]
pub(super) struct AttachSpec {
    /// `unix:/path` or `host:port`, already validated by the configuration model.
    pub(super) relay: String,
    /// How many connections to hold, which is how many requests run at once.
    pub(super) workers: u32,
    /// The master volucer started and supervises, or `None` when `command` was not set.
    ///
    /// **Held by the spec, not by the pool**, because a sweep needs it and a sweep reaches the
    /// spec: a successor is started and the predecessor stopped as part of one operation, and the
    /// spec is what every re-dial already clones. It is `Arc<Mutex<_>>` because starting a
    /// successor replaces the value the pool consults — a `&mut` reachable from `&self` would need
    /// the pool to hand out exclusive access on a request-free path, which it cannot.
    ///
    /// `None` is the ordinary `attach` deployment: somebody else's supervisor started the master,
    /// so a sweep can re-dial but can never deploy, and it says so instead of pretending.
    pub(super) supervisor: Option<Arc<Mutex<MasterHandle>>>,
}

/// The master behind an attached pool, when volucer started it.
///
/// Two values rather than one because a hand-over has two masters alive at once, and which one
/// goes is a decision the *sweep* makes after it has seen what the re-dials reached — not something
/// that can be expressed by replacing a single `Supervisor`.
#[derive(Debug)]
pub struct MasterHandle {
    /// The master the relay currently leads to.
    pub current: crate::attach_supervisor::Supervisor,
    /// The master the pool was on before, kept alive until the hand-over is confirmed.
    pub previous: Option<crate::attach_supervisor::Supervisor>,
    /// The `boot_id` of the master a hand-over is migrating *away from*, while one is in progress.
    ///
    /// The sweep's classification threshold, and it has to survive between passes: a hand-over under
    /// load takes several (a busy slot is not re-dialled), so a threshold recomputed from the pool at
    /// the start of each pass would be the *successor's* boot by the second one — and every slot that
    /// had already migrated would then be measured as "not newer" and reported `stale` for a deploy
    /// that had in fact shipped.
    ///
    /// `None` when no hand-over is running, which is also what a fresh start means.
    pub migrating_from: Option<u64>,
}

/// What a worker pool reaches: how to launch or attach, and the handshake-time policy every
/// slot must share.
///
/// Not `Clone`: an attached pool's spec owns the master it started, and a clone would be a second
/// owner of one process — dropping either would stop a master the other still needs. Every site
/// that used to clone a spec takes a reference instead.
#[derive(Debug)]
pub(super) struct Spec {
    pub(super) launch: Launch,
    /// The checksum policy to offer at handshake.
    ///
    /// On the spec rather than passed to `boot` because a *replaced* worker must be handshaken
    /// on the same terms as the one it replaces: a pool that negotiated `optional` at startup
    /// and then respawned a worker under `required` would have one worker verifying and the rest
    /// not, which is a difference nothing would report.
    pub(super) checksum: Checksum,
    /// How long one request may take before the slot's worker is replaced.
    ///
    /// On the spec rather than read from the configuration at each request, for the same reason
    /// `checksum` is: the value is a property of the pool this process built, and a reload does not
    /// change it — the deadlines a running pool enforces are the ones it started with, which is what
    /// `restart_only` says out loud.
    pub(super) request_timeout: Duration,
    /// The runtime that drives an attached worker's connection, or `None` for a spawned one.
    ///
    /// On the spec rather than passed to each `boot` because a *replacement* worker is booted from
    /// the same spec at twenty call sites, and a runtime that had to be handed in at each of them is
    /// a runtime that would eventually be forgotten at one — with the symptom being a replaced
    /// worker that silently reverted to the blocking exchange thread. The spec is already cloned into
    /// every replacement for the same reason.
    ///
    /// `None` for a spawned pool: its pipes are blocking and there is nothing to await. Kept as an
    /// `Option` on the one spec type rather than a second spec type, because everything else about
    /// reaching a worker is identical and two specs would be two sets of rules that must agree.
    pub(super) runtime: Option<Arc<crate::worker_pool::AsyncRuntime>>,
    /// How often to ping an idle worker, or `None` to never ping.
    ///
    /// On the spec rather than passed to each `boot` for the reason `checksum` and `runtime` are: a
    /// *replacement* worker joins the same keepalive as the one it replaces, and a period that had to
    /// be handed in at every replacement site is one that would eventually be forgotten at one — with
    /// the symptom being one slot that quietly stops being kept alive while its siblings are not.
    pub(super) keepalive: Option<Duration>,
    /// Whether each request should measure how long it waited for a slot.
    ///
    /// On the spec for the reason `keepalive` is: it is a property of this pool for its whole
    /// life rather than something read per request, and a *replacement* worker joins a pool whose
    /// measurement decision was already made at construction.
    pub(super) measure_wait: bool,
}

impl Spec {
    /// Split, resolve and check a configured worker command.
    ///
    /// Checked here rather than at spawn time so that a typo in `command` or `working_dir` is
    /// reported by name, before any port is bound and before a pool half-exists.
    pub(super) fn from_config(name: &str, config: &WorkerConfig) -> Result<Self> {
        let (program, args) =
            split_command(&config.command).map_err(|reason| ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            })?;
        let binary = resolve_program(&program);

        if !binary.is_file() {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "the worker program {} does not exist (from command {:?})",
                    binary.display(),
                    config.command
                ),
            });
        }

        if let Some(dir) = &config.working_dir {
            if !dir.is_dir() {
                return Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("working_dir {} is not a directory", dir.display()),
                });
            }
        }

        Ok(Spec {
            launch: Launch::Spawn {
                binary,
                args,
                working_dir: config.working_dir.clone(),
                env: config.env.clone(),
                transport: config.transport,
                socket: config.socket.clone(),
            },
            checksum: checksum_of(config.checksum),
            request_timeout: request_timeout_of(config.request_timeout, name)?,
            // **A socket-transport worker's connection is adoptable; a pipe's is not.**
            //
            // Not `None` for every spawned pool, which is what this said: the distinction that
            // matters is the *connection*, not who started the process. A `pipe` worker reaches the
            // slot through stdin/stdout, which has no descriptor a runtime can register, so it keeps
            // the exchange thread. A `socket` worker's connection is a unix socket or a loopback TCP
            // stream — the same two things an `attach` relay is — so the slot awaits it exactly as an
            // attached slot does, and the exchange thread disappears.
            //
            // Sized from `workers` for the same reason the attached runtime is: the connections are
            // readiness-driven, so a handful of threads holds the whole pool.
            runtime: match config.transport {
                WorkerTransport::Socket => Some(Arc::new(
                    crate::worker_pool::AsyncRuntime::start(name, config.workers as usize)
                        .map_err(|source| ServerError::Misconfigured {
                            backend: name.to_string(),
                            reason: format!("could not start the worker runtime: {source}"),
                        })?,
                )),
                WorkerTransport::Pipe => None,
            },
            keepalive: keepalive_of(config.idle_ping, name)?,
            measure_wait: config.measure_wait,
        })
    }

    /// Read a `[jobs.pool]` table into the same spec.
    ///
    /// A consumer pool is the same pool — boot, handshake, lease, recycle — so it is described by
    /// the same [`Spec`] rather than by a second one. The translation is the whole of the
    /// function, and it exists here rather than in `mod.rs` so that the fields which *are* a
    /// property of reaching a process (`transport`, `socket`) stay next to the code that acts on
    /// them.
    pub(super) fn from_jobs_config(name: &str, config: &JobsPoolConfig) -> Result<Self> {
        Self::from_config(
            name,
            &WorkerConfig {
                command: config.command.clone(),
                workers: config.workers,
                memory_limit: config.memory_limit,
                max_requests: config.max_jobs,
                working_dir: config.working_dir.clone(),
                request_timeout: None,
                idle_ping: None,
                env: config.env.clone(),
                services: Vec::new(),
                grpc_services: Vec::new(),
                grpc_serve_any: false,
                grpc_proto: Vec::new(),
                grpc_proto_services: Vec::new(),
                measure_wait: false,
                checksum: config.checksum,
                transport: config.transport,
                socket: config.socket.clone(),
                strip_headers: Vec::new(),
            },
        )
    }

    /// Read an `attach` backend's table.
    ///
    /// [`AttachConfig::validate`] has already refused a table whose values cannot mean what they
    /// look like, so this resolves rather than re-checks: the relay, the deadline, and — since
    /// `command` exists — the master, which is started here so that a command that cannot start is
    /// a startup failure rather than a sweep that discovers it later.
    ///
    /// **The `fork()` is still not volucer's.** [`crate::attach_supervisor`] starts the *supervisor*;
    /// the workers are forked by it, from an application it booted once. What volucer gains from
    /// starting the supervisor is the ability to start a **second** one and roll the pool onto it,
    /// which is the only way this backend can deploy at all.
    pub(super) fn from_attach_config(name: &str, config: &AttachConfig) -> Result<Self> {
        config
            .validate(name)
            .map_err(|reason| ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            })?;

        let relay = config
            .relay()
            .map_err(|reason| ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            })?;

        // The master first, when this deployment has one: a supervisor that cannot start must be
        // reported before a pool of slots is built around a relay it was supposed to publish.
        let supervisor = if config.supervises_master() {
            Some(Arc::new(Mutex::new(MasterHandle {
                current: crate::attach_supervisor::Supervisor::start(name, config, &relay)?,
                previous: None,
                migrating_from: None,
            })))
        } else {
            None
        };

        Ok(Spec {
            launch: Launch::Attach(AttachSpec {
                relay: relay.into_owned(),
                workers: config.workers,
                supervisor,
            }),
            checksum: checksum_of(config.checksum),
            // **This backend's own deadline.** It was hard-coded to the shared constant with a
            // comment claiming the value was configurable on "the backend it belongs to" — but an
            // `attach` backend *is* its own table, so there was no key to write and
            // `deny_unknown_fields` turned an attempt into a load error. A deployment whose
            // attached application legitimately takes longer than thirty seconds had no knob.
            request_timeout: config.request_timeout(name).map_err(|reason| {
                ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason,
                }
            })?,
            // **Started here, on the spec, so every replacement inherits it.** An attached
            // worker's transport is a socket, which the front-end's runtime drives instead of a
            // thread. The count is the pool's concurrency, which is what the runtime is sized from.
            runtime: Some(Arc::new(
                crate::worker_pool::AsyncRuntime::start(name, config.workers as usize).map_err(
                    |source| ServerError::Misconfigured {
                        backend: name.to_string(),
                        reason: format!("could not start the attach runtime: {source}"),
                    },
                )?,
            )),
            keepalive: keepalive_of(config.idle_ping, name)?,
            measure_wait: config.measure_wait,
        })
    }

    /// The program that is started, for the error paths that name one.
    ///
    /// `None` for an attached pool, which starts nothing: a failure there names the relay
    /// instead, through [`ServerError::Attach`].
    pub(super) fn binary(&self) -> Option<&PathBuf> {
        match &self.launch {
            Launch::Spawn { binary, .. } => Some(binary),
            Launch::Attach(_) => None,
        }
    }

    /// What this pool reaches, as an operator would name it: a command or a relay address.
    ///
    /// A socket-transport pool appends where it listens, because the transport is invisible on
    /// the wire and the address is the one thing an operator has to check when a worker will not
    /// connect. The prefix is shown rather than a slot's finished path: it is what the file says.
    pub(super) fn describe(&self) -> String {
        match &self.launch {
            Launch::Spawn {
                binary,
                args,
                transport,
                socket,
                ..
            } => {
                let mut line = binary.display().to_string();
                for arg in args {
                    line.push(' ');
                    line.push_str(arg);
                }
                if !transport.is_pipe() {
                    match socket {
                        Some(socket) => {
                            line.push_str(&format!(" ({} on {socket}.<slot>.sock)", transport));
                        }
                        // The loopback port is picked at bind time, so there is nothing to name
                        // here — saying "loopback" is still more than the transport alone says.
                        None => line.push_str(&format!(" ({transport} on a loopback port)")),
                    }
                }
                line
            }
            Launch::Attach(spec) => format!("{} (attached)", spec.relay),
        }
    }

    /// The worker socket bound by slot `index`, when this pool listens on unix sockets.
    ///
    /// `None` for a pipe, for an attached pool, and for a socket-transport pool whose address is
    /// a loopback port — the three cases in which volucer either binds nothing or lets the kernel
    /// choose.
    pub(super) fn worker_socket(&self, index: u32) -> Option<PathBuf> {
        match &self.launch {
            Launch::Spawn {
                transport, socket, ..
            } if !transport.is_pipe() => socket
                .as_deref()
                .map(|prefix| volucer_core::config::worker_socket_path(prefix, index)),
            _ => None,
        }
    }

    /// How many slots this spec asks for, when the spec itself decides.
    ///
    /// A spawned pool's `workers` lives on the configuration and is read by the caller, because
    /// `0` there means "one per CPU" and resolving that needs `worker_count`. An attached pool
    /// has no such convention — the supervisor already forked a specific number — so the count
    /// is part of the spec and there is nothing to resolve.
    pub(super) fn attached_workers(&self) -> Option<u32> {
        match &self.launch {
            Launch::Attach(spec) => Some(spec.workers),
            Launch::Spawn { .. } => None,
        }
    }
}

fn checksum_of(mode: ChecksumMode) -> Checksum {
    match mode {
        ChecksumMode::Required => Checksum::Required,
        ChecksumMode::Optional => Checksum::Optional,
    }
}

/// A configured `request_timeout_ms`, resolved or refused.
///
/// `None` means the pool's own default, which is the thirty seconds the constant always was. `0` is
/// refused rather than read as "no limit": a worker with no deadline can be lost for ever with the
/// slot it holds, and the pool has no way to tell that from a slow request — the two would be
/// indistinguishable until the pool ran out of slots.
fn request_timeout_of(
    configured: Option<volucer_core::TimeSpan>,
    backend: &str,
) -> Result<Duration> {
    match configured {
        None => Ok(crate::worker_pool::REQUEST_TIMEOUT),
        Some(timeout) if timeout.is_zero() => Err(ServerError::Misconfigured {
            backend: backend.to_string(),
            reason: format!(
                "request_timeout = {timeout} would give a worker no deadline at all, so a hung \
                 request could hold its slot for ever; write a span such as \"30s\" instead"
            ),
        }),
        Some(timeout) => Ok(timeout.as_duration()),
    }
}

/// A configured `idle_ping_ms`, resolved.
///
/// `None` and `Some(0)` both mean "never", which is what every configuration written before this key
/// existed means. Unlike `request_timeout_ms`, `0` is **not** refused: there, zero invited a
/// permanent hang, whereas here zero is the safe and correct pre-existing behaviour — a pool that
/// never pings is exactly what the server did until this key existed.
fn keepalive_of(
    configured: Option<volucer_core::TimeSpan>,
    _backend: &str,
) -> Result<Option<Duration>> {
    Ok(match configured {
        None => None,
        Some(span) if span.is_zero() => None,
        Some(span) => Some(span.as_duration()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_config(command: &str) -> WorkerConfig {
        WorkerConfig {
            command: command.to_string(),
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
            socket: Default::default(),
            strip_headers: Vec::new(),
        }
    }

    fn attach_config(workers: u32) -> AttachConfig {
        AttachConfig {
            relay: Some("unix:/run/app/workers.sock".to_string()),
            workers,
            max_requests: None,
            checksum: Default::default(),
            idle_ping: None,
            services: Vec::new(),
            grpc_services: Vec::new(),
            grpc_serve_any: false,
            grpc_proto: Vec::new(),
            grpc_proto_services: Vec::new(),
            measure_wait: false,
            request_timeout: None,
            command: None,
            working_dir: None,
            env: Default::default(),
            ready_timeout: None,
            restart_limit: None,
            restart_backoff: None,
            strip_headers: Vec::new(),
        }
    }

    #[test]
    fn a_missing_program_is_a_misconfiguration_not_a_panic() {
        let config = worker_config("definitely-not-a-php-binary worker.php");
        let err = Spec::from_config("test", &config).unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn a_working_directory_that_is_not_a_directory_is_refused() {
        // A path that certainly exists but is not a directory: the test binary itself.
        let binary = std::env::current_exe().expect("the test binary path");
        let mut config = worker_config(&binary.display().to_string());
        config.working_dir = Some(binary);
        let err = Spec::from_config("test", &config).unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "{err}");
    }

    #[test]
    fn an_empty_command_is_a_misconfiguration() {
        let err = Spec::from_config("test", &worker_config("")).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    /// **The transport, not the launch variant, decides whether a slot is awaited.**
    ///
    /// This is the regression test for a gate that used to read
    /// `matches!(launch, Launch::Attach(_)) && runtime.is_some()`, which conflated two different
    /// questions: *who started the process* and *who drives the connection*. A `worker` on the
    /// socket transport is spawned by this server and its connection is still a stream a runtime can
    /// register, so it belongs on the awaited path — and while the old gate was in place it silently
    /// took the threaded one, which is what made that arm cost ~11 µs per request more than it needed
    /// to.
    ///
    /// Asserted in both directions on purpose. A test that only checked "socket has a runtime" would
    /// pass against a spec that gave *every* spawned pool a runtime, and a pipe worker would then be
    /// handed a connection it cannot adopt.
    #[test]
    fn a_socket_worker_gets_a_runtime_and_a_pipe_worker_does_not() {
        // A program that exists and takes no arguments, so the spec resolves.
        let binary = std::env::current_exe().expect("the test binary path");
        let mut socket = worker_config(&binary.display().to_string());
        socket.transport = WorkerTransport::Socket;
        let runtime = Spec::from_config("test", &socket)
            .expect("a socket worker's spec resolves")
            .runtime;
        assert!(
            runtime.is_some(),
            "a socket-transport worker must carry a runtime, or its connection can never be awaited"
        );

        let mut pipe = worker_config(&binary.display().to_string());
        pipe.transport = WorkerTransport::Pipe;
        let runtime = Spec::from_config("test", &pipe)
            .expect("a pipe worker's spec resolves")
            .runtime;
        assert!(
            runtime.is_none(),
            "a pipe has no descriptor a runtime can register, so it must keep the exchange thread"
        );
    }

    #[test]
    fn an_attach_spec_carries_the_relay_and_its_connection_count() {
        let spec = Spec::from_attach_config("app", &attach_config(16)).expect("a valid relay");

        assert_eq!(Some(16), spec.attached_workers());
        assert!(spec.binary().is_none(), "an attached pool starts nothing");
        assert_eq!(
            "unix:/run/app/workers.sock (attached)",
            spec.describe(),
            "the relay is what an error should name"
        );
    }

    #[test]
    fn an_attach_spec_refuses_zero_workers_rather_than_resolving_it() {
        // `0` on a spawned pool means "one per CPU". Here that would silently disconnect every
        // child the supervisor forked, so the same number has to be refused instead.
        let err = Spec::from_attach_config("app", &attach_config(0)).unwrap_err();
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("at least 1"), "{err}");
    }
}
