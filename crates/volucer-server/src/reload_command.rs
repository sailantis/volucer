//! A `reload` command: what to run to make somebody else's server hand over, and how long to give it.
//!
//! # Why this is shared rather than two copies
//!
//! Two backend kinds now have a `reload` key, and they mean exactly the same thing:
//!
//! - **`external`** points at a `php-fpm` this server does not start, so a roll has no process of its
//!   own to replace. `reload = "systemctl reload php8.3-fpm"` is how the operator writes that
//!   instruction once instead of reissuing it on every deploy.
//! - **`upstream`** can be either shape, and the sides of a blue/green pair are where it matters
//!   most: `reload = "kill -HUP {pid}"` is `gunicorn`'s own hand-over and `reload = "kill -USR2 {pid}"`
//!   is Puma's, and both are better than a kill because the origin knows which of its children may
//!   still be serving a request.
//!
//! Both then need the same five things from a subprocess: split it without a shell, drain both pipes
//! so a full buffer cannot deadlock the command that has the answer, bound it, kill it by group when
//! the bound expires, and report `Ok`/`Err` rather than propagating a reason the sweep would have to
//! re-word. Two copies of that would be two places for the drain to be forgotten, and the failure it
//! prevents — a reload that hangs because nobody read its stderr — is exactly the kind of bug that
//! only appears on the one host where the command is chatty.

/// A command that makes somebody else's server hand over, and how long it may take.
///
/// One value rather than two fields on a backend, because the two travel together: a command with no
/// deadline, or a deadline with no command, is a configuration the file cannot express and the sweep
/// would have to guess about.
#[derive(Debug, Clone)]
pub struct ExternalReload {
    /// The command line, split with [`volucer_core::split_command`] — the same quote-aware, no-shell
    /// tokenizer `spawn_cgi`'s `command` uses. `reload = "sh -c \"kill -HUP {pid}\""` therefore
    /// reaches sh as three arguments rather than as a mangled seven.
    ///
    /// Placeholders are the caller's business: an `upstream` side substitutes `{pid}` before building
    /// this, because the pid is only known to the supervisor that started the process.
    pub command: String,
    /// How long it may take before it is killed and reported as a failed replacement.
    pub timeout: std::time::Duration,
}

impl ExternalReload {
    /// A command with a deadline, for a caller that has already resolved both.
    pub fn new(command: impl Into<String>, timeout: std::time::Duration) -> Self {
        ExternalReload {
            command: command.into(),
            timeout,
        }
    }

    /// Run the reload command, reporting what happened rather than propagating a reason.
    ///
    /// **Spawned through [`crate::lifecycle::spawn`]** so a reload command inherits the same
    /// "dies with us" protection as a slot: a `systemctl reload` that hangs while the server is
    /// being stopped must not outlive it. Its output is drained to the log for the reason
    /// [`spawn_cgi`'s slots](crate::CgiPool) drain theirs — the sentence explaining why php-fpm would
    /// not reload is in one of those two pipes, and a full pipe would deadlock the very command that
    /// has the answer.
    pub fn run(&self) -> std::result::Result<(), String> {
        let (program, args) = volucer_core::program::split_command(&self.command)
            .map_err(|reason| format!("the reload command {:?}: {reason}", self.command))?;
        let mut command = std::process::Command::new(&program);
        command
            .args(args)
            // Nothing volucer starts reads a terminal, and a program that blocks waiting for one
            // would hold the sweep rather than fail it.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::lifecycle::configure_command(&mut command);
        let mut child = crate::lifecycle::spawn(command).map_err(|err| {
            format!("could not run the reload command {program:?} ({err}); check the path")
        })?;
        if let Some(stdout) = child.stdout.take() {
            drain_reload(child.id(), stdout, "reload stdout");
        }
        if let Some(stderr) = child.stderr.take() {
            drain_reload(child.id(), stderr, "reload stderr");
        }
        let deadline = std::time::Instant::now() + self.timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(format!("the reload command exited with {status}")),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(None) => {
                    // Killed by group, so a shell wrapper's children go too — the same rule
                    // `CgiPool` follows for a slot that will not die.
                    let _ = crate::lifecycle::kill(&mut child);
                    let _ = child.wait();
                    return Err(format!(
                        "the reload command did not finish within {} ms; it was killed",
                        self.timeout.as_millis()
                    ));
                }
                Err(err) => {
                    return Err(format!("could not wait for the reload command: {err}"));
                }
            }
        }
    }
}

/// Read a reload command's output into the log until it closes, so a full pipe cannot block it.
fn drain_reload<R: std::io::Read + Send + 'static>(pid: u32, mut pipe: R, what: &'static str) {
    let spawned = std::thread::Builder::new()
        .name(format!("reload-{what}"))
        .spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(&mut pipe);
            let mut line = String::new();
            while let Ok(read) = reader.read_line(&mut line) {
                if read == 0 {
                    break;
                }
                let text = line.trim_end();
                if !text.is_empty() {
                    tracing::info!(pid, pipe = what, "reload: {text}");
                }
                line.clear();
            }
        });
    // Reported rather than ignored, because a reload whose output nobody reads is a reload whose
    // failure explanation is lost.
    if let Err(err) = spawned {
        tracing::warn!(pid, pipe = what, %err, "could not read a reload command's output");
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The command that succeeds on this platform, quoted the way the `upstream_pool` reload tests
    /// quote it.
    fn echo_success() -> &'static str {
        if cfg!(windows) {
            "cmd /C \"exit 0\""
        } else {
            "sh -c \"exit 0\""
        }
    }

    /// A reload command that needs quoting reaches its program as the arguments written, not as a
    /// whitespace-split mangling of them.
    ///
    /// `split_whitespace` was the first implementation and made `sh -c "exit 0"` exit 2 — the two
    /// `upstream_pool` reload tests failed on every platform because their success fixture is
    /// exactly that command.
    #[test]
    fn a_quoted_reload_command_is_split_like_every_other_command() {
        let reload = ExternalReload::new(echo_success(), std::time::Duration::from_secs(5));
        reload.run().expect("a quoted exit 0 must succeed");
    }

    /// An unbalanced quote is a refusal that names the command rather than a spawn failure.
    #[test]
    fn an_unbalanced_quote_is_refused_with_the_command_in_the_message() {
        let command = if cfg!(windows) {
            "cmd /C \"exit 0"
        } else {
            "sh -c \"exit 0"
        };
        let reload = ExternalReload::new(command, std::time::Duration::from_secs(5));
        let err = reload
            .run()
            .expect_err("an unbalanced quote cannot be split");
        assert!(
            err.contains("exit 0"),
            "the message names the command: {err}"
        );
    }
}
