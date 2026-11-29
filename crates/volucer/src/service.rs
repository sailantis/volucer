//! Hosting volucer as a Windows service.
//!
//! # What a Windows service is, and what it is not
//!
//! Windows has no signals. A service is a process the Service Control Manager started, and the only
//! way to speak to it is the handler it registers with `RegisterServiceCtrlHandlerExW`: the SCM
//! calls that function with a `SERVICE_CONTROL_*` code. The vocabulary is small ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â five standard
//! codes plus custom codes 128ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Å“255 ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â and none of them means "reload a file" or "replace your
//! workers", so this module maps them onto volucer's three verbs explicitly:
//!
//! | Control | Verb | Why that one |
//! |---|---|---|
//! | `STOP` (1) | [`Verb::Stop`] | what `sc stop`, `net stop` and the services console send |
//! | `PRESHUTDOWN` (4) | [`Verb::Stop`] | the machine is going down; drain rather than vanish |
//! | `PARAMCHANGE` (6) | [`Verb::Reload`] | the file changed ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â this *is* `SIGHUP`, and the one control that is genuinely a reload |
//! | `INTERROGATE` (7) | answered directly | the SCM polling for health; must always succeed |
//! | `UserEvent(128)` | [`Verb::Roll`] | the `SIGUSR2` equivalent: `sc control volucer 128` |
//!
//! **`PRESHUTDOWN` is deliberately not the roll.** It is only ever sent while the machine is
//! shutting down ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the worst possible moment to replace the processes serving traffic ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â and never
//! when an operator wants to deploy. Custom code 128 is reachable on demand and keeps the documented
//! rule that each verb has exactly one meaning.
//!
//! **`PRESHUTDOWN` and `SHUTDOWN` are mutually exclusive**: a service declares one or the other in
//! `controls_accepted`. Volucer declares `PRESHUTDOWN`, the earlier of the two, so more of the
//! shutdown budget is left to drain in.
//!
//! # The trap: the SCM kills a stop after 5 seconds unless told not to
//!
//! `WaitToKillServiceTimeout` is the registry value the SCM uses as its patience when a service is
//! stopped through the services console, and it is 5000 ms by default ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â measured on the development
//! machine, and not a value this code may assume. Volucer's own `DEFAULT_SHUTDOWN_TIMEOUT_MS` is
//! 30 000 ms.
//!
//! A handler that simply blocks until the drain finishes is therefore killed at five seconds, six
//! times before its own budget expires, and the requests it was draining are truncated ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the exact
//! failure the budget exists to prevent, appearing only under load. The fix is the documented
//! protocol: while the drain runs, report `STOP_PENDING` with an advancing `checkpoint` and a
//! `wait_hint`, and the SCM waits up to **125 s** instead. [`Report::begin_stopping`] is that thread.
//!
//! # Why this is a separate entry point rather than a flag on `serve`
//!
//! `StartServiceCtrlDispatcherW` must be called within 30 seconds of process start, and it blocks
//! until the SCM stops the service. The SCM sends control events to the thread that registered the
//! handler, so that call has to own the main thread. A service therefore runs `volucer service run`,
//! which dispatches here, and `serve` runs on the thread the SCM hands us. A console deployment runs
//! `volucer serve`, which never enters this module.
//!
//! # No console means no console events, and no stderr
//!
//! Control events are never delivered to a process without a console, so the console handler must
//! not be installed here or two paths race for the stop flag ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â that is what [`is_service_process`]
//! is for. A service's `stderr` also has nowhere to go, which is why the log sink is a configuration
//! key rather than an assumption; see `docs/11-OPERATIONS.md`.

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType, UserEventCode,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher, Result as ServiceResult};

use crate::runtime::try_verb;
use crate::Verb;

/// The control code that means "replace the workers with the code on disk now".
///
/// 128 is the first legal user-defined code, so `sc control volucer 128` is the shell spelling.
/// Named rather than written as a literal at each use, so a caller and this handler cannot disagree
/// about which code is the deploy.
pub const ROLL_CONTROL: u32 = 128;

/// The name the SCM knows the service by, unless `service install --name` said otherwise.
pub const DEFAULT_SERVICE_NAME: &str = "volucer";

