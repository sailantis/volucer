//! Checks that need the filesystem, not just the configuration file.
//!
//! Everything here is a *warning*, never an error. `volucer check` is a
//! diagnostic: a document root that does not exist yet is a normal thing to
//! check before a deploy creates it, and a front controller below the root is a
//! normal thing to serve from a directory whose contents are built later. What
//! these checks buy is that a mistake is reported once, here, instead of as a
//! puzzling 404 at the first request.

use std::path::{Path, PathBuf};

use crate::config::{BackendConfig, BasicAuthSetting, Config, OriginSpec};
use crate::program::{resolve_program, split_command};
use crate::sites::Sites;
use crate::SiteProtocol;

/// One thing that is probably not what the operator meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// What is wrong, in a sentence an operator can act on.
    pub message: String,

    /// How to fix it, when there is a specific answer.
    pub hint: Option<String>,
}

impl Warning {
    fn new(message: impl Into<String>) -> Self {
        Warning {
            message: message.into(),
            hint: None,
        }
    }

    /// A warning with nothing to act on — stated so a deployment can see what volucer is doing.
    ///
    /// The same constructor as [`Warning::new`], named for a reader rather than a compiler: the
    /// other warnings in this file all carry a hint because each one is something to *change*, and
    /// this one is something to *know*. Keeping the distinction in the call sites is what stops the
    /// next reader from adding a hint that does not exist.
    fn plain(message: impl Into<String>) -> Self {
        Warning::new(message)
    }

    fn with_hint(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Warning {
            message: message.into(),
            hint: Some(hint.into()),
        }
    }
}

/// Inspect the host and report anything that will not work as written.
///
/// `document_root` is the document root that will actually be used, after the
/// command line has had its say — so `check` can report the same decision `serve`
/// would make rather than the one the file happens to contain.
pub fn inspect(config: &Config, document_root: &Path) -> Vec<Warning> {
    inspect_with(config, document_root, None)
}

/// [`inspect`], resolving relative TLS paths against the config file's directory.
///
/// `config_path` is `None` when the caller has no file (a config built in a test), in which
/// case a relative TLS path is reported as written — the same answer `Path::parent` gives for
/// a bare filename, and better than inventing a directory.
pub fn inspect_with(
    config: &Config,
    document_root: &Path,
    config_path: Option<&Path>,
) -> Vec<Warning> {
    inspect_with_front_controller(config, document_root, config_path, None)
}

/// [`inspect_with`], with the front controller the command line resolved.
///
/// **The flag has to be passed in rather than read from the config**, because `serve` and `check`
/// resolve `--front-controller` (and the "only real files" value `--fcgi` implies) on top of the
/// table — so a preflight that read `config.server` alone would warn about an `index.php` the
/// deployment is not using, which is exactly the shape of the contradiction this file exists to
/// avoid.
pub fn inspect_with_front_controller(
    config: &Config,
    document_root: &Path,
    config_path: Option<&Path>,
    front_controller_flag: Option<&str>,
) -> Vec<Warning> {
    let mut warnings = Vec::new();

    if !document_root.exists() {
        warnings.push(Warning::with_hint(
            format!("document root {} does not exist", document_root.display()),
            document_root_hint(config.server.document_root.as_deref(), document_root),
        ));
    } else if !document_root.is_dir() {
        warnings.push(Warning::with_hint(
            format!(
                "document root {} is not a directory",
                document_root.display()
            ),
            "point server.document_root at the directory that holds the application",
        ));
    }

    // A front controller that is not there is the classic silent failure: every
    // unmatched path resolves to a script PHP will refuse to execute, and the
    // client sees a 404 that says nothing about the cause.
    if document_root.is_dir() {
        if let Some(front) = config
            .server
            .resolve_front_controller(front_controller_flag)
        {
            let script = document_root.join(&front);
            if !script.is_file() {
                warnings.push(Warning::with_hint(
                    format!(
                        "front controller {front} was not found under {}",
                        document_root.display()
                    ),
                    // `front_controller = \"\"` cannot be written in the file —
                    // TOML cannot tell an empty string from an absent key, so the
                    // meaning is reserved for the flag. The hint has to say that,
                    // or it recommends something the validator rejects.
                    "check the path, or serve with `--front-controller ''` to mean \"only real \
                     .php files\" — every unmatched request will 404 meanwhile"
                        .to_string(),
                ));
            }
        }
    }

    if config.server.statics().enabled && !document_root.is_dir() {
        warnings.push(Warning::new(
            "server.static_files is enabled, but nothing can be served while the document root \
             is unusable",
        ));
    }

    // A front-controller application that also runs the static layer pays for a
    // decision it cannot use. Every request to such an application is a path that
    // names no file — that is what a front controller *is* — so the layer answers
    // `NotAFile` on every one of them, after a `stat` and a hop to the blocking
    // pool.
    //
    // Measured on the competition host, same binary, `GET /items` at c=32: 2.05
    // `statx` per request with the layer on against 0.04 with it off, 33,043 rps
    // against 42,142.
    //
    // The layer is **turned off** for those sites rather than merely reported, so this
    // warning states a decision instead of proposing one. `Sites::from_config_with` makes it,
    // because that is the table `serve` actually serves from — a warning that disagreed with
    // the request path would send the operator to check a setting that is not in force. What
    // it must never be is silent: a layer the file configured and the server is not running
    // has to be said out loud.
    let sites = Sites::from_config_with(config, document_root, front_controller_flag);
    let suppressed = sites.suppressed_static_layer();
    if !suppressed.is_empty() {
        let names: Vec<&str> = suppressed.iter().map(|site| site.name.as_str()).collect();
        let subject = if names == ["<default>"] {
            "the document root holds".to_string()
        } else {
            format!("the document roots of {} hold", names.join(", "))
        };
        // The **resolved** front controller, not the configured one: with
        // `--front-controller ''` (which `--fcgi` implies) there is none, and the reason the
        // layer is off is then simply that the root has no asset — the clause about a front
        // controller would name something the deployment does not have.
        let cause = if config
            .server
            .resolve_front_controller(front_controller_flag)
            .is_some()
        {
            "server.static_files is on and a front controller is configured"
        } else {
            "server.static_files is on"
        };
        warnings.push(Warning::plain(format!(
            "{cause}, but {subject} no asset a file could be served from, so the static layer is \
             off for that site — it would answer the same requests, without a stat"
        )));
    }

    // A route's own `root` is validated as an absolute directory at parse time, but the *contents* are
    // not: a mount that exists and is empty is a valid thing to configure before a deploy populates it.
    // What is worth saying out loud is the ordinary mistake — a root pointing at the parent of the
    // directory the deployment wanted, so `/downloads/x` resolves one level too high.
    //
    // Reported for the default site's table and for each named site's, because a site replaces the
    // route list rather than extending it: a root written in `[server]` does not apply to a site that
    // states its own `routes`.
    for (site_name, routes) in std::iter::once(("<default>", &config.server.routes)).chain(
        config
            .sites
            .iter()
            .filter_map(|(name, site)| site.routes.as_ref().map(|routes| (name.as_str(), routes))),
    ) {
        for route in routes {
            let Some(root) = &route.root else { continue };
            let mounted = format!("{site_name}{}", route.path_prefix.as_deref().unwrap_or("*"));
            if !root.is_dir() {
                warnings.push(Warning::with_hint(
                    format!(
                        "route {mounted}: root {} is not a directory",
                        root.display()
                    ),
                    "create it, or point the route's `root` at the directory the URL prefix should \
                     serve; every request under that prefix will 404 meanwhile",
                ));
            } else if std::fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_none()) {
                warnings.push(Warning::plain(format!(
                    "route {mounted}: root {} is empty, so every file request under it will 404 — \
                     expected before a deploy populates it, a mistake otherwise",
                    root.display()
                )));
            }
        }
    }

    // Each site's own root and front controller, because those are what a request to that
    // site actually uses. A site whose root is missing is not visible in the default site's
    // checks at all, and it answers 404 or 500 for every request it receives.
    for (name, site) in &config.sites {
        let root = &site.document_root;
        if !root.is_dir() {
            // The same rule as the default site's, and the same three cases — see
            // [`document_root_hint`]. A site's root is absolutised when the *site table* is built,
            // not in `Config` — so what is checked here is still the path as written, which is what
            // makes the hint name something the operator can find in their file. The effective path
            // is computed for the message for the same reason.
            let hint = document_root_hint(Some(root), &effective(root)).replace(
                "create it, or point server.document_root somewhere else",
                "create it, or point this site's document_root somewhere else",
            );
            warnings.push(Warning::with_hint(
                format!(
                    "sites.{name}: document root {} does not exist",
                    effective(root).display()
                ),
                format!("{hint} — every request to this site's hosts fails meanwhile"),
            ));
            continue;
        }
        // The site's own controller, or the one it inherits. A site that says
        // `front_controller = false` has none on purpose and is not warned about.
        if let Some(controller) = &site.front_controller {
            if let Some(front) = controller.as_path() {
                if !root.join(front).is_file() {
                    warnings.push(Warning::with_hint(
                        format!(
                            "sites.{name}: front controller {front} was not found under {}",
                            root.display()
                        ),
                        "check the path, or write `front_controller = false` to serve only real \
                         files",
                    ));
                }
            }
        }
    }

    // A listener with no backends is a static-only deployment, which works — but
    // only for paths that name a file. A path that names nothing has nowhere to go
    // and answers 500, so it is worth saying once here rather than leaving it to be
    // discovered as an "internal error" at the first request.
    if config.backends.is_empty() {
        warnings.push(Warning::with_hint(
            "no backends are configured: only paths naming a real file can be answered",
            "with a front controller set, every other path is a 500 — either add a backend, or \
             serve with `--front-controller ''` if this really is files only",
        ));
    }

    // A mutation endpoint with nothing to mutate is a setting that does nothing, and the honest
    // report is a warning rather than a refusal: the deployment may be upstream-only today and gain
    // a worker backend tomorrow, and `serve` already answers `404` for every worker index in that
    // state. What it must not do is look configured.
    //
    // **`attach` counts.** An attached backend is built as a `Backend::Worker` (`backend.rs`), so its
    // slots are in the same `PoolDirectory` the three routes read: `workers.list` reports them and
    // `workers.restart` performs the hand-over. Testing only `BackendConfig::Worker` therefore
    // warned every `attach` deployment — the deployment that most needs the route, because a sweep
    // is the only way to roll an attached pool — that its status table was an address answering
    // nothing.
    if config
        .status
        .as_ref()
        .is_some_and(|status| status.allow.is_some())
        && !config.backends.values().any(|backend| {
            // **`spawn_cgi` counts, and forgetting it was a bug rather than a warning.** A
            // `spawn_cgi` pool has slots of its own, published to the same `PoolDirectory` the routes
            // read, so `/workers` and a reset are meaningful there — this check named only `worker`
            // and `attach` and told an operator to remove a grant that works.
            matches!(
                backend,
                BackendConfig::Worker(_) | BackendConfig::Attach(_) | BackendConfig::SpawnCgi(_)
            )
        })
    {
        warnings.push(Warning::with_hint(
            "[status] grants worker-control methods, but no backend has a pool: the routes exist and \
             every index is a 404",
            "either add a `kind = \"worker\"`, `kind = \"attach\"` or `kind = \"spawn_cgi\"` backend, \
             or remove [status] `allow` — a route with nothing behind it is an address an attacker can \
             probe for free",
        ));
    }

    inspect_programs(config, config_path, &mut warnings);
    inspect_tls_with(config, config_path, &mut warnings);
    inspect_status(config, &mut warnings);
    inspect_hsts(config, &mut warnings);
    inspect_basic_auth(config, document_root, config_path, &mut warnings);

    warnings
}

