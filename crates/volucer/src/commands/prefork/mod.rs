//! `volucer serve` for an `embedded_prefork` deployment.
//!
//! Two fork levels:
//!
//! - the **supervisor** is PHP-free, binds the listening sockets once, forks the manager, and
//!   restarts or replaces it;
//! - the **manager** starts the NTS engine once and forks one worker per configured process;
//! - each **worker** adopts the inherited engine, builds a single-threaded HTTP runtime, adopts the
//!   inherited listening sockets and serves.
//!
//! On Linux the supervisor holds each listener as a **bound-but-not-listening** reservation socket
//! and every worker binds its own listening socket on the same address with `SO_REUSEPORT`, so the
//! kernel distributes incoming connections across the workers instead of one shared accept queue
//! being pulled by all of them. Elsewhere one listening socket is bound once and inherited.
//!
//! The supervisor and the manager never create a tokio runtime; the worker is the only process that
//! does, after the fork.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use volucer_core::config::{BackendConfig, CacheDriver, Config, EmbeddedPreforkConfig};
use volucer_core::sites::Sites;
use volucer_http::{HttpLimits, HttpListener, ListenerSettings, ReloadHandles};
use volucer_server::Dispatcher;

use crate::resolution::{resolve_document_root, resolve_error_pages, resolve_sendfile};
use crate::runtime::build_observability_with_exporter;
use crate::*;

type Result<T> = std::result::Result<T, ServerError>;

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;
const WNOHANG: i32 = 1;
/// How long the supervisor waits for a fresh manager to report that it is serving.
const MANAGER_READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the manager waits for one forked worker to report that it is serving.
const WORKER_READY_TIMEOUT: Duration = Duration::from_secs(30);

