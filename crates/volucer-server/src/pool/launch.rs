use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use volucer_core::config::{
    SpawnCgiConfig, SpawnDriver, FCGI_ADDRESS_ENV, FCGI_ADDRESS_PLACEHOLDER,
    FCGI_CONCURRENCY_PLACEHOLDER,
};
use volucer_core::program::{resolve_program, split_command};

use crate::error::{Result, ServerError};

use super::*;

/// How one slot's process is started, resolved once at construction.
///
/// A value rather than a branch at every spawn site, and *resolved* rather than read from the
/// configuration again: a replacement slot must be started on the terms the pool was configured
/// with, not on whatever the file says now — the same rule `children` and `env` follow.
#[derive(Debug, Clone)]
pub(super) struct SlotLaunch {
    kind: SlotKind,
    /// The environment every slot is started with, already merged over `[server.env]`.
    env: BTreeMap<String, String>,
    pub(super) working_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
enum SlotKind {
    /// `php-cgi -b <address>` plus the prefork variables.
    PhpCgi {
        binary: PathBuf,
        /// `PHP_FCGI_CHILDREN`: `0` for one process, `n` for a preforked master.
        children: u32,
    },
    /// A configured command, with `{address}` substituted per slot.
    Command {
        /// The program, resolved through `PATH` once so a mistyped name is a startup error
        /// rather than a pool of 502s, and so `check` and `serve` agree about which file runs.
        binary: PathBuf,
        /// The remaining tokens, still carrying `{address}` (and `{concurrency}`) where the
        /// operator put them.
        args: Vec<String>,
        /// What `{concurrency}` becomes, resolved once here rather than read from the
        /// configuration at each spawn.
        ///
        /// **Carried for the same reason `children` is.** A replacement slot has to be started
        /// on the terms the pool was configured with, and `{concurrency}` is now one of those
        /// terms — so a recycled slot must see the same number as the one it replaces, not
        /// whatever the file says if it were re-read. Resolved through
        /// [`SpawnCgiConfig::slot_concurrency`] so `concurrency = 0` becomes the `1` the pool
        /// actually admits, never a `0` the program would read as "start nothing".
        concurrency: usize,
    },
}

impl SlotLaunch {
    /// Resolve a slot's launch from the configuration, before anything is spawned.
    ///
    /// Every check that can be made without a process happens here, so a mistyped `binary` or
    /// `command` is a startup failure naming the key rather than a slot that spawns and exits.
    pub(super) fn from_config(config: &SpawnCgiConfig, backend: &str) -> Result<Self> {
        let kind = match config.driver() {
            SpawnDriver::PhpCgi => {
                let configured =
                    config
                        .binary
                        .clone()
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: backend.to_string(),
                            reason: "`binary` is required for the php-cgi driver".to_string(),
                        })?;
                // Resolved exactly as `check` resolves it, so a bare `php-cgi` means the same
                // file to both commands. A value with a separator is returned unchanged.
                let binary = volucer_core::php::resolve_cgi_binary(&configured);
                if !binary.is_file() {
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "{} does not exist{}",
                            binary.display(),
                            if binary == configured {
                                String::new()
                            } else {
                                format!(" (from binary \"{}\")", configured.display())
                            }
                        ),
                    });
                }
                SlotKind::PhpCgi {
                    binary,
                    children: config.fcgi_children(),
                }
            }
            SpawnDriver::Command => {
                let command =
                    config
                        .command
                        .as_deref()
                        .ok_or_else(|| ServerError::Misconfigured {
                            backend: backend.to_string(),
                            reason: "`command` is required when no `binary` is set".to_string(),
                        })?;
                let (program, args) =
                    split_command(command).map_err(|reason| ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason,
                    })?;
                let binary = resolve_program(&program);
                if !binary.is_file() {
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "the slot program {} does not exist (from command {command:?})",
                            binary.display()
                        ),
                    });
                }
                // Checked here rather than at the spawn, because the failure it prevents is
                // worse than a wrong path: a command with no `{address}` and no reader of
                // `VOLUCER_FCGI_ADDRESS` ignores the address it was given and binds somewhere
                // of its own, so the pool connects to nothing and every request is a 502 after
                // the startup timeout. There is no way to tell the two apart from here, so the
                // placeholder requirement is stated rather than guessed: the variable is
                // documented as the alternative for a program that reads one, and a program
                // that reads *neither* cannot be started by a supervisor that assigns
                // addresses.
                if !args
                    .iter()
                    .any(|arg| arg.contains(FCGI_ADDRESS_PLACEHOLDER))
                {
                    // `{address}` may also be the program's own path, which is legal though
                    // unusual — `resolve_program` would have failed on it, so it cannot reach
                    // here; the check is on the args for that reason.
                    return Err(ServerError::Misconfigured {
                        backend: backend.to_string(),
                        reason: format!(
                            "the command {command:?} does not use {FCGI_ADDRESS_PLACEHOLDER}, so \
                             this slot would never be told the address to bind; put \
                             {FCGI_ADDRESS_PLACEHOLDER} where the program expects it (e.g. \
                             \"gunicorn app.wsgi --bind {FCGI_ADDRESS_PLACEHOLDER}\"), or, if it \
                             reads {FCGI_ADDRESS_ENV} from the environment, name it in the command \
                             so the placeholder is still present"
                        ),
                    });
                }
                SlotKind::Command {
                    binary,
                    args,
                    concurrency: config.slot_concurrency(),
                }
            }
        };

        if let Some(dir) = &config.working_dir {
            if !dir.is_dir() {
                return Err(ServerError::Misconfigured {
                    backend: backend.to_string(),
                    reason: format!("working_dir {} is not a directory", dir.display()),
                });
            }
        }

        Ok(SlotLaunch {
            kind,
            env: config.env.clone(),
            working_dir: config.working_dir.clone(),
        })
    }

    /// The command for one slot, with the address substituted.
    pub(super) fn command(&self, address: &str) -> Command {
        match &self.kind {
            SlotKind::PhpCgi { binary, children } => {
                let mut command = Command::new(binary);
                command
                    .arg("-b")
                    .arg(address)
                    // php-cgi's own preforking, which the pool *declares* rather than
                    // suppresses.
                    //
                    // A `php-cgi` started with `-b` is not necessarily one process: it is a
                    // parent that forks (or, on Windows, `CreateProcess`es)
                    // `PHP_FCGI_CHILDREN` children, all sharing the one bound socket, and each
                    // child accepts its own connections. The variable is read from php-cgi's
                    // *own* environment (`cgi_main.c:1964`), so leaving it unset inherits
                    // whatever a deployment exported for php-fpm — measured at 20 on a 12-core
                    // machine, which made `workers` a lie.
                    //
                    // So the value is always written, and it is always the pool's own
                    // decision: `children`, or `0` to mean one process per slot.
                    .env("PHP_FCGI_CHILDREN", children.to_string())
                    .env("PHP_FCGI_MAX_REQUESTS", "0")
                    .envs(&self.env);
                command
            }
            SlotKind::Command {
                binary,
                args,
                concurrency,
            } => {
                let mut command = Command::new(binary);
                // `replace` rather than a shell: the tokenizer has already made each token one
                // argument, so a path with a space in it stays one argument, and an address can
                // never become shell syntax. A token may carry either placeholder more than once
                // and any number of tokens may — `--bind {address} --pidfile {address}.pid` is
                // an ordinary pairing.
                //
                // `{concurrency}` is replaced with the *resolved* number, so the value the
                // program is told to fork equals the number of permits this pool holds for the
                // same address. Writing the configured value instead would pass `0` for
                // `concurrency = 0`, which means one, and a program told `--workers 0` starts
                // nothing while the pool happily admits a request to it.
                let concurrency = concurrency.to_string();
                for arg in args {
                    let arg = arg
                        .replace(FCGI_ADDRESS_PLACEHOLDER, address)
                        .replace(FCGI_CONCURRENCY_PLACEHOLDER, &concurrency);
                    command.arg(arg);
                }
                command.envs(&self.env);
                command
            }
        }
    }

    /// The binary, for error messages.
    pub(super) fn binary(&self) -> &Path {
        match &self.kind {
            SlotKind::PhpCgi { binary, .. } => binary,
            SlotKind::Command { binary, .. } => binary,
        }
    }

    /// Whether this driver's process is known to exit when it loses the bind race.
    ///
    /// `php-cgi` does — `exit()` after a failed `bind()`, which is the whole reason
    /// [`CgiPool::spawn_port_slot`] retries on the next port. A configured command's behaviour
    /// is not knowable from here, and retrying a program that died for the operator's own reason
    /// (a syntax error, a missing module) would turn one loud failure into ten slow ones. So the
    /// retry stays a php-cgi property, which is the one thing about the two drivers that differs
    /// in *policy* rather than in argv.
    pub(super) fn retries_lost_bind(&self) -> bool {
        matches!(self.kind, SlotKind::PhpCgi { .. })
    }
}