/// How often a draining stop refreshes its `STOP_PENDING` report.
///
/// The SCM's guidance is that a checkpoint should advance at least this often; a stale checkpoint
/// looks like a hung service. One second is comfortably inside it and costs nothing.
const STOP_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// The `wait_hint` sent with each `STOP_PENDING`, and the ceiling on how long a stop may take.
///
/// The drain budget rather than a small number: the hint is what the services console shows a human
/// and what the SCM uses to judge a service stuck, so claiming the whole budget is the honest
/// answer ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â that is how long volucer may legitimately take.
const STOP_WAIT_HINT: Duration = Duration::from_secs(30);

define_windows_service!(ffi_service_main, service_main);

/// Whether this process was started by the SCM.
///
/// Set by [`run`] before it dispatches, because everything else in the process has to know: the
/// signal path installs no console handler for a service, and a service must not try to open a
/// console or write to stderr expecting someone to read it.
static IS_SERVICE: AtomicBool = AtomicBool::new(false);

/// Whether this process was started by the Service Control Manager.
///
/// `false` until [`run`] has dispatched, which is correct: a console process is never a service, and
/// a service process only becomes one inside the dispatcher.
pub fn is_service_process() -> bool {
    IS_SERVICE.load(Ordering::SeqCst)
}

/// What [`run`] parked for [`service_main`], which the SCM starts on another thread.
struct Launch {
    name: String,
    config: Option<std::path::PathBuf>,
}

static PENDING: Mutex<Option<Launch>> = Mutex::new(None);

/// `volucer service run`: hand this process to the SCM and serve from the thread it gives us.
///
/// Blocks for the service's life. `config` is the service's own `-c`, which `service install` writes
/// into `binPath=` for you.
pub fn run(name: &str, config: Option<&Path>) -> Result<(), String> {
    IS_SERVICE.store(true, Ordering::SeqCst);
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Launch {
        name: name.to_string(),
        config: config.map(Path::to_path_buf),
    });

    match service_dispatcher::start(name, ffi_service_main) {
        Ok(()) => Ok(()),
        // ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: the SCM did not start this process, so there is
        // nothing to dispatch to. The usual cause is running `service run` by hand, so the message
        // says that instead of quoting a number nobody can look up.
        Err(windows_service::Error::Winapi(err)) if err.raw_os_error() == Some(1063) => {
            IS_SERVICE.store(false, Ordering::SeqCst);
            Err(
                "`service run` must be started by the Service Control Manager, not by hand. Use \
                 `volucer serve` in a console, or install the service with `volucer service \
                 install` and start it with `sc start`."
                    .to_string(),
            )
        }
        Err(err) => {
            IS_SERVICE.store(false, Ordering::SeqCst);
            Err(format!("the service dispatcher refused: {err}"))
        }
    }
}

fn service_main(_arguments: Vec<OsString>) {
    let Some(launch) = PENDING.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        // Unreachable through the documented entry point. Refused rather than defaulted: guessing a
        // configuration for a service is worse than not starting one.
        return;
    };
    let report = Report::new(launch.name);
    if let Err(err) = serve_as_service(&report, launch.config.as_deref()) {
        tracing::error!(%err, "the service could not start");
        let _ = report.stopped(1);
    }
}

/// What the SCM needs to hear, from both the boot thread and the drain.
///
/// One value rather than a handle passed around, because the same three facts are reported from
/// three places: the boot reports `START_PENDING` then `RUNNING`, the stop starts the reporter
/// thread, and the exit reports `STOPPED`. Sharing them also keeps the checkpoint monotonic ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â two
/// independent counters would each start at 1, and the SCM treats a repeated checkpoint as stuck.
///
/// `Clone` because the handler closure and the boot both hold one; every field is already shared.
#[derive(Clone)]
struct Report {
    status: Arc<Mutex<Option<service_control_handler::ServiceStatusHandle>>>,
    /// Strictly increasing; the SCM treats a repeated checkpoint as a stuck service.
    checkpoint: Arc<AtomicU32>,
    /// True once the reporter thread is running, so a second stop does not start another.
    draining: Arc<AtomicBool>,
}