/// The two ways a password ends up where anybody can read it.
fn inspect_basic_auth(
    config: &Config,
    document_root: &Path,
    config_path: Option<&Path>,
    warnings: &mut Vec<Warning>,
) {
    let sites = Sites::from_config_with(config, document_root, None);
    let all = || std::iter::once(sites.default_site()).chain(sites.named().values());

    // Behind `nginx` alone there is nothing to say: whether that is TLS is `nginx`'s business.
    let plain_tls = config.server.tls.as_ref().is_some_and(|tls| tls.plain);
    if config.server.http.is_some() || plain_tls {
        for site in all() {
            if site.basic_auth.is_some()
                && !site.redirect_to_https
                && site.protocols.admits(SiteProtocol::Http)
            {
                warnings.push(Warning::with_hint(
                    format!(
                        "site {} asks for a password over plain HTTP, where anybody on the way can \
                         read it",
                        site.name
                    ),
                    "set redirect_to_https = true, or leave \"http\" out of the site's protocols",
                ));
            }
        }
    }

    // A `users_file` the static layer can reach is a list of password hashes anybody can download.
    let config_dir = config_path
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(""));
    let tables = std::iter::once(config.server.basic_auth.as_ref())
        .chain(config.sites.values().map(|site| site.basic_auth.as_ref()));
    for table in tables {
        let Some(BasicAuthSetting::Table(table)) = table else {
            continue;
        };
        let Some(file) = &table.users_file else {
            continue;
        };
        let Ok(file) = std::fs::canonicalize(config_dir.join(file)) else {
            continue;
        };
        let served = all().any(|site| {
            std::fs::canonicalize(&site.document_root).is_ok_and(|root| file.starts_with(root))
        });
        if served {
            warnings.push(Warning::with_hint(
                format!(
                    "users_file {} is inside a document root, so it may be downloadable",
                    file.display()
                ),
                "move it outside every document root",
            ));
        }
    }
}

/// Report `Strict-Transport-Security` policies that reach further than the site they are written on.
///
/// The one HSTS mistake this file can see and the browser cannot: `includeSubDomains` binds names
/// the configuration never mentions, and if one of them is another site in this same deployment then
/// a browser that has visited the parent will refuse cleartext to it — including when that site was
/// deliberately cleartext, or reachable only on an internal address.
///
/// A warning rather than an error, because the policy may be exactly what the operator wants: the
/// subdomain may be TLS-only and public. What must not happen is that they did not notice.
fn inspect_hsts(config: &Config, warnings: &mut Vec<Warning>) {
    // Every site's resolved policy, since inheritance is what makes the parent's policy reach a
    // subdomain it does not own.
    let sites = Sites::from_config_with(config, Path::new("."), None);

    for (parent_name, parent) in &config.sites {
        // A site with no names has nothing for a browser to file a policy against, and validation
        // has already refused one that states its own.
        if parent.hosts.is_empty() {
            continue;
        }
        let Some(policy) = sites
            .named()
            .get(parent_name)
            .and_then(|site| site.hsts.as_ref())
        else {
            continue;
        };
        if !policy.include_subdomains {
            continue;
        }
        for host in &parent.hosts {
            // A wildcard names a pattern rather than a domain to be a superdomain *of*; skipping it
            // keeps this a report about concrete names, which is what a browser matches.
            if host.contains('*') {
                continue;
            }
            let suffix = format!(".{}", host.trim_end_matches('.').to_ascii_lowercase());
            // **Every** site, not only those with a policy of their own: the site that needs the
            // warning most is the one nobody wrote an HSTS table for, whose cleartext or internal
            // addresses the parent's policy now silently forecloses.
            for (child_name, child) in &config.sites {
                if child_name == parent_name {
                    continue;
                }
                for name in &child.hosts {
                    if name.contains('*') || !name.to_ascii_lowercase().ends_with(&suffix) {
                        continue;
                    }
                    warnings.push(Warning::with_hint(
                        format!(
                            "sites.{parent_name} sets includeSubDomains for {host}, which covers \
                             sites.{child_name} ({name}) too — a browser that has seen the \
                             policy will refuse cleartext to that name, including any internal \
                             address it resolves to"
                        ),
                        format!(
                            "make sure {name} serves TLS on every address it answers, or drop \
                             includeSubDomains from sites.{parent_name}"
                        ),
                    ));
                }
            }
        }
    }
}

/// The path the operating system would look at, for a path written in a configuration.
///
/// The same answer [`Path::join`] gives the OS: a relative path resolves against the working
/// directory, and Windows adds the current drive to one that has a root but none of its own.
/// Kept here rather than in the caller because it describes the *rule* the hint is explaining.
fn effective(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Why a document root is not where the operator probably meant, when it is not.
///
/// Three answers, because a path on Windows can be relative in two different ways and the fix
/// differs between them:
///
/// * **Written absolute** — the file said `C:/srv/app` or `/srv/app` on Unix and it is simply not
///   there. The working directory cannot have moved it, so mentioning it would be noise.
/// * **Drive-relative** — `/srv/app` on Windows has a root but no drive, so it resolves to
///   `C:/srv/app`: the *current drive*, not the working directory. Naming the working directory
///   here would send an operator to a fix that does not work.
/// * **Relative** — `public` resolves against the process's working directory, which is not the
///   configuration file's directory and is where a drop-in written for another machine goes wrong.
///
/// The first test is `written != resolved` rather than `is_relative`, because Rust's
/// `Path::is_relative` calls `/srv/app` relative on Windows — true, and not the rule that moved it.
fn document_root_hint(written: Option<&Path>, resolved: &Path) -> String {
    let Some(written) = written else {
        return "create it, or point server.document_root somewhere else".to_string();
    };
    if written == resolved {
        return "create it, or point server.document_root somewhere else".to_string();
    }

    // Has a root but no drive: the current drive, not the working directory.
    if written.has_root() && !written.is_absolute() {
        return format!(
            "{:?} has no drive, so Windows resolved it against the current drive — giving {}. \
             Write the drive ({:?}), or use forward slashes with one: \"C:/srv/app\"",
            written.display(),
            resolved.display(),
            format!("C:{}", written.display())
        );
    }

    format!(
        "document_root is relative to the process's working directory, not to the configuration \
         file — so {:?} resolved to {}; start the server from the directory you mean, or write an \
         absolute path",
        written.display(),
        resolved.display()
    )
}

/// Warn when a non-loopback status listener exposes mutating routes without a password.
///
/// The worker-control, cache and pair-switch routes change the running process. On loopback the
/// operator has already chosen who can reach it; on any other address the listener is reachable
/// from the network, and `[status.basic_auth]` is what stands between it and a caller who can roll
/// a worker pool or empty a cache. A warning rather than a refusal: a deployment behind a private
/// network may deliberately rely on its firewall.
pub fn inspect_status(config: &Config, warnings: &mut Vec<Warning>) {
    let Some(status) = &config.status else {
        return;
    };
    if status.basic_auth.is_some() {
        return;
    }
    let mutating = status.allow.as_ref().is_some_and(|allow| {
        allow.iter().any(|method| {
            method == "workers.reset"
                || method == "workers.restart"
                || method.starts_with("cache.")
                || method.ends_with(".switch")
        })
    });
    if !mutating {
        return;
    }
    if let Ok(crate::config::Listener::Tcp(address)) = crate::config::parse_listener(&status.listen)
    {
        if !address.ip().is_loopback() {
            warnings.push(Warning::with_hint(
                format!(
                    "[status] listens on {} — a non-loopback address — and grants mutating routes \
                     with no password ([status.basic_auth] is absent)",
                    status.listen
                ),
                "add [status.basic_auth] with `except = [\"/health\", \"/ready\"]` (and \
                 [status.tls] if the socket is not on a private network), or bind [status] to \
                 loopback",
            ));
        }
    }
}

/// Report TLS settings whose files are missing or unusable.
///
/// The paths here are as written in the configuration, so this runs against whatever the
/// caller resolved — `check` passes the config-file-relative paths it printed, which is the
/// point: the warning names the same file the operator sees.
///
/// Everything is a warning, like the rest of this module. A certificate that is not there yet
/// is a normal thing to check before a deploy copies it in, and the failure it would otherwise
/// cause is the worst kind: a listener that binds, reports nothing, and fails every handshake.
pub fn inspect_tls(config: &Config, warnings: &mut Vec<Warning>) {
    inspect_tls_with(config, None, warnings)
}

/// [`inspect_tls`], resolving relative paths against the config file's directory.
pub fn inspect_tls_with(config: &Config, config_path: Option<&Path>, warnings: &mut Vec<Warning>) {
    let Some(tls) = &config.server.tls else {
        return;
    };

    let base = config_path.and_then(Path::parent);
    let resolve = |path: &Path| -> PathBuf {
        match base {
            Some(dir) if !dir.as_os_str().is_empty() && path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        }
    };

    // A pair that is left out is *generated*, so there is no file to check and reporting a missing
    // path would name one the operator never wrote. Only a stated path is inspected.
    if let (Some(certificate), Some(key)) = (&tls.certificate, &tls.key) {
        let certificate = resolve(certificate);
        let key = resolve(key);
        check_pem(
            &format!("server.tls.certificate {}", certificate.display()),
            &certificate,
            "certificate",
            warnings,
        );
        check_pem(
            &format!("server.tls.key {}", key.display()),
            &key,
            "private key",
            warnings,
        );
    }

    for (name, site) in &config.sites {
        let Some(site_tls) = &site.tls else { continue };
        let (Some(certificate), Some(key)) = (&site_tls.certificate, &site_tls.key) else {
            continue;
        };
        let certificate = resolve(certificate);
        let key = resolve(key);
        check_pem(
            &format!("sites.{name}.tls.certificate {}", certificate.display()),
            &certificate,
            "certificate",
            warnings,
        );
        check_pem(
            &format!("sites.{name}.tls.key {}", key.display()),
            &key,
            "private key",
            warnings,
        );
    }
}

/// Report one PEM file that is missing, unreadable, or not PEM.
///
/// "Starts with a PEM header" is deliberately all this checks. Parsing the certificate properly
/// belongs to `serve`, which must do it anyway before it binds — and duplicating a real parser
/// here would be a second answer to the same question, which is the drift this codebase avoids.
/// A file that begins with `-----BEGIN` and is still corrupt is caught at startup.
fn check_pem(label: &str, path: &Path, what: &str, warnings: &mut Vec<Warning>) {
    if path.as_os_str().is_empty() {
        // Empty is already an error in `validate`; reaching here means the config was not
        // validated first, so saying nothing is better than repeating a weaker message.
        return;
    }
    let Ok(contents) = std::fs::read(path) else {
        warnings.push(Warning::with_hint(
            format!("{label} cannot be read"),
            format!("the {what} is missing or unreadable; TLS will fail to start"),
        ));
        return;
    };
    if !contents.windows(11).any(|w| w == b"-----BEGIN ") {
        warnings.push(Warning::with_hint(
            format!("{label} does not look like PEM"),
            format!("a {what} must be a PEM file beginning with -----BEGIN"),
        ));
    }
}

/// Warn when a per-slot socket prefix names a directory that is not there.
///
/// The directory, not the finished path: the pool appends `.<slot>.sock`, so a missing
/// parent is what a bind fails on, and the ENOENT the operator would otherwise see names a
/// path they never typed. A prefix whose directory exists is not checked further — whether
/// this process may write there is the bind's question, and answering it here would mean
/// creating and removing a probe file on every `check`.
///
/// Shared by `spawn_cgi` and the worker transport because the suffix rule is shared, so the
/// two warnings cannot disagree about which directory matters.
fn warn_about_socket_prefix(warnings: &mut Vec<Warning>, where_: &str, prefix: &str) {
    #[cfg(windows)]
    if prefix.starts_with(r"\\.\pipe\") {
        // A pipe is a namespace, not a path, so there is no directory to be missing.
        return;
    }
    let Some(path) = prefix.strip_prefix("unix:") else {
        return;
    };
    let Some(dir) = Path::new(path).parent() else {
        return;
    };
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return;
    }
    warnings.push(Warning::with_hint(
        format!(
            "{where_}: the directory {} for socket {prefix} does not exist",
            dir.display()
        ),
        "create it before serving, or point `socket` at a directory that exists — the pool \
         appends `.<slot>.sock` to the prefix, so the directory has to be writable by the \
         user running volucer",
    ));
}