/// Read a slot's output pipe into the log until it closes.
///
/// A thread per pipe rather than `Stdio::null()`, because the reason a non-PHP slot never started
/// listening is usually one line in one of these: a Python traceback, a Ruby `LoadError`, a
/// `php-cgi` warning about an extension. Nulling them turned every one of those into a bare
/// startup timeout.
///
/// `debug` rather than `info`, and that is the same level `upstream_pool` uses for an origin's
/// output: an application's access log belongs to the application, and a server that echoed every
/// request line at `info` would bury its own operational messages. A crash still surfaces —
/// through the slot's exit status in `StartupExited`, and through this line when the level is
/// raised.
///
/// The thread is detached and ends when the pipe does, which happens when the child exits or is
/// killed: nothing joins it, and nothing needs to, because it owns no state the pool reads.
pub(super) fn drain<R>(backend: String, pid: u32, source: R, stream: &'static str)
where
    R: std::io::Read + Send + 'static,
{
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
                        tracing::debug!(backend = %backend, pid, stream, line = %text, "slot output");
                    }
                }
                Err(err) => {
                    tracing::debug!(backend = %backend, pid, stream, %err, "slot output ended");
                    break;
                }
            }
        }
    });
}

/// A configured `request_timeout`, resolved or refused.
///
/// The same rule the worker pool's `Spec` applies, and stated separately because the two crates do
/// not share a module: a zero span is refused rather than read as "no limit". A `php-cgi` with no
/// deadline holding its slot is indistinguishable from a slow request until the pool runs out of
/// slots, and by then the cause is gone.
pub(super) fn request_timeout_of(
    configured: Option<volucer_core::TimeSpan>,
    backend: &str,
) -> Result<Duration> {
    match configured {
        None => Ok(REQUEST_TIMEOUT),
        Some(timeout) if timeout.is_zero() => Err(ServerError::Misconfigured {
            backend: backend.to_string(),
            reason: format!(
                "request_timeout = {timeout} would give a slot no deadline at all, so a hung \
                 request could hold it for ever; write a span such as \"30s\" instead"
            ),
        }),
        Some(timeout) => Ok(timeout.as_duration()),
    }
}