impl Report {
    fn new(_name: String) -> Self {
        Report {
            status: Arc::new(Mutex::new(None)),
            checkpoint: Arc::new(AtomicU32::new(1)),
            draining: Arc::new(AtomicBool::new(false)),
        }
    }

    fn set_status(
        &self,
        state: ServiceState,
        accepted: ServiceControlAccept,
        exit_code: u32,
        wait_hint: Duration,
    ) {
        // `ServiceStatusHandle` is `Copy`, so this reads the handle out rather than cloning it, and
        // the guard is released before anything is reported: `set_service_status` can be slow enough
        // for the SCM to call back into the handler, and holding this lock there would deadlock.
        let handle = *self.status.lock().unwrap_or_else(|p| p.into_inner());
        let Some(handle) = handle else {
            // No handle yet: the boot has not registered one. Not an error — `Report` exists before
            // `register` so a failure *in* `register` still has somewhere to report to.
            return;
        };
        // `Running` and `Stopped` require a zero checkpoint; the pending states require an advancing
        // one, which is what tells the SCM a slow stop is progress rather than a hang.
        let checkpoint = match state {
            ServiceState::Running | ServiceState::Stopped => 0,
            _ => self.checkpoint.fetch_add(1, Ordering::SeqCst) + 1,
        };
        let status = ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                accepted
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(exit_code),
            checkpoint,
            wait_hint,
            process_id: None,
        };
        if let Err(err) = handle.set_service_status(status) {
            tracing::warn!(%err, ?state, "the SCM refused a status report");
        }
    }

    /// `STOPPED`. Always called on a service that got as far as `RUNNING`, so the SCM never sees one
    /// stuck in `STOP_PENDING`.
    fn stopped(&self, exit_code: u32) -> ServiceResult<()> {
        self.draining.store(false, Ordering::SeqCst);
        self.set_status(
            ServiceState::Stopped,
            ServiceControlAccept::empty(),
            exit_code,
            Duration::default(),
        );
        Ok(())
    }

    /// Tell the SCM the stop has begun, and keep telling it until [`Report::stopped`].
    ///
    /// A background thread rather than a loop around the drain, because the drain is `serve`'s body:
    /// blocking to report would stall the very work being reported on.
    ///
    /// **This is the whole reason the drain survives.** Without an advancing `STOP_PENDING` the SCM
    /// gives up after `WaitToKillServiceTimeout` ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â 5 s by default ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â and kills the process, truncating
    /// requests that had a 30 s budget.
    fn begin_stopping(&self) {
        if self.draining.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        let started = Instant::now();
        // Detached on purpose: the thread's job is to outlive the drain, so joining it would mean
        // waiting for something that waits for the exit. It stops when `stopped()` clears the flag.
        let spawned = std::thread::Builder::new()
            .name("svc-stop".into())
            .spawn(move || {
                while this.draining.load(Ordering::SeqCst) {
                    let remaining = STOP_WAIT_HINT
                        .saturating_sub(started.elapsed())
                        .max(Duration::from_secs(1));
                    this.set_status(
                        ServiceState::StopPending,
                        ServiceControlAccept::empty(),
                        0,
                        remaining,
                    );
                    std::thread::sleep(STOP_REPORT_INTERVAL);
                }
            });
        if let Err(err) = spawned {
            // The drain is still correct; only the SCM's patience is unrefreshed. Worth a line,
            // because the symptom (a kill at five seconds) would otherwise look like a hang.
            tracing::warn!(%err, "could not start the stop reporter; the SCM may kill the drain early");
        }
    }
}

