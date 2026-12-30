//! The status-client subcommands: `health`, `workers` and `version`.
//
//! These speak HTTP to a running server rather than to its configuration — the same
//! routes `GET /health`, `/workers` and `POST /workers/restart` answer — which is why
//! they are separate from `check`: a listener that is not running still has a valid
//! configuration, and a container image with no shell still needs to ask.

use crate::config_path::resolve_config_path;
use crate::*;

/// Credentials and trust for a `[status]` listener that asks for them.
///
/// `--user` and `--password` become an `Authorization: Basic` header; `--ca` is a PEM certificate or
/// CA bundle used to verify an `https://` listener. With `--config` the trust anchor defaults to the
/// certificate `[status.tls]` names, so the CLI trusts the same certificate the listener serves.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProbeAuth {
    /// User name for `[status.basic_auth]`.
    pub(crate) user: Option<String>,
    /// Password for `[status.basic_auth]`.
    pub(crate) password: Option<String>,
    /// PEM certificate or CA bundle to verify an `https://` status listener.
    pub(crate) ca: Option<PathBuf>,
}

impl ProbeAuth {
    /// One flag without the other is a mistake, refused before any request is sent.
    fn check(&self) -> Result<(), HealthError> {
        if self.user.is_some() != self.password.is_some() {
            return Err(HealthError::Selector {
                reason: "--user and --password belong together: pass both, or set \
                         VOLUCER_STATUS_USER and VOLUCER_STATUS_PASSWORD"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// The `Authorization` header value, when both halves were given.
    fn header(&self) -> Option<String> {
        let (Some(user), Some(password)) = (&self.user, &self.password) else {
            return None;
        };
        use base64::Engine as _;
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Some(format!("Basic {encoded}"))
    }
}

/// The next step after a `401`, which every status client can meet when the listener asks for a
/// password. Empty for every other status.
pub(crate) fn unauthorized_hint(status: u16) -> &'static str {
    if status == 401 {
        "\n  the status listener asks for a password: pass --user and --password (or set \
         VOLUCER_STATUS_USER and VOLUCER_STATUS_PASSWORD)"
    } else {
        ""
    }
}

/// Where a status route is reached, and how to verify its TLS certificate.
pub(crate) struct StatusEndpoint {
    /// `http://host:port` or `https://host:port`, no trailing slash.
    pub(crate) base: String,
    /// The configuration the address was resolved from, when there was one.
    pub(crate) config: Option<Config>,
    /// Trust anchor for an `https://` listener: `[status.tls].certificate`, resolved.
    pub(crate) ca: Option<PathBuf>,
}

/// `health` asks a running server whether it is healthy, so a container image with no shell and no
/// `curl` can still be probed.
///
/// **The exit status is the whole interface**, because that is all a `HEALTHCHECK` reads: `0` for
/// healthy, `1` for anything else. The reason goes to stderr, which Docker keeps in the container's
/// health log — so `docker inspect` answers "why is this unhealthy" with the server's own words
/// (`not ready\nworker pool: 3 of 8 slots booting`) instead of a bare timeout.
///
/// One HTTP/1.1 request over `std::net::TcpStream` rather than a client crate: the request is a
/// literal and the response is reduced to a status code, so a TLS stack, a connection pool and a
/// URL parser would all be dependency weight for a program whose entire job is one `GET`. The
/// `Connection: close` framing means the read ends on EOF, which is why nothing here parses
/// `Content-Length` — a probe that fails because the framing changed would be a false alarm.
pub(crate) fn health(
    url: Option<&str>,
    config: Option<&Path>,
    ready: bool,
    timeout: u64,
    auth: &ProbeAuth,
) -> Result<(), HealthError> {
    let path = if ready { "/ready" } else { "/health" };
    // `VOLUCER_HEALTH_URL` is what a `HEALTHCHECK` in an image can set without rewriting its
    // command: Docker's `--health-cmd` and Compose's `healthcheck.test` are fixed at build time,
    // while the environment is the one part a deployment overrides. The flag wins, so an operator
    // debugging by hand is never surprised by a variable they forgot.
    let url = url.map(str::to_string).or_else(|| {
        std::env::var("VOLUCER_HEALTH_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
    });
    let (url, ca) = match (url.as_deref(), config) {
        (Some(url), _) => (url.to_string(), None),
        (None, Some(config)) => probe_url_for(config, path)?,
        (None, None) => {
            // Last resort, deliberately the same resolution `serve` uses: a `HEALTHCHECK` that
            // passes nothing at all should probe the file the `CMD` would have served. The default
            // name is kept even when *no* file exists, so the probe fails on a file it cannot read
            // rather than silently probing nothing.
            let default = resolve_config_path(None, Some("VOLUCER_HEALTH_CONFIG"), &|name| {
                std::env::var_os(name)
            })
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_NAMES[0]));
            probe_url_for(&default, path)?
        }
    };
    probe(&url, timeout, auth, ca.as_deref())
}

/// The URL a configuration file's own listeners are reachable on, and the CA that verifies it.
pub(crate) fn probe_url_for(
    config: &Path,
    path: &str,
) -> Result<(String, Option<PathBuf>), HealthError> {
    let endpoint = status_base(None, Some(config))?;
    Ok((format!("{}{path}", endpoint.base), endpoint.ca))
}

/// `workers restart` rolls application code by asking a running server to do it.
///
/// **A client of the `[status]` route, not a second implementation of the sweep.** The route is where
/// the pools are; a CLI that reimplemented the sweep would either have to start a second server or
/// reach into another process, and both are worse than an HTTP request. The consequence is worth
/// stating because it is a real requirement: the deployment must have granted
/// `[status] allow = ["workers.restart"]`, and a server that did not answers 404.
///
/// **The exit status distinguishes three outcomes**, because a deploy script acts on it: `0` for a
/// sweep that finished, `1` for a sweep that was accepted but left slots behind (a roll still in
/// progress — sweep again), and the ordinary failure for anything else. That is why the route's
/// `202` is not treated as success: a pipeline that read it as success would stop one sweep short of
/// deploying, which is a defect that only shows up as "some requests still ran the old code".
/// The query string a selector becomes: `?target=app` or `?target=app.3&target=fpm`.
///
/// Percent-encoded, because a backend name is a TOML key and one may contain characters an operator
/// would have to quote in a shell too. An empty string means "everything", which is what the route
/// reads as no `target` at all.
pub(crate) fn encode_targets(selector: &volucer_server::RespawnSelector) -> String {
    if selector.is_all() {
        return String::new();
    }
    let mut query = String::from("?");
    for target in selector.targets() {
        let spelling = match target {
            volucer_server::RespawnTarget::All => "*".to_string(),
            volucer_server::RespawnTarget::Backend(name) => name.clone(),
            volucer_server::RespawnTarget::Slot { backend, slot } => format!("{backend}.{slot}"),
        };
        if query.len() > 1 {
            query.push(if query.contains('?') { '&' } else { '?' });
        }
        query.push_str("target=");
        query.push_str(&percent_encode(&spelling));
    }
    query
}

/// Percent-encode everything outside the unreserved set, which is what a query value must be.
pub(crate) fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// The status listener's base URL, and the configuration it was resolved from when there was one.
///
/// Shared by `workers list` and `workers restart`, which differ in the route they append and in
/// nothing else about how they get there — the same rule `health` follows, so one file answers all
/// three commands. The configuration is returned as well as the address because the sweep needs the
/// backend names to resolve a selector against, and re-reading the file to get them would be a
/// second parse that could see a different file.
///
/// `--url` wins and yields no configuration: an operator who names an address has said everything the
/// client needs, and there is no file to check a selector against.
pub(crate) fn status_base(
    url: Option<&str>,
    config: Option<&Path>,
) -> Result<StatusEndpoint, HealthError> {
    if let Some(url) = url {
        return Ok(StatusEndpoint {
            base: url.trim_end_matches('/').to_string(),
            config: None,
            ca: None,
        });
    }
    let config = match config {
        Some(config) => config.to_path_buf(),
        None => resolve_config_path(None, Some("VOLUCER_STATUS_CONFIG"), &|name| {
            std::env::var_os(name)
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_NAMES[0])),
    };
    let loaded = Config::load(&config).map_err(|err| HealthError::Config(Box::new(err)))?;
    let status = loaded.status.as_ref().ok_or(HealthError::NoProbeListener)?;
    let scheme = if status.tls.is_some() {
        "https"
    } else {
        "http"
    };
    // `[status.tls]` paths resolve against the configuration file's directory, as the listener's
    // own certificate load does, so the client trusts the certificate the server presents.
    let ca = status.tls.as_ref().map(|tls| {
        let dir = config.parent().unwrap_or_else(|| Path::new(""));
        crate::resolution::resolve_tls_path(&tls.certificate, dir)
    });
    Ok(StatusEndpoint {
        base: format!("{scheme}://{}", probe_host(&status.listen)),
        config: Some(loaded),
        ca,
    })
}

pub(crate) fn workers_restart(
    targets: &[String],
    url: Option<&str>,
    config: Option<&Path>,
    json: bool,
    timeout: u64,
    purge_cache: Option<PurgeCache>,
    auth: &ProbeAuth,
) -> Result<(), HealthError> {
    // **The targets are resolved here, against the file the operator pointed at**, for one reason: a
    // typo has to be an error before a request is sent. The server would answer `202` for a selector
    // naming nothing (there is nothing left behind by rolling nothing), and a deploy script looping
    // on the exit status would spin for ever. `--url` has no file to check against, so the server
    // answers and the operator reads the empty report — stated here rather than papered over.
    let endpoint = status_base(url, config)?;
    let base = endpoint.base;
    let loaded = endpoint.config;
    let ca = endpoint.ca;

    // The one query parameter the route takes: `target`, repeated. Kept a query string rather than a
    // JSON body because the route is a `POST` with no body today, and a `curl -XPOST` from a CI step
    // has to keep working with no `Content-Type` and no payload.
    let query = match &loaded {
        Some(config) => {
            let names: Vec<&str> = config.backends.keys().map(String::as_str).collect();
            let selector =
                volucer_server::RespawnSelector::parse(targets.iter().map(String::as_str), &names)
                    .map_err(|reason| HealthError::Selector { reason })?;
            encode_targets(&selector)
        }
        // No file to check against: the values go through as written and the server decides. A
        // dotted name that is really a backend called `my-app.v2` therefore has to be spelled with
        // `--config`, because the decision needs the names that exist.
        None => {
            let raw: Vec<&str> = targets.iter().map(String::as_str).collect();
            match volucer_server::RespawnSelector::parse(raw, &[]) {
                Ok(selector) => encode_targets(&selector),
                // A bare name cannot be checked here, so it is sent and the server answers with an
                // empty report. Refusing it locally would reject every legitimate `--url app`.
                Err(_) => {
                    let mut query = String::from("?");
                    for (at, target) in targets.iter().enumerate() {
                        if at > 0 {
                            query.push(if query.contains('?') { '&' } else { '?' });
                        }
                        query.push_str("target=");
                        query.push_str(&percent_encode(target));
                    }
                    query
                }
            }
        }
    };
    // **`purge` is appended to whatever the selector built**, and the separator depends on whether one was:
    // a bare selector encodes to `""` and a targeted one to `"?target=app"`, so this cannot assume a `?`.
    // The value is the mode, so `--purge-cache=clear` reaches the route as `?purge=clear` and the flag
    // actually means what it says rather than being ignored in favour of the file's `on_roll`.
    let query = restart_query(query, purge_cache);
    let url = format!("{}/workers/restart{}", base.trim_end_matches('/'), query);
    let (authority, status, body) = round_trip(&url, "POST", None, timeout, auth, ca.as_deref())?;
    // `200` and `202` are both answers; anything else is the route refusing. The message is this
    // command's own rather than the health probe's, because a deploy that gets a 404 here needs to
    // learn that the route is ungranted rather than read that "the probe failed".
    if !matches!(status, 200 | 202) {
        return Err(HealthError::SweepRefused {
            address: authority,
            status,
            body: body.trim().to_string(),
        });
    }

    if json {
        println!("{}", body.trim());
    } else {
        // The summary is derived from the report's own fields rather than re-parsed as JSON: the
        // body is the `serde_json` of `RespawnReport`, and a `serde_json::Value` walk here would be a
        // second reader of a shape the server owns.
        let value: serde_json::Value =
            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        match value.get("backends").and_then(|b| b.as_array()) {
            Some(backends) if !backends.is_empty() => {
                for backend in backends {
                    println!("{}", describe_sweep(backend));
                }
            }
            _ => println!(
                "no worker pool reported: this deployment has none, or its pools were not up yet"
            ),
        }
    }

    // `202` is reported rather than swallowed; see the doc comment. The message is the returned
    // error's, and it is *not* also logged here: `main` folds an `Err` into one `error!` line, so a
    // `warn!` beside it printed the same instruction twice.
    if status == 202 {
        return Err(HealthError::Incomplete {
            reason: why_incomplete(&body),
        });
    }
    Ok(())
}

/// The query a sweep is asked for: the selector's own, plus `purge` when the flag was given.
///
/// **A function of its own because the separator is the bug waiting to happen.** `encode_targets` answers `""`
/// for "everything" and `"?target=app"` for a targeted roll, so appending `purge=` without checking for the
/// first `?` produces a URL that looks plausible (`?target=apppurge=clear`) and a route that refuses it — and
/// the only place that would show up is a deploy that rolled its workers and left the cache warm.
pub(crate) fn restart_query(selector_query: String, purge: Option<PurgeCache>) -> String {
    let Some(mode) = purge else {
        return selector_query;
    };
    let mut query = selector_query;
    query.push(if query.contains('?') { '&' } else { '?' });
    query.push_str("purge=");
    query.push_str(match mode.into_mode() {
        volucer_core::config::CacheOnRoll::Clear => "clear",
        _ => "stale",
    });
    query
}

/// Why a sweep answered `202` rather than `200`, in the report's own terms.///
/// Four causes, and telling them apart is the difference between a deploy script that loops and
/// one that pages somebody: a **busy** slot is an unfinished roll that the next sweep finishes, a
/// **failed** replacement is an application that does not start and will not start on a retry, a
/// **stale** slot is an `attach` pool whose master never changed so no amount of sweeping will
/// deploy, and an **unmanaged** backend is one volucer never owned. The report carries all four,
/// so this reads them rather than assuming the common case — a fixed sentence here told an operator
/// whose new code would not boot to "run it again", which is advice that cannot work.
pub(crate) fn why_incomplete(body: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let count = |key: &str| -> usize {
        value
            .get("backends")
            .and_then(|backends| backends.as_array())
            .map(|backends| {
                backends
                    .iter()
                    .map(|backend| {
                        backend
                            .get(key)
                            .and_then(|list| list.as_array())
                            .map_or(0, Vec::len)
                    })
                    .sum()
            })
            .unwrap_or(0)
    };
    // The first backend that carried a `reason`, which is the sweep's own account of a failure that
    // touched no slot. Quoted rather than paraphrased: it already names the cause and the action,
    // and a summary written here would be a second, weaker version of it.
    let stated = value
        .get("backends")
        .and_then(|backends| backends.as_array())
        .and_then(|backends| {
            backends
                .iter()
                .find_map(|backend| backend.get("reason").and_then(|r| r.as_str()))
        })
        .map(str::to_string);

    let failed = count("failed");
    let busy = count("skipped_busy");
    let stale = count("stale");
    let unmanaged = value
        .get("backends")
        .and_then(|backends| backends.as_array())
        .map(|backends| {
            backends
                .iter()
                .filter(|backend| {
                    backend
                        .get("unmanaged")
                        .is_some_and(|reason| !reason.is_null())
                })
                .count()
        })
        .unwrap_or(0);

    match (failed, busy, stale, unmanaged) {
        // Failure first: it is the one cause a second sweep cannot fix, so it must not be reported as
        // "busy" and buried under advice to retry.
        (failed, _, _, _) if failed > 0 => format!(
            "{failed} slot(s) could not be replaced, so the new code does not run there — check the \
             application's startup error in the server's log"
        ),
        (_, busy, _, _) if busy > 0 => format!(
            "{busy} slot(s) were serving a request and still run the previous code"
        ),
        // Before `unmanaged`, because the two are different answers to the same operator question and
        // this is the one that names an action. A backend that **was** swept can still have deployed
        // nothing: an attached pool re-dials every slot onto the master that was already there, and an
        // `external` pair cuts over onto whatever systemd already had running. Sweeping again cannot
        // help, so the remedy is a restart — and the wording names the *backend's own* process rather
        // than an `attach` supervisor, because both kinds reach this arm.
        //
        // **Deliberately not `stated`.** A stale report carries a `reason` that *explains* the stale
        // list rather than replacing the instruction, and the sentence above is the one that says what
        // to do about it. The reason itself is not lost: the CLI prints it on the line before this.
        (_, _, stale, _) if stale > 0 => format!(
            "{stale} slot(s) were re-pointed at a generation that did not change, so the code did not \
             change — restart the supervisor to start a new master, then sweep again (an `attach` pool \
             has a supervisor master; an `external` pair's pools are restarted through their systemd \
             units)"
        ),
        (_, _, _, unmanaged) if unmanaged > 0 => format!(
            "{unmanaged} backend(s) are not volucer's to roll; their own supervisor deploys them"
        ),
        // **The report's own reason, last, where nothing above could speak.** `reason` covers two
        // different situations and only one of them belongs here. When a list above is non-empty the
        // reason is an *explanation* of it — a stale pool carries one, and the arm above already
        // turned that into an instruction — so reading it first would replace good advice with a
        // restatement. What is left at this point is the reason as a *report in itself*: a sweep that
        // could not begin reaches no slot, so every count is zero and this is the only thing carrying
        // the news. Quoted rather than paraphrased, because it already names the cause and the action.
        (..) if stated.is_some() => stated.unwrap_or_default(),
        // A 202 with nothing to report is a shape this does not know. Said plainly rather than
        // guessed at, because a wrong cause is worse than none.
        _ => "the report named no busy, failed, stale or unmanaged slot, and no reason".to_string(),
    }
}

/// `workers list` prints what `GET /workers` answers, read back through the *server's own* type.
///
/// **Decoded into [`WorkerStatus`] rather than walked as a `serde_json::Value`**, which is the whole
/// point of the command being small: the route's document and this rendering are two readers of one
/// shape, and two readers agree only as long as somebody keeps them in step. Decoding makes a
/// renamed field a compile error here instead of a blank column at a deploy. The `--json` path is the
/// body untouched, because there the caller wants the server's bytes rather than this program's
/// interpretation of them.
///
/// **A command rather than a `curl | jq` line in the docs**, for the reason `health` is: the images
/// this server ships into are `scratch` and `distroless`, where there is no shell to pipe in and no
/// `jq` to read the answer with. `--wide` exists for the same audience — the two index numbers a
/// deployment with more than one backend has are exactly what a person resetting the wrong worker
/// gets wrong, and the narrow table leaves out the one a reset takes on purpose.
pub(crate) fn workers_list(
    url: Option<&str>,
    config: Option<&Path>,
    json: bool,
    wide: bool,
    timeout: u64,
    auth: &ProbeAuth,
) -> Result<(), HealthError> {
    let endpoint = status_base(url, config)?;
    let url = format!("{}/workers", endpoint.base.trim_end_matches('/'));

    let (authority, status, body) =
        round_trip(&url, "GET", None, timeout, auth, endpoint.ca.as_deref())?;
    if status != 200 {
        return Err(HealthError::ListRefused {
            address: authority,
            status,
            body: body.trim().to_string(),
        });
    }
    if json {
        println!("{}", body.trim());
        return Ok(());
    }

    // Chunked framing is what the status listener answers with, so a de-chunk is required before the
    // body is JSON at all. `round_trip` reads to EOF and a `Connection: close` request is what makes
    // that a complete read; what it does not do is undo the transfer encoding.
    let decoded = dechunk(&body);
    let workers: Vec<volucer_server::WorkerStatus> = match serde_json::from_str(&decoded) {
        Ok(workers) => workers,
        // A body this program cannot read is not "a deployment with no workers". Said as what it is,
        // with the body quoted, because the caller has no other way to see what arrived — and the
        // `--json` flag is the way to get it verbatim.
        Err(err) => {
            return Err(HealthError::ListUnreadable {
                address: authority,
                reason: err.to_string(),
                body: decoded.trim().to_string(),
            })
        }
    };

    if workers.is_empty() {
        // Not an error: `[]` is the documented answer of a deployment whose `[status]` grants the list
        // but whose backends have no pools (`external`, `upstream`), and a caller looping on this
        // command should not have to special-case it.
        println!("no worker pools: this deployment has no backend volucer forks processes for");
        return Ok(());
    }

    print_workers(&workers, wide);
    Ok(())
}

/// The table, which is the default because a person reads it and a script asks for `--json`.
///
/// Columns are padded rather than tab-separated: a terminal, a chat window and a `kubectl exec` all
/// disagree about tab stops, and a table that lines up in only one of them is a table somebody reads
/// wrongly. `boot` is the master's boot id, which is the column that answers "did the deploy land" —
/// every slot reporting one value is a pool on one master, two values is a pool mid-hand-over, and
/// `0` is an SDK that predates the field.
pub(crate) fn print_workers(workers: &[volucer_server::WorkerStatus], wide: bool) {
    for line in worker_table(workers, wide) {
        println!("{line}");
    }
    println!("{} worker(s)", workers.len());
}

/// The rows, as lines, so the layout is assertable rather than only visible.
pub(crate) fn worker_table(workers: &[volucer_server::WorkerStatus], wide: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(workers.len() + 1);
    let header = if wide {
        [
            "BACKEND", "INDEX", "SLOT", "PID", "IDLE", "SERVED", "MEMORY", "BOOT", "RUNTIME",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["BACKEND", "SLOT", "PID", "IDLE", "SERVED", "BOOT"]
            .map(String::from)
            .to_vec()
    };
    let rows: Vec<Vec<String>> = workers
        .iter()
        .map(|worker| {
            let idle = if worker.idle { "yes" } else { "no" };
            let boot = if worker.boot_id == 0 {
                "unknown".to_string()
            } else {
                worker.boot_id.to_string()
            };
            let memory = if worker.memory_bytes == 0 {
                "unknown".to_string()
            } else {
                format!("{} KiB", worker.memory_bytes / 1024)
            };
            let runtime = if worker.runtime.is_empty() {
                "unknown".to_string()
            } else {
                worker.runtime.clone()
            };
            if wide {
                vec![
                    worker.backend.clone(),
                    worker.index.to_string(),
                    worker.slot.to_string(),
                    worker.pid.to_string(),
                    idle.to_string(),
                    worker.served.to_string(),
                    memory,
                    boot,
                    runtime,
                ]
            } else {
                vec![
                    worker.backend.clone(),
                    worker.slot.to_string(),
                    worker.pid.to_string(),
                    idle.to_string(),
                    worker.served.to_string(),
                    boot,
                ]
            }
        })
        .collect();

    // Width per column, computed from the header and every row, so nothing is truncated. The last
    // column is never padded: trailing whitespace after the widest value is invisible in a terminal
    // and noisy in a diff.
    let width = (0..header.len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain(std::iter::once(header[column].chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();

    for row in std::iter::once(&header).chain(rows.iter()) {
        let mut line = String::new();
        for (column, cell) in row.iter().enumerate() {
            if column > 0 {
                line.push_str("  ");
            }
            if column + 1 == row.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}", width = width[column]));
            }
        }
        out.push(line);
    }
    out
}

/// Undo `Transfer-Encoding: chunked`, which the status listener may use.
///
/// A no-op on a body that is not chunk-sized, so it does not have to be told which one arrived: the
/// listener is a `hyper` server, which chunk-encodes a response whose length it could not declare and
/// sends a `Content-Length` when it could — both shapes reach this command, and a `dechunk` that
/// assumed framing would turn the second into garbage.
pub(crate) fn dechunk(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let Some((size, after)) = rest.split_once("\r\n") else {
            // No chunk header at all: this is not a chunked body.
            return body.to_string();
        };
        // A chunk extension (`3;ext=1`) is legal and carries no bytes.
        let size = size.split(';').next().unwrap_or(size).trim();
        let Ok(size) = usize::from_str_radix(size, 16) else {
            return body.to_string();
        };
        if size == 0 {
            return out;
        }
        // A chunk that claims more bytes than arrived is a truncated read. Handing back what did
        // arrive lets the caller's parse fail with a message about the JSON rather than about
        // framing, which is the more useful of the two.
        let data = after.get(..size).unwrap_or(after);
        out.push_str(data);
        // Exactly one CRLF terminates the data — `strip_prefix` rather than `trim_start_matches`,
        // which would also eat a `\r\n` that belongs to the *next* chunk's data.
        rest = after.get(size..).unwrap_or("");
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
}

/// One backend's share of a sweep, as a line.
pub(crate) fn describe_sweep(backend: &serde_json::Value) -> String {
    let name = backend
        .get("backend")
        .and_then(|value| value.as_str())
        .unwrap_or("<unnamed>");
    // **`is_null` as well as a presence check, and that is not belt-and-braces.** `RespawnReport`
    // serialises its `unmanaged` field as `null` when it is `None`, so `get` returns `Some(Null)`
    // and a presence check alone reported every successful sweep as "nothing replaced". Found by
    // running the command against a live server; every assertion on the route's own body passed,
    // because the route answers the report rather than this rendering of it.
    if let Some(unmanaged) = backend.get("unmanaged").filter(|value| !value.is_null()) {
        let reason = unmanaged
            .get("reason")
            .and_then(|value| value.as_str())
            .unwrap_or("volucer does not manage this backend's processes");
        return format!("{name}: nothing replaced — {reason}");
    }
    let list = |key: &str| -> Vec<u64> {
        backend
            .get(key)
            .and_then(|value| value.as_array())
            .map(|slots| slots.iter().filter_map(|slot| slot.as_u64()).collect())
            .unwrap_or_default()
    };
    let replaced = list("replaced");
    let busy = list("skipped_busy");
    let failed = list("failed");
    let stale = list("stale");
    let mut line = format!("{name}: {} slot(s) replaced", replaced.len());
    if !stale.is_empty() {
        line.push_str(&format!("; {} still on the previous master", stale.len()));
    }
    if !busy.is_empty() {
        line.push_str(&format!(
            "; {} busy and left for the next sweep",
            busy.len()
        ));
    }
    if !failed.is_empty() {
        line.push_str(&format!("; {} FAILED to restart", failed.len()));
    }
    if let Some(reason) = backend.get("reason").and_then(|value| value.as_str()) {
        line.push_str(&format!(" — {reason}"));
    }
    line
}

/// What to do next, given the report's own explanation of why the sweep is incomplete.
///
/// **One advice cannot serve every cause**, and getting it wrong is the same defect as a fixed
/// sentence here: "run it again" is useless advice for a sweep that never started, and actively
/// misleading — a deploy script that loops on the exit status would loop for ever on a cause no
/// retry can change.
///
/// The report's `reason` is set for exactly the failures that a second sweep cannot fix: a successor
/// master that never became ready, and an SDK too old to prove which master answered. Both need a
/// change *outside* the sweep, so both get advice that says so. An incomplete report with no reason
/// left slots behind — busy, failed or stale — and that is the one shape where sweeping again is the
/// right instruction.
pub(crate) fn advice_for(reason: &str) -> &'static str {
    // Matched on the phrase the report builds, because the reason is prose assembled at the point of
    // failure rather than a code. Two arms only: the distinction that matters to a caller is "retry
    // this" versus "retrying cannot help", not which particular thing went wrong — the reason itself
    // already names that.
    if reason.contains("could not start a successor master") {
        ". Fix what the master needs to start (the command, its environment, its boot time, or the \
         relay it has to bind), then sweep again — the pool is unchanged and still serving"
    } else if reason.contains("do not report a `boot_id`") {
        ". Upgrade sailantis/volucer-php-sdk on the master, then sweep again"
    } else {
        ". Run `volucer workers restart` again to finish the roll"
    }
}

/// The address to probe a listener on, from the address it binds.///
/// A wildcard bind has to be turned into something connectable: `0.0.0.0:2114` and `[::]:2114` are
/// not destinations, and a `HEALTHCHECK` that tried to connect to them would fail on the one
/// configuration a container actually uses — the default, where the listener has to be reachable
/// from outside the container. Loopback is the address the process itself answers on.
pub(crate) fn probe_host(address: &str) -> String {
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) => (host, port),
        None => return address.to_string(),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host {
        "0.0.0.0" | "" => format!("127.0.0.1:{port}"),
        "::" => format!("[::1]:{port}"),
        _ if address.starts_with('[') => format!("[{host}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

pub(crate) fn probe(
    url: &str,
    timeout: u64,
    auth: &ProbeAuth,
    ca: Option<&Path>,
) -> Result<(), HealthError> {
    let (authority, status, body) = round_trip(url, "GET", None, timeout, auth, ca)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(HealthError::Unhealthy {
            address: authority,
            status,
            body: body.trim().to_string(),
        })
    }
}

/// A connected probe stream: plain TCP, or TLS over it.
enum ProbeStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl std::io::Read for ProbeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ProbeStream::Plain(stream) => stream.read(buf),
            ProbeStream::Tls(stream) => stream.read(buf),
        }
    }
}

impl std::io::Write for ProbeStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ProbeStream::Plain(stream) => stream.write(buf),
            ProbeStream::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ProbeStream::Plain(stream) => stream.flush(),
            ProbeStream::Tls(stream) => stream.flush(),
        }
    }
}

