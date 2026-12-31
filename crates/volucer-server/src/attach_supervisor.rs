//! Starting the **master** behind an `attach` backend, and handing over to a successor.
//!
//! Everything else in this tree either *is* the server or is reached by it. An `attach` backend
//! reaches a master somebody else started — unless `command` is set, and then it starts one, which
//! is what this module is for.
//!
//! # Why this exists at all
//!
//! An attached child is a `fork()` of its master, so it inherits the loaded classes and the OPcache
//! segment. That sharing is the entire reason the backend exists, and it has one consequence that
//! decides how this backend deploys:
//!
//! > **The master's heap is the code version.** Restarting children deploys nothing.
//!
//! So a deployment needs a *new master*, and the only way to install one without a gap is to run
//! two at once: the successor boots and publishes the relay, volucer re-dials onto it, and the
//! predecessor drains. Volucer cannot perform the `fork()` — a PHP process cannot pass a listening
//! socket to another one, `ext/sockets` has no `SCM_RIGHTS` — so it can only ever start the
//! supervisor and decide *when*.
//!
//! # One `Supervisor` is one master
//!
//! Deliberately, and it is what makes a hand-over expressible: [`Supervisor::start_successor`]
//! returns a **second** `Supervisor`, so both masters exist as values and the predecessor's
//! lifetime is decided by whether that value is kept. Dropping a `Supervisor` stops the process it
//! started, which is the only sane rule — a server that exits must not leave the master that forked
//! its workers alive with nothing holding its configuration.
//!
//! # The four properties, each of which is a way to be quietly wrong
//!
//! The same four [`crate::upstream_pool`] documents, and for the same reasons:
//!
//! 1. **A missing binary is a startup failure, not a 502 later.** A typo in `command` is reported
//!    where the file is read, naming the key.
//! 2. **The first dial must not race the boot.** A master that has just been started has not bound
//!    the relay — the SDK binds inside `serve()`, after the application boots — so a readiness gate
//!    is the difference between a deploy and a burst of failures.
//! 3. **A command that cannot start must not become a busy loop.** A command that exits in
//!    milliseconds plus an unbounded restarter is a core burned and a log filled.
//! 4. **An orphan is worse than a crash.** The child is adopted into the same process group the CGI
//!    pool uses, and every path out of [`Supervisor::start`] that does not return a `Supervisor`
//!    kills what it started — including the readiness timeout, where the process *is* running.
//!
//! # What "ready" means here, and why connecting is not enough
//!
//! `upstream_pool` probes by connecting, because an origin that accepts a TCP connection can serve
//! HTTP. A relay is different: a master binds **before** it can serve, and it publishes by
//! `rename()`ing onto a path the predecessor may still hold. A `connect()` that succeeds therefore
//! proves only that *something* is bound — possibly the master being replaced. So the gate completes
//! a real `HELLO`/`HELLO_ACK`, which is the same proof the pool itself needs and the only one about
//! answering rather than about listening.
//!
//! A predecessor that is still draining answers the same handshake, so this check is not by itself
//! proof that the *successor* is the one answering. That is what `boot_id` is for, and it is the
//! sweep's comparison, not this gate's.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use volucer_core::config::AttachConfig;
use volucer_core::program::{resolve_program, split_command};
use volucer_worker::{BoundedChannel, Checksum, HelloAck};

use crate::error::{Hint, Result, ServerError};
use crate::lifecycle::{self, LifecycleGuard};

/// The handshake policy the readiness gate offers.
///
/// `Required`, because the gate is not a slot: it must not negotiate anything on the pool's behalf,
/// and an unchecked frame on a probe would be a policy this process never agreed to. The real slots
/// negotiate through their own handshake.
const PROBE_CHECKSUM: Checksum = Checksum::Required;

/// How long a `connect` to a relay being probed may take before the probe counts as a miss.
///
/// This also bounds the handshake that follows, because `Endpoint::connect` arms
/// `SO_RCVTIMEO`/`SO_SNDTIMEO` on the socket it returns. Short on purpose: a master that is up
/// answers in microseconds, and one that is not will not become so because a single attempt waited
/// longer. The outer loop's `ready_timeout` bounds the whole wait; this bounds one attempt.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// How often the readiness gate looks again.
const PROBE_INTERVAL: Duration = Duration::from_millis(25);

