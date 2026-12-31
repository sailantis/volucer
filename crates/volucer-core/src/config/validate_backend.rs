//! One backend, checked against the kind it declares.

use super::rules::is_header_name;
use super::upstream::{
    default_upstream_ready_timeout, default_upstream_restart_backoff,
    default_upstream_restart_limit,
};
use super::*;

impl Config {
    /// Check one backend's `strip_headers` list.
    ///
    /// Three refusals, and each is a way the list fails *silently* if it is written wrongly:
    ///
    /// - **Blank or malformed.** A blank entry names nothing, and a name that is not an HTTP token
    ///   cannot match a header — so the operator's belief that a header is stripped survives every
    ///   run while the header keeps arriving.
    /// - **Repeated.** Two spellings of one name (`X-Foo` and `x-foo`) are one header; keeping both
    ///   means one line disagrees with the other for no reason. Compared case-insensitively, which
    ///   is what a header name is.
    /// - **A name this server must send.** Stripping `Host` or `Content-Type` produces a backend
    ///   answer that is wrong in a way nobody attributes to this file.
    pub(super) fn validate_strip_headers(&self, name: &str, backend: &BackendConfig) -> Result<()> {
        let bad = |msg: String| Err(Error::Config(format!("backends.{name}: {msg}")));
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for header in backend.strip_headers() {
            let trimmed = header.trim();
            if trimmed.is_empty() {
                return bad(
                    "strip_headers contains an empty name, which matches no header; remove it or \
                     write the header you mean"
                        .to_string(),
                );
            }
            if !is_header_name(trimmed) {
                return bad(format!(
                    "strip_headers contains {trimmed:?}, which is not a header name; a name is \
                     letters, digits and !#$%&'*+-.^_`|~, e.g. \"CF-Connecting-IP\""
                ));
            }
            // These are the names whose absence changes what the *request* is rather than what the
            // application believes about the client, so dropping one is never the mitigation an
            // operator is after. Refused rather than warned: the configuration would otherwise be
            // accepted and every request to this backend would be subtly wrong.
            if let Some(reason) = unstripable_reason(trimmed) {
                return bad(format!(
                    "strip_headers cannot contain {trimmed:?}: {reason}"
                ));
            }
            if !seen.insert(trimmed.to_ascii_lowercase()) {
                return bad(format!(
                    "strip_headers names {trimmed:?} twice (a header name is case-insensitive, so \
                     two spellings are one header)"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_backend(&self, name: &str, backend: &BackendConfig) -> Result<()> {
        let bad = |msg: String| Err(Error::Config(format!("backends.{name}: {msg}")));
        // **`request_timeout = 0` is refused for every kind that has the key**, and checked
        // before the per-kind match so a new kind cannot inherit the key without the rule. The two
        // pools also refuse it at construction, which is the load-bearing check — `Spec` and
        // `CgiPool` are reachable from a `Config` that never went through `validate` — so this is
        // the one `volucer check` reports, by name, before anything is started.
        let timeout = backend.request_timeout();
        if timeout.is_some_and(TimeSpan::is_zero) {
            // The noun names what is actually held, because it is the difference an operator needs:
            // a pool slot is a process of ours that stays busy, while an `external` connection or
            // an origin's connection is somebody else's that stays busy and that volucer can never
            // reclaim.
            let held = match backend {
                BackendConfig::Worker(_)
                | BackendConfig::SpawnCgi(_)
                | BackendConfig::Attach(_) => "slot",
                BackendConfig::External(_) | BackendConfig::Upstream(_) => "connection",
                // A lane, and the distinction is worth the noun: it is a thread of this process that
                // stays busy, so unlike a connection there is something here that *could* be
                // abandoned — but the interpreter is the only thing that can unwind it safely, which
                // is why the deadline is handed to PHP rather than enforced by killing a thread.
                BackendConfig::EmbeddedLanguage(_) => "lane",
                BackendConfig::EmbeddedPrefork(_) => "worker process",
            };
            return bad(format!(
                "request_timeout = 0 would give a request no deadline at all, so one hung \
                 request could hold a {held} for ever; write the number of milliseconds you mean \
                 instead"
            ));
        }
        // The body half of the same key, refused on the same terms: `0` would read as "abandon a
        // body the instant it pauses", which is the opposite of what a deployment writing this key
        // wants, and remove the key is how "never" is spelled.
        if let BackendConfig::Upstream(u) = backend {
            if u.stream_idle_timeout.is_some_and(TimeSpan::is_zero) {
                return bad(
                    "stream_idle_timeout = 0 would abandon every response body the moment it \
                     paused between chunks, which would break server-sent events; remove the key to \
                     leave a body unbounded, or write the number of milliseconds you mean"
                        .to_string(),
                );
            }
        }
        // Checked for every kind, before the per-kind match, for the reason the timeout above is: a
        // new kind must not be able to inherit the key without the rule. This list is a *removal*
        // list, so an entry that matches nothing at runtime fails silently in the direction that
        // matters — the operator believes a header is stripped and it is not.
        self.validate_strip_headers(name, backend)?;
        match backend {
            BackendConfig::Worker(w) => {
                if w.command.trim().is_empty() {
                    return bad("worker command must not be empty".to_string());
                }
                crate::env::check_env_table(&format!("backends.{name}.env"), &w.env)
                    .map_err(Error::Config)?;
                // Checked by name against the allow-list, so a typo is refused here rather than
                // becoming a worker that boots, serves traffic, and is silently unable to call
                // anything. A duplicate is refused for the same reason a duplicate key would be:
                // it means two lines disagree and only one of them is read.
                validate_services(self, name, "worker", &w.services)?;

                // The gRPC side of the same rule, in the other direction: a name here decides what
                // may be *delivered* to this backend's workers. Checked against protobuf's own
                // grammar rather than against a table, because there is no table to check against —
                // the services live in the application, not in this file, and that is the whole
                // point.
                //
                // A name that is not a legal service is refused rather than warned about, and the
                // failure mode it prevents is the quiet one: `grpc_services = ["Greeter"]` beside a
                // client calling `/greeter.Greeter/SayHello` is a worker granted nothing, so every
                // call is answered `UNIMPLEMENTED` and no log line says why. That is the same silent
                // shape the `services` check exists for.
                let mut seen_service = std::collections::BTreeSet::new();
                for service in &w.grpc_services {
                    if !is_valid_grpc_service(service) {
                        return bad(format!(
                            "grpc_services contains {service:?}, which is not a protobuf service \
                             name; a service is identifiers joined by dots, e.g. \
                             \"greeter.Greeter\" — check the name in the application's `.proto`, \
                             with its package"
                        ));
                    }
                    if !seen_service.insert(service) {
                        return bad(format!("grpc_services names {service:?} twice"));
                    }
                }

                // `grpc_serve_any` beside a list is two statements about one thing, and each of the
                // two readings is wrong: honouring the list silently ignores the opt-out, and
                // honouring the opt-out silently ignores the list an operator wrote for a reason.
                // The same shape as `header` beside a key mode that does not read one.
                if w.grpc_serve_any && !w.grpc_services.is_empty() {
                    return bad(
                        "grpc_serve_any is set beside a non-empty grpc_services; they are two \
                         statements about what this backend may be asked to serve. Remove the \
                         list, or remove grpc_serve_any to keep the allow-list"
                            .to_string(),
                    );
                }

                // `grpc_proto` is the third statement about the same set, so it is refused beside
                // each of the other two for their reason: whatever the resolution order, one of the
                // three would be ignored, and an operator who wrote two of them wrote one for
                // nothing. This is the *only* rule about `grpc_proto` that can be checked without a
                // disk; what the files contain is read by `expand_grpc_proto`, when the
                // configuration is loaded.
                if !w.grpc_proto.is_empty() {
                    if !w.grpc_services.is_empty() {
                        return bad(
                            "grpc_proto is set beside a non-empty grpc_services; both name the \
                             services this backend may be asked to serve, and only one of them can \
                             be the answer. Remove grpc_services to let the `.proto` files decide, \
                             or remove grpc_proto to keep the list"
                                .to_string(),
                        );
                    }
                    if w.grpc_serve_any {
                        return bad(
                            "grpc_proto is set beside grpc_serve_any; serving every service makes \
                             reading the `.proto` files pointless. Remove one of them"
                                .to_string(),
                        );
                    }
                    if let Some(empty) =
                        w.grpc_proto.iter().find(|path| path.as_os_str().is_empty())
                    {
                        return bad(format!(
                            "grpc_proto contains {empty:?}, which names no file; give a `.proto` \
                             path or a directory, relative to the configuration file"
                        ));
                    }
                }

                // Where the server listens, when it is not a pipe. Checked here rather than
                // discovered at bind time for the reason every other address is: a typo is a
                // startup message naming the key, not a bind error after the pool half exists.
                if let Some(socket) = &w.socket {
                    validate_worker_socket(socket, w.transport)
                        .map_err(|err| Error::Config(format!("backends.{name}.socket: {err}")))?;
                }
            }
            BackendConfig::External(e) => {
                // **The pair rules first**, because they decide whether `socket` is even the field to
                // parse: a pair states its two addresses in side tables, and a lone `socket` beside one
                // would be a second statement of the same fact.
                self.validate_external_sides(name, e)?;
                // Every address, whichever shape this backend is. `sides()` answers one entry for a
                // single socket and two for a pair, so a bad address is refused on either path and the
                // message names which side it is.
                for side in e.sides() {
                    parse_listener(&side.socket).map_err(|err| {
                        Error::Config(format!(
                            "backends.{name}{}: {err}",
                            if e.is_pair() {
                                format!(".{}", side.side)
                            } else {
                                String::new()
                            }
                        ))
                    })?;
                }
                // The same allow-list a worker's channel is checked against, because `[rpc]` is the
                // same call plane reached a different way: an `external` backend's application
                // dials the listener and asks for a namespace by name, and a name this file cannot
                // honour is a call that would be refused at runtime with no line saying why.
                validate_services(self, name, "external", &e.services)?;
                // `0` is refused rather than read as "unlimited". `max_connections` is an
                // `Option`, so absent is how "no cap" is spelled; a zero would otherwise be a
                // backend that can never serve anything, and it would be discovered on the first
                // request instead of here.
                if e.max_connections == Some(0) {
                    return bad(format!(
                        "backends.{name}.max_connections is 0, so no request could ever be \
                         served; remove the key to leave the backend uncapped, which is the default"
                    ));
                }
            }
            BackendConfig::Attach(a) => {
                // Everything checkable is checkable here: a relay address is a path or an
                // address, and a connection count of zero is a pool with nothing in it. The
                // relay's *existence* is not checked, deliberately — it is created by a
                // supervisor volucer does not own, and refusing to start before it appears
                // would make the two processes' start order a configuration requirement.
                // `preflight` warns about a missing path instead.
                a.validate(name).map_err(Error::Config)?;
                // **This was missing.** An `attach` backend has a `services` list and its registry is
                // built from it, but nothing validated the names — so `services = ["workes"]` on the
                // one kind whose workers do get a channel passed `check` and granted nothing at all,
                // which is the quiet failure this allow-list exists to prevent. `attach` owns a pool,
                // like `worker`, so `workers.reset` is grantable here.
                validate_services(self, name, "attach", &a.services)?;
            }
            BackendConfig::SpawnCgi(c) => {
                // One call, because the rules are about this table alone: which driver is in
                // use, whether `children`/`concurrency` describe the same number twice, and
                // whether a `socket` is a shape the driver can bind. Kept on the type rather
                // than here so `spawn_cgi`'s rules are not split across two files.
                c.validate(name).map_err(Error::Config)?;
                validate_services(self, name, "spawn_cgi", &c.services)?;
            }
            BackendConfig::Upstream(u) => {
                crate::env::check_env_table(&format!("backends.{name}.env"), &u.env)
                    .map_err(Error::Config)?;
                validate_services(self, name, "upstream", &u.services)?;
                // **A backend owns one address or a pair, never both**, and the pair rules are
                // checked before anything parses an origin: a file that states two answers to "where
                // is the origin" has no single address for the parse below to check, so every
                // message after this point would be about whichever half was picked first.
                self.validate_upstream_sides(name, u)?;
                // Parsing is also the validation of the `[backends.<n>.tls]` table: the origin and
                // the table are only meaningful together, so `OriginSpec::parse` takes the table and
                // refuses one that has no handshake to describe.
                //
                // **One side stands for the pair**, because `tls` and `protocol` are the backend's
                // rather than each side's — which is exactly why the two sides of a pair cannot
                // disagree about the hop. Blue is the representative, and it is the one
                // `validate_upstream_sides` has already parsed.
                let origin = if u.is_pool() {
                    // `validate_upstream_sides` has already parsed every member. The first one
                    // stands for the pool's shared hop settings below (`tls` and `protocol`), which
                    // every member carries identically.
                    let representative = u.pool_origins().first().map(String::as_str).unwrap_or("");
                    OriginSpec::parse_with(representative, u.tls.clone(), u.protocol).map_err(
                        |reason| Error::Config(format!("backends.{name}.origins[0]: {reason}")),
                    )?
                } else {
                    match u.side(PairSide::Blue) {
                        Some(side) => {
                            OriginSpec::parse_with(&side.origin, u.tls.clone(), u.protocol)
                                .map_err(|reason| {
                                    Error::Config(format!("backends.{name}.origin: {reason}"))
                                })?
                        }
                        // No side, so this is a single-origin backend whose `origin` validation has
                        // already refused as empty when it was.
                        None => OriginSpec::parse_with(&u.origin, u.tls.clone(), u.protocol)
                            .map_err(|reason| {
                                Error::Config(format!("backends.{name}.origin: {reason}"))
                            })?,
                    }
                };
                // The scheme decides whether a `tls` table belongs at all, and the parse above has
                // already refused the combination that does not. `origin` is kept in scope rather
                // than discarded so the rule is readable here: `sni` and `ca` are only reachable
                // for a `https:` origin.

                // `protocol` beside a handshake is refused, because there the answer is ALPN's and a
                // claim of prior knowledge would be a second, worse answer: it would be wrong
                // whenever the origin offers `http/1.1` only, and the client would send the h2
                // preface to an HTTP/1.1 peer.
                if u.protocol.is_some() && origin.is_tls() {
                    return bad(format!(
                        "backends.{name}.protocol is set beside an `https://` origin, where the \
                         protocol is negotiated by ALPN during the handshake; remove the key to let \
                         the handshake decide, which is also what makes an HTTP/1.1-only origin work"
                    ));
                }

                // The supervisor's three knobs, checked here because every one of them is a
                // setting whose wrong value is silent rather than loud at runtime.
                //
                // **These describe a process, and a pair has two of them** — which is why the
                // backend-level values are *inherited* by both sides rather than refused. Refusing
                // them made the documented pair example unusable (`ready_timeout` is explicitly
                // backend-wide, "both sides inherit it"), and the refusal then pointed at adding a
                // `command` that `validate_upstream_sides` rejects for a pair in any case.
                let supervised = u.command.is_some() || u.is_pair();
                if supervised {
                    if let Some(command) = &u.command {
                        if command.trim().is_empty() {
                            return bad(format!(
                                "backends.{name}.command is empty; remove the key to let this origin be \
                                 somebody else's process, or name the program that serves it"
                            ));
                        }
                    }
                    if u.restart == Some(UpstreamRestart::Never) && u.restart_limit > 0 {
                        // Not contradictory — `never` wins — but the pair says two different things,
                        // which is how an operator comes to believe a limit is in force when no
                        // restart will ever happen.
                        return bad(format!(
                            "backends.{name} sets restart = \"never\" and restart_limit = {}, which \
                             cannot both be meant; remove restart_limit or say restart = \"on_failure\"",
                            u.restart_limit
                        ));
                    }
                    if u.restart_limit > 0 && u.restart_backoff.is_zero() {
                        // A zero backoff with a limit above 1 is a restart loop that looks bounded
                        // and is not: `restart_limit` counts *consecutive* failures, and a command
                        // that exits instantly with no delay between attempts is a spin for as long
                        // as the limit is high.
                        return bad(format!(
                            "backends.{name}.restart_backoff is 0, so {} restarts of an origin \
                             that exits immediately would run back to back with nothing between them",
                            u.restart_limit
                        ));
                    }
                    if u.restart_backoff > UPSTREAM_RESTART_BACKOFF_CAP {
                        // Refused rather than silently capped, so a deployment that wrote an hour
                        // learns that it is an hour *because this limit exists* rather than
                        // discovering a minute at runtime.
                        return bad(format!(
                            "backends.{name}.restart_backoff is {}, above the {} ms cap; the \
                             delay doubles per failure, and a first delay longer than the cap would \
                             be reduced by the doubling rather than grow from it",
                            u.restart_backoff, UPSTREAM_RESTART_BACKOFF_CAP
                        ));
                    }
                    if u.ready_timeout.is_zero() {
                        // The readiness gate is the whole point of supervising an origin here —
                        // see `UpstreamConfig::ready_timeout_ms`. Zero would mean "do not wait",
                        // which is the 502-on-first-request this key exists to prevent.
                        return bad(format!(
                            "backends.{name}.ready_timeout is 0, so startup would not wait for \
                             the origin to answer at all; that is the 502 the readiness gate exists \
                             to prevent"
                        ));
                    }
                } else {
                    // The three supervisor keys without a `command` describe a process nobody
                    // starts. Each would be silently ignored, and the operator would believe they
                    // had configured a supervisor.
                    let mut orphans: Vec<&str> = Vec::new();
                    if u.working_dir.is_some() {
                        orphans.push("working_dir");
                    }
                    if !u.env.is_empty() {
                        orphans.push("env");
                    }
                    if u.restart.is_some() {
                        orphans.push("restart");
                    }
                    if u.restart_limit != default_upstream_restart_limit() {
                        orphans.push("restart_limit");
                    }
                    if u.restart_backoff != default_upstream_restart_backoff() {
                        orphans.push("restart_backoff_ms");
                    }
                    if u.ready_timeout != default_upstream_ready_timeout() {
                        orphans.push("ready_timeout_ms");
                    }
                    if !orphans.is_empty() {
                        return bad(format!(
                            "backends.{name} sets {} but no `command`, so there is no process for \
                             them to describe; add the command that starts the origin, or remove \
                             them",
                            orphans.join(", ")
                        ));
                    }
                }

                if let Some(tls) = origin.tls() {
                    tls.check(&format!("backends.{name}.tls"))
                        .map_err(Error::Config)?;
                }
            }
            BackendConfig::EmbeddedLanguage(e) => {
                let settings = self
                    .engine_settings_for_language(name, e)
                    .map_err(|reason| Error::Config(format!("backends.{name}: {reason}")))?;
                // A named module's engine settings are validated on `[modules.<name>]` by
                // `validate_modules`; inline settings live on the backend and are checked here.
                if settings.reference.is_none() {
                    settings
                        .validate_engine(&format!("backends.{name}"))
                        .map_err(Error::Config)?;
                }
                // The table's own per-backend rules: a zero lane count, a zero deadline, a mode
                // and entrypoint that agree, and the environment.
                e.validate_fields(name).map_err(Error::Config)?;
                // The application reaches the call plane over `[rpc]`, like `embedded_prefork`, so
                // its grant names are judged against the whole configuration here.
                validate_services(self, name, "embedded_language", &e.services)?;
            }
            BackendConfig::EmbeddedPrefork(e) => {
                if !cfg!(unix) {
                    return bad(
                        "is an `embedded_prefork` backend, which needs fork() and is Unix-only; \
                         use `embedded_language` on this platform"
                            .to_string(),
                    );
                }
                let settings = self
                    .engine_settings_for_prefork(name, e)
                    .map_err(|reason| Error::Config(format!("backends.{name}: {reason}")))?;
                if settings.reference.is_none() {
                    settings
                        .validate_engine(&format!("backends.{name}"))
                        .map_err(Error::Config)?;
                }
                e.validate_fields(name).map_err(Error::Config)?;
                // A prefork backend reaches the call plane over `[rpc]` from a worker, so a grant
                // it names has to be a real one — the same check every other kind gets. It is
                // asked here rather than in the type's own `validate` because naming a storage or
                // a namespace is a question about the whole configuration, which only this layer
                // can see.
                validate_services(self, name, "embedded_prefork", &e.services)?;
            }
        }
        Ok(())
    }

    /// The blue/green rules for one `external` backend: which address shape it declares, and whether
    /// the pair is a pair.
    ///
    /// The same list of silent failures [`Self::validate_upstream_sides`] documents, with `socket`
    /// where that one says `origin` — and one rule this kind does not need: there is no
    /// `ready_timeout`, `command` or `{pid}` here, because volucer starts neither FastCGI server.
    fn validate_external_sides(&self, name: &str, e: &ExternalConfig) -> Result<()> {
        let bad = |msg: String| Err(Error::Config(format!("backends.{name}: {msg}")));

        let single = !e.socket.trim().is_empty();
        let pair = e.is_pair();

        // Both halves, or a switch has nothing to switch to.
        if pair {
            if e.blue.is_none() || e.green.is_none() {
                let missing = if e.blue.is_none() { "blue" } else { "green" };
                return bad(format!(
                    "names one side of a blue/green pair and not the other, so there is nothing to \
                     switch to; add [backends.{name}.{missing}], or remove both side tables and keep \
                     a single `socket`"
                ));
            }
            if single {
                return bad(
                    "sets `socket` beside a `[backends.<n>.blue]`/`[backends.<n>.green]` pair, which \
                     states two different addresses; keep `socket` for a single address, or move it \
                     into the two side tables"
                        .to_string(),
                );
            }
            // **Two sides on one address is a cut-over between an address and itself.** It would
            // report success and move nothing, and two php-fpm pools sharing a socket cannot both
            // bind it — so the failure would be a pool that never started, discovered on a deploy.
            if let (Some(blue), Some(green)) = (&e.blue, &e.green) {
                if blue.socket.trim() == green.socket.trim() {
                    return bad(format!(
                        "declares both sides on {:?}, so a switch would move traffic from an address \
                         to itself and report success; give each side its own socket, as in \
                         `unix:/run/php/php8.3-fpm-blue.sock` and `unix:/run/php/php8.3-fpm-green.sock`",
                        blue.socket.trim()
                    ));
                }
            }
        } else if !single {
            return bad(
                "has no `socket` and no blue/green pair; write `socket = \"unix:/run/php/php8.3-fpm.sock\"`, \
                 or name both sides with `[backends.<n>.blue]` and [backends.<n>.green]"
                    .to_string(),
            );
        }

        // `active` names one side of a pair, and only a pair has sides.
        if e.active.is_some() && !pair {
            return bad(
                "sets `active` but declares no blue/green pair; `active` chooses which side of a pair \
                 starts, so add the two side tables or remove the key"
                    .to_string(),
            );
        }

        // **A backend-level `reload` beside a pair cannot say which pool it reloads.** Refused with the
        // spelling that works, rather than run against both or silently against one.
        if pair && (e.reload.is_some() || e.reload_timeout.is_some()) {
            let key = if e.reload.is_some() {
                "reload"
            } else {
                "reload_timeout"
            };
            return bad(format!(
                "sets `{key}` on the backend beside a blue/green pair, where it could not say \
                 which of the two servers to reload; move it into the side's own table, as in \
                 [backends.{name}.blue] `reload = \"systemctl reload php8.3-fpm@blue\"`"
            ));
        }

        // Every side's reload command and deadline. `sides()` resolves one entry for a single socket
        // and two for a pair, so this loop covers both shapes — the same arrangement the address
        // check above uses, and what keeps the two shapes from needing two blocks of rules.
        for side in e.sides() {
            let where_ = if e.is_pair() {
                format!("backends.{name}.{}", side.side)
            } else {
                format!("backends.{name}")
            };
            if let Some(command) = &side.reload {
                if command.trim().is_empty() {
                    return Err(Error::Config(format!(
                        "{where_}.reload is empty; write the command that makes the server hand over \
                         (for example `systemctl reload php8.3-fpm`), or remove the key to keep this \
                         {} cutting over",
                        if e.is_pair() { "side" } else { "backend" }
                    )));
                }
                // **`{pid}` is refused by name here**, and it is the one placeholder rule that differs
                // from an `upstream` side: volucer did not start this server, so it has no pid to
                // substitute and would run the command with a literal `{pid}` in it.
                if command.contains(UPSTREAM_PID_PLACEHOLDER) {
                    return Err(Error::Config(format!(
                        "{where_}.reload names {UPSTREAM_PID_PLACEHOLDER}, but volucer does not start \
                         this FastCGI server and so does not know its pid; write the command that \
                         reloads the service instead, as in \
                         `systemctl reload php8.3-fpm` (or `kill -USR2 /run/php/php8.3-fpm.pid`)"
                    )));
                }
            }
        }

        // **A deadline with no command bounds nothing**, and it is nearly always a typo for a `reload`
        // that did not get written. Checked against the *written* shape rather than the resolved one,
        // because resolving fills the deadline in from its default and so cannot tell "absent" from
        // "written as thirty seconds".
        let mut unreloadable: Vec<String> = Vec::new();
        // **A written `0` is refused**, on the same rule as every other zero in this file, and it has
        // to be checked on the *written* span: `sides()` filters a zero out and substitutes the
        // thirty-second default, so a configuration saying `reload_timeout = "0s"` would otherwise run
        // with 30 s and never mention it.
        let mut zero_deadline: Option<String> = None;
        if e.is_pair() {
            for (side, written) in [
                (PairSide::Blue, e.blue.as_ref()),
                (PairSide::Green, e.green.as_ref()),
            ] {
                if let Some(written) = written {
                    let key = format!("backends.{name}.{side}.reload_timeout");
                    if written.reload_timeout.is_some_and(TimeSpan::is_zero) {
                        zero_deadline.get_or_insert(key.clone());
                    }
                    if written.reload_timeout.is_some()
                        && written.reload.as_deref().unwrap_or("").trim().is_empty()
                    {
                        unreloadable.push(key);
                    }
                }
            }
        } else {
            let key = format!("backends.{name}.reload_timeout");
            if e.reload_timeout.is_some_and(TimeSpan::is_zero) {
                zero_deadline.get_or_insert(key.clone());
            }
            if e.reload_timeout.is_some() && e.reload.as_deref().unwrap_or("").trim().is_empty() {
                unreloadable.push(key);
            }
        }
        if let Some(key) = zero_deadline {
            return Err(Error::Config(format!(
                "{key} = 0 would kill the reload command the instant it started, so a real hand-over \
                 could never finish; write a span such as \"30s\" instead, or remove the key for the \
                 default"
            )));
        }
        if let Some(key) = unreloadable.first() {
            return Err(Error::Config(format!(
                "{key} bounds nothing, because no `reload` command accompanies it; add the command, \
                 or remove the deadline"
            )));
        }
        Ok(())
    }

    /// The blue/green rules for one `upstream` backend: which address shape it declares, and whether
    /// the pair is a pair.
    ///
    /// Every rule here is a way a switch fails *silently* if it is written wrongly, which is why none
    /// of them is a warning:
    ///
    /// - **`origin` beside a side** states two answers to "where is the origin", and any implementation
    ///   would pick one and be right only by accident.
    /// - **Half a pair** makes `active` name a side that does not exist — discovered on the first
    ///   switch, which is the middle of a deploy.
    /// - **Identical addresses** is a cut-over between an address and itself: it reports success and
    ///   moves no traffic, and the two commands would fight over one port.
    /// - **`active` with no pair** is a key describing a decision this backend cannot make.
    /// - **A side that parses but cannot be started** is a successor that fails exactly when it is
    ///   needed, so its origin, its placeholders and its reload command are all checked here.
    fn validate_upstream_sides(&self, name: &str, u: &UpstreamConfig) -> Result<()> {
        let bad = |msg: String| Err(Error::Config(format!("backends.{name}: {msg}")));

        let single = !u.origin.trim().is_empty();
        let pair = u.is_pair();

        // **An origin pool is its own third shape**, never combined with the other two. Checked
        // first so `origins` beside `origin` or a pair reports the contradiction rather than
        // whichever half the single/pair rules happened to look at first.
        if let Some(origins) = &u.origins {
            if single {
                return bad(
                    "sets `origin` beside `origins`, which states two answers to \"where is the \
                     origin\"; keep `origin` for a single address, or remove it and list the pool \
                     in `origins`"
                        .to_string(),
                );
            }
            if pair {
                return bad(
                    "sets `origins` beside a `[backends.<n>.blue]`/`[backends.<n>.green]` pair; \
                     keep the pair for two processes to cut over between, or replace it with \
                     `origins = [...]` for a load-balanced pool"
                        .to_string(),
                );
            }
            if u.active.is_some() {
                return bad(
                    "sets `active` with `origins`; `active` chooses a blue/green side, which a \
                     pool does not have — remove the key"
                        .to_string(),
                );
            }
            let mut misplaced: Vec<&str> = Vec::new();
            if u.command.is_some() {
                misplaced.push("command");
            }
            if u.working_dir.is_some() {
                misplaced.push("working_dir");
            }
            if !u.env.is_empty() {
                misplaced.push("env");
            }
            if u.reload.is_some() {
                misplaced.push("reload");
            }
            if u.reload_timeout.is_some() {
                misplaced.push("reload_timeout");
            }
            if !misplaced.is_empty() {
                return bad(format!(
                    "sets {} beside `origins`, but a pool has no single process to start or \
                     reload; remove them, or proxy to one origin with `origin` and `command`",
                    misplaced.join(", ")
                ));
            }
            if origins.len() < 2 {
                return bad(format!(
                    "lists {} origin(s) in `origins`, but a pool needs at least two; write \
                     `origin` for a single address, or list two or more origins to balance across",
                    origins.len()
                ));
            }
            let mut parsed_pool: Vec<OriginSpec> = Vec::with_capacity(origins.len());
            for (index, written) in origins.iter().enumerate() {
                let origin = OriginSpec::parse_with(written, u.tls.clone(), u.protocol).map_err(
                    |reason| Error::Config(format!("backends.{name}.origins[{index}]: {reason}")),
                )?;
                // Duplicate addresses would double one origin's share and eject both together as
                // if they were one — a mistake that looks like a working pool.
                if let Some(seen) = parsed_pool.iter().position(|other| *other == origin) {
                    return bad(format!(
                        "origins[{seen}] and origins[{index}] both resolve to {}, so two pool \
                         members are the same origin; list each origin once",
                        origins[index]
                    ));
                }
                parsed_pool.push(origin);
            }
            if let Some(health) = &u.health {
                if health.failure_threshold == 0 {
                    return bad(
                        "health.failure_threshold is 0, so an origin would be ejected before any \
                         failure could be counted; remove the key for the default of 3"
                            .to_string(),
                    );
                }
                if health.cooldown.is_zero() {
                    return bad(
                        "health.cooldown is 0, so an ejected origin would be retried on every \
                         request and the ejection would do nothing; remove the key for the 10 \
                         second default"
                            .to_string(),
                    );
                }
            }
            return Ok(());
        }
        if u.strategy.is_some() {
            return bad(
                "sets `strategy` but no `origins` pool to select within; add `origins` or remove \
                 the key"
                    .to_string(),
            );
        }
        if u.health.is_some() {
            return bad(
                "sets `health` but no `origins` pool to health-check; add `origins` or remove the \
                 key"
                .to_string(),
            );
        }

        // Both halves of a pair, or a switch has nothing to switch to.
        if pair {
            if u.blue.is_none() || u.green.is_none() {
                let missing = if u.blue.is_none() { "blue" } else { "green" };
                return bad(format!(
                    "names one side of a blue/green pair and not the other, so there is nothing to \
                     switch to; add [backends.{name}.{missing}], or remove both side tables and keep \
                     a single `origin`"
                ));
            }
            if single {
                return bad(
                    "sets `origin` beside a `[backends.<n>.blue]`/`[backends.<n>.green]` pair, which \
                     states two different origins; keep `origin` for a single address, or move it \
                     into the two side tables"
                        .to_string(),
                );
            }
        } else if !single {
            return bad(
                "has no `origin`, no `origins` pool and no blue/green pair; write \
                 `origin = \"http://127.0.0.1:3000\"`, list two or more in \
                 `origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]`, or name both \
                 sides with `[backends.<n>.blue]` and `[backends.<n>.green]`"
                    .to_string(),
            );
        }

        // `active` names one side of a pair, and only a pair has sides.
        if u.active.is_some() && !pair {
            return bad(
                "sets `active` but declares no blue/green pair; `active` chooses which side of a pair \
                 starts, so add the two side tables or remove the key"
                    .to_string(),
            );
        }

        // The single-origin supervisor keys are the *pair's*, and each has a per-side spelling.
        if pair {
            let mut misplaced: Vec<&str> = Vec::new();
            if u.command.is_some() {
                misplaced.push("command");
            }
            if u.working_dir.is_some() {
                misplaced.push("working_dir");
            }
            if !u.env.is_empty() {
                misplaced.push("env");
            }
            // **`reload` too, and this one is a footgun rather than tidiness.** A pair's two sides are
            // two programs, and a backend-level `reload` beside a pair would be a command that
            // silently applied to neither — an operator would configure it, see a cut-over happen,
            // and conclude the reload had been tried and failed.
            if u.reload.is_some() {
                misplaced.push("reload");
            }
            if u.reload_timeout.is_some() {
                misplaced.push("reload_timeout");
            }
            if !misplaced.is_empty() {
                return bad(format!(
                    "sets {} at the backend, but a blue/green pair states them per side; move each \
                     into [backends.{name}.blue] or [backends.{name}.green], because the two sides \
                     are two processes and one value cannot describe both",
                    misplaced.join(", ")
                ));
            }
        }

        if !pair {
            // A single-origin backend's `reload` follows the same rule a side's does:
            // `UPSTREAM_PID_PLACEHOLDER` names the process volucer started, so there has to be one.
            // Refused here rather than left to substitute nothing, which would run `kill -HUP` with
            // no argument — the failure `ExternalConfig::reload` already refuses for `external`.
            if let Some(reload) = &u.reload {
                if reload.trim().is_empty() {
                    return bad(
                        "reload is empty; remove the key to let a roll restart the origin, or write \
                         the command that makes it hand over in place (for example `kill -HUP {pid}`)"
                            .to_string(),
                    );
                }
                if u.command.is_none() {
                    return bad(
                        "names a `reload` command but no `command`, so volucer has no process to \
                         reload and no pid to name; add the command that starts the origin, or remove \
                         `reload` to let a roll restart it"
                            .to_string(),
                    );
                }
                // Checked with a placeholder pid, so the substituted line is validated the way the
                // roll will build it.
                if let Some(origin) = u
                    .origin_of(PairSide::Blue)
                    .and_then(std::result::Result::ok)
                {
                    UpstreamConfig::substitute(reload, &origin, Some(0)).map_err(|reason| {
                        Error::Config(format!("backends.{name}.reload: {reason}"))
                    })?;
                }
            } else if u.reload_timeout.is_some() {
                return bad(
                    "reload_timeout is set but there is no `reload` command for it to bound; add the \
                     command, or remove the timeout"
                        .to_string(),
                );
            }
            return Ok(());
        }

        // Each side, parsed and checked on its own terms.
        let mut parsed: Vec<(PairSide, OriginSpec)> = Vec::with_capacity(2);
        for side in u.sides() {
            let label = side.side;
            let origin = OriginSpec::parse_with(&side.origin, u.tls.clone(), u.protocol).map_err(
                |reason| Error::Config(format!("backends.{name}.{label}.origin: {reason}")),
            )?;

            // `{port}` needs a port to be, and a socket has a path instead. Checked with the *parsed*
            // origin rather than by looking for `unix:` in the string, so it follows whatever the
            // parser accepted.
            if let Some(command) = &side.command {
                if command.trim().is_empty() {
                    return bad(format!(
                        "{label}.command is empty; remove the key to let volucer proxy to an origin \
                         somebody else started, or name the program that serves it"
                    ));
                }
                UpstreamConfig::substitute(command, &origin, None).map_err(|reason| {
                    Error::Config(format!("backends.{name}.{label}.command: {reason}"))
                })?;
            }

            let written = if label == PairSide::Blue {
                u.blue.as_ref()
            } else {
                u.green.as_ref()
            }
            .expect("a side exists only when its table does");

            if let Some(reload) = &side.reload {
                if reload.trim().is_empty() {
                    return bad(format!(
                        "{label}.reload is empty; remove the key to have a roll cut over to the \
                         other side instead of reloading this one in place"
                    ));
                }
                if side.command.is_none() {
                    // The pid is the one volucer started, and there is not one. Refused rather than
                    // left to substitute nothing, which would run `kill -HUP` with no argument.
                    return bad(format!(
                        "{label} names a `reload` command but no `command`, so volucer has no process \
                         to reload and no pid to name; add the command that starts this side, or \
                         remove `reload` to let a roll switch to the other side"
                    ));
                }
                // Checked with a placeholder pid so the substituted line is validated the way the roll
                // will build it — a `{port}` in a reload command is a mistake worth catching here.
                UpstreamConfig::substitute(reload, &origin, Some(0)).map_err(|reason| {
                    Error::Config(format!("backends.{name}.{label}.reload: {reason}"))
                })?;
            } else if written.reload_timeout.is_some() {
                return bad(format!(
                    "{label}.reload_timeout is set but there is no `reload` command for it to bound; \
                     add the command, or remove the timeout"
                ));
            }

            let mut orphans: Vec<&str> = Vec::new();
            if written.working_dir.is_some() {
                orphans.push("working_dir");
            }
            if !written.env.is_empty() {
                orphans.push("env");
            }
            if side.command.is_none() && !orphans.is_empty() {
                return bad(format!(
                    "{label} sets {} but no `command`, so there is no process for them to describe; \
                     add the command that starts this side, or remove them",
                    orphans
                        .iter()
                        .map(|key| format!("`{key}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }

            parsed.push((label, origin));
        }

        // The two sides must be two addresses. Compared on the *parsed* form, so `http://a:80` and
        // `http://a` are the same address — which is the pair an operator most plausibly writes by
        // accident, since only one of them spells the default port.
        if parsed.len() == 2 {
            let (first_side, first) = &parsed[0];
            let (second_side, second) = &parsed[1];
            if first == second {
                return bad(format!(
                    "{first_side} and {second_side} both resolve to {}, so a cut-over would move \
                     traffic from an address to itself; give each side a different port",
                    u.sides()
                        .get(1)
                        .map(|side| side.origin.clone())
                        .unwrap_or_default()
                ));
            }
        }

        Ok(())
    }
}

/// Why `name` may never be in a `strip_headers` list, or `None` when it may.
///
/// The list exists to stop a *client* asserting something. These names are not a client's assertion:
/// they are the shape of the request, and removing one does not deny a claim — it produces a request
/// an application cannot act on.
fn unstripable_reason(name: &str) -> Option<&'static str> {
    let reason = match &name.to_ascii_lowercase()[..] {
        // The CGI kinds build `Host` from the authority, so stripping it here removes what *this
        // server* sent rather than what the client did. It is also how a site is selected
        // downstream, and an origin reached over HTTP/2 rebuilds `:authority` from it.
        "host" => {
            "it is how a site is selected and how an HTTP/2 origin is addressed; it is set by this \
             server, not asserted by a client"
        }
        "content-type" | "content-length" => {
            "it describes the body, and a request without one is malformed rather than untrusted"
        }
        // Consumed and dropped by the proxy anyway; naming it here would suggest to a reader that
        // the proxy forwards it, which is the opposite of what this key is for.
        "connection" => "it is hop-by-hop and already dropped before any backend sees a request",
        _ => return None,
    };
    Some(reason)
}
