//! Hosting volucer as a Windows service.
//!
//! This platform has no Service Control Manager, so there is nothing to host. The module still
//! exists â€” and [`is_service_process`] still answers â€” because the signal path consults it on every
//! platform to decide whether a console handler belongs, and because `#[cfg]`-ing the *call sites*
//! rather than this module would put the platform difference in a dozen places instead of two.
//!
//! The `volucer service` subcommand is real on this platform too, and it refuses each verb with a
//! reason rather than "unknown subcommand": an operator who typed it wants to know what to use
//! instead, and that answer is different per verb.

use std::path::Path;

use crate::{ServiceVerb, Verb};

/// The name the SCM knows a service by. Only a Windows concept; present so the CLI surface compiles.
pub const DEFAULT_SERVICE_NAME: &str = "volucer";

/// Whether this process was started by the Service Control Manager.
///
/// Always `false` here â€” there is no SCM to be started by â€” which is what makes the signal path
/// install its console handler unconditionally on this platform.
pub fn is_service_process() -> bool {
    false
}

/// `volucer service run`: not applicable.
///
/// **Unprefixed on purpose.** A leading underscore on an argument whose type is `Option<&Path>` makes
/// clap treat it as a *hidden* argument rather than a named one, so `service run -c file` failed with
/// "unexpected argument" on this platform while working on Windows. The parameters are genuinely
/// unused here, so the lint is silenced at the function instead of in the signature.
#[allow(unused_variables)]
pub fn run(name: &str, config: Option<&Path>) -> Result<(), String> {
    Err(platform_hint(Verb::Stop))
}

/// `volucer service install`: not applicable.
#[allow(unused_variables)]
pub fn install(
    name: &str,
    config: Option<&Path>,
    auto_start: bool,
    user: bool,
) -> Result<(), String> {
    Err(platform_hint(Verb::Stop))
}

/// `volucer service uninstall`: not applicable.
#[allow(unused_variables)]
pub fn uninstall(name: &str) -> Result<(), String> {
    Err(platform_hint(Verb::Stop))
}

/// `volucer service control`: not applicable, and the advice differs per verb.
///
/// `verb` decides which alternative is named, so it is used; `name` has nothing to name here.
#[allow(unused_variables)]
pub fn control(name: &str, verb: Verb) -> Result<(), String> {
    Err(platform_hint(verb))
}

/// What to use instead, which is the only useful thing to say.
///
/// **Per verb rather than one sentence**, because "this platform has no service manager" does not
/// answer the question the operator asked. Someone typing `service control volucer roll` wants to
/// deploy; telling them only that Windows services do not exist here would leave them looking for
/// another page.
fn platform_hint(verb: Verb) -> String {
    let action = match verb {
        Verb::Stop => "stop volucer, send SIGTERM or SIGINT",
        Verb::Reload => "reload its configuration, send SIGHUP",
        Verb::Roll => "roll its application code, send SIGUSR2 or run `volucer workers restart`",
    };
    format!(
        "`volucer service` is Windows only: this platform has no Service Control Manager to \
         install into or control. To {action}."
    )
}

/// The words `service control` accepts, so `--help` and the error agree. Unused here beyond the
/// type's existence, which the CLI's value parser needs on every platform.
#[allow(dead_code)]
fn verbs() -> [ServiceVerb; 3] {
    [ServiceVerb::Stop, ServiceVerb::Reload, ServiceVerb::Roll]
}