/// How long a stopped master has to exit before it is killed.
///
/// Generous compared with a worker's two seconds, because a master is draining its own children:
/// the SDK gives them five seconds, and killing at two would truncate exactly the responses that
/// grace period exists to protect.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The default readiness gate for a successor, which has no configuration of its own.
///
/// The single source is [`volucer_core::config::DEFAULT_ATTACH_READY_MS`]; the test
/// `the_successor_gate_matches_the_configured_default` pins that the two agree. A local constant
/// that drifted would silently give a successor a different deadline from an ordinary start, which
/// is the kind of difference nothing reports: both numbers are plausible and only one was written.
const SUCCESSOR_READY_MS: u64 = volucer_core::config::DEFAULT_ATTACH_READY_MS;

/// What to run, resolved once.
///
/// Built before anything is spawned, so a command that cannot be split or a program that does not
/// exist is a startup failure naming the key rather than a partially started supervisor.
#[derive(Debug, Clone)]
struct Spec {
    binary: PathBuf,
    args: Vec<String>,
    working_dir: Option<PathBuf>,
    env: std::collections::BTreeMap<String, String>,
    /// The relay the master is told to listen on, exported as `VOLUCER_RELAY_SOCKET`.
    ///
    /// The one fact both halves need, and the SDK already resolves it from the environment on its
    /// side — so passing it here is what lets `command = "php supervisor.php"` carry no arguments
    /// and no second copy of the path.
    relay: String,
}

/// One master volucer started.
///
/// Dropping it stops the process, so a hand-over is expressed by holding two of these and dropping
/// the one that should go. See the module documentation for why the lifetime is the API.
#[derive(Debug)]
pub struct Supervisor {
    /// The backend name, for logs.
    name: String,
    /// The relay the master publishes, so a successor is pointed at the same path.
    relay: String,
    /// Resolved once, so a successor runs the *same* command as the master it replaces.
    spec: Spec,
    /// The process, behind a mutex because the readiness gate inspects it while the caller holds
    /// the value.
    child: Arc<Mutex<Child>>,
    /// Set before the process is signalled, so a stop is not mistaken for a crash by anything
    /// watching the value.
    stopping: Arc<AtomicBool>,
    /// Adopted so the process cannot outlive this one however this one ends.
    ///
    /// Not `_guard`: the field is never *read*, and that is the point — the guard reaps on drop, so
    /// holding it is the whole of its use. Named rather than underscored because `_guard` would
    /// read as "unused on purpose" to a reviewer wondering whether the adoption matters.
    #[allow(dead_code)]
    guard: LifecycleGuard,
}

impl Supervisor {
    /// Resolve `command` and start the master, waiting until a child answers a handshake.
    ///
    /// Every failure path kills what it started: the readiness timeout is the one that matters,
    /// because there the process *is* running and would otherwise hold the relay for ever.
    pub fn start(name: &str, config: &AttachConfig, relay: &str) -> Result<Self> {
        Self::start_after(name, config, relay, None)
    }

    /// The same, gated on a handshake that reports a `boot_id` **newer** than `newer_than`.
    ///
    /// `None` accepts any handshake, which is right for a first start: there is no earlier master
    /// to be confused with. A successor passes `Some(highest)`, because the relay still leads to
    /// the predecessor while the successor boots — see [`Supervisor::start_successor`].
    fn start_after(
        name: &str,
        config: &AttachConfig,
        relay: &str,
        newer_than: Option<u64>,
    ) -> Result<Self> {
        let spec = Spec::resolve(name, config)?;

        let guard = LifecycleGuard::new(&format!("volucer-{name}-master")).map_err(|source| {
            ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("could not create the master's lifecycle guard: {source}"),
            }
        })?;

        let mut child = spawn(&spec)?;
        if let Err(source) = guard.adopt(&child) {
            // Not adopted, so nothing else will reap it. A process that already exited is not a
            // lifecycle failure, and saying "job object" would hide the real reason.
            let exit = child.try_wait();
            let _ = lifecycle::kill(&mut child);
            let _ = child.wait();
            return Err(match exit {
                Ok(Some(status)) => ServerError::StartupExited {
                    binary: spec.binary.clone(),
                    status: status.to_string(),
                    hint: Hint::default(),
                },
                _ => ServerError::Spawn {
                    binary: spec.binary.clone(),
                    source,
                },
            });
        }