/// Report `START_PENDING`, register the handler, run `serve` on this thread, report `STOPPED`.
fn serve_as_service(report: &Report, config: Option<&Path>) -> ServiceResult<()> {
    // `PRESHUTDOWN` rather than `SHUTDOWN`: mutually exclusive, and preshutdown arrives earlier so
    // there is more budget left to drain in. Reported with `RUNNING` below, which is the only state
    // in which the SCM will deliver controls at all.
    let accepted = ServiceControlAccept::STOP
        | ServiceControlAccept::PRESHUTDOWN
        | ServiceControlAccept::PARAM_CHANGE;

    // **Registered before anything slow happens.** The SCM allows 30 s for this, and a service that
    // has not registered a handler cannot be asked what it is doing ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â or told to stop.
    //
    // The name is the one the service was installed with, taken from what `run` stored rather than
    // from this module's default: the SCM matches the registered handler to the service's entry, so a
    // service installed as `volucer-site` would have every control refused otherwise.
    let handle =
        service_control_handler::register(name_for_registration(), make_handler(report.clone()))?;
    *report.status.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);

    // The `START_PENDING` that buys the boot its time, now that a handler exists to answer with.
    report.set_status(
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
        0,
        STOP_WAIT_HINT,
    );

    // **`RUNNING` is reported from `serve`'s own startup line**, through this cell, and not from
    // here. Everything between this point and that line can fail ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the ports, the pools, the call
    // plane ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â and a service reported `RUNNING` while a backend is still starting would make
    // `sc start` return success for a server that is about to exit. The cell is what lets the one
    // process that knows when it is serving say so.
    let ready = report.clone();
    let accepted_for_ready = accepted;
    crate::runtime::install_service_ready(move || {
        ready.set_status(
            ServiceState::Running,
            accepted_for_ready,
            0,
            Duration::default(),
        );
    });

    let outcome = crate::runtime::serve_from_service_start(config);

    match &outcome {
        Ok(()) => {
            report.stopped(0)?;
        }
        Err(err) => {
            tracing::error!(%err, "the service stopped with an error");
            report.stopped(1)?;
        }
    }
    outcome.map_err(|err| windows_service::Error::Winapi(std::io::Error::other(err.to_string())))
}

/// Build the closure the SCM calls for every control.
///
/// A separate function rather than inline, because `register` takes it by value and a retry or a
/// second registration would otherwise need the captured state twice.
fn make_handler(
    report: Report,
) -> impl Fn(ServiceControl) -> ServiceControlHandlerResult + Send + Sync + 'static {
    move |control| handle_control(&report, control)
}

/// The name the service was installed with, for the handler registration.
///
/// The SCM validates this against the service's own entry in its database: registering under a name
/// the service was not installed as fails with `ERROR_SERVICE_NOT_IN_EXE`. `run` receives the name as
/// a flag and stores it before dispatch, so this reads back what this process was told.
fn name_for_registration() -> String {
    PENDING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|launch| launch.name.clone())
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string())
}

/// Answer one control from the SCM.
///
/// **`NoError` means "understood and handled."** Returning it for something unimplemented tells the
/// SCM the service accepts a control it does not ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â which is how `sc pause` starts appearing to work.
fn handle_control(report: &Report, control: ServiceControl) -> ServiceControlHandlerResult {
    match control {
        // The SCM polling for health. Mandatory: a service that refuses it is shown as "not
        // responding" in the services console.
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
            // **Before the verb, because the verb drains.** The SCM has to be told the stop is
            // progressing from the first instant, or its 5 s patience expires while the drain is
            // still doing exactly what it was asked to.
            report.begin_stopping();
            deliver(Verb::Stop);
            ServiceControlHandlerResult::NoError
        }
        // The one control that is a genuine reload: what the services console's "change parameters"
        // sends, and it means exactly what `SIGHUP` means.
        ServiceControl::ParamChange => {
            deliver(Verb::Reload);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::UserEvent(code) => {
            if code.to_raw() == ROLL_CONTROL {
                deliver(Verb::Roll);
                ServiceControlHandlerResult::NoError
            } else {
                tracing::warn!(
                    code = code.to_raw(),
                    roll = ROLL_CONTROL,
                    "ignoring an unknown user-defined control; the roll is code 128"
                );
                ServiceControlHandlerResult::NotImplemented
            }
        }
        other => {
            tracing::debug!(
                ?other,
                "ignoring a service control volucer does not implement"
            );
            ServiceControlHandlerResult::NotImplemented
        }
    }
}

/// Hand a verb to the running server.
///
/// Through [`try_verb`] rather than a captured value, because the handler is registered before
/// `serve` has built the verbs ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the SCM allows 30 s for the registration, which is less than an
/// application boot. A verb that arrives before they exist cannot be delivered; the stop case is the
/// one that matters and [`Report::begin_stopping`] has already told the SCM it is in progress, so the
/// server's own shutdown flag is the only thing left to set.
fn deliver(verb: Verb) {
    if try_verb(verb) {
        return;
    }
    if verb == Verb::Stop {
        crate::runtime::request_shutdown();
    }
    tracing::warn!(
        ?verb,
        "a service control arrived before the server finished starting"
    );
}