/// Report every configured program that cannot be started.
///
/// This is the check `check` was missing: a mistyped `binary` is the mistake a
/// configuration file is *most* likely to make, and it is the one thing in the
/// file that is a filesystem path rather than a value with a default. Without
/// this, `volucer check` answered "configuration OK" for a configuration that
/// could not start a single backend, because `Config::validate` is about the
/// shape of the file and the pool's own existence check only ran inside `serve`.
///
/// A warning rather than an error, for the same reason the document-root checks
/// are: an image that installs PHP in a later layer is a normal thing to check,
/// and refusing to report anything else because one binary is not there yet
/// would be the wrong trade. The value is that the mistake is reported once,
/// here, instead of as a startup failure the operator has to go looking for.
fn embedded_config_text(
    name: &str,
    inline: Option<&str>,
    file: Option<&str>,
    config_path: Option<&Path>,
    warnings: &mut Vec<Warning>,
) -> Option<String> {
    if let Some(text) = inline {
        return Some(text.to_string());
    }
    let file = file?;
    let base = config_path.and_then(Path::parent);
    let resolved = match base {
        Some(dir) if !dir.as_os_str().is_empty() && Path::new(file).is_relative() => dir.join(file),
        _ => PathBuf::from(file),
    };
    match std::fs::read_to_string(&resolved) {
        Ok(text) => Some(text),
        Err(err) => {
            warnings.push(Warning::with_hint(
                format!(
                    "backends.{name}: config_file {} cannot be read: {err}",
                    resolved.display()
                ),
                "check the path, or name a file relative to this configuration file",
            ));
            None
        }
    }
}

fn has_opcache(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim().replace(' ', "");
        line.starts_with("opcache.enable=")
            && !line.ends_with("=0")
            && !line.ends_with("=off")
            && !line.ends_with("=false")
    })
}