        let supervisor = Supervisor {
            name: name.to_string(),
            relay: relay.to_string(),
            spec,
            child: Arc::new(Mutex::new(child)),
            stopping: Arc::new(AtomicBool::new(false)),
            guard,
        };
        supervisor.await_ready(config.ready_timeout(), newer_than)?;
        Ok(supervisor)
    }

    /// Start a second master, alongside this one, and wait until **it** — not the predecessor — is
    /// answering.
    ///
    /// This is the hand-over, and the ordering inside it is the whole of why it drops nothing: the
    /// successor is started **while the predecessor is still serving**, so the relay path is never
    /// unbound. The SDK publishes by `rename()`ing a temporary name onto the path, which is atomic
    /// and leaves the predecessor's inode reachable through the connections it already holds.
    ///
    /// # `newer_than` is not optional, and the reason is the bug it was found by
    ///
    /// A readiness probe that merely completes a handshake proves *something* is answering — and
    /// while a successor boots, the relay still leads to the predecessor, which answers perfectly.
    /// So the gate would pass instantly, the sweep would re-dial onto the old master, and every slot
    /// would (correctly) report `stale` while a half-booted successor sat in the background. Found
    /// by running the hand-over end to end: the report said "the same master as before" for a
    /// hand-over that had never started.
    ///
    /// `newer_than` is the pool's highest current `boot_id`, so the gate waits for a handshake that
    /// carries a *strictly greater* one — which only the successor can produce. That is the whole
    /// reason `boot_id` is an ordered timestamp rather than an opaque id.
    ///
    /// The predecessor is *not* stopped here. A successor that boots and then proves unable to serve
    /// must leave the deployment exactly as it was, so stopping is a separate decision — drop this
    /// `Supervisor` once the successor is confirmed to be the one answering.
    ///
    /// The command is this master's own, resolved at startup, rather than re-read from the
    /// configuration. A successor must run the same program as the master it replaces; reading the
    /// table again would let a `command` edited between the two starts produce a hand-over onto an
    /// entirely different application.
    pub fn start_successor(&self, newer_than: u64) -> Result<Supervisor> {
        let successor = Supervisor::start_after(
            &self.name,
            &self.spec.as_config(),
            &self.relay,
            Some(newer_than),
        )?;

        tracing::info!(
            backend = %self.name,
            relay = %self.relay,
            pid = successor.pid(),
            "started a successor master; the relay now leads to it and the previous one keeps \
             serving the requests it already holds"
        );

        Ok(successor)
    }

    /// The pid of the master this value owns.
    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap_or_else(|p| p.into_inner()).id()
    }

    /// Stop the master and wait for it to be gone.
    ///
    /// `SIGTERM` first, because the SDK's handler is what stops the accept loop and gives the
    /// serving children five seconds to finish — the graceful half. `SIGKILL` is the fallback, never
    /// the first move.
    pub fn stop(&mut self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        signal_term(child.id());

        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }

        tracing::warn!(
            backend = %self.name,
            pid = child.id(),
            "the master did not exit within its grace period; killing it"
        );
        let _ = lifecycle::kill(&mut child);
        let _ = child.wait();
    }

    /// Wait until a handshake on the relay is answered — by a master newer than `newer_than`, when
    /// one is named — or report why it was not.
    ///
    /// The loop checks the child for an exit on every pass, so a command that cannot start is
    /// reported at once rather than after the full timeout — the difference an operator reads as
    /// "broken" rather than as "slow".
    fn await_ready(&self, timeout: Duration, newer_than: Option<u64>) -> Result<()> {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            {
                let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Err(ServerError::StartupExited {
                            binary: self.spec.binary.clone(),
                            status: status.to_string(),
                            hint: Hint::default(),
                        })
                    }
                    Ok(None) => {}
                    Err(source) => return Err(ServerError::Io(source)),
                }
            }

            if let Some(ack) = handshake_probe(&self.relay) {
                // A handshake is proof that *something* answers, which is all a first start needs.
                // For a successor it is not proof of the right thing: the relay still leads to the
                // predecessor, whose handshake is indistinguishable from the successor's except for
                // this one field. So the gate waits for a strictly newer boot, and a predecessor
                // answering is a miss rather than a success.
                let newer = newer_than.is_none_or(|threshold| ack.boot_id > threshold);
                if newer {
                    return Ok(());
                }
                tracing::debug!(
                    backend = %self.name,
                    boot_id = ack.boot_id,
                    ?newer_than,
                    "a handshake answered, but from a master no newer than the one being replaced; \
                     still waiting for the successor to publish the relay"
                );
            }

            std::thread::sleep(PROBE_INTERVAL);
        }

        Err(ServerError::StartupTimeout {
            binary: self.spec.binary.clone(),
            address: self.relay.clone(),
            timeout,
            hint: Hint::default(),
        })
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // `stop` is idempotent: after it, the child has exited and this second pass returns from
        // `try_wait` immediately. An explicit `stop` followed by a drop is the ordinary path.
        self.stop();
    }
}