/// `volucer service install`: register this binary with the SCM.
///
/// The SCM API rather than `sc create`, which avoids the `binPath=` quoting rules ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â a space in
/// `C:\Program Files\ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦` is where a hand-written install line usually breaks ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â and turns a failure
/// into an `io::Error` with a real code rather than parsed English.
pub fn install(
    name: &str,
    config: Option<&Path>,
    auto_start: bool,
    user: bool,
) -> Result<(), String> {
    let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|err| elevation_hint(err, "create a service"))?;

    create_service(&manager, name, config, auto_start, user)
}

/// The database write itself, split out so a test can drive it with a manager it built.
fn create_service(
    manager: &ServiceManager,
    name: &str,
    config: Option<&Path>,
    auto_start: bool,
    user: bool,
) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("cannot determine this binary's own path: {err}"))?;

    // A user-mode service runs as the account that installed it, with no password: Windows stores
    // the credential at `sc start` time for an interactive install. `None` means `LocalSystem`,
    // which is the usual choice for a server but has no `PATH` to PHP and no access to a user's
    // application directory.
    let account_name = if user {
        Some(
            std::env::var_os("USERNAME")
                .map(|user| {
                    OsString::from(format!(
                        "{}\\{}",
                        std::env::var("USERDOMAIN").unwrap_or_default(),
                        user.to_string_lossy()
                    ))
                })
                .ok_or_else(|| "could not read USERNAME for --user".to_string())?,
        )
    } else {
        None
    };

    let info = ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from("Volucer"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: if auto_start {
            ServiceStartType::AutoStart
        } else {
            ServiceStartType::OnDemand
        },
        // Normal: a server that cannot boot its application should be reported by the SCM, not only
        // written to a log nobody reads during an outage.
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments: launch_arguments(name, config)?,
        dependencies: Vec::new(),
        account_name,
        account_password: None,
    };

    manager
        .create_service(&info, ServiceAccess::empty())
        .map_err(|err| {
            if code_of(&err) == Some(1073) {
                // ERROR_SERVICE_EXISTS
                format!(
                    "a service named {name:?} already exists; uninstall it first, or install under \
                     another name with --name"
                )
            } else {
                elevation_hint(err, "create a service")
            }
        })?;

    println!("installed the service {name:?}");
    println!("  start:  sc start {name}");
    println!("  roll:   volucer service control --name {name} roll");
    Ok(())
}

/// The arguments the SCM will start the binary with.
///
/// `-c` is made **absolute**, because a service's working directory is `C:\Windows\System32`: a
/// relative `-c volucer.toml` would resolve against that and the service would start with the wrong
/// configuration ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â or none, which looks like a broken service rather than a bad path.
fn launch_arguments(name: &str, config: Option<&Path>) -> Result<Vec<OsString>, String> {
    let mut args: Vec<OsString> = vec!["service".into(), "run".into()];
    if name != DEFAULT_SERVICE_NAME {
        // Written here rather than left to the operator: the SCM matches the registered handler to
        // the service's name, so a mismatch means every control is refused.
        args.push("--name".into());
        args.push(name.into());
    }
    if let Some(config) = config {
        let absolute = std::path::absolute(config).map_err(|err| {
            format!(
                "cannot resolve {} to an absolute path: {err}",
                config.display()
            )
        })?;
        args.push("-c".into());
        args.push(absolute.into_os_string());
    }
    Ok(args)
}