fn inspect_programs(config: &Config, config_path: Option<&Path>, warnings: &mut Vec<Warning>) {
    // A shared `[modules.<name>]` is one package and one set of module-level warnings: report its
    // missing file, expectations and OPcache once, on the first backend that uses it. Backend-level
    // facts (lane count, mode, process count) still appear for every backend below.
    let mut inspected_modules: std::collections::BTreeSet<PathBuf> =
        std::collections::BTreeSet::new();
    for (name, backend) in &config.backends {
        match backend {
            BackendConfig::Worker(worker) => {
                let (program, _) = match split_command(&worker.command) {
                    Ok(parts) => parts,
                    // An empty or unbalanced command is a hard error in
                    // `Config::validate`, so this is unreachable in practice;
                    // skipping keeps the two checks from disagreeing about
                    // who reports what.
                    Err(_) => continue,
                };
                let binary = resolve_program(&program);
                if !binary.is_file() {
                    warnings.push(Warning::with_hint(
                        format!(
                            "backends.{name}: the worker program {} does not exist (from command \
                             {:?})",
                            binary.display(),
                            worker.command
                        ),
                        "check the path, or the `command` of this backend — the worker is started \
                         with `command`, not with `binary`, so the two are independent settings",
                    ));
                }
                // Where the pool will listen, when it is not a pipe. A directory that does
                // not exist is the one mistake that is both cheap to check and confusing to
                // diagnose later: the bind fails after the pool has already resolved its
                // program, and the message that reaches the operator is a bare ENOENT from a
                // path they did not type — the pool appends `.<slot>.sock`.
                if let (Some(socket), false) = (&worker.socket, worker.transport.is_pipe()) {
                    warn_about_socket_prefix(warnings, &format!("backends.{name}"), socket);
                }
            }
            BackendConfig::SpawnCgi(cgi) => {
                // One program per driver, checked by the same rule: a mistyped path is the
                // mistake a configuration file is most likely to make, and it is a warning here
                // rather than an error for the reason the document root is — an image that
                // installs the runtime in a later layer is a normal thing to check.
                match (&cgi.binary, &cgi.command) {
                    (Some(configured), _) => {
                        // Resolved the way the pool resolves it: a bare `php-cgi` is a lookup
                        // in the PHP search directories, not a path relative to the working
                        // directory. Checking the configured string instead was how `check`
                        // reported a binary it had just found and then warned it was missing.
                        let binary = crate::php::resolve_cgi_binary(configured);
                        if !binary.is_file() {
                            // The "from binary …" clause only when the name was resolved and
                            // failed: with an explicit path there is nothing to add, and quoting
                            // a `PathBuf` with `{:?}` doubled every backslash of a Windows path.
                            let detail = if binary == *configured {
                                String::new()
                            } else {
                                format!(" (from binary \"{}\")", configured.display())
                            };
                            let hint = if detail.is_empty() {
                                "point `binary` at the php-cgi executable for this host — \
                                 `volucer check` lists every PHP binary it found above"
                            } else {
                                "check the path, or put the directory holding php-cgi first on \
                                 `PATH` — `check` resolved the name and found nothing there"
                            };
                            warnings.push(Warning::with_hint(
                                format!(
                                    "backends.{name}: {} does not exist{detail}",
                                    binary.display()
                                ),
                                hint,
                            ));
                        }
                    }
                    (None, Some(command)) => {
                        // Resolved the way the pool resolves it, so what is checked is the file
                        // that will actually run: a bare `gunicorn` is a `PATH` lookup.
                        let program = crate::program::split_command(command)
                            .map(|(program, _)| program)
                            .unwrap_or_else(|_| command.clone());
                        let binary = crate::program::resolve_program(&program);
                        if !binary.is_file() {
                            warnings.push(Warning::with_hint(
                                format!(
                                    "backends.{name}: the slot program {} does not exist (from \
                                     command {command:?})",
                                    binary.display()
                                ),
                                "check the path or the `command` of this backend — each slot is \
                                 started with `command`, and `{address}` is replaced with the \
                                 address that slot must bind",
                            ));
                        }
                        if let Some(dir) = &cgi.working_dir {
                            if !dir.is_dir() {
                                warnings.push(Warning::with_hint(
                                    format!(
                                        "backends.{name}: working_dir {} is not a directory",
                                        dir.display()
                                    ),
                                    "a Python or Ruby application is started here, so a missing \
                                     directory is a slot that cannot import its own code",
                                ));
                            }
                        }
                        if !command.contains(crate::config::FCGI_ADDRESS_PLACEHOLDER) {
                            warnings.push(Warning::with_hint(
                                format!(
                                    "backends.{name}: the command {command:?} does not use \
                                     {{address}}, so this slot is never told the address it must \
                                     bind"
                                ),
                                "put {address} where the program expects its bind address, e.g. \
                                 \"gunicorn app.wsgi --bind {address}\"",
                            ));
                        }
                        // `{concurrency}` with nothing to resolve it to is the one silent
                        // failure the placeholder can cause: the command still binds, the pool
                        // still connects, and the program is told to start one worker while the
                        // pool holds two permits — so the second request waits in the socket
                        // backlog. `Config::validate` cannot catch it because it is legal, so
                        // it is a warning that spells out the number the program will get.
                        if command.contains(crate::config::FCGI_CONCURRENCY_PLACEHOLDER)
                            && cgi.concurrency == 0
                        {
                            warnings.push(Warning::with_hint(
                                format!(
                                    "backends.{name}: the command uses {{concurrency}} but no \
                                     `concurrency` is set, so the program is told to start 1 worker \
                                     and this slot admits 1 request at a time"
                                ),
                                "set `concurrency` to the worker count the program should start, \
                                 and write {concurrency} where that number belongs in the \
                                 command — the two then cannot disagree",
                            ));
                        }
                    }
                    _ => {}
                }
                if let Some(socket) = &cgi.socket {
                    warn_about_socket_prefix(warnings, &format!("backends.{name}"), socket);
                }
            }
            BackendConfig::External(external) => {
                // Nothing to look for on disk: the socket belongs to another
                // process, and whether it is there yet is not a configuration
                // mistake. A `unix:` path can be checked cheaply, though, and a
                // missing one is the common cause of a first-request 502.
                //
                // Not PHP-specific: `external` is a socket and a protocol, and the pool behind
                // it may be `php-fpm` or any other FastCGI server. The message says "FastCGI
                // server" for that reason — an operator reading it has to be able to match it
                // to what they are running.
                //
                // **Every side of a pair**, because a successor that is not listening is a
                // cut-over that fails exactly when it is needed — the failure mode a pair exists to
                // avoid, discovered on the deploy rather than here.
                for side in external.sides() {
                    let Some(path) = side.socket.strip_prefix("unix:") else {
                        continue;
                    };
                    if !Path::new(path).exists() {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}{}: nothing is listening on {} yet",
                                if external.is_pair() {
                                    format!(".{}", side.side)
                                } else {
                                    String::new()
                                },
                                side.socket
                            ),
                            "start the FastCGI server before serving, or ignore this if it starts first",
                        ));
                    }
                }
            }
            BackendConfig::Attach(attach) => {
                // The same cheap check as `external`'s socket, and it means more here: an
                // attached supervisor is a process volucer has never met, so a path that does
                // not exist is the most likely reason a deployment starts and then 502s. The
                // warning is not an error because the supervisor may legitimately be slower to
                // start, and because a relay in another container is reached over TCP where
                // nothing is checkable here.
                //
                // A relay that comes from `RELAY_SOCKET_ENV` is checked identically: which of the
                // two places the address was written in makes no difference to whether something
                // is listening on it.
                let relay = attach.relay().unwrap_or_default();
                if let Some(path) = relay.trim().strip_prefix("unix:") {
                    if !Path::new(path).exists() {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}: nothing is listening on {} yet, so every \
                                 connection to this pool will fail at startup",
                                relay.trim()
                            ),
                            "start the supervisor that forks this backend's workers — volucer \
                             does not start it, which is the whole point of `attach` — or ignore \
                             this if it starts first",
                        ));
                    }
                }
            }
            BackendConfig::Upstream(upstream) => {
                // A unix socket is checked the same way the `external` backend's is, and for the
                // same reason: a missing one is the common cause of a first-request 502, and it is
                // cheap to notice. A malformed origin is *not* reported here — `Config::validate`
                // refuses it outright, so repeating it as a warning would be a weaker second
                // answer to a question already answered.
                //
                // **Every side is inspected, not only the active one.** A successor whose socket does
                // not exist is exactly the thing a cut-over needs to know *before* the deploy rather
                // than during it, and this is the one command that runs before there is traffic.
                for side in upstream.sides() {
                    let Ok(origin) = OriginSpec::parse_with(
                        &side.origin,
                        upstream.tls.clone(),
                        upstream.protocol,
                    ) else {
                        continue;
                    };
                    let label = if upstream.is_pair() {
                        format!("backends.{name}.{}", side.side)
                    } else {
                        format!("backends.{name}")
                    };
                    if let Some(path) = origin.socket_path() {
                        if !path.exists() {
                            warnings.push(Warning::with_hint(
                                format!("{label}: nothing is listening on {} yet", side.origin),
                                "start the application before serving, or ignore this if it starts \
                                 first",
                            ));
                        }
                    }
                    // The one thing an origin cannot state about itself, and the reason this is a
                    // warning rather than silence: an operator who wrote `http://` for a hop that
                    // crosses a network has made a security decision, possibly without noticing it.
                    // Loopback and a socket are excluded, because neither leaves the host.
                    if !origin.is_tls() && !origin.is_local() {
                        warnings.push(Warning::with_hint(
                            format!(
                                "{label}: {:?} sends the request in clear text to another host",
                                side.origin
                            ),
                            "use `https://` if this hop crosses a network you do not control; \
                             `http://` is fine for a loopback address or a unix socket",
                        ));
                    }
                }
                // The remaining warnings are about the **hop** rather than a side — the spoofing trap
                // and the `tls` table — so they are reported once, and the active side is what stands
                // for the pair for the reason `validate_backend` gives.
                let representative = upstream.origin_of(upstream.active()).or_else(|| {
                    upstream
                        .sides()
                        .first()
                        .and_then(|side| upstream.origin_of(side.side))
                });
                // The origin itself is not read past this point: the two warnings below are about the
                // *hop*, and what they need from a side is which one stands for the pair. The
                // substitution is the guard, so an origin that cannot be parsed skips the rest rather
                // than reporting a hop for an address this file never validated.
                if !matches!(representative, Some(Ok(_))) {
                    continue;
                }
                // **The one warning that names the spoofing trap rather than a mistake in the file.**
                // An origin that reads the *first* `X-Forwarded-For` element — which is what an
                // application without a trusted-proxy setting does, Umami's collector and PHP's
                // `$_SERVER['HTTP_X_FORWARDED_FOR'][0]` being two — reads the client's own claim under
                // the default append rule. So a deployment behind a proxy needs the trust table (which
                // makes the appended value the real client) *and* this server's `replace` mode (which
                // removes the claim in front of it), or it needs the operator to know why not.
                //
                // Warned rather than refused: an origin on a private network with no untrusted route
                // to it has no spoofing problem at all, and only the operator knows which they run.
                //
                // **A trust table alone is not mitigation**: under `append` it makes the value this
                // server writes correct and leaves the client's claim *in front of it*, which is
                // exactly what a left-most reader takes. Both halves are needed, or the operator must
                // name the header in `strip_headers` instead.
                let trust_configured = config
                    .server
                    .proxy
                    .as_ref()
                    .is_some_and(|proxy| !proxy.trusted_subnets.is_empty());
                let names_address_headers = backend.strip_headers().iter().any(|name| {
                    crate::config::ADDRESS_HEADERS
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(name))
                });
                let mitigated = (trust_configured
                    && !config.server.forwarded_for().keeps_the_clients_value())
                    || names_address_headers;
                if !mitigated {
                    warnings.push(Warning::with_hint(
                        format!(
                            "backends.{name}: this origin is handed the client's own \
                             X-Forwarded-For value in front of the real one, and nothing here says \
                             the origin is expected to read right-to-left"
                        ),
                        format!(
                            "set [server.proxy] trusted_subnets to the proxy's address and \
                             forwarded_for = \"replace\", or add {name} to strip_headers' \
                             [\"X-Forwarded-For\"] -- otherwise an origin that reads the first \
                             element believes whatever a client sends"
                        ),
                    ));
                }
                // A supervised origin, reported because it is the one backend whose process volucer
                // owns and the one thing this file can say that the configuration cannot: the
                // command was resolved and started, and what `restart` will do about it.
                if let Some(command) = &upstream.command {
                    warnings.push(Warning::plain(format!(
                        // **No ` ms` after the number**: `ready_timeout` became a `TimeSpan`, whose `Display`
                        // already states its unit, so the old suffix printed "waits up to 30s ms".
                        "backends.{name}: volucer starts {:?}, waits up to {} for it to answer, \
                         and restarts it {}",
                        command,
                        upstream.ready_timeout,
                        upstream.restart_policy()
                    )));
                }
                // **Each supervised side of a pair, with the port already substituted**, because the
                // whole point of the pair is that a roll runs one of these two command lines and the
                // deploy should read back the one it will actually run rather than the template.
                for side in upstream.sides() {
                    if side.command.is_none() {
                        continue;
                    }
                    let label = if upstream.is_pair() {
                        format!("backends.{name}.{}", side.side)
                    } else {
                        format!("backends.{name}")
                    };
                    // An `if let` chain rather than a `match`, because the two failure arms are the
                    // same answer — a side that cannot be described is not reported at all here, and
                    // `Config::validate` has already refused it.
                    let Some(Ok(origin)) = upstream.origin_of(side.side) else {
                        continue;
                    };
                    match side.command_with(&origin) {
                        Ok(Some(substituted)) => warnings.push(Warning::plain(format!(
                            "{label}: volucer starts {substituted:?}, waits up to {} for it to \
                             answer, and restarts it {}{}",
                            upstream.ready_timeout,
                            upstream.restart_policy(),
                            if side.reloads() {
                                ", reloading it in place on a roll"
                            } else if upstream.is_pair() {
                                ", cutting over to the other side on a roll"
                            } else {
                                ""
                            }
                        ))),
                        // A placeholder that cannot be substituted is `Config::validate`'s refusal, so
                        // reaching it means a configuration that was never checked.
                        Ok(None) => {}
                        Err(reason) => warnings.push(Warning::plain(format!(
                            "{label}: the command cannot be resolved: {reason}"
                        ))),
                    }
                }
            }
            BackendConfig::EmbeddedLanguage(embedded) => {
                // **The two things this backend cannot check from a configuration file, reported
                // because only a human can act on them.**
                //
                // 1. The module is a real file. `Config::validate` cannot check it and neither can
                //    startup: the path may be relative to the configuration's own directory, which
                //    only the loader knows, and a module that is missing is a load error with a
                //    message about a shared library rather than about the file the operator wrote.
                //    This is a warning and not an error for the reason every path in this function
                //    is: an image that installs the plugin in a later layer is a normal thing to
                //    check.
                let base = config_path.and_then(Path::parent).unwrap_or(Path::new("."));
                let settings = config.engine_settings_for_language(name, embedded).ok();
                let module = match &settings {
                    Some(settings) => settings.module_path(base),
                    None => resolve_program(&embedded.module),
                };
                let first_for_module = inspected_modules.insert(module.clone());
                if first_for_module && !module.is_file() {
                    warnings.push(Warning::with_hint(
                        format!(
                            "backends.{name}: the language module {} does not exist",
                            module.display()
                        ),
                        "install the plugin package that contains it, or fix `module` — the path \
                         is absolute or relative to this configuration file, and nothing else is \
                         searched",
                    ));
                }

                // 2. What is being given up, stated where an operator reads it. This is the one
                //    backend whose failure mode is the whole process, and a deployment that chose it
                //    for the throughput should not have to learn that from an incident.
                //
                //    The scope phrase follows the mode rather than the kind: a worker lane keeps the
                //    application alive across requests, so printing "reset per request" there would
                //    tell an operator the opposite of what the mode does.
                warnings.push(Warning::plain(format!(
                    "backends.{name}: runs the interpreter inside this process, so a native \
                     extension that crashes will take the listener with it; {} lane(s), {} ms per \
                     request, {}",
                    embedded.lane_count(),
                    embedded.request_timeout,
                    embedded.mode.describe()
                )));

                // 2b. What the module is required to be, or the fact that nothing requires anything.
                //
                //    Both halves are worth printing, and the silent one is the more useful: a
                //    deployment that pins nothing will load whatever package happens to be at
                //    `module`, including one left behind by a failed rollback. The check itself runs
                //    at startup — this only reports whether it is armed.
                if first_for_module {
                    let expect_version = settings
                        .as_ref()
                        .map_or(embedded.expect_version.as_deref(), |settings| {
                            settings.expect_version
                        });
                    let expect_module_api = settings
                        .as_ref()
                        .map_or(embedded.expect_module_api, |settings| {
                            settings.expect_module_api
                        });
                    let expectations = [
                        expect_version.map(|version| format!("version {version}")),
                        expect_module_api.map(|api| format!("module API {api}")),
                    ];
                    let stated: Vec<String> = expectations.into_iter().flatten().collect();
                    if stated.is_empty() {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}: nothing is declared about which interpreter this \
                                 module must be, so whichever build sits at `module` will serve \
                                 traffic"
                            ),
                            "add `expect_version` and `expect_module_api` to match the package — they are \
                             checked against the module's own report before the engine starts, and a \
                             mismatch is a startup failure rather than a page that breaks later",
                        ));
                    } else {
                        warnings.push(Warning::plain(format!(
                            "backends.{name}: the module must report {}, or startup is refused",
                            stated.join(" and ")
                        )));
                    }
                }

                // 3. The two settings that decide whether this backend is competitive, checked
                //    because both defaults are wrong for it and neither failure is visible.
                //
                //    **OPcache.** A `per_request` backend re-executes a script that was already
                //    compiled, and without OPcache it is recompiled from disk every time. Measured
                //    on a 12-core host against the same page: enabling OPcache with the JIT took the
                //    front-end from ~36k to ~38.5k rps, and — more to the point — the PHP VM's
                //    `execute_ex` disappeared from the profile, which is the difference between
                //    interpreting and running compiled code. `validate_timestamps=0` is part of the
                //    recommendation rather than a detail: with it on, every request still stats the
                //    file it is about to serve.
                //
                //    This is a warning and not an error because a disabled OPcache is a legitimate
                //    choice during development, where a changed file must be picked up without a
                //    restart.
                //
                //    **Lanes.** The obvious reading of "one lane per core" oversubscribes this
                //    backend, because the HTTP front-end's own runtime threads share the same cores
                //    and the interpreter's lanes contend with them. Measured on a 6-core pin with
                //    OPcache enabled: 4 lanes reached 38.5k where 8 reached 34.1k and 12 reached
                //    33.8k — monotonic, and the same shape at c=32 and c=128. So a lane count above
                //    the physical core count is worth saying out loud; it is never a correctness
                //    problem, which is why it is a warning.
                if first_for_module {
                    let (config_text, config_file) = match &settings {
                        Some(settings) => (settings.config, settings.config_file),
                        None => (embedded.config.as_deref(), embedded.config_file.as_deref()),
                    };
                    let module_config =
                        embedded_config_text(name, config_text, config_file, config_path, warnings);
                    let opcache = module_config.as_deref().is_some_and(has_opcache);
                    if !opcache {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}: OPcache is not enabled, so every request \
                                 recompiles and re-executes its script from source"
                            ),
                            "add `opcache.enable=1`, `opcache.validate_timestamps=0`, \
                             `opcache.jit=function` and `opcache.jit_buffer_size=64M` to `config` \
                             (or to the file named by `config_file`) — measured worth ~7% of \
                             throughput and the difference between interpreting and running compiled \
                             code",
                        ));
                    }
                }

                // The lane count against the machine, for the reason the OPcache warning gives.
                // `available_parallelism` is this process's share rather than the machine's, which is
                // what makes the comparison meaningful under a `taskset` pin or a cgroup quota.
                let cores =
                    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
                let lanes = embedded.lane_count();
                if lanes > cores {
                    warnings.push(Warning::with_hint(
                        format!(
                            "backends.{name}: {lanes} lane(s) on {cores} usable core(s), so the \
                             interpreter's threads and the HTTP runtime's threads contend for the \
                             same cores"
                        ),
                        "set `lanes` to roughly half the cores this process may use — measured on \
                         6 cores, 4 lanes answered 38.5k where 8 answered 34.1k and 12 answered \
                         33.8k, at both c=32 and c=128",
                    ));
                }
            }
            BackendConfig::EmbeddedPrefork(embedded) => {
                let base = config_path.and_then(Path::parent).unwrap_or(Path::new("."));
                let settings = config.engine_settings_for_prefork(name, embedded).ok();
                let module = match &settings {
                    Some(settings) => settings.module_path(base),
                    None => resolve_program(&embedded.module),
                };
                let first_for_module = inspected_modules.insert(module.clone());
                if first_for_module && !module.is_file() {
                    warnings.push(Warning::with_hint(
                        format!(
                            "backends.{name}: the language module {} does not exist",
                            module.display()
                        ),
                        "install the plugin package that contains it, or fix `module` — the path \
                         is absolute or relative to this configuration file, and nothing else is \
                         searched",
                    ));
                }
                warnings.push(Warning::plain(format!(
                    "backends.{name}: runs one NTS interpreter per forked worker process ({} \
                     process(es)); a crashed worker is replaced by its manager instead of taking \
                     the listener with it; {} ms per request, {}",
                    embedded.processes,
                    embedded.request_timeout,
                    embedded.mode.describe()
                )));
                if first_for_module {
                    let (config_text, config_file) = match &settings {
                        Some(settings) => (settings.config, settings.config_file),
                        None => (embedded.config.as_deref(), embedded.config_file.as_deref()),
                    };
                    let module_config =
                        embedded_config_text(name, config_text, config_file, config_path, warnings);
                    let opcache = module_config.as_deref().is_some_and(has_opcache);
                    if !opcache {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}: OPcache is not enabled, so every request \
                                 recompiles and re-executes its script from source"
                            ),
                            "add `opcache.enable=1`, `opcache.validate_timestamps=0`, \
                             `opcache.jit=tracing` and `opcache.jit_buffer_size=64M` to `config` \
                             (or to the file named by `config_file`)",
                        ));
                    }
                    let expect_version = settings
                        .as_ref()
                        .map_or(embedded.expect_version.as_deref(), |settings| {
                            settings.expect_version
                        });
                    let expect_module_api = settings
                        .as_ref()
                        .map_or(embedded.expect_module_api, |settings| {
                            settings.expect_module_api
                        });
                    let expectations = [
                        expect_version.map(|version| format!("version {version}")),
                        expect_module_api.map(|api| format!("module API {api}")),
                    ];
                    let stated: Vec<String> = expectations.into_iter().flatten().collect();
                    if stated.is_empty() {
                        warnings.push(Warning::with_hint(
                            format!(
                                "backends.{name}: nothing is declared about which interpreter this \
                                 module must be, so whichever build sits at `module` will serve \
                                 traffic"
                            ),
                            "add `expect_version` and `expect_module_api` to match the package — they \
                             are checked against the module's own report before the engine starts, and \
                             a mismatch is a startup failure rather than a page that breaks later",
                        ));
                    } else {
                        warnings.push(Warning::plain(format!(
                            "backends.{name}: the module must report {}, or startup is refused",
                            stated.join(" and ")
                        )));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path as a TOML basic string, so a Windows path's backslashes survive.
    fn toml_string(path: &Path) -> String {
        let mut out = String::with_capacity(path.as_os_str().len() + 2);
        out.push('"');
        for character in path.display().to_string().chars() {
            match character {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                other => out.push(other),
            }
        }
        out.push('"');
        out
    }

    fn config() -> Config {
        // The worker command names a program that certainly exists, so these
        // tests stay about the document root. `inspect` now also reports a
        // configured program that cannot be started, so a fixture naming `php`
        // would make every test in this module depend on whether PHP happens to
        // be installed on the host.
        let exe = std::env::current_exe().expect("the test binary path");
        let text = format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[backends.app]
kind = "worker"
command = "{}"
"#,
            // Backslashes are escaped because this is a TOML basic string, which
            // is the same papercut a hand-written Windows path hits.
            exe.display().to_string().replace('\\', "\\\\")
        );
        Config::from_toml(&text).expect("config parses")
    }

    /// The static layer's default costs a front-controller application a `stat` it
    /// can never use, so the layer is turned off for it — and that is said out loud.
    ///
    /// Both directions matter. A site whose document root holds only a front controller
    /// loses the layer, because every request to it is a path that names no file; a site
    /// that ships an asset directory keeps it, because the layer is exactly what it wants.
    /// And a site that stated the setting itself keeps whatever it stated — the decision
    /// this makes is only for a layer nobody asked for.
    #[test]
    fn a_front_controller_with_no_assets_loses_the_static_layer() {
        let fixture = Fixture::bare("no-assets");
        fixture.write("index.php");
        let config = config();

        let warnings = inspect(&config, fixture.path());
        // No hint: there is nothing left to change. The message says what happened.
        let found = warnings.iter().any(|warning| {
            warning
                .message
                .contains("no asset a file could be served from")
        });
        assert!(
            found,
            "expected the static-layer warning, got {warnings:#?}"
        );

        let sites = Sites::from_config(&config, fixture.path());
        assert!(
            !sites.default_site().static_files.enabled,
            "the layer must actually be off, not merely reported"
        );
        assert!(sites.default_site().static_files_suppressed);
        drop(fixture);
    }

    #[test]
    fn a_document_root_with_an_asset_directory_keeps_the_static_layer() {
        let fixture = Fixture::bare("with-assets");
        fixture.write("index.php");
        fixture.write("assets/app.css");
        let config = config();

        let warnings = inspect(&config, fixture.path());
        assert!(
            !warnings.iter().any(|warning| warning
                .message
                .contains("no asset a file could be served from")),
            "an application with assets wants the layer: {warnings:#?}"
        );
        assert!(
            Sites::from_config(&config, fixture.path())
                .default_site()
                .static_files
                .enabled,
            "a site with assets must keep the layer"
        );
        drop(fixture);
    }

    #[test]
    fn a_layer_the_deployment_asked_for_is_never_turned_off() {
        // The decision is only ever made on a layer nobody asked for. `enabled = true` is a
        // stated preference, and honouring it is what keeps this from being a silent
        // behaviour change on upgrade.
        let fixture = Fixture::bare("asked-for");
        fixture.write("index.php");

        let text = format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
static_files = {{ enabled = true }}

[backends.app]
kind = "worker"
command = "{}"
"#,
            std::env::current_exe()
                .expect("the test binary path")
                .display()
                .to_string()
                .replace('\\', "\\\\")
        );
        let config = Config::from_toml(&text).expect("config parses");
        let warnings = inspect(&config, fixture.path());
        assert!(
            !warnings.iter().any(|warning| warning
                .message
                .contains("no asset a file could be served from")),
            "a layer the deployment asked for is kept, and not warned about: {warnings:#?}"
        );
        assert!(
            Sites::from_config(&config, fixture.path())
                .default_site()
                .static_files
                .enabled,
            "a stated `enabled = true` must survive"
        );
        drop(fixture);
    }

    /// A configuration with one backend whose program cannot be started.
    fn config_with_worker_command(command: &str) -> Config {
        let text = format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[backends.app]
kind = "worker"
command = "{command}"
"#
        );
        Config::from_toml(&text).expect("config parses")
    }

    /// `{concurrency}` with no `concurrency` key resolves to one, and that is worth saying.
    ///
    /// It is the one silent failure the placeholder can cause: the command binds, the pool
    /// connects, and a program told `--workers 1` sits behind a slot the operator believes is
    /// wider. `Config::validate` cannot refuse it because it is legal, so `check` says the number
    /// out loud — and says nothing when the two agree, because a warning about a correct file is
    /// the one that trains an operator to ignore the rest.
    #[test]
    fn a_concurrency_placeholder_with_no_key_is_reported() {
        let exe = std::env::current_exe().expect("the test binary path");
        let text = format!(
            r#"
[server]
default_backend = "py"
http = "127.0.0.1:8080"
[backends.py]
kind = "spawn_cgi"
command = "{} --workers {{concurrency}} --bind {{address}}"
"#,
            exe.display().to_string().replace('\\', "\\\\")
        );
        let config = Config::from_toml(&text).expect("config parses");
        let fixture = Fixture::bare("concurrency-placeholder");
        let warnings = inspect(&config, fixture.path());
        assert!(
            warnings.iter().any(|warning| {
                warning.message.contains("{concurrency}")
                    && warning.message.contains("no `concurrency` is set")
            }),
            "expected the placeholder warning, got {warnings:#?}"
        );
        drop(fixture);
    }

    /// The same file with `concurrency` set is quiet about the placeholder.
    #[test]
    fn a_resolved_concurrency_placeholder_is_not_reported() {
        let exe = std::env::current_exe().expect("the test binary path");
        let text = format!(
            r#"
[server]
default_backend = "py"
http = "127.0.0.1:8080"
[backends.py]
kind = "spawn_cgi"
command = "{} --workers {{concurrency}} --bind {{address}}"
concurrency = 4
"#,
            exe.display().to_string().replace('\\', "\\\\")
        );
        let config = Config::from_toml(&text).expect("config parses");
        let fixture = Fixture::bare("concurrency-resolved");
        let warnings = inspect(&config, fixture.path());
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("{concurrency}")),
            "a resolved placeholder must not be warned about: {warnings:#?}"
        );
        drop(fixture);
    }

    /// A directory that is removed when the test ends.
    struct Fixture(std::path::PathBuf);

    impl Fixture {
        /// An empty root, for the tests that are *about* the static layer warning.
        fn bare(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("volucer-preflight-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create the fixture");
            Fixture(path)
        }

        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("volucer-preflight-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create the fixture");
            // A directory, so these tests stay about the document root rather than
            // about the static layer. A root holding only a front controller is now
            // warned about (it pays a stat per request for nothing), and a fixture
            // that triggered that would make every test here assert two subjects at
            // once. The warning has its own tests, which build their own root.
            std::fs::create_dir_all(path.join("assets")).expect("create the asset directory");
            Fixture(path)
        }

        fn write(&self, relative: &str) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create the parent");
            }
            std::fs::write(path, "<?php\n").expect("write the fixture file");
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_directory_with_its_front_controller_is_clean() {
        let root = Fixture::new("clean");
        root.write("index.php");
        assert_eq!(inspect(&config(), root.path()), Vec::new());
    }

    /// The check `check` was missing: a `binary` that is not there.
    ///
    /// This is the mistake a configuration file is most likely to make, because
    /// `binary` is the one setting that is a filesystem path rather than a value
    /// with a default — and it is the one `Config::validate` cannot see.
    #[test]
    fn a_php_cgi_binary_that_does_not_exist_is_reported() {
        let root = Fixture::new("bad-binary");
        root.write("index.php");
        let text = r#"
[server]
default_backend = "cgi"
http = "127.0.0.1:8080"
[backends.cgi]
kind = "spawn_cgi"
binary = "C:/definitely/not/php-cgi.exe"
"#;
        let config = Config::from_toml(text).expect("config parses");
        // Validation is about the shape of the file, so the missing file is not
        // its business — which is exactly why `inspect` has to catch it.
        config.validate().expect("the shape of the file is valid");

        let warnings = inspect(&config, root.path());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].message.contains("does not exist"),
            "{warnings:?}"
        );
    }

    /// A worker's program comes from `command`, not from a `binary` key, so the
    /// check has to read the command rather than look for a field that is not
    /// there.
    #[test]
    fn a_worker_command_naming_a_missing_program_is_reported() {
        let root = Fixture::new("bad-command");
        root.write("index.php");
        let config = config_with_worker_command("definitely-not-php worker.php");
        let warnings = inspect(&config, root.path());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].message.contains("does not exist"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].message.contains("command"),
            "the message must name `command`, since that is the setting at fault: {warnings:?}"
        );
    }

    /// The `spawn_fpm` key is gone, and a file that still carries it must be rejected
    /// by name rather than parsed into something else.
    ///
    /// It used to be accepted and then refused at startup, with `check` warning that it
    /// would not be started — a key that looked supported and could not work. `deny_unknown_fields`
    /// on the backend table is what turns that into an error at the point the file is
    /// read, which is where a removed setting should be noticed.
    #[test]
    fn the_removed_spawn_fpm_backend_is_rejected_by_name() {
        let text = r#"
[server]
default_backend = "fpm"
http = "127.0.0.1:8080"
[backends.fpm]
kind = "spawn_fpm"
binary = "/usr/sbin/php-fpm"
"#;
        let err = Config::from_toml(text).expect_err("the key must be rejected");
        assert!(
            err.to_string().contains("spawn_fpm"),
            "the message must name the key that was removed: {err}"
        );
    }

    /// No backends is a static-only deployment: valid, warned about, and the
    /// warning has to say what breaks (a path that names no file).
    #[test]
    fn a_static_only_configuration_is_valid_and_warned_about() {
        let root = Fixture::new("static-only");
        // A front controller that *is* present, so the warning under test is the
        // only one: this fixture deliberately has nothing to dispatch to while
        // still naming a script, which is the shape that answers 500.
        root.write("index.php");
        // No front controller key, so the default (`index.php`) is in effect and
        // a path naming no file would answer 500 — which is what the warning
        // exists to say before the first request does.
        let config = Config::from_toml(
            r#"
[server]
http = "127.0.0.1:8080"
"#,
        )
        .expect("config parses");
        config.validate().expect("no backends is valid");

        let warnings = inspect(&config, root.path());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("no backends"), "{warnings:?}");
        assert!(
            warnings[0]
                .hint
                .as_deref()
                .unwrap_or_default()
                .contains("front-controller"),
            "the hint must offer the files-only escape: {warnings:?}"
        );
    }

    #[test]
    fn a_missing_document_root_is_reported() {
        let root = Fixture::new("missing");
        let gone = root.path().join("not-created-yet");
        let warnings = inspect(&config(), &gone);
        // Two: the root is gone, and the static layer — on by default — has nothing to
        // serve from. Both are true and both name the same cause, which is the point.
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].message.contains("does not exist"),
            "{warnings:?}"
        );
        assert!(warnings[0].hint.is_some());
        assert!(
            warnings[1].message.contains("static_files is enabled"),
            "the static layer's own consequence must be stated: {warnings:?}"
        );
    }

    /// A root written **relative** is reported with the rule that resolved it, not just the fact
    /// that it is missing.
    ///
    /// This is the warning a `conf.d` layout makes necessary: a drop-in saying
    /// `document_root = "public"` reads as "beside this file" and resolves against the working
    /// directory, so the operator gets a path they never wrote and no statement of why. Asserting
    /// the *rule* rather than the path is deliberate — the path depends on where the test runs.
    #[test]
    fn a_relative_document_root_names_the_working_directory_rule() {
        let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "public"
[backends.app]
kind = "external"
socket = "unix:/run/php.sock"
"#;
        let config = Config::from_toml(text).expect("parses");
        // Resolved the way `serve` resolves it: against the working directory.
        let resolved = std::env::current_dir()
            .expect("a working directory")
            .join("public");
        let warnings = inspect(&config, &resolved);

        let warning = warnings
            .iter()
            .find(|warning| warning.message.contains("does not exist"))
            .unwrap_or_else(|| panic!("the missing root must be reported: {warnings:?}"));
        let hint = warning.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("working directory"),
            "the hint must name the rule that resolved it: {hint}"
        );
        assert!(
            hint.contains("not to the configuration file"),
            "and must say what it is *not* relative to, which is the mistake: {hint}"
        );
        assert!(hint.contains("absolute"), "and must offer the fix: {hint}");
    }

    /// An **absolute** root gets the plain hint: the working-directory rule cannot have moved a
    /// path the operator wrote in full, so mentioning it would be noise.
    ///
    /// The path is built from a real absolute prefix rather than written as `/definitely/not/here`:
    /// on Windows that string has no drive and is a *relative* path, so the test would assert the
    /// opposite of its name on the platform the CI also runs on.
    #[test]
    fn an_absolute_document_root_does_not_mention_the_working_directory() {
        let root = Fixture::new("absolute-root");
        let absolute = root.path().join("not-created-yet");
        assert!(absolute.is_absolute(), "{} ", absolute.display());
        let text = format!(
            r#"
[server]
http = "127.0.0.1:8080"
document_root = {}
[backends.app]
kind = "external"
socket = "unix:/run/php.sock"
"#,
            toml_string(&absolute)
        );
        let config = Config::from_toml(&text).expect("parses");
        let warnings = inspect(&config, &absolute);

        let warning = warnings
            .iter()
            .find(|warning| warning.message.contains("does not exist"))
            .unwrap_or_else(|| panic!("the missing root must be reported: {warnings:?}"));
        let hint = warning.hint.as_deref().unwrap_or_default();
        assert!(
            !hint.contains("working directory"),
            "an absolute path was not moved by the working directory, so the rule is irrelevant: \
             {hint}"
        );
    }

    /// A root with a root slash but **no drive** is a third case, and naming the working directory
    /// for it would be wrong: Windows resolves `/srv/app` against the *current drive*, not the
    /// working directory.
    ///
    /// Asserted on Windows only, because it is a Windows-only spelling: on Unix `/srv/app` is a
    /// perfectly good absolute path, and the branch must not fire there.
    #[cfg(windows)]
    #[test]
    fn a_drive_relative_document_root_names_the_current_drive() {
        let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app/public"
[backends.app]
kind = "external"
socket = "unix:/run/php.sock"
"#;
        let config = Config::from_toml(text).expect("parses");
        // The path the OS builds: the current drive plus the written path — *not* the working
        // directory plus it, which is the whole distinction this test is about.
        let drive = std::env::current_dir()
            .expect("a working directory")
            .components()
            .next()
            .expect("a drive prefix")
            .as_os_str()
            .to_string_lossy()
            .into_owned();
        let resolved = PathBuf::from(format!("{drive}/srv/app/public"));
        let warnings = inspect(&config, &resolved);

        let warning = warnings
            .iter()
            .find(|warning| warning.message.contains("does not exist"))
            .unwrap_or_else(|| panic!("the missing root must be reported: {warnings:?}"));
        let hint = warning.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("no drive"),
            "the hint must name the drive, which is what moved this path: {hint}"
        );
        assert!(
            !hint.contains("working directory"),
            "and must not blame the working directory, which did not: {hint}"
        );
    }

    /// A **site's** relative root gets the same rule. A site is where a relative root is most
    /// likely to be written, and its warning is a different branch of the same function.
    #[test]
    fn a_sites_relative_document_root_names_the_working_directory_rule() {
        let root = Fixture::new("site-relative-root");
        let text = r#"
[server]
http = "127.0.0.1:8080"
[backends.app]
kind = "external"
socket = "unix:/run/php.sock"
[sites.shop]
hosts = ["shop.test"]
document_root = "shop"
"#;
        let config = Config::from_toml(text).expect("parses");
        let warnings = inspect(&config, root.path());

        let warning = warnings
            .iter()
            .find(|warning| warning.message.contains("sites.shop"))
            .unwrap_or_else(|| panic!("the site's missing root must be reported: {warnings:?}"));
        let hint = warning.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("working directory"), "{hint}");
    }

    #[test]
    fn a_missing_front_controller_is_reported_with_the_escape_hatch() {
        let root = Fixture::new("no-front");
        let warnings = inspect(&config(), root.path());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].message.contains("front controller"),
            "{warnings:?}"
        );
        let hint = warnings[0].hint.as_deref().unwrap_or_default();
        assert!(hint.contains("--front-controller"), "{hint}");
    }

    /// A hint that recommends something the validator rejects is worse than no
    /// hint, so the two are checked against each other rather than by eye. This
    /// is not hypothetical: the first version of this hint said to write
    /// `server.front_controller = ""`, which `Config::validate` refuses.
    #[test]
    fn no_hint_tells_the_operator_to_write_something_validation_refuses() {
        let root = Fixture::new("hints");
        for path in [root.path().to_path_buf(), root.path().join("gone")] {
            for warning in inspect(&config(), &path) {
                let Some(hint) = &warning.hint else { continue };
                assert!(
                    !hint.contains("front_controller = \"\""),
                    "the hint recommends a value the validator rejects: {hint}"
                );
            }
        }
    }

    #[test]
    fn an_empty_front_controller_is_not_checked_for() {
        // "Only real .php files" has nothing to look for, so a directory holding
        // no index.php is perfectly correct.
        let root = Fixture::new("files-only");
        let mut config = config();
        config.server.front_controller = Some(String::new());
        assert_eq!(inspect(&config, root.path()), Vec::new());
    }

    #[test]
    fn a_document_root_that_is_a_file_is_reported() {
        let root = Fixture::new("is-a-file");
        root.write("index.php");
        let warnings = inspect(&config(), &root.path().join("index.php"));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].message.contains("not a directory"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].message.contains("static_files is enabled"),
            "{warnings:?}"
        );
    }

    // ---- TLS -------------------------------------------------------------------------

    /// A config with `[server.tls]`, so the PEM checks have something to look at.
    fn tls_config(certificate: &str, key: &str) -> Config {
        let text = format!(
            r#"
[server]
http = "127.0.0.1:443"

[server.tls]
certificate = "{certificate}"
key = "{key}"
"#
        );
        Config::from_toml(&text).expect("config parses")
    }

    /// A valid-looking PEM block. The check is deliberately shallow — it asks whether the
    /// file starts with a PEM header, not whether the certificate parses, because parsing
    /// belongs to `serve` and a second parser here would be a second answer.
    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

    /// Only the warnings this module's TLS checks produced.
    ///
    /// The fixture deliberately has no front controller and no backends, so `inspect_with`
    /// also reports those — they are real findings about the fixture, not about TLS, and
    /// counting them here would make these tests break whenever an unrelated check grows.
    fn tls_warnings(warnings: &[Warning]) -> Vec<&Warning> {
        warnings
            .iter()
            .filter(|w| w.message.contains("tls."))
            .collect()
    }

    #[test]
    fn a_readable_pem_pair_is_clean() {
        let root = Fixture::new("tls-clean");
        std::fs::write(root.path().join("c.crt"), PEM).expect("write cert");
        std::fs::write(root.path().join("c.key"), PEM).expect("write key");

        let config = tls_config("c.crt", "c.key");
        let warnings = inspect_with(
            &config,
            root.path(),
            Some(&root.path().join("volucer.toml")),
        );
        assert_eq!(tls_warnings(&warnings).len(), 0, "{warnings:?}");
    }

    #[test]
    fn a_missing_certificate_is_reported_by_the_resolved_path() {
        // The path in the message must be the resolved one, not the path as written: the
        // reader is looking at a file, and `certs/a.crt` names two different files depending
        // on the directory it is resolved against.
        let root = Fixture::new("tls-missing");
        let config = tls_config("certs/default.crt", "certs/default.key");
        let config_path = root.path().join("volucer.toml");

        let warnings = inspect_with(&config, root.path(), Some(&config_path));
        let tls = tls_warnings(&warnings);
        assert_eq!(tls.len(), 2, "{warnings:?}");
        assert!(tls[0].message.contains("cannot be read"), "{warnings:?}");
        assert!(
            tls[0].message.contains("server.tls.certificate"),
            "{warnings:?}"
        );
        // Resolved against the config file's directory, which is the whole point of the
        // separate rule.
        assert!(
            tls[0].message.contains("certs") && tls[0].message.contains("default.crt"),
            "{warnings:?}"
        );
        assert!(tls[1].message.contains("server.tls.key"), "{warnings:?}");
    }

    #[test]
    fn a_file_that_is_not_pem_is_reported() {
        let root = Fixture::new("tls-notpem");
        std::fs::write(root.path().join("c.crt"), "not a certificate\n").expect("write");
        std::fs::write(root.path().join("c.key"), PEM).expect("write key");

        let config = tls_config("c.crt", "c.key");
        let warnings = inspect_with(
            &config,
            root.path(),
            Some(&root.path().join("volucer.toml")),
        );
        let tls = tls_warnings(&warnings);
        assert_eq!(tls.len(), 1, "{warnings:?}");
        assert!(
            tls[0].message.contains("does not look like PEM"),
            "{warnings:?}"
        );
        assert!(
            tls[0]
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("-----BEGIN")),
            "the hint should name what PEM means: {warnings:?}"
        );
    }

    #[test]
    fn a_site_certificate_is_checked_too() {
        let root = Fixture::new("tls-site");
        std::fs::write(root.path().join("default.crt"), PEM).expect("write");
        std::fs::write(root.path().join("default.key"), PEM).expect("write");

        let text = r#"
[server]
http = "127.0.0.1:443"

[server.tls]
certificate = "default.crt"
key = "default.key"

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.tls]
certificate = "shop.crt"
key = "shop.key"
"#;
        let config = Config::from_toml(text).expect("parses");
        let warnings = inspect_with(
            &config,
            root.path(),
            Some(&root.path().join("volucer.toml")),
        );

        // The server's pair is present, the site's is not — so exactly the site's two are
        // reported, and the server's absence of a warning is what proves the check is
        // looking at the right pair rather than reporting everything.
        let tls = tls_warnings(&warnings);
        assert_eq!(tls.len(), 2, "{warnings:?}");
        assert!(
            tls[0].message.contains("sites.shop.tls.certificate"),
            "{warnings:?}"
        );
        assert!(
            tls[1].message.contains("sites.shop.tls.key"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_plaintext_config_reports_nothing_about_tls() {
        // The control: no `[server.tls]` means the TLS checks must be entirely absent, not
        // merely quiet.
        let root = Fixture::new("tls-none");
        root.write("index.php");
        let warnings = inspect(&config(), root.path());
        assert!(
            tls_warnings(&warnings).is_empty(),
            "a deployment with no TLS must not be warned about TLS: {warnings:?}"
        );
    }

    // -----------------------------------------------------------------------
    // The upstream backend's two filesystem-adjacent checks.
    // -----------------------------------------------------------------------

    /// A plaintext origin on another host is the one thing an operator may not have noticed.
    ///
    /// The counterpart to a missing socket: it is not a mistake `Config::validate` can see,
    /// because `http://10.0.0.5:3000` is a perfectly well-formed origin. What makes it worth
    /// saying is that a hop crossing a network in clear text is a *security decision*, and the
    /// configuration does not otherwise say so anywhere.
    #[test]
    fn a_plaintext_origin_on_another_host_is_reported() {
        let root = Fixture::new("upstream-plaintext");
        root.write("index.php");
        let text = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "http://10.0.0.5:3000"
"#;
        let config = Config::from_toml(text).expect("parses");
        let warnings = inspect(&config, root.path());
        // Asserted by content rather than by count: this origin is also reported for handing a
        // client-supplied `X-Forwarded-For` to an origin that may believe it, and a test that pinned
        // the total would couple two unrelated checks. What this test is about is the `http://` hop.
        let clear_text = warnings
            .iter()
            .find(|warning| warning.message.contains("clear text"))
            .unwrap_or_else(|| panic!("the clear-text hop must be reported: {warnings:?}"));
        assert!(
            clear_text.message.contains("10.0.0.5"),
            "the message must name the origin at fault: {warnings:?}"
        );
        assert!(
            clear_text
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("https://")),
            "the hint must name the fix: {warnings:?}"
        );
    }

    /// A loopback origin, a socket and a TLS origin are all silent.
    ///
    /// The three ways a hop can be fine, asserted together because the rule is one rule: it is
    /// *crossing a network* that is worth a word, and none of these does. A check that warned on
    /// all of them would be noise an operator learns to skip.
    #[test]
    fn a_local_or_tls_origin_is_not_warned_about() {
        let root = Fixture::new("upstream-local");
        root.write("index.php");

        let local = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
"#;
        // `10.0.0.5` with TLS: across a network, but encrypted, so there is nothing to say.
        let tls = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "https://10.0.0.5:8443"
"#;
        for (label, text) in [("loopback", local), ("tls", tls)] {
            let config = Config::from_toml(text).expect("parses");
            let warnings = inspect(&config, root.path());
            assert!(
                !warnings.iter().any(|w| w.message.contains("clear text")),
                "{label} must not be warned about: {warnings:?}"
            );
        }
    }

    /// The spoofing trap, reported as a warning rather than a refusal.
    ///
    /// An upstream is handed the client's own `X-Forwarded-For` in front of the real address, so an
    /// origin that reads the *first* element — which is what an application with no trusted-proxy
    /// setting does — believes whatever a client sends. Only the operator knows whether that is their
    /// origin, so this warns and states the two ways out rather than refusing to start.
    #[test]
    fn an_upstream_with_no_header_policy_is_reported_for_reading_the_wrong_element() {
        let root = Fixture::new("upstream-forwarded-for");
        root.write("index.php");

        let warned = |extra: &str| {
            let text = format!(
                r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
{extra}
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
"#
            );
            let config = Config::from_toml(&text).expect("parses");
            inspect(&config, root.path())
                .into_iter()
                .any(|warning| warning.message.contains("X-Forwarded-For value in front"))
        };

        // Nothing configured: the trap is live.
        assert!(warned(""), "an unmitigated upstream must be reported");

        // A trust table alone is *not* mitigation under `append`: it fixes the value this server
        // writes and leaves the client's claim in front of it, which is the element a left-most
        // reader takes. This is the assertion that would fail if the check were written as
        // "a trust table exists".
        assert!(
            warned(
                r#"[server.proxy]
trusted_subnets = ["127.0.0.1"]"#
            ),
            "trust alone must not silence the warning"
        );

        // Both halves together are the fix.
        assert!(
            !warned(
                r#"[server.proxy]
trusted_subnets = ["127.0.0.1"]
forwarded_for = "replace""#
            ),
            "trust plus replace must silence the warning"
        );

        // And naming the header is the other route, for a deployment that resolves nothing here.
        let named = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
strip_headers = ["X-Forwarded-For"]
"#;
        let config = Config::from_toml(named).expect("parses");
        assert!(
            !inspect(&config, root.path())
                .iter()
                .any(|warning| warning.message.contains("X-Forwarded-For value in front")),
            "stripping the header must silence the warning"
        );
    }

    /// A unix-socket origin whose socket is not there is reported, exactly as the
    /// `external` backend's is.
    ///
    /// The same courtesy for the same reason: a missing local socket is the common cause of a
    /// first-request 502, and it is cheap to notice before the listener binds.
    #[cfg(unix)]
    #[test]
    fn a_missing_upstream_socket_is_reported() {
        let root = Fixture::new("upstream-socket");
        root.write("index.php");
        let socket = root.path().join("nothing-here.sock");
        let text = format!(
            r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "unix:{}"
"#,
            socket.display()
        );
        let config = Config::from_toml(&text).expect("parses");
        let warnings = inspect(&config, root.path());
        // Counted by subject rather than by `warnings.len()`: this configuration is also handed
        // the client's own `X-Forwarded-For`, so it carries a warning of its own. What this test
        // is about is that the missing socket is reported *once*.
        let missing: Vec<_> = warnings
            .iter()
            .filter(|warning| warning.message.contains("nothing is listening"))
            .collect();
        assert_eq!(missing.len(), 1, "{warnings:?}");
        assert!(
            missing[0].message.contains("nothing-here.sock"),
            "{warnings:?}"
        );
    }

    /// A policy that reaches a sibling site is reported, because the file is the only place the
    /// overlap is visible: the browser applies `includeSubDomains` to names this deployment never
    /// wrote in one table.
    #[test]
    fn a_parent_policy_covering_a_sibling_site_is_reported() {
        let root = Fixture::new("hsts-subdomains");
        root.write("index.php");
        let text = r#"
[server]
http = "127.0.0.1:8080"
https = "127.0.0.1:8443"

[server.tls]
certificate = "c.crt"
key = "c.key"

[sites.shop]
hosts = ["example.com"]
document_root = "."

[sites.shop.hsts]
max_age = "600s"
include_subdomains = true

[sites.admin]
hosts = ["admin.example.com"]
document_root = "."
"#;
        let config = Config::from_toml(text).expect("parses");
        config.validate().expect("valid");
        let warnings = inspect(&config, root.path());
        let message = warnings
            .iter()
            .find(|w| w.message.contains("includeSubDomains"))
            .unwrap_or_else(|| panic!("the overlap must be reported: {warnings:?}"));
        assert!(message.message.contains("admin.example.com"), "{message:?}");
        assert!(
            message.hint.as_deref().is_some_and(|h| h.contains("TLS")),
            "the hint must name the fix: {message:?}"
        );

        // Without `includeSubDomains` there is no overlap to report — the policy stops at the
        // name it was written for.
        let text = text.replace("include_subdomains = true", "");
        let config = Config::from_toml(&text).expect("parses");
        config.validate().expect("valid");
        let warnings = inspect(&config, root.path());
        assert!(
            !warnings
                .iter()
                .any(|w| w.message.contains("includeSubDomains")),
            "{warnings:?}"
        );
    }

    /// A subdomain that only *inherits* from the parent is not a second site, so it is not an
    /// overlap — the warning would otherwise fire on every wildcard deployment.
    #[test]
    fn a_site_is_not_reported_for_covering_itself() {
        let root = Fixture::new("hsts-self");
        root.write("index.php");
        let text = r#"
[server]
http = "127.0.0.1:8080"
https = "127.0.0.1:8443"

[server.tls]
certificate = "c.crt"
key = "c.key"

[server.hsts]
max_age = "600s"
include_subdomains = true
"#;
        let config = Config::from_toml(text).expect("parses");
        config.validate().expect("valid");
        let warnings = inspect(&config, root.path());
        assert!(
            !warnings
                .iter()
                .any(|w| w.message.contains("includeSubDomains")),
            "{warnings:?}"
        );
    }

    /// **`attach` is a worker pool for the purpose of the `[status]` worker grant.**
    ///
    /// The two are built as the same `Backend::Worker` and enumerated by the same `PoolDirectory`,
    /// so `workers.list` reports an attached pool's slots and `workers.restart` performs the
    /// hand-over. A preflight that tested only `BackendConfig::Worker` therefore warned every
    /// `attach` deployment that its status table was an address answering nothing — and `attach` is
    /// the backend that most needs the route, because a sweep is the only way to roll it.
    ///
    /// Asserted in both directions: widening the test to "any backend at all" would silence the
    /// warning for an `external` deployment, where every worker index really is a 404.
    #[test]
    fn an_attached_backend_has_workers_for_the_status_routes_to_read() {
        let root = Fixture::new("attach-workers");
        root.write("index.php");

        let attached = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[status]
listen = "127.0.0.1:2114"
allow = ["workers.list", "workers.restart"]

[backends.app]
kind = "attach"
relay = "unix:/run/app/workers.sock"
workers = 4
"#;
        let config = Config::from_toml(attached).expect("parses");
        config.validate().expect("valid");
        let warnings = inspect(&config, root.path());
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("no backend has a pool")),
            "an attached pool is exactly what the routes read: {warnings:#?}"
        );

        // The other direction: an `external` backend is not a pool this server holds, so the
        // warning is still the right answer there.
        let external = attached
            .replace("kind = \"attach\"", "kind = \"external\"")
            .replace(
                "relay = \"unix:/run/app/workers.sock\"",
                "socket = \"unix:/run/app/workers.sock\"",
            )
            .replace("workers = 4", "");
        let config = Config::from_toml(&external).expect("parses");
        let warnings = inspect(&config, root.path());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("no backend has a pool")),
            "an external pool is not one of ours: {warnings:#?}"
        );
    }

    /// An embedded backend with neither OPcache nor a sane lane count is warned about, because both
    /// defaults cost throughput and neither failure is visible from outside.
    #[test]
    fn an_embedded_backend_without_opcache_is_told_so() {
        let root = Fixture::new("embedded-no-opcache");
        root.write("index.php");
        // The module has to exist, or the missing-file warning appears beside the ones under test
        // and the assertion stops being about OPcache.
        root.write("module.so");

        let text = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[backends.app]
kind = "embedded_language"
module = "module.so"
request_timeout = "30s"
lanes = 1
"#;
        let config = Config::from_toml(text).expect("parses");
        let warnings = inspect(&config, root.path());
        let hint = warnings
            .iter()
            .find(|warning| warning.message.contains("OPcache is not enabled"))
            .unwrap_or_else(|| panic!("no OPcache warning: {warnings:#?}"))
            .hint
            .as_deref()
            .unwrap_or_default()
            .to_string();
        // The hint has to name the directives, or an operator has to go and find them.
        for directive in [
            "opcache.enable=1",
            "opcache.validate_timestamps=0",
            "opcache.jit=function",
        ] {
            assert!(
                hint.contains(directive),
                "the hint must name {directive}: {hint}"
            );
        }
        // One lane on any machine with more than one core is under-using it, but it is not above the
        // core count, so that warning must not fire here.
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("lane(s) on")),
            "one lane is not an oversubscription: {warnings:#?}"
        );
    }

    /// The crash-risk warning states the scope the *mode* implies, not the one the kind implies.
    ///
    /// This is the line an operator reads to decide whether their application is responsible for
    /// clearing its own per-request state. Printing "reset per request" for a worker backend would tell
    /// them the opposite of what the mode does, and the mistake it invites — leaving request state on a
    /// resident object — is the kind that shows up as one tenant's data in another tenant's response.
    #[test]
    fn a_named_module_resolves_its_path_config_and_expectations() {
        let root = Fixture::new("embedded-named-module");
        root.write("index.php");
        root.write("module.so");

        let text = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[modules.php]
path = "module.so"
expect_version = "8.5.13"
expect_module_api = 20250925
config = """
opcache.enable=1
opcache.validate_timestamps=0
opcache.jit=function
opcache.jit_buffer_size=64M
"""

[backends.app]
kind = "embedded_language"
module = "php"
request_timeout = "30s"
lanes = 1
"#;
        let config = Config::from_toml(text).expect("parses");
        let config_path = root.path().join("volucer.toml");
        let warnings = inspect_with(&config, root.path(), Some(&config_path));

        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("does not exist")),
            "the module path in [modules.php] must resolve: {warnings:#?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("OPcache is not enabled")),
            "the config in [modules.php] must be read: {warnings:#?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("version 8.5.13")
                    && warning.message.contains("module API 20250925")),
            "the expectations in [modules.php] must be reported: {warnings:#?}"
        );
    }

    #[test]
    fn a_shared_module_warns_once_about_module_level_problems() {
        let root = Fixture::new("embedded-shared-module-warnings");
        root.write("index.php");

        let text = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "api"

[modules.php]
path = "missing.so"

[backends.api]
kind = "embedded_language"
module = "php"
request_timeout = "30s"
lanes = 1

[backends.app]
kind = "embedded_language"
module = "php"
request_timeout = "30s"
lanes = 1
"#;
        let config = Config::from_toml(text).expect("parses");
        let config_path = root.path().join("volucer.toml");
        let warnings = inspect_with(&config, root.path(), Some(&config_path));
        let count = |needle: &str| {
            warnings
                .iter()
                .filter(|warning| warning.message.contains(needle))
                .count()
        };

        assert_eq!(count("does not exist"), 1, "{warnings:#?}");
        assert_eq!(count("nothing is declared"), 1, "{warnings:#?}");
        assert_eq!(count("OPcache is not enabled"), 1, "{warnings:#?}");
        // Backend-level facts still appear for both.
        assert_eq!(count("will take the listener with it"), 2, "{warnings:#?}");
    }

    #[test]
    fn the_embedded_warning_states_the_scope_the_mode_implies() {
        let root = Fixture::new("embedded-mode-scope");
        root.write("index.php");
        root.write("module.so");
        root.write("worker.php");

        let warnings_for = |mode: &str| {
            let text = format!(
                r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[backends.app]
kind = "embedded_language"
module = "module.so"
request_timeout = "30s"
lanes = 1
{mode}
config = """
opcache.enable=1
"""
"#
            );
            let config = Config::from_toml(&text).expect("parses");
            inspect(&config, root.path())
                .into_iter()
                .find(|warning| warning.message.contains("will take the listener with it"))
                .unwrap_or_else(|| panic!("no crash-risk warning for mode {mode:?}"))
                .message
        };

        let per_request = warnings_for("");
        assert!(
            per_request.contains("per_request"),
            "the default mode must be named: {per_request}"
        );

        let worker = warnings_for("mode = \"worker\"\nentrypoint = \"worker.php\"");
        assert!(
            worker.contains("worker"),
            "worker mode must be named: {worker}"
        );
        assert!(
            !worker.contains("per_request"),
            "worker mode must not be described as per-request: {worker}"
        );
    }

    /// Enabling OPcache silences the warning, and an explicit `opcache.enable=0` does not.
    #[test]
    fn an_embedded_backend_with_opcache_is_not_warned_about_it() {
        let root = Fixture::new("embedded-opcache");
        root.write("index.php");
        root.write("module.so");

        let with = |enable: &str| {
            format!(
                r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[backends.app]
kind = "embedded_language"
module = "module.so"
request_timeout = "30s"
lanes = 1
config = """
opcache.enable={enable}
opcache.validate_timestamps=0
opcache.jit=function
opcache.jit_buffer_size=64M
"""
"#
            )
        };

        let config = Config::from_toml(&with("1")).expect("parses");
        let warnings = inspect(&config, root.path());
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.message.contains("OPcache is not enabled")),
            "an enabled OPcache must not be warned about: {warnings:#?}"
        );

        // `0` is the directive's own spelling of off, and it must not be mistaken for enabled just
        // because the key is present.
        let config = Config::from_toml(&with("0")).expect("parses");
        let warnings = inspect(&config, root.path());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message.contains("OPcache is not enabled")),
            "opcache.enable=0 is disabled: {warnings:#?}"
        );
    }
}