impl Spec {
    /// Resolve the configured command, or report the key that named something unusable.
    fn resolve(name: &str, config: &AttachConfig) -> Result<Self> {
        let Some(command) = config.command.as_deref() else {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "backends.{name}.command is not set, so there is no master to start"
                ),
            });
        };

        let parts = split_command(command).map_err(|reason| ServerError::Misconfigured {
            backend: name.to_string(),
            reason: format!("backends.{name}.command: {reason}"),
        })?;
        let (program, args) = parts;
        if program.is_empty() {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!("backends.{name}.command is empty"),
            });
        }

        let binary = resolve_program(&program);
        if !binary.is_file() {
            return Err(ServerError::Misconfigured {
                backend: name.to_string(),
                reason: format!(
                    "backends.{name}.command: the master program {} does not exist (from \
                     command {command:?})",
                    binary.display()
                ),
            });
        }

        // Refused here rather than at the spawn, because a working directory that does not exist is
        // a configuration mistake and the child's own error would be a `chdir` failure with no key
        // named. `upstream_pool` makes the same check for the same reason.
        if let Some(dir) = &config.working_dir {
            if !dir.is_dir() {
                return Err(ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!(
                        "backends.{name}.working_dir {} is not a directory",
                        dir.display()
                    ),
                });
            }
        }

        Ok(Spec {
            binary,
            args,
            working_dir: config.working_dir.clone(),
            env: config.env.clone(),
            relay: config
                .relay()
                .map_err(|reason| ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason,
                })?
                .into_owned(),
        })
    }

    /// This spec as a configuration a successor can be started from.
    ///
    /// Round-tripping through `AttachConfig` rather than adding a second constructor keeps one place
    /// that turns a command line into a process. The command is re-joined from the **resolved**
    /// binary and arguments, which is what makes a successor identical rather than merely similar:
    /// `resolve_program` may have turned a name into a path, and re-resolving a name that has since
    /// changed on `PATH` would hand the pool to a different program.
    fn as_config(&self) -> AttachConfig {
        let mut command = shell_quote(&self.binary.to_string_lossy());
        for arg in &self.args {
            command.push(' ');
            command.push_str(&shell_quote(arg));
        }

        AttachConfig {
            // The successor is started by `Supervisor::start`, which is handed the relay
            // separately — so this is only a placeholder it overwrites. Nothing reads it: the
            // value that reaches the *process* is the one `spawn` exports, from `Spec::relay`.
            relay: Some(self.relay.clone()),
            workers: 1,
            max_requests: None,
            checksum: Default::default(),
            measure_wait: false,
            idle_ping: None,
            services: Vec::new(),
            grpc_services: Vec::new(),
            grpc_serve_any: false,
            grpc_proto: Vec::new(),
            grpc_proto_services: Vec::new(),
            request_timeout: None,
            command: Some(command),
            working_dir: self.working_dir.clone(),
            env: self.env.clone(),
            ready_timeout: Some(volucer_core::config::TimeSpan::from_millis(
                SUCCESSOR_READY_MS,
            )),
            restart_limit: None,
            restart_backoff: None,
            strip_headers: Vec::new(),
        }
    }
}