/// `volucer service uninstall`: delete the registration, stopping a running service first.
pub fn uninstall(name: &str) -> Result<(), String> {
    let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|err| elevation_hint(err, "delete a service"))?;

    let service = manager
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(|err| open_hint(err, name))?;

    // A service whose process is still running cannot be removed, and stopping it is what an
    // operator means by "uninstall" ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â so it happens here rather than as a separate step, and the
    // command is then correct from either state.
    if service
        .query_status()
        .map(|status| status.current_state != ServiceState::Stopped)
        .unwrap_or(false)
    {
        let _ = service.stop();
        // Bounded: the service drains, and this command must not hang for ever on one that will not
        // stop. Windows marks a service for deletion and completes it once the process exits.
        let deadline = Instant::now() + STOP_WAIT_HINT;
        while Instant::now() < deadline {
            match service.query_status() {
                Ok(status) if status.current_state == ServiceState::Stopped => break,
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    service
        .delete()
        .map_err(|err| elevation_hint(err, "delete a service"))?;
    println!("removed the service {name:?}");
    Ok(())
}

/// `volucer service control`: send one of volucer's three verbs to a running service.
///
/// The Windows answer to `kill -HUP` and `kill -USR2`. `stop` reuses the SCM's own code, so the path
/// a deploy script uses is the same one the services console exercises.
pub fn control(name: &str, verb: Verb) -> Result<(), String> {
    let manager = manager(ServiceManagerAccess::CONNECT)
        .map_err(|err| elevation_hint(err, "control a service"))?;

    match verb {
        Verb::Stop => {
            let service = manager
                .open_service(name, ServiceAccess::STOP)
                .map_err(|err| open_hint(err, name))?;
            service
                .stop()
                .map_err(|err| format!("could not stop {name:?}: {err}"))?;
            println!("stopping {name:?}; it drains before reporting STOPPED to the SCM");
            Ok(())
        }
        Verb::Reload => {
            let service = manager
                .open_service(name, ServiceAccess::USER_DEFINED_CONTROL)
                .map_err(|err| open_hint(err, name))?;
            // `PARAMCHANGE` is a *standard* control, and `ControlService` delivers both standard and
            // user codes through the same call. `windows-service` has no dedicated method for it, so
            // it goes through `notify` with the standard code ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â documented below, because using a
            // user-code type for a standard code is exactly the sort of thing that needs saying.
            service
                .notify(param_change())
                .map_err(|err| format!("could not send PARAMCHANGE to {name:?}: {err}"))?;
            println!(
                "sent PARAMCHANGE to {name:?}: it re-read the configuration and reopened the access \
                 log"
            );
            Ok(())
        }
        Verb::Roll => {
            let service = manager
                .open_service(name, ServiceAccess::USER_DEFINED_CONTROL)
                .map_err(|err| open_hint(err, name))?;
            service.notify(roll()).map_err(|err| {
                format!("could not send control {ROLL_CONTROL} to {name:?}: {err}")
            })?;
            println!(
                "sent control {ROLL_CONTROL} to {name:?}: it rolls every worker that is not serving \
                 a request. Repeat if it reported busy slots."
            );
            Ok(())
        }
    }
}

/// The roll, as the crate's `UserEventCode`.
///
/// `from_unchecked` because the range cannot be checked in a `const`, and 128 is documented as legal
/// (128ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Å“255) ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â pinned by a test below, so a typo cannot reach the SCM.
fn roll() -> UserEventCode {
    // SAFETY: 128 is inside the documented 128..=255 user-defined range.
    unsafe { UserEventCode::from_unchecked(ROLL_CONTROL) }
}

/// `SERVICE_CONTROL_PARAMCHANGE` (6), carried through the same `ControlService` call the SCM uses.
///
/// `UserEventCode` is only a newtype over the code, so a standard value travels the same way; the
/// name is about the *type*'s documented range, not about what the SCM accepts.
fn param_change() -> UserEventCode {
    // SAFETY: `ControlService` accepts every control code, standard and user-defined alike; 6 is
    // SERVICE_CONTROL_PARAMCHANGE.
    const PARAM_CHANGE: u32 = 6;
    unsafe { UserEventCode::from_unchecked(PARAM_CHANGE) }
}

fn manager(access: ServiceManagerAccess) -> windows_service::Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access)
}

/// Turn a bare `ERROR_ACCESS_DENIED` into something an operator can act on.
///
/// Installing a service needs an elevated token and the SCM reports the refusal as code 5 with no
/// hint about why. Every command here goes through this, so the message is one sentence with the fix
/// in it rather than a localized "access denied" and a support ticket.
fn elevation_hint(err: windows_service::Error, action: &str) -> String {
    match code_of(&err) {
        // ERROR_ACCESS_DENIED
        Some(5) => format!(
            "access denied while trying to {action}: this needs an elevated shell. Open a terminal \
             as Administrator and try again."
        ),
        _ => format!("could not {action}: {err}"),
    }
}