/// The host part of an authority, without its port or IPv6 brackets, for the TLS server name.
fn authority_host(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        _ => authority,
    }
}

/// Wrap a connected socket in TLS, verified against `ca` (or the public roots when none is named).
fn start_tls(
    stream: TcpStream,
    authority: &str,
    ca: Option<&Path>,
) -> Result<ProbeStream, HealthError> {
    volucer_http::tls::install_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    match ca {
        Some(path) => {
            let chain = volucer_http::tls::load_chain(path).map_err(|err| HealthError::Tls {
                address: authority.to_string(),
                reason: format!("{}: {err}", path.display()),
            })?;
            for certificate in chain {
                roots.add(certificate).map_err(|err| HealthError::Tls {
                    address: authority.to_string(),
                    reason: err.to_string(),
                })?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(
        authority_host(authority).to_string(),
    )
    .map_err(|err| HealthError::Tls {
        address: authority.to_string(),
        reason: err.to_string(),
    })?;
    let connection =
        rustls::ClientConnection::new(Arc::new(config), server_name).map_err(|err| {
            HealthError::Tls {
                address: authority.to_string(),
                reason: err.to_string(),
            }
        })?;
    let mut tls = rustls::StreamOwned::new(connection, stream);
    // Drive the handshake now, so a rejected certificate is reported as a TLS failure rather than
    // as a broken pipe on the write below.
    tls.conn
        .complete_io(&mut tls.sock)
        .map_err(|err| HealthError::Tls {
            address: authority.to_string(),
            reason: err.to_string(),
        })?;
    Ok(ProbeStream::Tls(Box::new(tls)))
}

/// One HTTP/1.1 request, reduced to a status, its body and the address it was sent to.
///
/// Shared by `health` and `workers restart`, because they are the same program: a supervisor that
/// has no shell and no `curl` is exactly the caller for both, and a second hand-written request
/// would be a second place that gets `[::1]` authorities wrong on the one deployment that used a
/// v6 literal.
///
/// `Connection: close` framing means the read ends on EOF, which is why nothing here parses
/// `Content-Length` — a caller that failed because the framing changed would be a false alarm.
pub(crate) fn round_trip(
    url: &str,
    method: &str,
    body: Option<&str>,
    timeout: u64,
    auth: &ProbeAuth,
    default_ca: Option<&Path>,
) -> Result<(String, u16, String), HealthError> {
    auth.check()?;
    let (scheme, rest) = url.split_once("://").ok_or_else(|| HealthError::NotHttp {
        url: url.to_string(),
    })?;
    let tls = match scheme {
        "http" => false,
        "https" => true,
        _ => {
            return Err(HealthError::NotHttp {
                url: url.to_string(),
            });
        }
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(HealthError::NoAuthority {
            url: url.to_string(),
        });
    }

    let timeout = Duration::from_millis(timeout);
    // `to_socket_addrs` rather than `format!("{authority}")` into a `TcpStream`: `[::1]:2114` is a
    // valid authority that a `&str` split on `:` cannot parse, and a probe that only works for
    // IPv4 would fail on the one deployment that set `[status] address` to a v6 literal.
    let addresses: Vec<_> = authority
        .to_socket_addrs()
        .map_err(|source| HealthError::Connect {
            address: authority.to_string(),
            source,
        })?
        .collect();
    // Every resolved address is tried, because a `localhost` that resolves to `::1` first on a
    // server bound only to `127.0.0.1` is the ordinary case, not the exotic one — and a probe that
    // gave up after the first failure would report a healthy server as unhealthy.
    let mut last: Option<(std::net::SocketAddr, std::io::Error)> = None;
    let mut stream = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(source) => last = Some((address, source)),
        }
    }
    let Some(stream) = stream else {
        // A name that resolved to nothing is not a connection failure the OS can report, so it is
        // described as what it is rather than as a fabricated "connection refused".
        let (address, source) = match last {
            Some(pair) => pair,
            None => {
                return Err(HealthError::Connect {
                    address: authority.to_string(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "the name resolved to no address",
                    ),
                });
            }
        };
        return Err(HealthError::Connect {
            address: address.to_string(),
            source,
        });
    };

    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|source| HealthError::Connect {
            address: authority.to_string(),
            source,
        })?;

    let mut stream = if tls {
        start_tls(stream, authority, auth.ca.as_deref().or(default_ca))?
    } else {
        ProbeStream::Plain(stream)
    };

    let payload = body.unwrap_or("");
    let authorization = auth
        .header()
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: volucer/{}\r\n\
         Connection: close\r\nContent-Length: {}\r\n{authorization}\r\n{payload}",
        env!("CARGO_PKG_VERSION"),
        payload.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| HealthError::Write {
            address: authority.to_string(),
            source,
        })?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|source| match source.kind() {
            // A read that timed out is the one failure worth its own variant: "the server is
            // alive but wedged" is a different operator action from "nothing is listening".
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => HealthError::Timeout {
                address: authority.to_string(),
                timeout: timeout.as_millis() as u64,
            },
            _ => HealthError::Read {
                address: authority.to_string(),
                source,
            },
        })?;

    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| HealthError::NotHttpResponse {
            address: authority.to_string(),
            head: head.lines().next().unwrap_or("").to_string(),
        })?;
    Ok((authority.to_string(), status, body.to_string()))
}