/// Quote one argument so the same tokenizer the configuration uses reads it back as one word.
///
/// Needed because the round trip is through the *text* form: an argument containing a space would
/// otherwise split into two, and a successor would start with different arguments from the master
/// it is replacing — a difference nothing reports, because both commands look plausible.
fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:=@+%".contains(c))
    {
        return arg.to_string();
    }
    format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Start the resolved command with the lifecycle protection every other spawn here uses.
fn spawn(spec: &Spec) -> Result<Child> {
    let mut command = Command::new(&spec.binary);
    command.args(&spec.args);
    command.stdin(Stdio::null());
    // Diagnostics stay readable rather than captured: the master's stderr is where its own log lines
    // go, and volucer's job here is to start it, not to speak for it.
    command.stdout(Stdio::inherit());
    command.stderr(Stdio::inherit());
    if let Some(dir) = &spec.working_dir {
        command.current_dir(dir);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    // **The relay, in the one variable both sides read.** The master needs to know where to listen
    // and volucer needs to know where to dial, and the SDK resolves this variable on its side
    // (`Supervisor::RELAY_ENV`) exactly as the configuration does when `relay` is omitted. Passing
    // it here is what lets a `command` be just `php supervisor.php` — no argv to keep in step with
    // a configuration file, and no second copy of the path that can drift from the first.
    //
    // Set *after* the configured `env`, because the address is the configuration's: a deployment
    // that wrote `VOLUCER_RELAY_SOCKET` into a backend's `env` has made a statement about where the
    // master listens, and it is not one this process can honour while dialling somewhere else.
    command.env(volucer_core::config::RELAY_SOCKET_ENV, &spec.relay);
    lifecycle::configure_command(&mut command);

    lifecycle::spawn(command).map_err(|source| ServerError::Spawn {
        binary: spec.binary.clone(),
        source,
    })
}

/// Ask a master to stop, where the platform has signals to ask with.
fn signal_term(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: `kill` on a pid this process started is a documented, safe call. A pid that has
        // already exited answers `ESRCH`, which is ignored: the wait in `stop` sees the exit anyway.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        // Windows has no `attach` — the SDK's supervisor needs `pcntl` — so this arm exists only so
        // the module compiles there. `kill` in `stop` is the whole of the stop.
        let _ = pid;
    }
}