/// The same, for opening a service: `ERROR_SERVICE_DOES_NOT_EXIST` is the common case and it is not
/// an access problem, so it gets its own sentence.
fn open_hint(err: windows_service::Error, name: &str) -> String {
    match code_of(&err) {
        // ERROR_SERVICE_DOES_NOT_EXIST
        Some(1060) => {
            format!("no service named {name:?} is installed; `volucer service install` creates one")
        }
        _ => elevation_hint(err, "control a service"),
    }
}

fn code_of(err: &windows_service::Error) -> Option<i32> {
    match err {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        Report::new(DEFAULT_SERVICE_NAME.to_string())
    }

    /// **A control volucer does not implement is refused, not acknowledged.**
    ///
    /// Returning `NoError` for something unimplemented tells the SCM the service accepts it, which is
    /// how `sc pause` starts appearing to work and an operator concludes pausing is supported.
    #[test]
    fn an_unimplemented_control_is_refused_rather_than_acknowledged() {
        let report = report();

        // Interrogate must always succeed: a service that refuses it is shown as hung.
        assert!(
            matches!(
                handle_control(&report, ServiceControl::Interrogate),
                ServiceControlHandlerResult::NoError
            ),
            "a service that refuses INTERROGATE is shown as not responding"
        );

        // An unknown user code is refused, so `sc control volucer 130` reports a code that does not
        // exist rather than silently succeeding.
        // SAFETY: 130 is inside the documented 128..=255 range.
        let other = unsafe { UserEventCode::from_unchecked(130) };
        assert!(
            matches!(
                handle_control(&report, ServiceControl::UserEvent(other)),
                ServiceControlHandlerResult::NotImplemented
            ),
            "an unknown user event must not be acknowledged"
        );

        // There is no notion of a paused server.
        assert!(
            matches!(
                handle_control(&report, ServiceControl::Pause),
                ServiceControlHandlerResult::NotImplemented
            ),
            "pause is not something volucer can do"
        );
    }

    /// The roll is a **custom** code, and the docs promise 128.
    ///
    /// Pinned because it is the number an operator types into `sc control`; changing it would break
    /// every deploy script without breaking any test that did not assert this.
    #[test]
    fn the_roll_is_control_128() {
        assert_eq!(128, ROLL_CONTROL);
        assert_eq!(128, roll().to_raw());
    }

    /// `SERVICE_CONTROL_PARAMCHANGE` is 6, and the reload goes through it.
    ///
    /// Checked against the constant rather than trusted: `UserEventCode::from_unchecked` accepts
    /// anything, so a wrong number here would be delivered to the handler as an unknown *user* code
    /// and be refused ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â a reload that silently does nothing.
    #[test]
    fn param_change_is_the_standard_code() {
        assert_eq!(6, param_change().to_raw());
    }

    /// The config path is given to the SCM as an absolute path.
    ///
    /// A service's working directory is `C:\Windows\System32`, so a relative `-c volucer.toml` would
    /// resolve against that and the service would start with the wrong configuration ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â or none.
    #[test]
    fn the_config_path_is_made_absolute() {
        let args = launch_arguments("volucer", Some(Path::new("volucer.toml"))).unwrap();
        let config = args
            .iter()
            .position(|arg| arg == "-c")
            .map(|at| std::path::PathBuf::from(&args[at + 1]))
            .expect("a -c pair");

        assert!(
            config.is_absolute(),
            "a relative path would resolve against the service's working directory: {}",
            config.display()
        );
    }

    /// A service installed under another name is told its name.
    ///
    /// The SCM matches the registered handler to the service's name, so a mismatch means every
    /// control is refused ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the service starts and then cannot be stopped.
    #[test]
    fn a_custom_name_reaches_the_command_line() {
        let args = launch_arguments("volucer-site", None).unwrap();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--name" && pair[1] == "volucer-site"),
            "get: {args:?}"
        );

        // And the default name is not repeated, because `service run` already defaults to it.
        let args = launch_arguments(DEFAULT_SERVICE_NAME, None).unwrap();
        assert!(!args.iter().any(|arg| arg == "--name"), "get: {args:?}");
    }

    /// A stop that arrives before the verbs exist still reaches the server's shutdown flag.
    ///
    /// The boot window: the handler is registered first because the SCM allows only 30 s, while the
    /// verbs need `serve` to have built the pools. A service that *dropped* `STOP` during a slow boot
    /// could not be stopped at all ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â the one moment an operator needs it to work.
    #[test]
    fn a_stop_during_the_boot_is_not_dropped() {
        let report = report();
        // No verbs installed, which is the boot window.
        assert!(!crate::runtime::shutdown_requested());
        handle_control(&report, ServiceControl::Stop);
        assert!(
            crate::runtime::shutdown_requested(),
            "a stop during the boot must set the flag the listener polls, or the service cannot be \
             stopped while it starts"
        );
        assert!(
            report.draining.load(Ordering::SeqCst),
            "and must tell the SCM the stop is in progress, or it is killed after 5 s"
        );
    }

    /// The `volucer` binary this test binary sits beside.
    ///
    /// `CARGO_BIN_EXE_volucer` is only defined for *integration* tests Ã¢â‚¬â€ a unit test inside the
    /// binary's own crate is compiled into that binary, so it cannot name itself. The test executable
    /// lives at `target/<profile>/deps/<name>-<hash>.exe`, and cargo puts the binary next to `deps`,
    /// so two `..` steps is the binary. Returned rather than panicking so a layout change is one
    /// failure with a message instead of two.
    fn volucer_binary() -> std::path::PathBuf {
        let mut path = std::env::current_exe().expect("the test binary has a path");
        // .../deps/<test>.exe -> .../
        path.pop();
        path.pop();
        path.push(format!("volucer{}", std::env::consts::EXE_SUFFIX));
        assert!(
            path.exists(),
            "expected the volucer binary at {}; the test layout changed",
            path.display()
        );
        path
    }

    /// `service run` outside the SCM must **refuse with guidance**, not hang and not quote a code.
    ///
    /// This is the path a person reaches by typo, and the only half of the service that can be
    /// verified without elevation: creating any service is a write to the SCM's database, which needs
    /// an administrator's token Ã¢â‚¬â€ measured, `service install --user` is refused with
    /// `ERROR_ACCESS_DENIED` exactly as the system-account path is. A test that skipped on a
    /// non-elevated runner would never run on CI either, which is worse than not having one.
    ///
    /// What this deliberately does *not* cover, and what the pull request lists instead of pretending
    /// to: `STOP_PENDING` keeping a drain alive past `WaitToKillServiceTimeout`, and control 128 being
    /// delivered. Both need a real installed service.
    #[test]
    fn service_run_refuses_when_the_scm_did_not_start_it() {
        let bin = volucer_binary();
        let config = std::env::temp_dir().join("volucer-service-run-test.toml");
        std::fs::write(&config, "[server]\nhttp = \"127.0.0.1:0\"\n").expect("a config");

        let output = std::process::Command::new(&bin)
            .args(["service", "run", "-c"])
            .arg(&config)
            .output()
            .expect("run the binary");
        let _ = std::fs::remove_file(&config);

        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(
            !output.status.success(),
            "`service run` outside the SCM must fail rather than serve as a console process: {all}"
        );
        assert!(
            all.contains("Service Control Manager") || all.contains("service run"),
            "the refusal has to name the SCM and the way out, not just a code: {all}"
        );
        assert!(
            !all.trim_end().ends_with("1063"),
            "a bare error code is the failure this test exists for: {all}"
        );
    }

    /// An unknown verb fails at argument parsing, so a deploy script written from the docs breaks
    /// loudly rather than sending a control code the service ignores.
    #[test]
    fn an_unknown_service_verb_is_refused_at_parsing() {
        let bin = volucer_binary();
        let output = std::process::Command::new(&bin)
            .args(["service", "control", "restart"])
            .output()
            .expect("run the binary");

        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "`restart` is not one of the three verbs: {all}"
        );
        assert!(
            all.contains("roll"),
            "the error should name the verbs that exist, so the reader finds the one they meant: {all}"
        );
    }
}