extern "C" {
    fn fork() -> i32;
    fn kill(pid: i32, signal: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn getpid() -> i32;
    fn getppid() -> i32;
    fn _exit(status: i32) -> !;
}

/// Whether this configuration uses the prefork path.
pub(crate) fn is_prefork(config: &Config) -> bool {
    config
        .backends
        .values()
        .any(|backend| matches!(backend, BackendConfig::EmbeddedPrefork(_)))
}

/// Supervisor entry point, called from `serve` when the configuration is a prefork one.
pub(crate) fn serve(
    source: &Source,
    mut config: Config,
    document_root_flag: Option<&Path>,
    front_controller_flag: Option<&str>,
    max_connections_flag: Option<usize>,
) -> Result<()> {
    validate_shape(&config)?;
    let max_connections = max_connections_flag.unwrap_or_else(|| config.server.max_connections());

    // The command line describes the default site; a site states its own root and controller. The
    // rule is `serve`'s, repeated here because the prefork path never reaches that function's
    // body.
    if !config.sites.is_empty() {
        if document_root_flag.is_some() {
            return Err(ServerError::Misconfigured {
                backend: "<cli>".to_string(),
                reason: "--document-root cannot be combined with [sites]: each site states its \
                         own document_root"
                    .to_string(),
            });
        }
        if front_controller_flag.is_some() {
            return Err(ServerError::Misconfigured {
                backend: "<cli>".to_string(),
                reason: "--front-controller cannot be combined with [sites]: each site states its \
                         own front_controller"
                    .to_string(),
            });
        }
    }

    let sockets = Sockets::bind(&config)?;
    let document_root = crate::resolution::absolute_document_root(&resolve_document_root(
        document_root_flag,
        &config,
    ));
    let front_controller = config
        .server
        .resolve_front_controller(front_controller_flag);

    println!("volucer");
    println!("  document root:    {}", document_root.display());
    println!(
        "  front controller: {}",
        front_controller
            .as_deref()
            .unwrap_or("(none: only real .php files are served)")
    );
    println!("  backends:         {}", config.backends.len());
    let (_name, embedded) = prefork_backend(&config)?;
    println!("  processes:        {}", embedded.processes);
    println!("  mode:             {}", embedded.mode.describe());
    println!("  reactor:          {}", embedded.reactor().describe());
    if config.server.cache.is_enabled() {
        println!("  cache:            enabled (memory driver, one cache per worker process)");
    }
    // The same `http:`/`https:` lines `serve` prints, so a tool that reads a deployment's
    // listeners does not have to know which process layout produced them.
    let tls_on_http = config.server.tls.is_some() && config.server.https.is_none();
    match &sockets.http {
        Some(bound) => println!(
            "  http:             {}{}",
            bound.address(),
            if tls_on_http { " (https)" } else { "" }
        ),
        None => println!("  http:             (disabled)"),
    }
    match &sockets.https {
        Some(bound) => println!("  https:            {} (https)", bound.address()),
        None if config.server.tls.is_some() => println!("  https:            (disabled)"),
        None => {}
    }
    println!("press Ctrl-C to stop");

    let stop = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));
    let roll = Arc::new(AtomicBool::new(false));
    install_supervisor_signals(&stop, &reload, &roll);

    let mut manager = spawn_manager(
        &config,
        &sockets,
        &source.dir(),
        &document_root,
        front_controller.as_deref(),
        max_connections,
    )?;

    let mut stopping = false;
    let mut stop_deadline: Option<Instant> = None;
    let mut restart_at: Option<Instant> = None;
    let mut failures: u32 = 0;

    loop {
        if (reload.swap(false, Ordering::SeqCst) || roll.swap(false, Ordering::SeqCst)) && !stopping
        {
            match source.load() {
                Ok(new_config) => match validate_shape(&new_config) {
                    Ok(()) => {
                        if !sockets.same_addresses(&new_config) {
                            tracing::error!(
                                "prefork reload refused: changing a listener address needs a \
                                 restart; keeping the bound sockets"
                            );
                        } else {
                            let new_controller = new_config
                                .server
                                .resolve_front_controller(front_controller_flag);
                            match spawn_manager(
                                &new_config,
                                &sockets,
                                &source.dir(),
                                &document_root,
                                new_controller.as_deref(),
                                max_connections,
                            ) {
                                Ok(new_manager) => {
                                    tracing::info!("prefork: a new manager generation is serving");
                                    let old = manager;
                                    terminate(old, SIGTERM);
                                    manager = new_manager;
                                    config = new_config;
                                }
                                Err(err) => tracing::error!("prefork reload refused: {err}"),
                            }
                        }
                    }
                    Err(err) => tracing::error!("prefork reload refused: {err}"),
                },
                Err(err) => tracing::error!("prefork reload failed: {err}"),
            }
        }

        while let Some((pid, normal)) = reap_nonblocking() {
            if pid != manager {
                continue;
            }
            manager = 0;
            if stopping {
                continue;
            }
            if !normal {
                tracing::error!(pid, "the prefork manager exited abnormally");
            } else {
                tracing::warn!(pid, "the prefork manager exited; starting a new one");
            }
            failures = (failures + 1).min(5);
            restart_at = Some(Instant::now() + Duration::from_millis(200 * (1u64 << failures)));
        }

        if manager == 0 && !stopping && restart_at.is_some_and(|at| Instant::now() >= at) {
            restart_at = None;
            match spawn_manager(
                &config,
                &sockets,
                &source.dir(),
                &document_root,
                front_controller.as_deref(),
                max_connections,
            ) {
                Ok(pid) => {
                    tracing::info!(pid, "a replacement prefork manager is serving");
                    manager = pid;
                    failures = 0;
                }
                Err(err) => {
                    tracing::error!("could not start a replacement prefork manager: {err}");
                    failures = (failures + 1).min(5);
                    restart_at =
                        Some(Instant::now() + Duration::from_millis(200 * (1u64 << failures)));
                }
            }
        }

        if stop.load(Ordering::SeqCst) && !stopping {
            stopping = true;
            tracing::info!("stopping prefork; draining workers");
            terminate(manager, SIGTERM);
            stop_deadline =
                Some(Instant::now() + config.server.shutdown_timeout() + Duration::from_secs(10));
        }
        if stopping {
            if manager <= 0 {
                println!("stopped");
                return Ok(());
            }
            if stop_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                tracing::error!("prefork drain deadline reached; killing the manager");
                terminate(manager, SIGKILL);
                reap_blocking(manager);
                println!("stopped");
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Kill a child and reap it without blocking the supervisor forever.
fn terminate(pid: i32, signal: i32) {
    if pid > 0 {
        // SAFETY: kill(2) with a pid this process created.
        let _ = unsafe { kill(pid, signal) };
    }
}

/// A reaped child's pid and whether it exited successfully.
fn reap_nonblocking() -> Option<(i32, bool)> {
    let mut status = 0;
    // SAFETY: waitpid(2) writes one int to a valid stack pointer.
    let pid = unsafe { waitpid(-1, &mut status, WNOHANG) };
    if pid <= 0 {
        return None;
    }
    let normal = (status & 0x7f) == 0 && ((status >> 8) & 0xff) == 0;
    Some((pid, normal))
}

/// Wait for one specific child to exit, discarding its status.
fn reap_blocking(pid: i32) {
    let mut status = 0;
    // SAFETY: waitpid(2) writes one int to a valid stack pointer.
    let _ = unsafe { waitpid(pid, &mut status, 0) };
}

fn prefork_backend(config: &Config) -> Result<(&str, &EmbeddedPreforkConfig)> {
    let mut found = None;
    for (name, backend) in &config.backends {
        match backend {
            BackendConfig::EmbeddedPrefork(embedded) => {
                if found.is_some() {
                    return Err(ServerError::Misconfigured {
                        backend: name.clone(),
                        reason: "two embedded_prefork backends cannot share one worker process"
                            .to_string(),
                    });
                }
                found = Some((name.as_str(), embedded));
            }
            other => {
                return Err(ServerError::Misconfigured {
                    backend: name.clone(),
                    reason: format!(
                        "an embedded_prefork deployment cannot combine a {} backend in the same \
                         configuration yet",
                        other.kind()
                    ),
                });
            }
        }
    }
    found.ok_or_else(|| ServerError::Misconfigured {
        backend: "<prefork>".to_string(),
        reason: "no embedded_prefork backend is configured".to_string(),
    })
}

fn validate_shape(config: &Config) -> Result<()> {
    let bad = |reason: &str| {
        Err(ServerError::Misconfigured {
            backend: "<prefork>".to_string(),
            reason: reason.to_string(),
        })
    };
    if config.server.fastcgi.is_some() {
        return bad("embedded_prefork does not support a FastCGI listener yet");
    }
    if config.server.http3.is_some() {
        return bad("embedded_prefork does not support [server.http3] yet");
    }
    if config.server.acme.is_some()
        || config
            .sites
            .values()
            .any(|site| site.acme.as_ref().is_some_and(|acme| acme.issues()))
    {
        return bad("embedded_prefork does not support ACME in its forked workers yet");
    }
    if config.status.is_some() {
        return bad("embedded_prefork does not support [status] yet");
    }
    if !config.kv.is_empty() || config.lock.is_some() || config.rpc.is_some() {
        return bad("embedded_prefork does not support [kv], [lock] or [rpc] yet");
    }
    if config
        .jobs
        .as_ref()
        .is_some_and(|jobs| !jobs.consume.is_empty())
    {
        return bad("embedded_prefork does not support [jobs] consumers yet");
    }
    if config.sites.values().any(|site| site.websockets.is_some()) {
        return bad("embedded_prefork does not support WebSocket endpoints yet");
    }
    if !config.server.reload.is_empty()
        || config.sites.values().any(|site| {
            site.reload
                .as_ref()
                .is_some_and(|reload| !reload.is_empty())
        })
    {
        return bad("embedded_prefork does not support [reload] watchers yet");
    }
    if config.server.cache.is_enabled() {
        if config.server.cache.driver == CacheDriver::Disk
            || config
                .server
                .cache
                .pools
                .values()
                .any(|pool| pool.driver == Some(CacheDriver::Disk))
        {
            return bad(
                "embedded_prefork cache pools must use driver = \"memory\" until the disk lock is \
                 multi-process safe; each worker has its own memory cache",
            );
        }
        if config.server.cache.epoch.driver.is_shared() {
            return bad("embedded_prefork does not support a shared cache epoch yet");
        }
    }
    Ok(())
}

/// The accept backlog of a prefork listener, matching the multi-runtime listener's.
#[cfg(target_os = "linux")]
const LISTEN_BACKLOG: i32 = 1024;

/// How the supervisor holds an endpoint before any fork.
enum Holding {
    /// Linux: a socket bound to the address but **not listening**, with `SO_REUSEPORT` set. It
    /// reserves the port without forming an accept queue, and every worker binds its own listening
    /// socket on the same address with `SO_REUSEPORT`, so the kernel spreads connections over the
    /// workers instead of all of them pulling from one shared queue.
    #[cfg(target_os = "linux")]
    Reserved {
        /// Held for the process lifetime so the port stays reserved.
        _reservation: socket2::Socket,
        bind_addr: std::net::SocketAddr,
    },
    /// Elsewhere: one listening socket, bound and listening, inherited by every worker.
    Inherited(TcpListener),
}

/// One endpoint the supervisor holds before any fork.
struct Bound {
    /// The endpoint as configured, for the reload comparison and for messages.
    spec: String,
    holding: Holding,
}

impl Bound {
    /// The endpoint as a client reaches it — the bound address, which resolves `:0` too.
    fn address(&self) -> String {
        match &self.holding {
            #[cfg(target_os = "linux")]
            Holding::Reserved { bind_addr, .. } => bind_addr.to_string(),
            Holding::Inherited(listener) => listener
                .local_addr()
                .map(|address| address.to_string())
                .unwrap_or_else(|_| self.spec.clone()),
        }
    }

    fn port(&self) -> Option<u16> {
        match &self.holding {
            #[cfg(target_os = "linux")]
            Holding::Reserved { bind_addr, .. } => Some(bind_addr.port()),
            Holding::Inherited(listener) => {
                listener.local_addr().ok().map(|address| address.port())
            }
        }
    }

    /// The listening socket one worker serves on.
    ///
    /// Under a reservation this is a fresh socket on the same address, so each worker owns its own
    /// queue; otherwise it is a duplicate of the inherited one.
    fn worker_listener(&self, what: &str) -> Result<TcpListener> {
        match &self.holding {
            #[cfg(target_os = "linux")]
            Holding::Reserved { bind_addr, .. } => {
                use socket2::{Domain, Protocol, Socket, Type};
                let domain = if bind_addr.is_ipv4() {
                    Domain::IPV4
                } else {
                    Domain::IPV6
                };
                let socket =
                    Socket::new(domain, Type::STREAM, Some(Protocol::TCP)).map_err(|err| {
                        ServerError::Listener {
                            reason: format!("could not create the {what} listener: {err}"),
                        }
                    })?;
                let set = |result: std::io::Result<()>| {
                    result.map_err(|err| ServerError::Listener {
                        reason: format!("could not configure the {what} listener: {err}"),
                    })
                };
                set(socket.set_reuse_address(true))?;
                set(socket.set_reuse_port(true))?;
                set(socket.bind(&(*bind_addr).into()))?;
                set(socket.listen(LISTEN_BACKLOG))?;
                Ok(socket.into())
            }
            Holding::Inherited(listener) => adopt_inherited(listener, what),
        }
    }
}

/// What the supervisor holds for each configured endpoint, for its own lifetime and the
/// generations it forks.
struct Sockets {
    http: Option<Bound>,
    https: Option<Bound>,
}

impl Sockets {
    fn bind(config: &Config) -> Result<Self> {
        let http = Self::bind_one(config.server.http.as_deref(), "http")?;
        let https = Self::bind_one(config.server.https.as_deref(), "https")?;
        if http.is_none() && https.is_none() {
            return Err(ServerError::NoListener);
        }
        Ok(Self { http, https })
    }

    fn bind_one(spec: Option<&str>, what: &str) -> Result<Option<Bound>> {
        let Some(spec) = spec else {
            return Ok(None);
        };
        let parsed =
            volucer_core::config::parse_listener(spec).map_err(|reason| ServerError::Listener {
                reason: format!("embedded_prefork listens on TCP only: {reason}"),
            })?;
        let volucer_core::config::Listener::Tcp(socket) = parsed else {
            return Err(ServerError::Listener {
                reason: format!(
                    "embedded_prefork listens on TCP only, so the {what} listener cannot be a \
                     unix socket"
                ),
            });
        };
        #[cfg(target_os = "linux")]
        {
            use socket2::{Domain, Protocol, Socket, Type};
            let domain = if socket.is_ipv4() {
                Domain::IPV4
            } else {
                Domain::IPV6
            };
            let reservation =
                Socket::new(domain, Type::STREAM, Some(Protocol::TCP)).map_err(|source| {
                    ServerError::Listener {
                        reason: format!("could not create {what} listener {spec}: {source}"),
                    }
                })?;
            let configure = |result: std::io::Result<()>| {
                result.map_err(|source| ServerError::Listener {
                    reason: format!("could not configure {what} listener {spec}: {source}"),
                })
            };
            configure(reservation.set_reuse_address(true))?;
            let reuse_port = reservation.set_reuse_port(true).is_ok();
            configure(reservation.set_nonblocking(true))?;
            configure(reservation.bind(&socket.into()))?;
            if reuse_port {
                // Bound, not listening: the port is held and each worker binds its own socket.
                let bind_addr = reservation
                    .local_addr()
                    .ok()
                    .and_then(|address| address.as_socket())
                    .ok_or_else(|| ServerError::Listener {
                        reason: format!("could not read the bound address of {what} {spec}"),
                    })?;
                Ok(Some(Bound {
                    spec: spec.to_string(),
                    holding: Holding::Reserved {
                        _reservation: reservation,
                        bind_addr,
                    },
                }))
            } else {
                // No `SO_REUSEPORT` on this kernel: listen here and inherit, as on other unixes.
                configure(reservation.listen(LISTEN_BACKLOG))?;
                Ok(Some(Bound {
                    spec: spec.to_string(),
                    holding: Holding::Inherited(reservation.into()),
                }))
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let listener = TcpListener::bind(socket).map_err(|source| ServerError::Listener {
                reason: format!("could not bind {what} listener {spec}: {source}"),
            })?;
            listener
                .set_nonblocking(true)
                .map_err(|source| ServerError::Listener {
                    reason: format!("could not set {what} listener {spec} non-blocking: {source}"),
                })?;
            Ok(Some(Bound {
                spec: spec.to_string(),
                holding: Holding::Inherited(listener),
            }))
        }
    }

    fn same_addresses(&self, config: &Config) -> bool {
        let configured = |bound: &Option<Bound>| bound.as_ref().map(|bound| bound.spec.clone());
        configured(&self.http) == config.server.http
            && configured(&self.https) == config.server.https
    }
}

fn install_supervisor_signals(
    stop: &Arc<AtomicBool>,
    reload: &Arc<AtomicBool>,
    roll: &Arc<AtomicBool>,
) {
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGUSR2};
    use signal_hook::flag;
    let _ = flag::register(SIGTERM, Arc::clone(stop));
    let _ = flag::register(SIGINT, Arc::clone(stop));
    let _ = flag::register(SIGHUP, Arc::clone(reload));
    let _ = flag::register(SIGUSR2, Arc::clone(roll));
}

/// Fork a manager and wait until it reports that all of its workers are serving.
///
/// # Errors
///
/// When the manager cannot start, or reports a failure of its own. The manager's own message has
/// already been written to stderr by the time this returns.
fn spawn_manager(
    config: &Config,
    sockets: &Sockets,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    max_connections: usize,
) -> Result<i32> {
    let (ready_rx, ready_tx) = UnixStream::pair().map_err(|err| ServerError::Listener {
        reason: format!("could not create the prefork readiness socket: {err}"),
    })?;
    // SAFETY: getpid(2) has no preconditions. Captured *before* the fork, because in the child
    // `getpid()` answers the child's own pid.
    let expected_parent = unsafe { getpid() };
    // SAFETY: fork(2) in a single-threaded supervisor.
    let pid = unsafe { fork() };
    if pid < 0 {
        return Err(ServerError::Listener {
            reason: format!(
                "could not fork the prefork manager: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    if pid == 0 {
        drop(ready_rx);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            manager_loop(
                config,
                sockets,
                config_dir,
                document_root,
                front_controller,
                max_connections,
                ready_tx,
                expected_parent,
            )
        }));
        // SAFETY: the child must not run the parent's destructors or return into the supervisor.
        unsafe { _exit(if outcome.is_ok() { 0 } else { 1 }) };
    }
    drop(ready_tx);

    let mut ready = ready_rx;
    let _ = ready.set_read_timeout(Some(MANAGER_READY_TIMEOUT));
    let mut byte = [0u8; 1];
    match ready.read(&mut byte) {
        Ok(1) if byte[0] == b'R' => Ok(pid),
        _ => {
            terminate(pid, SIGKILL);
            reap_blocking(pid);
            Err(ServerError::Listener {
                reason: "the embedded_prefork manager did not start; see the messages above for \
                         the reason"
                    .to_string(),
            })
        }
    }
}

/// Ask Linux to signal this process when the one that forked it dies.
///
/// A supervisor that dies — SIGKILL, an OOM kill, a container stop that missed the process — must
/// take its manager and workers with it rather than leaving an orphaned generation serving a
/// listener nobody supervises.
#[cfg(target_os = "linux")]
unsafe fn die_with_parent(signal: i32) {
    const PR_SET_PDEATHSIG: i32 = 1;
    extern "C" {
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    }
    // SAFETY: prctl(2) with a valid option and an unsigned long argument.
    let _ = unsafe { prctl(PR_SET_PDEATHSIG, signal as u64, 0, 0, 0) };
}

/// The manager process: boot the NTS engine once, fork workers, restart them, drain on SIGTERM.
#[allow(clippy::too_many_arguments)]
fn manager_loop(
    config: &Config,
    sockets: &Sockets,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    max_connections: usize,
    mut ready: UnixStream,
    expected_parent: i32,
) {
    // SAFETY: set in the freshly forked manager, before it opens anything.
    #[cfg(target_os = "linux")]
    unsafe {
        die_with_parent(SIGTERM);
    }
    if unsafe { getppid() } != expected_parent {
        // The supervisor died in the window between `fork()` and `prctl()`, and PDEATHSIG will
        // not fire for a parent that is already gone.
        return;
    }

    let announce_failure = |ready: &mut UnixStream| {
        let _ = ready.write_all(b"F");
        let _ = ready.flush();
    };

    let stop = Arc::new(AtomicBool::new(false));
    {
        use signal_hook::consts::signal::{SIGINT, SIGTERM};
        let _ = signal_hook::flag::register(SIGTERM, Arc::clone(&stop));
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(&stop));
    }

    let (_name, embedded) = match prefork_backend(config) {
        Ok(found) => found,
        Err(err) => {
            eprintln!("volucer prefork manager: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    let language = embedded.as_language();
    let expected = volucer_module::Expected {
        language: None,
        version: embedded.expect_version.clone(),
        module_api: embedded.expect_module_api.map(|api| api as i32),
    };
    let module_path = language.module_path(config_dir);
    let module = match volucer_module::load_prefork(&module_path, &expected) {
        Ok(module) => Arc::new(module),
        Err(err) => {
            eprintln!("volucer prefork manager: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    let module_config = match language.resolved_config(config_dir) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("volucer prefork manager: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    if let Err(err) = module.start(&module_config, Some(manager_log_sink)) {
        eprintln!("volucer prefork manager: PHP refused to start: {err}");
        announce_failure(&mut ready);
        return;
    }
    tracing::info!(
        language = %module.identity().language,
        version = %module.identity().version,
        processes = embedded.processes,
        "prefork manager started the interpreter; forking workers"
    );
    // Kept for the manager's whole life: replacements are forks of this image, so the loaded
    // library and the booted engine must stay alive here.
    let _module = module;

    let wanted = embedded.processes as usize;
    let mut slots: Vec<Option<i32>> = vec![None; wanted];
    let mut failures: Vec<u32> = vec![0; wanted];
    let mut backoff_until: Vec<Instant> = vec![Instant::now(); wanted];
    let mut stopping = false;
    let mut drain_deadline: Option<Instant> = None;
    let grace = config.server.shutdown_timeout();

    // The first generation, forked before the supervisor is told the deployment is up: a worker
    // that cannot start is reported as a failure to start rather than as a server that silently
    // retries for ever.
    for (index, slot) in slots.iter_mut().enumerate() {
        match fork_and_wait(
            sockets,
            config,
            config_dir,
            document_root,
            front_controller,
            max_connections,
            index,
        ) {
            Ok(pid) => *slot = Some(pid),
            Err(err) => {
                eprintln!("volucer prefork manager: worker {index} could not start: {err}");
                for pid in slots.iter().flatten() {
                    terminate(*pid, SIGKILL);
                    reap_blocking(*pid);
                }
                announce_failure(&mut ready);
                return;
            }
        }
    }
    let _ = ready.write_all(b"R");
    let _ = ready.flush();
    drop(ready);

    loop {
        while let Some((pid, normal)) = reap_nonblocking() {
            if let Some(position) = slots.iter().position(|slot| *slot == Some(pid)) {
                slots[position] = None;
                if !stopping {
                    if !normal {
                        failures[position] = (failures[position] + 1).min(5);
                        tracing::warn!(
                            worker = pid,
                            index = position,
                            "prefork worker died abnormally"
                        );
                    } else {
                        failures[position] = 0;
                    }
                    backoff_until[position] =
                        Instant::now() + Duration::from_millis(200 * (1u64 << failures[position]));
                }
            }
        }

        if stop.load(Ordering::SeqCst) && !stopping {
            stopping = true;
            tracing::info!("prefork manager stopping its workers");
            for pid in slots.iter().flatten() {
                terminate(*pid, SIGTERM);
            }
            drain_deadline = Some(Instant::now() + grace + Duration::from_secs(5));
        }

        if stopping {
            if slots.iter().all(Option::is_none) {
                break;
            }
            if drain_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                tracing::error!("prefork workers did not drain in time; killing them");
                for pid in slots.iter().flatten() {
                    terminate(*pid, SIGKILL);
                }
                for pid in slots.iter_mut() {
                    if let Some(pid) = pid.take() {
                        reap_blocking(pid);
                    }
                }
                break;
            }
        } else {
            for index in 0..wanted {
                if slots[index].is_some() || Instant::now() < backoff_until[index] {
                    continue;
                }
                match fork_and_wait(
                    sockets,
                    config,
                    config_dir,
                    document_root,
                    front_controller,
                    max_connections,
                    index,
                ) {
                    Ok(pid) => {
                        slots[index] = Some(pid);
                    }
                    Err(err) => {
                        failures[index] = (failures[index] + 1).min(5);
                        backoff_until[index] =
                            Instant::now() + Duration::from_millis(200 * (1u64 << failures[index]));
                        tracing::error!(index, "could not start a prefork worker: {err}");
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    tracing::info!("prefork manager stopped");
}

extern "C" fn manager_log_sink(message: *const std::ffi::c_char, len: usize) {
    if message.is_null() || len == 0 {
        return;
    }
    // SAFETY: the module owns the buffer for the duration of the callback.
    let bytes = unsafe { std::slice::from_raw_parts(message.cast::<u8>(), len) };
    let text = String::from_utf8_lossy(bytes);
    tracing::debug!(target: "volucer::embedded", "{}", text.trim_end());
}

/// Fork one worker and wait for it to report that it is serving.
#[allow(clippy::too_many_arguments)]
fn fork_and_wait(
    sockets: &Sockets,
    config: &Config,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    max_connections: usize,
    index: usize,
) -> std::result::Result<i32, String> {
    let (ready_rx, ready_tx) = UnixStream::pair().map_err(|err| err.to_string())?;
    // SAFETY: getpid(2) has no preconditions. Captured *before* the fork, because in the child it
    // answers the child's own pid.
    let expected_parent = unsafe { getpid() };
    // SAFETY: the manager has no tokio runtime and no threads of its own; forking here is safe as
    // long as native extensions loaded by PHP do not hold threads (documented restriction).
    let pid = unsafe { fork() };
    if pid < 0 {
        return Err(format!("fork failed: {}", std::io::Error::last_os_error()));
    }
    if pid == 0 {
        drop(ready_rx);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            worker_main(
                sockets,
                config,
                config_dir,
                document_root,
                front_controller,
                max_connections,
                index,
                ready_tx,
                expected_parent,
            )
        }));
        let code = match outcome {
            Ok(Ok(())) => 0,
            Ok(Err(err)) => {
                eprintln!("volucer prefork worker {index}: {err}");
                1
            }
            Err(_) => 1,
        };
        // SAFETY: never return into the manager's stack or run its destructors.
        unsafe { _exit(code) };
    }
    drop(ready_tx);

    let mut ready = ready_rx;
    let _ = ready.set_read_timeout(Some(WORKER_READY_TIMEOUT));
    let mut byte = [0u8; 1];
    match ready.read(&mut byte) {
        Ok(1) if byte[0] == b'1' => Ok(pid),
        _ => {
            terminate(pid, SIGKILL);
            reap_blocking(pid);
            Err("the worker did not report that it was listening".to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_main(
    sockets: &Sockets,
    config: &Config,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    max_connections: usize,
    index: usize,
    ready: UnixStream,
    expected_parent: i32,
) -> Result<()> {
    // SAFETY: set in the freshly forked worker, before it opens anything.
    #[cfg(target_os = "linux")]
    unsafe {
        die_with_parent(SIGTERM);
    }
    if unsafe { getppid() } != expected_parent {
        return Ok(());
    }

    // **Grow the descriptor table here, while the worker is still single-threaded.** The fork
    // reset it to the kernel's starting size (64) — `dup_fd` sizes a child's table from the
    // descriptors actually open, and the widened table the supervisor may have had is not
    // inherited. Under the first connection burst every worker would otherwise cross the
    // boundary in `accept4`, and `expand_files()` would block each one for an RCU grace period
    // (measured: 80–300 ms p99 on 8 workers against 10–15 ms once widened). See
    // `volucer_server::fdtable`.
    volucer_server::fdtable::widen(max_connections);

    let stop = Arc::new(AtomicBool::new(false));
    {
        use signal_hook::consts::signal::{SIGINT, SIGTERM};
        let _ = signal_hook::flag::register(SIGTERM, Arc::clone(&stop));
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(&stop));
    }

    let sites = Arc::new(Sites::from_config_with(
        config,
        document_root,
        front_controller,
    ));
    let routing = crate::routing_of(sites.default_site());
    let dispatcher = Arc::new(Dispatcher::from_config_prefork(
        config, routing, config_dir, None,
    )?);

    let (observe, telemetry) = build_observability_with_exporter(config, config_dir);
    let observe = Arc::new(observe);

    let (site_cache, cache_pools) = volucer_cache::Pools::from_config_in(config, config_dir)
        .map_err(|reason| ServerError::Misconfigured {
            backend: "<server.cache>".to_string(),
            reason,
        })?;
    let site_cache = Arc::new(site_cache);
    let cache_pools = Arc::new(cache_pools);

    let tls_active = config.server.tls.is_some();
    let tls_on_http = tls_active && config.server.https.is_none();
    let tls_resolver = if tls_active {
        Some(Arc::new(
            volucer_http::SniResolver::from_config(config, config_dir).map_err(|err| {
                ServerError::Listener {
                    reason: err.to_string(),
                }
            })?,
        ))
    } else {
        None
    };

    let error_pages = resolve_error_pages(&sites, config_dir);
    let sendfile =
        resolve_sendfile(config, config_dir).map_err(|reason| ServerError::Listener { reason })?;
    let client_ip = Arc::new(
        config
            .server
            .client_ip()
            .map_err(|reason| ServerError::Listener { reason })?,
    );
    let rate_limit = Arc::new(volucer_http::RateLimitCell::new(
        config
            .server
            .rate_limiter()
            .map_err(|reason| ServerError::Listener { reason })?,
    ));
    let access = Arc::new(volucer_http::AccessCell::new(
        config
            .server
            .access_policy()
            .map_err(|reason| ServerError::Listener { reason })?,
    ));
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        (*sites).clone(),
    )));
    let base_handles = ReloadHandles::new(registry)
        .with_observability(Arc::clone(&observe))
        .with_client_ip(Arc::clone(&client_ip))
        .with_error_pages(error_pages)
        .with_rate_limit(Arc::clone(&rate_limit))
        .with_access(Arc::clone(&access))
        .with_resolved_sendfile(sendfile)
        .with_cache((*site_cache).clone(), Arc::clone(&cache_pools));

    let https_port = sockets.https.as_ref().and_then(Bound::port);

    let http_inherited = match &sockets.http {
        Some(bound) => Some((bound.address(), bound.worker_listener("http")?)),
        None => None,
    };
    let https_inherited = match &sockets.https {
        Some(bound) => Some((bound.address(), bound.worker_listener("https")?)),
        None => None,
    };

    let limits = HttpLimits {
        max_connections,
        max_body_bytes: config.server.max_body_bytes(),
        max_stream_bytes: config.server.stream_threshold_bytes(),
    };
    let shutdown_timeout = config.server.shutdown_timeout();

    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| ServerError::Listener {
                reason: format!("no runtime for the prefork worker: {err}"),
            })?,
    );

    let mut ready = ready;
    let (shutdowns, tasks) = {
        // Listeners are built inside the runtime's context: a tokio listener registers with the
        // runtime that created it, and `from_std_listener` calls `TcpListener::from_std`.
        let _guard = runtime.enter();
        let mut shutdowns = Vec::new();
        let mut tasks = Vec::new();

        if let Some((address, listener)) = http_inherited {
            let speaks_tls = tls_on_http;
            let handles = match (speaks_tls, &tls_resolver) {
                (true, Some(resolver)) => base_handles.clone().with_tls(Arc::clone(resolver)),
                _ => base_handles.clone(),
            };
            let settings = ListenerSettings {
                tls: if speaks_tls {
                    Some(volucer_http::TlsSettings { config, config_dir })
                } else {
                    None
                },
                https_port,
                alt_svc_port: None,
                shutdown_timeout,
                threads: Some(1),
            };
            let http = HttpListener::from_std_listener(
                &address,
                listener,
                Arc::clone(&dispatcher),
                handles,
                limits,
                settings,
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            shutdowns.push(http.shutdown_handle());
            tasks.push(tokio::spawn(async move {
                if let Err(err) = http.run().await {
                    tracing::error!(%err, "prefork worker http listener stopped");
                }
            }));
        }

        if let Some((address, listener)) = https_inherited {
            let resolver = tls_resolver.as_ref().ok_or_else(|| ServerError::Listener {
                reason: "an https listener needs [server.tls]".to_string(),
            })?;
            let handles = base_handles.clone().with_tls(Arc::clone(resolver));
            let settings = ListenerSettings {
                tls: Some(volucer_http::TlsSettings { config, config_dir }),
                https_port,
                alt_svc_port: None,
                shutdown_timeout,
                threads: Some(1),
            };
            let https = HttpListener::from_std_listener(
                &address,
                listener,
                Arc::clone(&dispatcher),
                handles,
                limits,
                settings,
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            shutdowns.push(https.shutdown_handle());
            tasks.push(tokio::spawn(async move {
                if let Err(err) = https.run().await {
                    tracing::error!(%err, "prefork worker https listener stopped");
                }
            }));
        }
        (shutdowns, tasks)
    };

    // Hand the runtime to the pool for an inline `worker` deployment: PHP blocks in `take_request`
    // on this thread and drives the listeners from there. In `per_request` there is no resident
    // loop, and a `threaded` worker keeps serving from its own lane thread, so in both those cases
    // the runtime is driven below by the ordinary loop instead.
    if prefork_backend(config)
        .map(|(_, embedded)| {
            embedded.mode == volucer_core::config::EmbeddedMode::Worker
                && embedded.reactor() == volucer_core::config::PreforkReactor::Inline
        })
        .unwrap_or(false)
    {
        dispatcher
            .install_inline_reactor(Arc::clone(&runtime), Arc::clone(&stop))
            .map_err(|reason| ServerError::Listener { reason })?;
    }

    let _ = ready.write_all(b"1");
    let _ = ready.flush();
    drop(ready);
    tracing::info!(worker = index, "prefork worker listening");

    // Whether this deployment has a resident inline worker loop. If it does, `run_prefork_worker`
    // blocks here while `take_request` drives the runtime on this same thread, replacing the lane
    // thread and the per-request wake entirely. If it does not (`per_request`, or a `threaded`
    // worker whose lane serves independently), the runtime is driven by the loop below until the
    // stop flag is set.
    let resident = prefork_backend(config)
        .map(|(_, embedded)| {
            embedded.mode == volucer_core::config::EmbeddedMode::Worker
                && embedded.reactor() == volucer_core::config::PreforkReactor::Inline
        })
        .unwrap_or(false);
    if resident {
        dispatcher.run_prefork_worker()?;
    } else {
        runtime.block_on(async {
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }

    for shutdown in &shutdowns {
        shutdown.shutdown();
    }
    runtime.block_on(async move {
        for task in tasks {
            let _ = task.await;
        }
    });

    telemetry.stop();
    Ok(())
}

fn adopt_inherited(listener: &TcpListener, what: &str) -> Result<TcpListener> {
    let copy = listener.try_clone().map_err(|err| ServerError::Listener {
        reason: format!("could not duplicate the inherited {what} listener: {err}"),
    })?;
    copy.set_nonblocking(true)
        .map_err(|err| ServerError::Listener {
            reason: format!("could not set the inherited {what} listener non-blocking: {err}"),
        })?;
    Ok(copy)
}