/// Complete one `HELLO`/`HELLO_ACK` on the relay, returning the ack or `None`.
///
/// A new connection per probe, closed straight after: a master forks a child per accepted connection
/// and that child exits as soon as its handshake has been answered, so a probe costs one fork. That
/// is deliberate — it proves the whole path the pool will use, rather than the weaker fact that
/// something is listening.
fn handshake_probe(relay: &str) -> Option<HelloAck> {
    let endpoint = volucer_fcgi::Endpoint::parse(relay).ok()?;
    // The endpoint's own connect timeout is the deadline: `Endpoint::connect` sets
    // `SO_RCVTIMEO`/`SO_SNDTIMEO` for the handshake it expects to follow, which is what bounds the
    // read below as well. A master that accepts and then says nothing therefore ends one attempt
    // rather than the whole startup.
    let stream = endpoint.connect(Some(PROBE_TIMEOUT)).ok()?;
    let reader = stream.try_clone_stream().ok()?;
    let mut channel = BoundedChannel::new(stream, reader);
    channel.offer_no_checksum(PROBE_CHECKSUM == Checksum::Optional);
    channel.handshake().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(command: &str) -> AttachConfig {
        AttachConfig {
            relay: Some("unix:/run/app/workers.sock".to_string()),
            workers: 4,
            max_requests: None,
            checksum: Default::default(),
            measure_wait: false,
            idle_ping: None,
            services: Vec::new(),
            grpc_services: Vec::new(),
            grpc_serve_any: false,
            grpc_proto: Vec::new(),
            grpc_proto_services: Vec::new(),
            request_timeout: None,
            command: Some(command.to_string()),
            working_dir: None,
            env: Default::default(),
            ready_timeout: Some(volucer_core::config::TimeSpan::from_millis(400)),
            restart_limit: None,
            restart_backoff: None,
            strip_headers: Vec::new(),
        }
    }

    /// A missing program is refused by name, not spawned and discovered later.
    #[test]
    fn a_missing_command_program_is_refused_by_name_not_spawned() {
        let err = Spec::resolve("app", &config("definitely-not-a-program --serve"))
            .expect_err("a missing program must not resolve");
        assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(
            err.to_string().contains("app.command"),
            "the message names the key: {err}"
        );
    }

    /// A command that exits at once is a startup failure, and promptly.
    ///
    /// The distinction that matters: a master that could not boot at all must say so at once rather
    /// than after `ready_timeout_ms`, which is what an operator reads as "slow".
    #[test]
    fn a_command_that_exits_at_once_is_a_startup_failure_not_a_timeout() {
        let command = if cfg!(windows) {
            "cmd /C exit 3"
        } else {
            "sh -c \"exit 3\""
        };
        let err = Supervisor::start("app", &config(command), "unix:/nonexistent/relay.sock")
            .expect_err("a master that cannot start must not be reported as ready");
        assert!(matches!(err, ServerError::StartupExited { .. }), "{err}");
    }

    /// A working directory that is not a directory is refused rather than used.
    #[test]
    fn a_working_directory_that_is_not_a_directory_is_refused() {
        let mut config = config(if cfg!(windows) {
            "cmd /C exit 0"
        } else {
            "true"
        });
        config.working_dir = Some(PathBuf::from("definitely-not-a-directory"));
        let err =
            Spec::resolve("app", &config).expect_err("a bad working directory must not resolve");
        assert!(err.to_string().contains("is not a directory"), "{err}");
    }

    /// **A successor runs the command it was started with, not the one the file now says.**
    ///
    /// The hand-over depends on this: a `command` edited between starting a master and asking for a
    /// successor would otherwise hand the pool over to a different application, and the report would
    /// say the roll succeeded because a new master answered — which it would have, just not with the
    /// code that was on disk when the sweep began.
    #[test]
    fn a_successor_inherits_the_resolved_command_rather_than_re_reading_the_file() {
        let spec = Spec::resolve("app", &config("php /srv/app/supervisor.php --flag"))
            .expect("the command resolves");
        let carried = spec.as_config();

        let command = carried.command.expect("the command is carried");
        assert!(
            command.contains("/srv/app/supervisor.php"),
            "the program survives the round trip: {command}"
        );
        assert!(
            command.contains("--flag"),
            "and so do its arguments: {command}"
        );
        assert_eq!(
            Some(SUCCESSOR_READY_MS),
            carried
                .ready_timeout
                .map(volucer_core::config::TimeSpan::as_millis),
            "and the successor's readiness gate is the default one, not `None` (which would mean \
             the master must answer instantly)"
        );
    }

    /// An argument containing a space survives the round trip as **one** argument.
    ///
    /// The carry is through the textual command, so an unquoted space would split the successor's
    /// argument list — and a command line that differs by one argument is exactly the difference
    /// nothing reports, because both look plausible.
    #[test]
    fn an_argument_with_a_space_survives_the_round_trip() {
        let quoted = shell_quote("/srv/my app/supervisor.php");
        assert_eq!("\"/srv/my app/supervisor.php\"", quoted);
        assert_eq!(
            "/srv/my app/supervisor.php",
            split_command(&quoted).expect("the quoted form tokenizes").0,
            "the tokenizer must read the quotes back as one word"
        );

        // An ordinary path is left alone, so the common case stays readable in a log.
        assert_eq!(
            "/srv/app/supervisor.php",
            shell_quote("/srv/app/supervisor.php")
        );
        assert_eq!(
            "--define=a:1",
            split_command(&shell_quote("--define=a:1"))
                .expect("punctuation is not quoted")
                .0
        );
    }

    /// The local default and the configured one are the same number.
    ///
    /// A copy that drifted would give a successor a different deadline from an ordinary start, and
    /// nothing would report it: both values are plausible and only one is what an operator wrote.
    #[test]
    fn the_successor_gate_matches_the_configured_default() {
        assert_eq!(
            volucer_core::config::DEFAULT_ATTACH_READY_MS,
            SUCCESSOR_READY_MS,
            "the mirror must be the value, not a similar one"
        );
    }
}
