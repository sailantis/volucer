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
//! A deployment that configures `[status]`, `[rpc]`/`[kv]`/`[lock]` or `[jobs]` consumers also gets
//! a **sidecar**, forked by the supervisor before the manager: it owns those process-wide services
//! with the single-process `serve` wiring, and the workers reach the call plane over `[rpc]`.
//!
//! On Linux the supervisor holds each listener as a **bound-but-not-listening** reservation socket
//! and every worker binds its own listening socket on the same address with `SO_REUSEPORT`, so the
//! kernel distributes incoming connections across the workers instead of one shared accept queue
//! being pulled by all of them. Elsewhere one listening socket is bound once and inherited.
//!
//! The supervisor and the manager never create a thread (the supervisor forks a new manager on
//! every reload, so it must stay single-threaded); the worker and the sidecar are the processes
//! that do, after the fork.
#![cfg(unix)]

mod fanout;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use volucer_core::config::{BackendConfig, Config, EmbeddedPreforkConfig};
use volucer_core::sites::Sites;
use volucer_http::{HttpLimits, HttpListener, ListenerSettings, ReloadHandles};
use volucer_server::Dispatcher;

use crate::resolution::{
    acme_authority, acme_issues, acme_scopes, acme_uses_tls_alpn, build_acme_engine,
    resolve_document_root, resolve_error_pages, resolve_reloads, resolve_sendfile, split_pem_pair,
    AcmeEngine, AcmeScope,
};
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
    if config.server.cache.is_enabled() {
        let scope = config.server.cache.scope();
        println!(
            "  cache:            enabled ({} driver, {})",
            config.server.cache.driver.as_str(),
            if scope.is_shared() {
                "one shared index for every worker"
            } else {
                "one cache per worker process"
            }
        );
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

    let stop = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));
    let roll = Arc::new(AtomicBool::new(false));
    install_supervisor_signals(&stop, &reload, &roll);

    let mut watchers = reload_watchers(
        &config,
        &source.dir(),
        &document_root,
        front_controller_flag,
    )?;

    // One call-plane secret for this generation, minted once so the sidecar (which derives the
    // tokens it accepts) and each worker (which hands its application the matching token) agree.
    // `None` for a deployment with no `[rpc]` grants, which is the ordinary case.
    let mut rpc_secret = prefork_rpc_secret(&config);
    // The relay's directory is created once by the supervisor, before any fork, and removed when
    // the supervisor stops. Its path stays the same across reload generations, so a worker of the
    // new generation reaches the new sidecar without a restart.
    let mut acme_relay = acme_relay_path(&config, None)?;
    // A shared cache is one memfd per `scope = "shared"` pool, created here before any fork and
    // published in the environment, so the sidecar, the manager and every worker map the same
    // pages. Held for the supervisor's lifetime: dropping it unmaps this process's view, and the
    // pages live while any child still maps the descriptor.
    let config_dir = source.dir();
    let mut shared_cache = SharedCache::create(&config, &config_dir, &[])?;
    // The sidecar's cache-control fan-out reaches every worker over one private socket path per
    // worker, created (the directory, not the sockets, which the workers bind) before any fork so
    // every child inherits the path in its environment.
    let cache_ctl = fanout::control_socket_path().map_err(|err| ServerError::Listener {
        reason: format!("could not create the cache control socket directory: {err}"),
    })?;
    fanout::publish_control_socket(&cache_ctl);

    let mut sidecar = spawn_sidecar(
        &config,
        &sockets,
        &source.dir(),
        &document_root,
        front_controller_flag,
        rpc_secret.as_deref(),
        acme_relay.as_deref(),
    )?;

    let mut manager = spawn_manager(
        &config,
        &sockets,
        &source.dir(),
        &document_root,
        front_controller_flag,
        max_connections,
        rpc_secret.as_deref(),
        acme_relay.as_deref(),
    )?;
    // The last line of the banner, printed only now: the signal handlers are installed, the sidecar
    // has printed its `status:` line, and the manager has reported that every worker is listening.
    // Before this, a client that read the listener address from the banner could be refused by a
    // socket no worker had listened on yet, and a `SIGHUP`, `SIGUSR2` or `SIGTERM` sent on the
    // banner's word could reach the process before its handlers existed.
    println!("press Ctrl-C to stop");

    let mut stopping = false;
    let mut stop_deadline: Option<Instant> = None;
    let mut restart_at: Option<Instant> = None;
    let mut failures: u32 = 0;

    loop {
        tick_reload_watchers(&mut watchers, &reload, &roll);
        let rolled = roll.swap(false, Ordering::SeqCst);
        if (reload.swap(false, Ordering::SeqCst) || rolled) && !stopping {
            match source.load() {
                Ok(new_config) => match validate_shape(&new_config) {
                    Ok(()) => {
                        if !sockets.same_addresses(&new_config) {
                            tracing::error!(
                                "prefork reload refused: changing a listener address needs a \
                                 restart; keeping the bound sockets"
                            );
                        } else {
                            let new_secret = prefork_rpc_secret(&new_config);
                            let new_relay =
                                match acme_relay_path(&new_config, acme_relay.as_deref()) {
                                    Ok(path) => path,
                                    Err(err) => {
                                        tracing::error!("prefork reload refused: {err}");
                                        continue;
                                    }
                                };
                            let old_relay = acme_relay.clone();
                            // A reload that changed a shared pool's policy gets a fresh region, so
                            // the new generation's workers map a region matching their own policy;
                            // the old generation keeps its own until it is replaced.
                            let candidate_shared = if shared_cache.matches(&new_config) {
                                None
                            } else {
                                let held = shared_cache.held_locks();
                                match SharedCache::create(&new_config, &config_dir, &held) {
                                    Ok(created) => Some(created),
                                    Err(err) => {
                                        tracing::error!("prefork reload refused: {err}");
                                        continue;
                                    }
                                }
                            };
                            // The sidecar binds its own status/RPC addresses, so a new one cannot
                            // start while the old one still holds them: stop and reap the old
                            // generation first, then spawn the new sidecar and manager. A failure
                            // to spawn either leaves no sidecar until the next reload, which is the
                            // same direction the manager's replacement takes.
                            let old_sidecar = sidecar;
                            if old_sidecar > 0 {
                                terminate(old_sidecar, SIGTERM);
                                wait_for_exit(old_sidecar, Duration::from_secs(5));
                            }
                            sidecar = 0;
                            // **A per-worker disk pool locks `worker-<index>` for the worker's
                            // life.** A replacement generation that forked a new worker before the
                            // old one of the same index had exited would fail to open its directory
                            // ("already in use by another process") and the whole reload would be
                            // refused. So a reload that has a worker-scope disk pool stops the old
                            // manager (and its workers) and waits for it to exit *before* spawning
                            // the new one; every other deployment keeps the zero-downtime swap.
                            let worker_disk = has_worker_scope_disk_pool(&new_config);
                            if worker_disk && manager > 0 {
                                terminate(manager, SIGTERM);
                                wait_for_exit(
                                    manager,
                                    config.server.shutdown_timeout() + Duration::from_secs(5),
                                );
                                manager = 0;
                            }
                            match spawn_sidecar(
                                &new_config,
                                &sockets,
                                &source.dir(),
                                &document_root,
                                front_controller_flag,
                                new_secret.as_deref(),
                                new_relay.as_deref(),
                            ) {
                                Ok(new_sidecar) => {
                                    match spawn_manager(
                                        &new_config,
                                        &sockets,
                                        &source.dir(),
                                        &document_root,
                                        front_controller_flag,
                                        max_connections,
                                        new_secret.as_deref(),
                                        new_relay.as_deref(),
                                    ) {
                                        Ok(new_manager) => {
                                            tracing::info!(
                                                "prefork: a new manager generation is serving"
                                            );
                                            let old = manager;
                                            terminate(old, SIGTERM);
                                            manager = new_manager;
                                            sidecar = new_sidecar;
                                            config = new_config;
                                            rpc_secret = new_secret;
                                            if let Some(created) = candidate_shared {
                                                shared_cache = created;
                                            }
                                            if old_relay != new_relay {
                                                cleanup_acme_relay(old_relay.as_deref());
                                            }
                                            acme_relay = new_relay;
                                            // The generation swap is complete: when it was a
                                            // *roll* (SIGUSR2, a `[reload]` watcher with
                                            // `on_change = "roll"`), apply
                                            // `[server.cache.purge] on_roll` the way the
                                            // single-process roll does. A plain config reload
                                            // (SIGHUP) is not a roll and must not invalidate a
                                            // cache entry for unchanged code.
                                            if rolled {
                                                apply_prefork_on_roll(
                                                    &config,
                                                    &config_dir,
                                                    &cache_ctl,
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            terminate(new_sidecar, SIGTERM);
                                            wait_for_exit(new_sidecar, Duration::from_secs(5));
                                            // Restore the environment the next attempt's children
                                            // inherit to the regions the current generation maps.
                                            if candidate_shared.is_some() {
                                                shared_cache.publish();
                                            }
                                            tracing::error!("prefork reload refused: {err}");
                                            // A worker-scope disk pool stopped the old manager
                                            // before this attempt, so nothing is serving until one
                                            // starts. Schedule it with the previous configuration.
                                            if manager == 0 {
                                                restart_at = Some(Instant::now());
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    // The sidecar's fork inherited the candidate environment; put
                                    // the current generation's regions back for the next child.
                                    if candidate_shared.is_some() {
                                        shared_cache.publish();
                                    }
                                    tracing::error!("prefork reload refused: {err}");
                                    if manager == 0 {
                                        restart_at = Some(Instant::now());
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => tracing::error!("prefork reload refused: {err}"),
                },
                Err(err) => tracing::error!("prefork reload failed: {err}"),
            }
        }

        while let Some((pid, normal)) = reap_nonblocking() {
            if pid == sidecar {
                // The sidecar is the services process, not a worker generation: its death is
                // reported but it is not restarted here, because a replacement would bind the
                // call-plane and status addresses again against the sockets this generation
                // already holds. A reload generation replaces it, the same way it replaces the
                // manager.
                sidecar = 0;
                if !stopping {
                    tracing::error!(pid, "the prefork sidecar exited");
                }
                continue;
            }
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
                front_controller_flag,
                max_connections,
                rpc_secret.as_deref(),
                acme_relay.as_deref(),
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
            terminate(sidecar, SIGTERM);
            stop_deadline =
                Some(Instant::now() + config.server.shutdown_timeout() + Duration::from_secs(10));
        }
        if stopping {
            if manager <= 0 && sidecar <= 0 {
                cleanup_acme_relay(acme_relay.as_deref());
                fanout::cleanup_control_socket(&cache_ctl);
                println!("stopped");
                return Ok(());
            }
            if stop_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                tracing::error!("prefork drain deadline reached; killing the manager");
                terminate(manager, SIGKILL);
                terminate(sidecar, SIGKILL);
                reap_blocking(manager);
                if sidecar > 0 {
                    reap_blocking(sidecar);
                }
                cleanup_acme_relay(acme_relay.as_deref());
                fanout::cleanup_control_socket(&cache_ctl);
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

/// Wait up to `deadline` for a child to exit, reaping it once it has, and force-kill it otherwise.
///
/// Used before replacing a process that owns a listening address (the sidecar's status and `[rpc]`
/// sockets): the replacement binds the same addresses, so it cannot start until the old one has
/// released them.
fn wait_for_exit(pid: i32, deadline: Duration) {
    if pid <= 0 {
        return;
    }
    let until = Instant::now() + deadline;
    loop {
        let mut status = 0;
        // SAFETY: waitpid(2) with a child pid this process created and a valid status pointer.
        let reaped = unsafe { waitpid(pid, &mut status, 1) };
        if reaped == pid || reaped < 0 {
            return;
        }
        if Instant::now() >= until {
            terminate(pid, SIGKILL);
            reap_blocking(pid);
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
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
    Ok(())
}

/// The shared cache regions the supervisor owns, one per `scope = "shared"` pool.
///
/// Created before any fork, so the descriptor is already in the environment when the sidecar,
/// the manager and every worker are forked from this process — an inherited descriptor is one
/// mapping shared by all of them, which is the whole point. On a platform without the shared
/// region there is nothing to create and the configuration cannot ask for one (validation refuses
/// `scope = "shared"` off Linux).
struct SharedCache {
    /// Kept alive for the supervisor's lifetime: dropping a region unmaps this process's view, and
    /// the mapping (not the destructor) is what keeps the environment's descriptor valid.
    #[cfg(target_os = "linux")]
    regions: Vec<(String, volucer_cache::SharedRegion)>,
    /// The exclusive directory locks this supervisor holds for its shared disk pools, keyed by
    /// resolved directory, dropped only when the deployment stops. Shared through an `Arc` so a
    /// reload that recreates a region over the same directory keeps the one lock rather than trying
    /// to take it a second time.
    #[cfg(target_os = "linux")]
    locks: Vec<(std::path::PathBuf, Arc<volucer_cache::DirLock>)>,
    #[cfg(target_os = "linux")]
    policies: Vec<(String, u64, u64, usize, bool)>,
}

impl SharedCache {
    #[cfg(target_os = "linux")]
    fn create(
        config: &Config,
        config_dir: &Path,
        inherited_locks: &[(std::path::PathBuf, Arc<volucer_cache::DirLock>)],
    ) -> Result<SharedCache> {
        let mut regions = Vec::new();
        let mut locks = Vec::new();
        let mut policies = Vec::new();
        let cache = volucer_core::cache::SiteCache::from_config(config).map_err(|reason| {
            ServerError::Misconfigured {
                backend: "<server.cache>".to_string(),
                reason,
            }
        })?;
        for pool in cache.pools().iter() {
            if !pool.is_used() || !pool.scope.is_shared() {
                continue;
            }
            let root = if pool.driver.is_disk() {
                let relative = pool
                    .path
                    .as_deref()
                    .ok_or_else(|| ServerError::Misconfigured {
                        backend: "<server.cache>".to_string(),
                        reason: format!(
                            "cache pool {}: driver is \"disk\" but no path is configured",
                            pool.name
                        ),
                    })?;
                Some(volucer_core::config::resolve_cache_path(
                    relative, config_dir,
                ))
            } else {
                None
            };
            // A shared disk pool is one index over one directory: the supervisor takes the
            // exclusive directory lock for the deployment's lifetime, so a second deployment on the
            // same path is refused and no worker opens it as its own process-private directory.
            // A reload that rebuilds the region over a directory this supervisor already locked
            // reuses that lock instead of taking it twice.
            if let Some(root) = &root {
                let lock = match inherited_locks.iter().find(|(path, _)| path == root) {
                    Some((_, held)) => Arc::clone(held),
                    None => Arc::new(volucer_cache::SharedRegion::lock_directory(root).map_err(
                        |err| ServerError::Misconfigured {
                            backend: "<server.cache>".to_string(),
                            reason: format!(
                                "cache pool {}: cannot lock disk directory {}: {err}",
                                pool.name,
                                root.display()
                            ),
                        },
                    )?),
                };
                locks.push((root.clone(), lock));
            }
            let epoch = root
                .as_deref()
                .map(|root| volucer_cache::SharedRegion::journal_floors(root).0)
                .unwrap_or(0);
            let region =
                volucer_cache::SharedRegion::create_with(pool, epoch).map_err(|reason| {
                    ServerError::Misconfigured {
                        backend: "<server.cache>".to_string(),
                        reason,
                    }
                })?;
            if let Some(root) = &root {
                let admitted = region.scan_disk(pool, root);
                if admitted > 0 || pool.driver.is_disk() {
                    tracing::info!(
                        pool = %pool.name,
                        path = %root.display(),
                        admitted,
                        "shared disk cache index built from the pool directory"
                    );
                }
            }
            policies.push((
                pool.name.clone(),
                pool.fingerprint,
                pool.max_bytes.as_u64(),
                pool.shards.max(1),
                pool.driver.is_disk(),
            ));
            regions.push((pool.name.clone(), region));
        }
        Ok(SharedCache {
            regions,
            locks,
            policies,
        })
    }

    /// Republish every region this supervisor owns in the environment.
    ///
    /// Used when a reload created replacement regions and then failed to start its generation: the
    /// environment still names the abandoned ones, and the next child forked must inherit the
    /// regions the generation that is still running maps.
    #[cfg(target_os = "linux")]
    fn publish(&self) {
        for (pool, region) in &self.regions {
            region.publish_env(pool);
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn publish(&self) {}

    #[cfg(not(target_os = "linux"))]
    fn create(
        _config: &Config,
        _config_dir: &Path,
        _inherited_locks: &[(std::path::PathBuf, Arc<volucer_cache::DirLock>)],
    ) -> Result<SharedCache> {
        Ok(SharedCache {})
    }

    /// The directory locks this supervisor holds, so a reload that rebuilds a region can reuse one.
    #[cfg(target_os = "linux")]
    fn held_locks(&self) -> Vec<(std::path::PathBuf, Arc<volucer_cache::DirLock>)> {
        self.locks.clone()
    }

    #[cfg(not(target_os = "linux"))]
    fn held_locks(&self) -> Vec<(std::path::PathBuf, Arc<volucer_cache::DirLock>)> {
        Vec::new()
    }

    /// Whether the regions this supervisor holds already match `config`'s shared pools.
    ///
    /// If they do, a reload generation keeps mapping the same pages, so the cache survives a
    /// reload. If they do not — a shared pool was added, resized, dropped, or its driver changed —
    /// the supervisor creates a fresh set, because a region's layout, policy and payload kind are
    /// fixed at creation.
    #[cfg(target_os = "linux")]
    fn matches(&self, config: &Config) -> bool {
        let Ok(cache) = volucer_core::cache::SiteCache::from_config(config) else {
            return false;
        };
        let wanted: Vec<(String, u64, u64, usize, bool)> = cache
            .pools()
            .iter()
            .filter(|pool| pool.is_used() && pool.scope.is_shared())
            .map(|pool| {
                (
                    pool.name.clone(),
                    pool.fingerprint,
                    pool.max_bytes.as_u64(),
                    pool.shards.max(1),
                    pool.driver.is_disk(),
                )
            })
            .collect();
        wanted == self.policies
    }

    #[cfg(not(target_os = "linux"))]
    fn matches(&self, _config: &Config) -> bool {
        true
    }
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

/// The UDP address the supervisor reserved for `[server.http3]`, if one is configured.
struct Http3Reservation {
    spec: String,
    address: std::net::SocketAddr,
}

#[allow(dead_code)]
impl Http3Reservation {
    fn address(&self) -> String {
        self.address.to_string()
    }

    fn port(&self) -> u16 {
        self.address.port()
    }

    /// A fresh UDP socket bound to the reserved address, with `SO_REUSEPORT` so siblings share it.
    fn worker_socket(&self) -> Result<std::net::UdpSocket> {
        use socket2::{Domain, Protocol, Socket, Type};
        let domain = if self.address.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP)).map_err(|err| {
            ServerError::Listener {
                reason: format!("could not create the http3 socket: {err}"),
            }
        })?;
        let configure = |result: std::io::Result<()>| {
            result.map_err(|err| ServerError::Listener {
                reason: format!("could not configure the http3 socket: {err}"),
            })
        };
        configure(socket.set_reuse_address(true))?;
        // `SO_REUSEPORT` lets every worker bind the same UDP address and the kernel distribute
        // datagrams to them; without it only one worker could bind.
        let reuse_port = socket.set_reuse_port(true).is_ok();
        if !reuse_port {
            return Err(ServerError::Listener {
                reason: format!(
                    "embedded_prefork needs SO_REUSEPORT for [server.http3] ({}) and this kernel \
                     does not provide it",
                    self.spec
                ),
            });
        }
        configure(socket.bind(&self.address.into()))?;
        Ok(socket.into())
    }
}

/// What the supervisor holds for each configured endpoint, for its own lifetime and the
/// generations it forks.
struct Sockets {
    http: Option<Bound>,
    https: Option<Bound>,
    http3: Option<Http3Reservation>,
}

impl Sockets {
    fn bind(config: &Config) -> Result<Self> {
        let http = Self::bind_one(config.server.http.as_deref(), "http")?;
        let https = Self::bind_one(config.server.https.as_deref(), "https")?;
        let http3 = Self::bind_http3(config.server.http3.as_ref().map(|h3| h3.listen.as_str()))?;
        if http.is_none() && https.is_none() {
            return Err(ServerError::NoListener);
        }
        Ok(Self { http, https, http3 })
    }

    /// Reserve the UDP address for `[server.http3]` with `SO_REUSEPORT`, so each worker can bind
    /// its own socket on it.
    ///
    /// Unlike a TCP reservation — held bound-but-not-listening — a bound UDP socket would receive
    /// a share of the datagrams and drop them, so the supervisor does not hold one. The port is
    /// stated (a port of `0` is refused in prefork, since every worker would otherwise pick a
    /// different one) and each worker binds it with `SO_REUSEPORT`.
    fn bind_http3(listen: Option<&str>) -> Result<Option<Http3Reservation>> {
        let Some(spec) = listen else {
            return Ok(None);
        };
        let address =
            spec.parse::<std::net::SocketAddr>()
                .map_err(|err| ServerError::Listener {
                    reason: format!("[server.http3].listen {spec:?} is not a UDP host:port: {err}"),
                })?;
        if address.port() == 0 {
            return Err(ServerError::Listener {
                reason:
                    "embedded_prefork cannot use port 0 for [server.http3]: every worker binds \
                         the address with SO_REUSEPORT and a kernel-chosen port would differ per \
                         worker; write the port explicitly"
                        .to_string(),
            });
        }
        Ok(Some(Http3Reservation {
            spec: spec.to_string(),
            address,
        }))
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
        let http3 = self.http3.as_ref().map(|h3| h3.spec.clone());
        configured(&self.http) == config.server.http
            && configured(&self.https) == config.server.https
            && http3 == config.server.http3.as_ref().map(|h3| h3.listen.clone())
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

/// One resolved `[reload]` watcher, driven inline by the supervisor loop.
///
/// A thread would be the single-process shape, and the supervisor cannot have one: it `fork()`s a
/// new manager on every reload generation, and a forked child must not inherit a process that
/// other threads are touching. So the poller's two halves — a [`volucer_reload::Snapshot`] and the
/// deadline of the next walk — live in the loop itself, and `tick_reload_watchers` does one walk
/// when the deadline has passed.
///
/// The supervisor already owns the two verbs a change produces: `SIGHUP` for a configuration reload
/// and `SIGUSR2` for a roll. A watcher only sets the same flags those signals set — there is no
/// second mechanism and no code in the workers, which must keep their single NTS thread and have
/// no shared dispatcher.
struct ReloadWatcher {
    site: String,
    plan: volucer_reload::Plan,
    interval: Duration,
    on_change: volucer_core::config::OnChange,
    snapshot: volucer_reload::Snapshot,
    next_at: Instant,
}

/// Resolve the `[reload]` plans into the inline watchers the supervisor loop ticks.
fn reload_watchers(
    config: &Config,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
) -> Result<Vec<ReloadWatcher>> {
    let sites = Sites::from_config_with(config, document_root, front_controller);
    let known_backends: Vec<&str> = config.backends.keys().map(String::as_str).collect();
    let plans = resolve_reloads(&sites, config_dir, &known_backends)
        .map_err(|reason| ServerError::Listener { reason })?;
    let mut watchers = Vec::with_capacity(plans.len());
    for resolved in plans {
        println!(
            "  reload:           {} ({} dir(s), {}ms, {}, backends: {})",
            resolved.site,
            resolved.plan.dirs.len(),
            resolved.interval.as_millis(),
            resolved.on_change.as_str(),
            resolved.backends.join(", ")
        );
        tracing::info!(site = %resolved.site, "watching for changes");
        let snapshot = volucer_reload::Snapshot::of(&resolved.plan);
        watchers.push(ReloadWatcher {
            site: resolved.site,
            plan: resolved.plan,
            interval: resolved.interval,
            on_change: resolved.on_change,
            snapshot,
            next_at: Instant::now() + resolved.interval,
        });
    }
    Ok(watchers)
}

/// Walk every watcher whose interval has elapsed and set the flags a change asks for.
fn tick_reload_watchers(
    watchers: &mut [ReloadWatcher],
    reload: &Arc<AtomicBool>,
    roll: &Arc<AtomicBool>,
) {
    let now = Instant::now();
    for watcher in watchers.iter_mut() {
        if now < watcher.next_at {
            continue;
        }
        watcher.next_at = now + watcher.interval;
        let current = volucer_reload::Snapshot::of(&watcher.plan);
        let changes = current.changes_from(&watcher.snapshot);
        if !changes.any() {
            continue;
        }
        if let Some(summary) = changes.describe() {
            tracing::info!(
                site = %watcher.site,
                on_change = watcher.on_change.as_str(),
                "{}",
                summary
            );
        }
        if watcher.on_change.reloads() {
            reload.store(true, Ordering::SeqCst);
        }
        if watcher.on_change.rolls() {
            roll.store(true, Ordering::SeqCst);
        }
        watcher.snapshot = current;
    }
}

/// The shared call-plane secret for a prefork generation, when the deployment has one.
///
/// `None` for a deployment with no `[rpc]` table or nothing granted, which is the ordinary case.
/// Minted once by the supervisor so the sidecar (which derives the tokens it accepts) and each
/// worker (which hands its application the matching token) agree. `None` also means a deployment
/// whose `[rpc]` was configured without any grant — refused by validation, but a file built by
/// hand can still reach here, and refusing to mint is the safe direction.
fn prefork_rpc_secret(config: &Config) -> Option<String> {
    (config.rpc.is_some() && config.serves_rpc())
        .then(volucer_server::new_secret)
        .flatten()
}

/// The private socket path the sidecar's ACME challenge relay answers on.
///
/// Created by the supervisor before either child is forked, inside a directory only this account
/// can traverse, so no other local user can connect to or replace the relay. `None` when this
/// configuration issues no certificate, which is the ordinary case and forks nothing extra for it.
fn acme_relay_path(config: &Config, existing: Option<&Path>) -> Result<Option<PathBuf>> {
    // A DNS-01-only deployment is validated through its hook, so no CA opens an `acme-tls/1`
    // handshake and there is nothing to relay.
    if !acme_uses_tls_alpn(config) {
        return Ok(None);
    }
    if let Some(path) = existing {
        return Ok(Some(path.to_path_buf()));
    }
    let dir = private_temp_dir("volucer-acme").map_err(|err| ServerError::Listener {
        reason: format!("could not create the private ACME relay directory: {err}"),
    })?;
    Ok(Some(dir.join("relay.sock")))
}

/// A new private directory under the temp directory, mode `0o700`, owned by this process.
///
/// The name carries the pid and random bytes rather than only one of them, and the directory is
/// created (failing if it exists) with its mode set at creation. A predictable name could be
/// pre-created by a local user as a symlink, and a follow-up `chmod` or socket bind would then act
/// on what the link names. The pid keeps the name attributable to the process that owns it.
fn private_temp_dir(prefix: &str) -> std::io::Result<PathBuf> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{suffix}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    Ok(dir)
}

/// Remove the relay directory once no generation needs it.
fn cleanup_acme_relay(path: Option<&Path>) {
    if let Some(path) = path {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A sink for the sidecar's ACME engines: the cache is the handoff to the workers.
///
/// The sidecar serves no TLS, so there is no serving table to install into. Every worker reads the
/// same cache directory, which is what makes the sidecar's `install_cached`/renewal write visible to
/// all of them without a second IPC channel.
#[derive(Debug)]
struct CacheOnlySink;

impl volucer_acme::CertificateSink for CacheOnlySink {
    fn install(
        &self,
        _pem: &[u8],
        _domains: &[String],
    ) -> std::result::Result<(), volucer_acme::AcmeError> {
        Ok(())
    }
}

/// Build the sidecar's ACME engines and the challenge relay that answers validation handshakes.
///
/// One engine per scope, each on its own thread exactly as the single-process `serve` runs them. The
/// relay is started **before** this returns, so the supervisor's ready byte cannot reach the workers
/// before the socket exists.
fn start_sidecar_acme(
    config: &Config,
    config_dir: &Path,
    relay_path: Option<&Path>,
) -> Result<Option<volucer_acme::ChallengeRelay>> {
    if !acme_issues(config) {
        return Ok(None);
    }
    // The challenge-only listener signs with rustls' process provider, the same one the certificate
    // loader uses; install it before any engine or certificate is touched.
    volucer_http::tls::install_crypto_provider();
    let scopes = acme_scopes(config, config_dir);
    let mut engines: Vec<AcmeEngine> = Vec::with_capacity(scopes.len());
    let mut composite = volucer_acme::CompositeChallengeSource::new();
    let mut needs_relay = false;
    for scope in &scopes {
        let engine = build_acme_engine(scope, config_dir, Arc::new(CacheOnlySink))
            .map_err(|reason| ServerError::Listener { reason })?;
        if let AcmeEngine::Tls(engine) = &engine {
            needs_relay = true;
            composite = match &scope.site {
                None => composite.with_unscoped(Arc::new(engine.challenge_source())),
                Some(site) => {
                    composite.with_site(site.clone(), Arc::new(engine.site_challenge_source(site)))
                }
            };
        }
        println!(
            "  acme:             ({}) {}",
            scope.label,
            scope.domains.join(", ")
        );
        println!("    authority:      {}", scope.authority.as_str());
        println!("    challenge:      {}", scope.challenge.as_str());
        engines.push(engine);
    }

    let relay = if needs_relay {
        let Some(relay_path) = relay_path else {
            return Err(ServerError::Listener {
                reason: "ACME is configured but the prefork sidecar was given no relay socket path"
                    .to_string(),
            });
        };
        Some(
            volucer_acme::ChallengeRelay::start(relay_path.to_path_buf(), composite).map_err(
                |err| ServerError::Listener {
                    reason: format!("the ACME challenge relay could not bind: {err}"),
                },
            )?,
        )
    } else {
        None
    };

    for engine in engines {
        std::thread::Builder::new()
            .name("acme".to_string())
            .spawn(move || match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(engine.run()),
                Err(err) => tracing::error!(
                    %err,
                    "no runtime for ACME issuance in the prefork sidecar; certificates will not \
                     be renewed"
                ),
            })
            .map_err(|err| ServerError::Listener {
                reason: format!("the ACME task could not be started: {err}"),
            })?;
    }
    Ok(relay)
}

/// Fork the sidecar — the one process of a prefork deployment that owns the process-wide services.
///
/// The supervisor forks it **before** the manager, while the supervisor is still single-threaded:
/// the sidecar is the process that starts threads (the status listener, the `[rpc]` accept loop,
/// the consumer poller), and a process that has already spawned threads must not fork a child that
/// then touches the same allocator or locks. The sidecar never forks, so it can.
fn spawn_sidecar(
    config: &Config,
    sockets: &Sockets,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    rpc_secret: Option<&str>,
    acme_relay: Option<&Path>,
) -> Result<i32> {
    // Nothing the sidecar owns is configured: no `[status]`, no `[rpc]`/`[kv]`/`[lock]`, no
    // `[jobs]` consumers. Forking it anyway would be a whole extra process for no surface, so the
    // supervisor skips it and the workers simply have no sidecar to reach.
    if !sidecar_needed(config) {
        return Ok(0);
    }
    let (ready_rx, ready_tx) = UnixStream::pair().map_err(|err| ServerError::Listener {
        reason: format!("could not create the prefork sidecar readiness socket: {err}"),
    })?;
    // SAFETY: getpid(2) has no preconditions.
    let expected_parent = unsafe { getpid() };
    // SAFETY: fork(2) while the supervisor is still single-threaded (no manager or worker has been
    // forked yet, and the sidecar is the first child that starts threads).
    let pid = unsafe { fork() };
    if pid < 0 {
        return Err(ServerError::Listener {
            reason: format!(
                "could not fork the prefork sidecar: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    if pid == 0 {
        drop(ready_rx);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sidecar_main(
                config,
                config_dir,
                document_root,
                front_controller,
                rpc_secret,
                acme_relay,
                ready_tx,
                expected_parent,
            )
        }));
        // SAFETY: the child must not run the parent's destructors or return into the supervisor.
        unsafe { _exit(if outcome.is_ok() { 0 } else { 1 }) };
    }
    drop(ready_tx);
    // The supervisor keeps `sockets` for its own use and to fork the manager; the sidecar does not
    // need the HTTP listeners, so nothing is inherited by hand here.
    let _ = sockets;

    let mut ready = ready_rx;
    let _ = ready.set_read_timeout(Some(MANAGER_READY_TIMEOUT));
    let mut byte = [0u8; 1];
    match ready.read(&mut byte) {
        Ok(1) if byte[0] == b'R' => Ok(pid),
        _ => {
            terminate(pid, SIGKILL);
            reap_blocking(pid);
            Err(ServerError::Listener {
                reason: "the embedded_prefork sidecar did not start; see the messages above for \
                         the reason"
                    .to_string(),
            })
        }
    }
}

/// Whether the configuration has a per-worker disk cache pool.
///
/// A `driver = "disk"` pool under `scope = "worker"` takes an exclusive lock on its
/// `worker-<index>` directory for the life of the worker, so a replacement generation can only fork
/// its workers after the old generation's workers have exited. A shared disk pool's directory is
/// held by the supervisor itself, and a memory pool has no directory at all.
fn has_worker_scope_disk_pool(config: &Config) -> bool {
    let cache = &config.server.cache;
    if !cache.is_enabled() || cache.scope().is_shared() {
        return false;
    }
    let default_driver = cache.driver;
    default_driver.is_disk()
        || cache.pools.values().any(|pool| {
            pool.resolved_against(cache)
                .driver
                .unwrap_or(default_driver)
                .is_disk()
        })
}

/// Apply `[server.cache.purge] on_roll` after a completed prefork generation swap.
///
/// The single-process `serve` path applies it from `Roller::invalidate_after_roll`; under prefork
/// the supervisor is the process that owns the swap and the cache-control fan-out, so it applies
/// the policy itself:
///
/// - `scope = "shared"`: the region is the supervisor's own (`SharedCache`), so a fresh attach over
///   the same pages clears or marks every entry in one call;
/// - `scope = "worker"`: the sidecar's fan-out over the per-worker control sockets broadcasts the
///   same operation, so a worker's `worker-<index>` disk directory does not keep serving entries
///   stored before the roll.
///
/// **Best-effort**, exactly as the single-process roll is: the deploy has already landed, so a
/// fan-out that cannot reach a worker is a warning that names the consequence, never a refusal of
/// the reload.
fn apply_prefork_on_roll(config: &Config, config_dir: &Path, cache_ctl: &Path) {
    let policy = config.server.cache.purge.on_roll;
    if !policy.invalidates() || !config.server.cache.is_enabled() {
        return;
    }
    let control: Option<Arc<dyn volucer_http::CacheControl>> =
        if config.server.cache.scope().is_shared() {
            // A shared pool is the region this supervisor created; attach it and clear or mark
            // stale. The attach maps the same pages the workers hold, so a sweep reaches every
            // worker's view of the cache.
            #[cfg(target_os = "linux")]
            match volucer_cache::Pools::from_config_shared(config, config_dir) {
                Ok((_site_cache, pools)) => volucer_http::PoolCacheControl::new(&pools)
                    .map(|control| Arc::new(control) as Arc<dyn volucer_http::CacheControl>),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "prefork roll: the shared cache could not be attached to apply on_roll"
                    );
                    None
                }
            }
            #[cfg(not(target_os = "linux"))]
            None
        } else {
            let worker_count = prefork_backend(config)
                .map(|(_, embedded)| embedded.processes as usize)
                .unwrap_or(0);
            let control = fanout::FanOutCacheControl::new(None, cache_ctl, worker_count);
            control
                .has_any()
                .then(|| Arc::new(control) as Arc<dyn volucer_http::CacheControl>)
        };
    let Some(control) = control else {
        tracing::warn!(
            on_roll = policy.as_str(),
            "prefork roll: on_roll asked for an invalidation but no cache control could be built"
        );
        return;
    };
    let outcome = match policy {
        volucer_core::config::CacheOnRoll::Clear => control.clear(),
        volucer_core::config::CacheOnRoll::Stale | volucer_core::config::CacheOnRoll::None => {
            control.soft_purge_all()
        }
    };
    match outcome {
        Ok(outcome) => tracing::info!(
            on_roll = policy.as_str(),
            matched = outcome.matched,
            generation = outcome.generation,
            "prefork roll: invalidated the cache, because the code behind every URL changed"
        ),
        Err(reason) => tracing::warn!(
            on_roll = policy.as_str(),
            %reason,
            "prefork roll: the cache invalidation did not reach every worker; a worker may serve \
             an entry stored before the roll until max_ttl"
        ),
    }
}

/// The cache-control surface the prefork sidecar serves.
///
/// A shared pool is acted on directly against the region (`cache_pools` maps it). A worker-scope
/// pool is fanned out over the per-worker control sockets (`fanout`), because the sidecar owns none
/// of those pools. `None` for a deployment that configured no cache at all, which is what makes
/// `GET /cache` and the mutation routes `404` rather than reporting an empty cache.
fn build_sidecar_cache_control(
    config: &Config,
    cache_pools: &Arc<volucer_cache::Pools>,
) -> Option<Arc<dyn volucer_http::CacheControl>> {
    let shared = volucer_http::PoolCacheControl::new(cache_pools)
        .map(|control| Arc::new(control) as Arc<dyn volucer_http::CacheControl>);
    // A worker-scope pool is one each worker owns. The fan-out is needed whenever the deployment has
    // any pool (shared or worker): the shared ones are reported and mutated through `shared`, and
    // the worker ones through the sockets. A shared deployment has no worker socket to dial (a
    // shared pool is never counted per worker), so the fan-out is built only for worker scope.
    let worker_scope = config.server.cache.is_enabled() && !config.server.cache.scope().is_shared();
    match (&shared, worker_scope) {
        (None, false) => None,
        (Some(shared), false) => Some(Arc::clone(shared)),
        (shared, true) => {
            let worker_count = prefork_backend(config)
                .map(|(_, embedded)| embedded.processes as usize)
                .unwrap_or(0);
            let base = fanout::control_socket_from_env()?;
            let control = fanout::FanOutCacheControl::new(shared.clone(), &base, worker_count);
            control
                .has_any()
                .then(|| Arc::new(control) as Arc<dyn volucer_http::CacheControl>)
        }
    }
}

/// Whether a prefork deployment needs a sidecar for the process-wide services.
fn sidecar_needed(config: &Config) -> bool {
    config.status.is_some()
        || !config.kv.is_empty()
        || config.lock.is_some()
        || config.rpc.is_some()
        || config
            .jobs
            .as_ref()
            .is_some_and(|jobs| !jobs.consume.is_empty())
        || acme_issues(config)
        || config.sites.values().any(|site| site.websockets.is_some())
}

/// The sidecar process: the process-wide services with no PHP of its own.
///
/// It owns `[status]`, `[rpc]`/`[kv]`/`[lock]`, `[jobs]` consumers and the call plane's method
/// registries, and it never accepts an application request: the interpreter stays in the manager
/// and its workers, which reach these services over `[rpc]`. A reload generation replaces it the
/// same way it replaces the manager.
#[allow(clippy::too_many_arguments)]
fn sidecar_main(
    config: &Config,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    rpc_secret: Option<&str>,
    acme_relay: Option<&Path>,
    mut ready: UnixStream,
    expected_parent: i32,
) {
    // SAFETY: set in the freshly forked sidecar, before it opens anything.
    #[cfg(target_os = "linux")]
    unsafe {
        die_with_parent(SIGTERM);
    }
    if unsafe { getppid() } != expected_parent {
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    {
        use signal_hook::consts::signal::{SIGINT, SIGTERM};
        let _ = signal_hook::flag::register(SIGTERM, Arc::clone(&stop));
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(&stop));
    }

    let announce_failure = |ready: &mut UnixStream| {
        let _ = ready.write_all(b"F");
        let _ = ready.flush();
    };

    let sites = Arc::new(Sites::from_config_with(
        config,
        document_root,
        front_controller,
    ));
    let routing = crate::routing_of(sites.default_site());
    let websocket_limits = config
        .sites
        .values()
        .find_map(|site| site.websockets.as_ref())
        .map(|websocket| websocket.registry_limits());
    let live_connections = websocket_limits.map(|limits| {
        let base = fanout::control_socket_from_env()
            .unwrap_or_else(|| std::env::temp_dir().join("volucer-websocket-fanout-missing"));
        let worker_count = config
            .backends
            .values()
            .find_map(|backend| match backend {
                volucer_core::config::BackendConfig::EmbeddedPrefork(prefork) => {
                    Some(prefork.processes as usize)
                }
                _ => None,
            })
            .unwrap_or(0);
        Arc::new(fanout::FanOutConnections::new(&base, worker_count, limits))
            as Arc<dyn volucer_server::LiveConnections>
    });
    let dispatcher = match Dispatcher::from_config_prefork_sidecar_with_live_connections(
        config,
        routing,
        config_dir,
        rpc_secret,
        live_connections,
    ) {
        Ok(dispatcher) => Arc::new(dispatcher),
        Err(err) => {
            eprintln!("volucer prefork sidecar: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    // A worker-scope pool is one each worker owns, so a copy here would be a second, empty cache
    // that describes nothing; a shared-scope pool is the same region every worker maps, so the
    // status routes and purges reach the live cache. For a worker-scope pool the sidecar's cache
    // control is a fan-out over the workers' control sockets; the shared pools are part of that
    // same control so a mutation is applied to a shared pool once, never once per worker.
    #[cfg(target_os = "linux")]
    let cache_pools = match volucer_cache::Pools::from_config_shared(config, config_dir) {
        Ok((_site_cache, pools)) => pools,
        Err(err) => {
            eprintln!("volucer prefork sidecar: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    #[cfg(not(target_os = "linux"))]
    let cache_pools = Arc::new(volucer_cache::Pools::default());
    // The shared pools are this process's to publish, so the metric families must be registered
    // here too — a scrape or push against an undeclared name is refused by the registry.
    if !cache_pools.is_empty() {
        volucer_cache::metrics::describe(crate::metrics_registry());
    }

    let reset_gate = Arc::new(match &config.status {
        Some(status) => volucer_http::WorkerResetGate::open(worker_grant(status)),
        None => volucer_http::WorkerResetGate::closed(),
    });
    let cache_gate = Arc::new(volucer_http::CacheControlGate::open(cache_settings(config)));
    let pair_gates = crate::runtime::PairGates::new(config.status.as_ref());

    let cache_control = build_sidecar_cache_control(config, &cache_pools);
    // The sidecar serves the status listener but no request listeners of its own, so there are no
    // listener counters to publish from this process. The workers' counters are scraped over
    // their control sockets and merged into the sidecar's exposition on every scrape.
    let process = Arc::new(crate::ProcessMetrics::default());
    let worker_metrics: Option<Arc<dyn crate::RemoteMetrics>> = fanout::control_socket_from_env()
        .and_then(|base| {
            let worker_count = prefork_backend(config)
                .map(|(_, embedded)| embedded.processes as usize)
                .unwrap_or(0);
            (worker_count > 0).then(|| {
                Arc::new(fanout::FanOutMetrics::new(&base, worker_count))
                    as Arc<dyn crate::RemoteMetrics>
            })
        });
    // The sidecar owns jobs, KV/lock calls and shared cache pools; its own OTLP push carries those
    // under the sidecar's resource, while each worker pushes its own process's series (the
    // exporter tags every push with `service.instance.id`). Without a refresh before the snapshot
    // the push would repeat whatever a scrape last wrote — nothing, in a process nobody scrapes.
    let sidecar_metrics = config.telemetry.as_ref().and_then(|telemetry| {
        telemetry.metrics.as_ref()?;
        let refresh_dispatcher = Arc::clone(&dispatcher);
        let refresh_pools = Arc::clone(&cache_pools);
        let refresh_process = Arc::clone(&process);
        let source = crate::runtime::metrics_source(Box::new(move || {
            crate::publish_process_metrics(&refresh_dispatcher, &refresh_pools, &refresh_process);
        }));
        match volucer_otlp::MetricsExporter::start(telemetry, source) {
            Ok(exporter) => {
                tracing::info!(
                    endpoint = exporter.endpoint(),
                    service = %telemetry.service_name,
                    "prefork sidecar metrics export enabled"
                );
                Some(Arc::new(exporter))
            }
            Err(err) => {
                tracing::error!(
                    endpoint = %telemetry.endpoint,
                    %err,
                    "metrics export could not start, so no metrics will be exported; the server is \
                     unaffected"
                );
                None
            }
        }
    });
    let status = match crate::runtime::build_status_with_cache(
        config,
        &dispatcher,
        &reset_gate,
        &cache_gate,
        &pair_gates,
        &cache_pools,
        cache_control,
        &process,
        worker_metrics,
        config_dir,
    ) {
        Ok(status) => status,
        Err(err) => {
            eprintln!("volucer prefork sidecar: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    if let Some(status) = &status {
        println!("  status:           {}", status.local_addr());
    }

    let consumers = match crate::runtime::start_consumers(config, &dispatcher) {
        Ok(consumers) => consumers,
        Err(err) => {
            eprintln!("volucer prefork sidecar: {err}");
            announce_failure(&mut ready);
            if let Some(status) = status {
                status.stop();
            }
            return;
        }
    };
    if let Some(consumers) = &consumers {
        println!(
            "  consumers:        {} consumer(s) on {:?}",
            consumers.len(),
            consumers.pipelines()
        );
        // So `volucer_jobs_processed_total` is published by the sidecar, which owns the consumers.
        process.add_consumers(Arc::clone(consumers));
    }
    let poller = consumers.as_ref().map(|consumers| {
        let running = Arc::clone(consumers);
        let stopper = running.stopper();
        (stopper, std::thread::spawn(move || running.run()))
    });

    let rpc_thread = match (&config.rpc, dispatcher.rpc()) {
        (Some(rpc_config), Some(grants)) => {
            match volucer_server::RpcListener::bind(rpc_config, Arc::clone(grants)) {
                Ok(listener) => {
                    let listener = Arc::new(listener);
                    let stop_rpc = listener.stop_handle();
                    match std::thread::Builder::new()
                        .name("rpc".to_string())
                        .spawn(move || {
                            if let Err(err) = listener.run() {
                                tracing::warn!(%err, "the prefork rpc listener stopped");
                            }
                        }) {
                        Ok(thread) => Some((stop_rpc, thread)),
                        Err(err) => {
                            eprintln!(
                                "volucer prefork sidecar: the rpc listener could not start: {err}"
                            );
                            announce_failure(&mut ready);
                            return;
                        }
                    }
                }
                Err(err) => {
                    eprintln!("volucer prefork sidecar: {err}");
                    announce_failure(&mut ready);
                    return;
                }
            }
        }
        (Some(_), None) => {
            eprintln!(
                "volucer prefork sidecar: [rpc] is configured but the call plane could not be \
                 built; see the messages above, which name the reason"
            );
            announce_failure(&mut ready);
            return;
        }
        (None, _) => None,
    };
    if let Some((_, _)) = &rpc_thread {
        if let Some(rpc) = &config.rpc {
            println!("  rpc:              {} (call plane)", rpc.listen);
        }
    }

    // ACME last: its engine spawns threads and its relay binds a socket a worker may already be
    // allowed to connect to once the supervisor sees the ready byte below.
    let acme_relay = match start_sidecar_acme(config, config_dir, acme_relay) {
        Ok(relay) => relay,
        Err(err) => {
            eprintln!("volucer prefork sidecar: {err}");
            announce_failure(&mut ready);
            if let Some((stop_rpc, thread)) = rpc_thread {
                stop_rpc.stop();
                let _ = thread.join();
            }
            if let Some((stopper, poller)) = poller {
                stopper.store(true, Ordering::Relaxed);
                let _ = poller.join();
            }
            if let Some(status) = status {
                status.stop();
            }
            return;
        }
    };

    let _ = ready.write_all(b"R");
    let _ = ready.flush();
    drop(ready);
    tracing::info!("prefork sidecar serving the process-wide services");

    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }

    tracing::info!("prefork sidecar stopping");
    if let Some(relay) = acme_relay {
        relay.stop();
    }
    if let Some((stop_rpc, thread)) = rpc_thread {
        stop_rpc.stop();
        let _ = thread.join();
    }
    if let Some((stopper, poller)) = poller {
        stopper.store(true, Ordering::Relaxed);
        let _ = poller.join();
    }
    if let Some(status) = status {
        status.stop();
    }
    if let Some(exporter) = sidecar_metrics {
        exporter.stop();
        let counts = exporter.counts();
        println!(
            "telemetry: {} metric export(s) accepted, {} lost to the collector",
            counts.exported, counts.failed
        );
    }
    drop(consumers);
    tracing::info!("prefork sidecar stopped");
}

/// Fork a manager and wait until it reports that all of its workers are serving.
///
/// # Errors
///
/// When the manager cannot start, or reports a failure of its own. The manager's own message has
/// already been written to stderr by the time this returns.
#[allow(clippy::too_many_arguments)]
fn spawn_manager(
    config: &Config,
    sockets: &Sockets,
    config_dir: &Path,
    document_root: &Path,
    front_controller: Option<&str>,
    max_connections: usize,
    rpc_secret: Option<&str>,
    acme_relay: Option<&Path>,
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
                rpc_secret,
                acme_relay,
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
    rpc_secret: Option<&str>,
    acme_relay: Option<&Path>,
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

    let (name, embedded) = match prefork_backend(config) {
        Ok(found) => found,
        Err(err) => {
            eprintln!("volucer prefork manager: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    let settings = match config.engine_settings_for_prefork(name, embedded) {
        Ok(settings) => settings,
        Err(reason) => {
            eprintln!(
                "volucer prefork manager: {}",
                ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason,
                }
            );
            announce_failure(&mut ready);
            return;
        }
    };
    let expected = volucer_module::Expected {
        language: None,
        version: settings.expect_version.map(str::to_string),
        module_api: settings.expect_module_api.map(|api| api as i32),
    };
    let module_path = settings.module_path(config_dir);
    let module = match volucer_module::load_prefork(&module_path, &expected) {
        Ok(module) => Arc::new(module),
        Err(err) => {
            eprintln!("volucer prefork manager: {err}");
            announce_failure(&mut ready);
            return;
        }
    };
    let module_config = match settings.resolved_config(config_dir) {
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
            rpc_secret,
            acme_relay,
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
                    rpc_secret,
                    acme_relay,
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
    rpc_secret: Option<&str>,
    acme_relay: Option<&Path>,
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
                rpc_secret,
                #[cfg(unix)]
                acme_relay,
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
    rpc_secret: Option<&str>,
    #[cfg(unix)] acme_relay: Option<&Path>,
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
    let connections = config
        .sites
        .values()
        .find_map(|site| site.websockets.as_ref())
        .map(|websocket| {
            Arc::new(volucer_websocket::ConnectionRegistry::new_with_base(
                websocket.registry_limits(),
                fanout::connection_id_base(index),
            ))
        });
    let dispatcher = Arc::new(Dispatcher::from_config_prefork_with_secret(
        config,
        routing,
        config_dir,
        connections.clone(),
        rpc_secret,
    )?);
    // The same condition as `serve`: a metrics consumer exists when either the status listener
    // exposes `/metrics` or telemetry pushes it. Without it the request path records nothing.
    if config
        .status
        .as_ref()
        .is_some_and(|status| status.metrics.is_some())
        || config
            .telemetry
            .as_ref()
            .is_some_and(|telemetry| telemetry.metrics.is_some())
    {
        dispatcher.enable_request_metrics();
    }
    if let Some(metrics) = config
        .status
        .as_ref()
        .and_then(|status| status.metrics.as_ref())
    {
        crate::runtime::describe_collected(metrics);
    }

    let (site_cache, cache_pools) =
        volucer_cache::Pools::from_config_prefork(config, config_dir, index).map_err(|reason| {
            ServerError::Misconfigured {
                backend: "<server.cache>".to_string(),
                reason,
            }
        })?;
    let site_cache = Arc::new(site_cache);
    let cache_pools: Arc<volucer_cache::Pools> = cache_pools;

    // The listeners register their counters here as they start; the cache pools and this process's
    // own readings are the rest of what a scrape or a periodic OTLP metric push reports.
    let process = Arc::new(crate::ProcessMetrics::default());
    // A worker-scope pool belongs to this worker alone, so it is published from here; a shared
    // pool is the one region every worker maps and the sidecar publishes it, so publishing it here
    // too would multiply it by the worker count.
    let worker_pools = (!cache_pools.is_empty() && !config.server.cache.scope().is_shared())
        .then(|| Arc::clone(&cache_pools));
    if worker_pools.is_some() {
        volucer_cache::metrics::describe(crate::metrics_registry());
    }

    let refresh_dispatcher = Arc::clone(&dispatcher);
    let refresh_process = Arc::clone(&process);
    let refresh_pools = worker_pools.clone();
    let (observe, telemetry) = build_observability_with_exporter(
        config,
        config_dir,
        Box::new(move || {
            let registry = crate::metrics_registry();
            refresh_dispatcher.publish_metrics(registry);
            refresh_process.publish(registry);
            if let Some(pools) = &refresh_pools {
                pools.publish_metrics(registry);
            }
        }),
    )
    .map_err(|reason| ServerError::Listener { reason })?;
    let observe = Arc::new(observe);

    // The sidecar's cache-control fan-out reaches this worker over its own socket; it answers using
    // the same store methods the single-process cache routes call. A worker-scope pool is one this
    // worker owns, so this is the only path a purge has to it under `embedded_prefork`. A shared
    // pool is the one region the sidecar maps itself, so no per-worker socket is bound for it.
    // The socket is bound **here**, synchronously, before the worker reports ready, so the
    // supervisor's `on_roll` fan-out cannot race the listener thread's bind.
    let has_websocket = connections.is_some();
    let scrape_metrics = config
        .status
        .as_ref()
        .is_some_and(|status| status.metrics.is_some());
    if (!cache_pools.is_empty() && !config.server.cache.scope().is_shared())
        || has_websocket
        || scrape_metrics
    {
        match fanout::control_socket_from_env() {
            Some(base) => {
                let path = fanout::worker_socket_path(&base, index);
                match fanout::bind_worker_control(&path) {
                    Ok(listener) => {
                        let pools = Arc::clone(&cache_pools);
                        let stopping = Arc::clone(&stop);
                        let websocket = connections.clone();
                        let metrics = fanout::WorkerMetrics {
                            dispatcher: Arc::clone(&dispatcher),
                            process: Arc::clone(&process),
                            pools: worker_pools.clone(),
                            instance: format!(
                                "{}-{}",
                                std::process::id(),
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map_or(0, |since| since.as_nanos())
                            ),
                        };
                        if let Err(err) = std::thread::Builder::new()
                            .name(format!("cache-ctl-{index}"))
                            .spawn(move || {
                                fanout::serve_worker_control(
                                    listener,
                                    pools,
                                    websocket,
                                    Some(metrics),
                                    stopping,
                                )
                            })
                        {
                            tracing::warn!(
                                %err,
                                "the worker cache control listener thread could not start"
                            );
                        }
                    }
                    Err(err) => tracing::warn!(
                        path = %path.display(),
                        %err,
                        "the worker cache control socket could not bind; this worker's cache cannot \
                         be invalidated from the sidecar"
                    ),
                }
            }
            None => tracing::warn!(
                "the prefork cache control socket path is not set; this worker's cache cannot be \
                 invalidated from the sidecar"
            ),
        }
    }

    // The worker's single-threaded runtime is also what keeps a shared cache epoch's connection
    // manager alive: a `ConnectionManager` spawns its reconnect listener onto the runtime current
    // at connect time, and that listener advances only while the runtime is driven. In
    // `per_request` (inline) the runtime drives each request, and in `worker` mode it drives the
    // resident PHP loop — so the runtime is never merely parked and the reader reconnects.
    //
    // **Dialled here, after the fork**, and never in the manager: a connected socket inherited
    // across `fork()` is shared by two processes and the stream desynchronises the moment both
    // use it. Every worker therefore owns one reader of its own against the fleet's counter.
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| ServerError::Listener {
                reason: format!("no runtime for the prefork worker: {err}"),
            })?,
    );
    #[cfg(feature = "redis")]
    let cache_pools = if site_cache.pools().iter().any(|pool| pool.shared_epoch) {
        runtime
            .block_on(volucer_cache::Pools::dial_epochs(
                Arc::clone(&cache_pools),
                site_cache.pools(),
            ))
            .map_err(|reason| ServerError::Misconfigured {
                backend: "<server.cache.epoch>".to_string(),
                reason,
            })?
    } else {
        cache_pools
    };

    let tls_active = config.server.tls.is_some();
    let tls_on_http = tls_active && config.server.https.is_none();
    let tls_resolver = if tls_active {
        let resolver = Arc::new(
            volucer_http::SniResolver::from_config(config, config_dir).map_err(|err| {
                ServerError::Listener {
                    reason: err.to_string(),
                }
            })?,
        );
        // The cached certificates the sidecar's ACME engines have stored are installed here,
        // before any port is served: a worker that waited for its first poll would answer the
        // first handshakes with the placeholder the configuration names. Each scope is a partial
        // update for its own names, exactly as `serve` installs them.
        let scopes = acme_scopes(config, config_dir);
        let mut seen: Vec<Option<Vec<u8>>> = vec![None; scopes.len()];
        for (scope, last_seen) in scopes.iter().zip(seen.iter_mut()) {
            if install_cached_certificate(&resolver, scope, last_seen) {
                tracing::info!(
                    domains = ?scope.domains,
                    site = ?scope.site,
                    "the cached ACME certificate is serving before any port was bound"
                );
            }
        }
        if !scopes.is_empty() {
            spawn_acme_cache_poll(Arc::clone(&resolver), scopes, seen, Arc::clone(&stop))?;
        }
        Some(resolver)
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
    // A worker never owns the ACME state, so an `acme-tls/1` validation handshake is relayed to
    // the sidecar that does — on every TLS listener here, including the one `http` doubles as.
    #[cfg(unix)]
    let base_handles = match acme_relay {
        Some(path) if acme_uses_tls_alpn(config) => {
            base_handles.with_acme_relay(path.to_path_buf())
        }
        _ => base_handles,
    };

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
        ..HttpLimits::from_server(&config.server)
    };
    let shutdown_timeout = config.server.shutdown_timeout();

    // `[server.http3]` advertises itself through the TCP listeners' `Alt-Svc` header, so the port
    // has to be known before those listeners are built. Each worker binds its own `SO_REUSEPORT`
    // UDP socket on the address the supervisor reserved, and one listener serves it.
    #[cfg(feature = "http3")]
    let alt_svc_port = sockets.http3.as_ref().map(Http3Reservation::port);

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
                #[cfg(feature = "http3")]
                alt_svc_port,
                #[cfg(not(feature = "http3"))]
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
            process.add_http_listener(
                "http",
                http.stats(),
                speaks_tls,
                has_websocket,
                config.server.proxy_protocol,
            );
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
                #[cfg(feature = "http3")]
                alt_svc_port,
                #[cfg(not(feature = "http3"))]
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
            process.add_http_listener(
                "https",
                https.stats(),
                true,
                has_websocket,
                config.server.proxy_protocol,
            );
            shutdowns.push(https.shutdown_handle());
            tasks.push(tokio::spawn(async move {
                if let Err(err) = https.run().await {
                    tracing::error!(%err, "prefork worker https listener stopped");
                }
            }));
        }
        (shutdowns, tasks)
    };

    // On Linux (and any unix with SO_REUSEPORT) each worker owns its own UDP socket on the reserved
    // HTTP/3 address, so the kernel spreads QUIC connections across workers. Its listener runs on a
    // thread of its own, so the runtime and the PHP loop below stay unaffected.
    #[cfg(feature = "http3")]
    let http3 = match &sockets.http3 {
        Some(reservation) => {
            let resolver = tls_resolver.as_ref().ok_or_else(|| ServerError::Listener {
                reason: "[server.http3] needs [server.tls]: QUIC is TLS 1.3 with no cleartext mode"
                    .to_string(),
            })?;
            let handles = base_handles.clone().with_tls(Arc::clone(resolver));
            let socket = reservation.worker_socket()?;
            let running = volucer_http::RunningHttp3::start_with_socket(
                socket,
                &reservation.address(),
                Arc::clone(&dispatcher),
                handles,
                limits,
                ListenerSettings {
                    tls: Some(volucer_http::TlsSettings { config, config_dir }),
                    https_port: None,
                    alt_svc_port: None,
                    shutdown_timeout,
                    threads: Some(1),
                },
            )
            .map_err(|err| ServerError::Listener {
                reason: err.to_string(),
            })?;
            process.add_http3_listener("http3", running.stats());
            Some(running)
        }
        None => None,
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
    #[cfg(feature = "http3")]
    if let Some(http3) = http3 {
        http3.stop();
    }
    runtime.block_on(async move {
        for task in tasks {
            let _ = task.await;
        }
    });

    // Drain batched access logs before the exporter stops: their queue lives in memory until the
    // writer thread flushes, and shutdown is the last chance to write it.
    let dropped_logs = observe.flush_access_logs();
    if dropped_logs > 0 {
        println!("access log: {dropped_logs} record(s) dropped because the queue was full");
    }
    telemetry.stop();
    Ok(())
}

/// Read one scope's cached certificate and install it, unless it is the one already installed.
///
/// The PEM is read through `volucer_acme::load_cached_pem`, the same `CertCache` lookup the sidecar
/// engine uses — so the file name's hash of `(domains, directory_url)` lives in one place — and
/// split by label, because `rustls-acme` stores the private key first. `last_seen` is updated only
/// when the pair parsed and installed, so a cache file caught mid-write is retried on the next poll
/// rather than being taken for a new certificate or an error.
///
/// Returns whether this call installed a certificate that was not already serving.
fn install_cached_certificate(
    resolver: &volucer_http::SniResolver,
    scope: &AcmeScope,
    last_seen: &mut Option<Vec<u8>>,
) -> bool {
    let authority = acme_authority(&scope.authority);
    // Each driver stores under its own file name in the shared cache; reading with the wrong
    // one's name would quietly find nothing and serve the placeholder for ever.
    let cached = if scope.challenge.is_dns01() {
        futures::executor::block_on(volucer_acme::load_cached_dns01_pem(
            &scope.cache,
            &scope.domains,
            &authority,
        ))
    } else {
        futures::executor::block_on(volucer_acme::load_cached_pem(
            &scope.cache,
            &scope.domains,
            &authority,
        ))
    };
    let pem = match cached {
        Ok(Some(pem)) => pem,
        Ok(None) => return false,
        Err(err) => {
            tracing::debug!(%err, domains = ?scope.domains, "the ACME certificate cache could not be read");
            return false;
        }
    };
    if last_seen.as_deref() == Some(pem.as_slice()) {
        return false;
    }
    let (cert_pem, key_pem) = split_pem_pair(&pem);
    match resolver.install_issued(&cert_pem, &key_pem, &scope.domains, scope.site.is_none()) {
        Ok(_) => {
            *last_seen = Some(pem);
            true
        }
        Err(err) => {
            tracing::debug!(
                %err,
                domains = ?scope.domains,
                "the cached ACME certificate is not usable yet; the previous one keeps serving"
            );
            false
        }
    }
}

/// Watch the shared ACME cache for renewals and install them into this worker's table.
///
/// A thread rather than a task on the worker's own runtime because the worker's runtime may be
/// driven inside the resident PHP loop, where nothing else would poll; a thread is what the ACME
/// engine itself uses. The thread ends when the worker's stop flag is set, and the process ending
/// takes it with it.
fn spawn_acme_cache_poll(
    resolver: Arc<volucer_http::SniResolver>,
    scopes: Vec<AcmeScope>,
    mut seen: Vec<Option<Vec<u8>>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("acme-cache".to_string())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(30));
                for (scope, last_seen) in scopes.iter().zip(seen.iter_mut()) {
                    if install_cached_certificate(&resolver, scope, last_seen) {
                        tracing::info!(
                            domains = ?scope.domains,
                            site = ?scope.site,
                            "a renewed ACME certificate is now being served"
                        );
                    }
                }
            }
        })
        .map(|_| ())
        .map_err(|err| ServerError::Listener {
            reason: format!("the ACME cache poll could not be started: {err}"),
        })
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
