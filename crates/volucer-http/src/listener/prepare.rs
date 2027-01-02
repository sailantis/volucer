use super::*;

/// Why a CGI dispatch produced no response.
///
/// **Two kinds, because they need different answers and only one of them is a backend's fault.** A
/// request that never became a CGI request — a path naming no script, one the configuration forbids —
/// is answered `404`/`403` whatever the protocol, because there is no call to report a gRPC status
/// about: nothing was dispatched, so nothing failed. A backend that was asked and failed is where the
/// gRPC mapping applies.
///
/// Collapsing them would mean either answering a missing script with a `grpc-status`, which claims a
/// service was consulted where none was, or answering a dead worker with a `404`, which hides a
/// failure an operator needs.
pub(super) enum BackendFailure {
    /// The request never became a CGI request; nothing reached a backend.
    Request(HttpError),
    /// A backend was asked, and did not answer.
    Backend(volucer_server::ServerError),
}

impl From<HttpError> for BackendFailure {
    fn from(err: HttpError) -> Self {
        BackendFailure::Request(err)
    }
}

/// The two gates that must run before the request body is read: `[server.access]` and the
/// process-wide rate limit. HTTP/3 buffers its body before `prepare`, so it calls this first and
/// marks the request [`PreChecked`](super::request::PreChecked); sharing the function keeps the
/// order and identity identical to the TCP path.
pub(crate) fn pre_body_checks(
    front_end: &FrontEnd,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<()> {
    check_access(front_end, headers, resolved_peer)?;
    check_process_rate_limit(front_end, headers, resolved_peer)
}

/// Read the body, build the CGI environment, dispatch, and translate the answer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare(
    request: Request<Payload>,
    front_end: &Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    hsts: &mut Option<volucer_core::config::HstsPolicy>,
    // This request's cache outcome and diagnostic header, filled in as each becomes known. A shared handle
    // beside `hsts` and for the same reason: the header has to reach the response `handle_over` returns,
    // including the ones built from an `Err`, and `handle_over` is the one point every response passes through.
    report: &cache_path::Report,
    // Which site answered **and the generation it was resolved from**, filled in as soon as it is
    // known, for the same reason `hsts` is a parameter rather than a return value: `handle` renders
    // the errors this function returns as `Err`, and a 404 a *site* produced has to be the page that
    // site configured — from the same snapshot the site came from. `None` because a failure before
    // resolution — a refused body, a bad request — belongs to no site and takes the default's pages.
    resolved_error_pages: &mut Option<(Arc<Reloaded>, String)>,
    // What the access rules decided, filled in here and read by `handle_over` for the same reason:
    // the answer to a restricted path is rewritten whichever way it was produced.
    admission: &mut Admission,
    // The backend a dispatch reached, filled in by the helper that dispatches and read by
    // `handle_over` once the final status is known, so the request metrics count only requests that
    // really reached a backend.
    selected_backend: &mut Option<String>,
    // `None` when observability consumes no identity — see `handle_over`. Every reader is guarded
    // by `needs_request_identity`, so the absent case is the one that reads nothing.
    context: Option<&volucer_observe::RequestContext>,
    // The client's half of a protocol switch, when this connection offered one.
    upgrade: Option<OnUpgrade>,
    // Whether this request arrived on HTTP/3, where a switch has no client half to hand over.
    on_http3: bool,
) -> Result<Response<ResponseBody>> {
    let (mut parts, body) = request.into_parts();
    // **The formatted address is deferred.** The origin path needs the `IpAddr` itself and formats
    // it itself, so building a `String` here and parsing it back was two avoidable allocations per
    // request; only the CGI and WebSocket paths read a string, and they take one from here.
    let remote_addr = std::sync::OnceLock::new();
    let remote_addr = || -> Option<&str> {
        remote_addr
            .get_or_init(|| resolved_peer.map(|address| address.to_string()))
            .as_deref()
    };

    // **The access list is the first thing consulted, above even the rate limit.** Both exist to
    // stop a request costing something, but they answer different questions and the difference
    // decides the order: a rate limit says "you have had enough *for now*" and expects the caller
    // back, while an access list says "not you, ever". Checking the limit first would let a blocked
    // caller spend a token out of a bucket it can never use, and would answer a 429 to a client an
    // operator has already decided to refuse — a retryable status for a permanent decision.
    //
    // `resolved_peer` and not the socket peer: the list is applied to the address `[server.proxy]`
    // resolved, which is the same identity the rate limit and the access log use. That makes a
    // trusted `X-Forwarded-For` an admission decision, which is why `trusted_subnets` has to name
    // the proxy — a client that can set the header itself can claim an allowed address.
    //
    // `None` (a unix socket) is decided by the policy's default rather than skipped, and
    // `validate` is what stops a `deny` default being written beside a socket listener.
    // **The rate limit is the first thing consulted, and before anything that costs work.**
    // Before the redirect, before the site table, before the static layer's `stat`, and above all
    // before the body is read: a limited request must cost a map lookup and a clock read, not a
    // file lookup or a buffered body. The whole purpose of the feature is to stop a caller
    // spending the server's work, so a check that ran after some of that work would be a limit on
    // the *remainder*.
    //
    // `resolved_peer` and not the socket peer: the identity is the address `[server.proxy]`
    // resolved, which is why that table was built before this one. A limit keyed on the socket peer
    // behind nginx would throttle the proxy and could not tell two clients apart.
    //
    // With no peer — a unix socket — there is no address to key on, so an IP-keyed limit has no
    // identity and the request is not counted. The alternative would be one bucket shared by every
    // caller on the socket, which reads as a working per-caller limit and is a global one.
    // HTTP/3 reads its body before `prepare` and runs these two gates first, marking the request
    // `PreChecked`; running them again here would spend a second rate-limit token.
    if parts
        .extensions
        .get::<super::request::PreChecked>()
        .is_none()
    {
        pre_body_checks(front_end, &parts.headers, resolved_peer)?;
    }

    // The site is resolved before the redirect, because **the redirect is per site**: a site bound
    // to an internal address with `protocols = ["http"]` is deliberately cleartext, and bouncing it
    // to `https` would send its clients to a scheme it does not serve. `[server.redirect_to_https]`
    // is what a site that states nothing inherits, so the deployment-wide key keeps its meaning and
    // a site that wants to differ says so.
    //
    // Still before anything that costs work — one map probe plus a comparison, with nothing read
    // from the body. `cleartext` is what makes it safe when TLS shares the port: a connection that
    // arrived over TLS has already done what the redirect asks for, so redirecting it would loop
    // the client for ever. That flag is per connection, not per listener, because with
    // `plain = true` one listener carries both.
    let host = request_host(&parts.headers, &parts.uri);
    let state = front_end.state();
    // The protocol is decided by the **connection**, not by a header: `cleartext` is the listener's
    // own fact, and `X-Forwarded-Proto` is a client's claim. A site restricted to `https` must not
    // be selectable by a cleartext request that says otherwise — the same argument that makes the
    // local address the trustworthy half of the binding.
    let protocol = if cleartext {
        SiteProtocol::Http
    } else {
        SiteProtocol::Https
    };
    let resolved = state.resolve_request(host, local, protocol);
    let site = resolved.site;
    // Recorded before anything below can fail, so an error this site produced is rendered with the
    // page *this site* configured — and, crucially, from *this* snapshot: `state` is moved in beside
    // the name, so a reload between here and the renderer cannot pair one generation's site with
    // another's pages.
    *resolved_error_pages = Some((Arc::clone(&state), site.name.clone()));
    let (routing, statics, site_compression, site_error_pages) = (
        resolved.routing,
        resolved.statics,
        resolved.compression,
        resolved.error_pages,
    );

    if let Some(response) = https_redirect(cleartext, host, &parts, site, front_end)? {
        return Ok(response);
    }

    // The policy travels out of `prepare` as a **value** rather than being applied here, because
    // `handle` is where every answer is stamped — including the error pages this function returns
    // as `Err`. A policy on a 404 matters as much as one on a 200: both tell the browser what this
    // name is. `resolved` borrows the snapshot, so it cannot be returned.
    *hsts = if cleartext { None } else { site.hsts.clone() };

    // Static content is decided before the body is read: a `GET` for a file has
    // no body worth buffering, and refusing to buffer one it will never use is
    // the point of a limit.
    //
    // `serve_only` decides whether this happens at all. A site that serves only a
    // backend skips it, which is the difference between "static files first" and "no
    // static layer": the first still stats on every request to discover there is no
    // file, and for an application host there never is one.
    // The route is selected *before* the static decision.
    // It used to be selected after, so a route's `policy` could not affect the layering at all
    // and the two layers could disagree about which subtree they were serving. One selection,
    // used by both, is the same rule the `skip_stat` work established: two answers to one
    // question is the drift.
    let (route, route_index) =
        match volucer_core::config::select_route_indexed(&site.routes, host, parts.uri.path()) {
            Some((route, index)) => (Some(route), Some(index)),
            None => (None, None),
        };

    // **The second gate, and it is deliberately here rather than beside the first.** The process-wide
    // limit was consulted before the site was known, so that a refused request cost a map lookup
    // rather than the `stat` and the body it meant to spend. These limits cannot be consulted there —
    // they are named by the site and the route, which *are* the routing decision — so they are
    // applied the moment routing produces an answer and before anything else costs work.
    //
    // Additive: the deployment's limit is still in force above, and this only ever adds a bucket. See
    // `volucer_core::route_limits` for why a route can narrow the allowance but never loosen it.
    //
    // The route's limit wins over its site's when both exist, and the reason is the route table's
    // own — the more specific answer applies — rather than both applying, which would make the
    // site's limit an unavoidable floor under every route that tried to be tighter.
    if let Some(limit) = state.route_limits().effective(resolved.site, route_index) {
        check_limit(limit, &parts.headers, resolved_peer)?;
    }

    // **Who may ask, before anything that would answer.** After the HTTPS redirect, so that no
    // browser is asked for a password over cleartext; after the limits, so that a refused client
    // costs no password hash; and before the redirect, the cache, the static layer, the WebSocket
    // endpoint and the backend, because each of those is an answer.
    // **Where from, before who.** An address the rules refuse is never asked for a password under
    // `satisfy = "all"`; under `satisfy = "any"` either an admissible address or a covering
    // authenticator admits, and `access::decide` is what holds the rule (the FastCGI front end asks
    // the same function).
    let auth_covers = volucer_core::access::AuthCoverage {
        basic_auth: site
            .basic_auth
            .as_ref()
            .is_some_and(|auth| auth.covers_any(parts.uri.path(), &[], &site.script_extensions)),
        forward_auth: site.forward_auth.as_ref().is_some_and(|forward| {
            forward.covers_any(parts.uri.path(), &[], &site.script_extensions)
        }),
    };
    let access = volucer_core::access::decide(
        site.path_access.as_deref(),
        parts.uri.path(),
        &[],
        &site.script_extensions,
        resolved_peer,
        auth_covers,
    );
    // Set before a refusal, so that the 403 is not cached for everybody either.
    admission.restricted = access.restricted;
    if let Some(refusal) = &access.refusal {
        return Err(forbidden(&parts.headers, refusal));
    }

    if access.authenticate {
        if let Some(auth) = &site.basic_auth {
            if auth_covers.basic_auth {
                let user = authenticate(auth, &parts.headers, resolved_peer).await?;
                parts.extensions.insert(RemoteUser {
                    user: user.clone(),
                    auth_type: "Basic",
                });
                admission.user = Some(user);
            }
        }

        // **External authentication, after the password and before anything that answers.** A path
        // covered by both `basic_auth` and `forward_auth` must pass both; a subrequest that fails,
        // times out or answers anything but `2xx` fails closed.
        if let Some(forward) = &site.forward_auth {
            if auth_covers.forward_auth {
                let (user, copied) = forward_authenticate(
                    front_end,
                    forward,
                    &parts,
                    host,
                    resolved_peer,
                    cleartext,
                )
                .await?;
                // Never let a client-supplied value survive under a name the auth service owns:
                // a service that admits without setting `X-Auth-User` must not forward the client's.
                for name in forward
                    .copy_headers()
                    .iter()
                    .map(String::as_str)
                    .chain(forward.user_header())
                {
                    if let Ok(name) = hyper::header::HeaderName::from_bytes(name.as_bytes()) {
                        parts.headers.remove(&name);
                    }
                }
                // The headers the service named travel with the request to every backend: CGI sees
                // them as `HTTP_*`, an upstream as headers, and a worker in its request head.
                for (name, value) in copied {
                    if let Ok(name) = hyper::header::HeaderName::from_bytes(name.as_bytes()) {
                        parts.headers.insert(name, value);
                    }
                }
                if let Some(user) = user {
                    parts.extensions.insert(RemoteUser {
                        user: user.clone(),
                        auth_type: "Forward",
                    });
                    admission.user = Some(user);
                }
            }
        }
    }
    // The gate above may have inserted headers copied from the auth service. `host` is looked up
    // again, so the borrow of `parts.headers` the gate read ends before the insertion and the rest
    // of `prepare` sees the request as it now stands.
    let host = request_host(&parts.headers, &parts.uri);

    // A redirect answers the request here and reaches neither layer below. It is placed **after
    // the route is selected and before the static layer**, which is the only position that makes
    // both halves of its meaning true: it wins over a file that happens to exist at the old path
    // (which is the whole point of a migration — the file is what you are retiring), and it costs
    // no `stat` and no dispatch.
    //
    // **Before the body is read, deliberately.** A `307`/`308` preserves the method, so a redirected
    // `POST` is answered without this server ever buffering its body: the client is told where to go
    // and sends it there. Buffering first would spend the upload on an answer that never needed it.
    if let Some(response) = route_redirect(route, &parts)? {
        return Ok(response);
    }

    // A route's policy is the site's `serve_only` for one subtree -- the only place a
    // deployment can say "/assets is files, /api is the application" without splitting the
    // site in two. A route that states nothing gets the site's behaviour, because `policy`
    // defaults to `all`.
    let policy = route.map(|route| route.policy).unwrap_or_default();
    let serves_files = policy.serves_files() && site.serve_only.serves_files();
    let serves_backend = policy.serves_backend() && site.serve_only.serves_backend();

    // **The cache is consulted here**, and the position is the whole of its contract:
    //
    // - *after* the site is resolved, because a cache key names the site — one entry must never be served across two
    //   sites that happen to share a path;
    // - *after* the route redirect above, because a redirect is a complete answer that sets its own `Cache-Control`
    //   and must not be replaced by an entry stored under a rule the operator has since changed;
    // - *before* the static layer's `stat` and before a backend is chosen, because a hit must reach neither. That is
    //   the entire benefit: a page answered in memory costs no `open`, no pipe and no interpreter.
    //
    // The decision is computed from the request alone — method, path, host, headers — so it does not depend on which
    // producer answers. That is what lets one rule set govern a worker, a FastCGI pool and an `upstream` origin
    // identically, and why the static layer is the only producer with a condition of its own (`allow_static`).
    //
    // **Awaited, because request collapse waits here.** A miss joins an in-flight fill of the same key for at most
    // the pool's `lock_wait`, and that wait is the only place in this path where a request can be held on the cache's
    // behalf — bounded, and failing open to the origin, which is what makes it an optimisation rather than a
    // dependency.
    let decision = lookup_cache(
        &state,
        site,
        host,
        cleartext,
        admission.restricted,
        &parts,
        report,
    )
    .await;
    if let Some(response) = decision.served {
        return Ok(response);
    }
    let mut cache_fill = decision.fill;

    // On a case-insensitive filesystem the static layer opens the raw path, while routes match
    // case-sensitively: `/API/config.json` would serve `api/config.json` even though a `/api` route
    // owns it. Refuse the static answer when another route selects a spelling the OS resolves.
    let route_case_conflict = cfg!(any(windows, target_os = "macos"))
        && !site.routes.is_empty()
        && volucer_core::path::os_spellings(parts.uri.path(), true)
            .iter()
            .any(|spelling| {
                volucer_core::config::select_route_indexed(&site.routes, host, spelling)
                    .map(|(_, index)| index)
                    != route_index
            });
    if serves_files && !route_case_conflict {
        if let Some(response) = static_answer(
            &parts,
            host,
            route,
            statics,
            site_error_pages,
            &mut cache_fill,
        )
        .await?
        {
            return Ok(response);
        }
    }

    // A site that serves only files has no backend to fall through to, and the honest
    // answer for a path naming no file is then 404 — not a dispatch, and not a 500 from
    // a backend the deployment never configured.
    if !serves_backend {
        return Err(HttpError::NotFound(parts.uri.path().to_string()));
    }

    // **A configured WebSocket endpoint claims the upgrade here**, and the position is the whole
    // rule. It is after the site is resolved (a path belongs to a site, and the same `/ws` on two
    // sites may be two endpoints or one endpoint and one ordinary route), after the static layer has
    // had its chance (so `/ws` beside a file of that name still serves the file), and before the
    // backend is chosen and ? above all ? before `read_body`: a handshake has no body, and reading
    // one would read the client's first frames as though they were a request body.
    //
    // A path that does not match is untouched by this: `websockets` is `None` for every site that
    // configured no endpoint, so the cost on an ordinary deployment is one `Option` test.
    // **RFC 8441's extended `CONNECT` reaches the same endpoint by a different name.** An HTTP/2
    // client asks for a WebSocket with `CONNECT` and `:protocol: websocket`, and `hyper` surfaces
    // that as a [`hyper::ext::Protocol`] in the request's extensions ? the same extension the
    // *client* side writes from `client-legacy`. So the two spellings are recognised here, once,
    // and everything after this point is one path: the same handshake, the same registry, the same
    // frame loop.
    //
    // The path is still the endpoint's, because `CONNECT` carries one when it is extended (RFC 8441
    // ?4 requires `:path` and `:scheme`), which is what lets a deployment put two endpoints on two
    // paths of one site. A bare `CONNECT` ? a tunnel request with no `:protocol` ? is *not* this:
    // it is not a WebSocket, and this server does not proxy arbitrary TCP.
    let extended_connect = is_websocket_connect(&parts);
    if let Some(websocket) = site
        .websockets
        .as_ref()
        .filter(|websocket| websocket.path == parts.uri.path())
    {
        return websocket_upgrade(
            front_end,
            websocket,
            &site.name,
            parts,
            remote_addr(),
            SwitchTransport {
                upgrade,
                extended_connect,
                on_http3,
                cleartext,
            },
        )
        .await;
    }

    // Borrowed rather than cloned: the route's name lives in the routing snapshot for the whole
    // request, the site's default backend and the dispatcher's live in the same place. `to_string()`
    // here was a heap allocation on every request that named no route of its own — which is most of
    // them. A named site's `default_backend` wins over the server-wide default; a site that states
    // none inherited the server's when it was resolved.
    let default_backend: &str = site
        .default_backend
        .as_deref()
        .unwrap_or_else(|| front_end.dispatcher.default_backend());
    let backend: std::borrow::Cow<'_, str> = match route.and_then(|route| route.backend.as_deref())
    {
        Some(name) => std::borrow::Cow::Borrowed(name),
        None => std::borrow::Cow::Borrowed(default_backend),
    };

    // **The one place a route may change the path a backend receives.** Validated at startup to be
    // impossible for a backend that resolves scripts, so this cannot produce a `SCRIPT_FILENAME` for
    // a file the client did not name — it only ever applies on the two paths that read the path as a
    // URL. Computed once, here, because both of them start from this decision.
    let strip_prefix: Option<String> = route.filter(|route| route.strip_prefix).and_then(|route| {
        let target = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");
        volucer_core::config::strip_route_prefix(target, route.path_prefix.as_deref())
    });

    // A gRPC call leaves this function twice as often as a plain request does, so the one answer is
    // decided here rather than at each of them.
    let is_grpc = volucer_upstream::is_grpc(&parts.headers);
    // The header this server wants the backend to treat as its parent, or `None` when
    // `[server].trace_context` says not to write one. Computed here — before either request path
    // starts — and from the same `context` the span and the log use, so the exported span id and
    // the id a backend was told are necessarily the same string.
    let outbound_traceparent =
        context.and_then(|context| front_end.observe.outbound_traceparent(context));

    // The one branch between the two request paths, and it is here rather than inside the
    // dispatcher on purpose: every other backend is a blocking process on a pipe, so making the
    // dispatcher's *type* async to accommodate the one that is not would drag `spawn_blocking`
    // into the type system of all four.
    //
    // It is *before* `read_body`, which is the whole difference between the paths: the CGI body
    // has to be a `Vec` because the environment carries its length, and an origin's must not be
    // touched at all.
    if front_end.dispatcher.is_upstream(&backend) {
        // **The origin's answer is offered to the cache**, and only after the response exists: policy is decided
        // from the request, but storability depends on the status and the headers. An unknown-length answer was
        // never a candidate — `CacheFill::store` checks the size hint and returns a relayed body untouched.
        //
        // Cloned only when there is a fill to store into — the common deployment has no cache
        // configured, and an unconditional clone was a map allocation and a refcount per header on
        // every request for a value that was then dropped unused.
        let cache_headers = cache_fill.is_some().then(|| parts.headers.clone());
        // The request's `PathAndQuery` is cloned for the URI, so an unchanged client path never
        // goes through a string parse; a rewritten target (`strip_prefix`) still does, because it
        // was edited here and a malformed rewrite is a backend failure rather than a client's
        // fault. Cloned only on this branch: the CGI path never reads it.
        let original_path = parts.uri.path_and_query().cloned();
        let response = upstream(
            front_end,
            &backend,
            parts,
            body,
            resolved_peer,
            cleartext,
            is_grpc,
            original_path,
            outbound_traceparent,
            strip_prefix,
            site_compression,
            upgrade,
        )
        .await;
        return store_origin_answer(response, cache_fill, cache_headers.as_ref()).await;
    }

    // **A backend that cannot answer asynchronously keeps the blocking path, and it is decided
    // here rather than inside the dispatcher.** `answers_asynchronously` is the gate, and today the
    // only kind that can fail it is a `spawn_cgi` slot whose address is a Windows named pipe — a
    // transport no runtime can register.
    //
    // The other three kinds that used to fail it have each been moved across, and the reason was
    // always the same one: a blocking exchange parks a thread, and on this front-end that thread is
    // a runtime thread.
    //
    // `external` was the first. It used to be blocking on the grounds that `volucer-fcgi` had no
    // `async fn`. It does now (`volucer_fcgi::AsyncClient`), and the reason it was worth writing is
    // measured: a FastCGI backend answered through `spawn_blocking` held one thread per in-flight
    // request — 185 threads against nginx's 5 at concurrency 100 — and cost 78.9 us of front-end CPU
    // per request against 46.3 for the awaited worker path, for 44.4k rps against 95.7k.
    //
    // `spawn_cgi` was the last, and it needed a change to the slot lifecycle rather than to a socket:
    // its permit was taken with a `Condvar`, which parks whichever thread asks, so twelve concurrent
    // requests would have parked all twelve runtime threads and left nothing running to release one.
    // `CgiPool` now waits on that same count with `tokio::sync::Notify` when the request is awaited,
    // and drives the connections it already owned from a runtime of its own.
    let awaits_its_backend = front_end.dispatcher.answers_asynchronously(&backend);

    // **A gRPC call this backend was not granted is refused here**, and every part of that sentence
    // is load-bearing.
    //
    // *Before the body is read*: a gRPC call is delivered to an application, and this server is not
    // one. Reading a request body for a call that will not be dispatched is work an attacker asked
    // for, on a path whose whole purpose is refusing.
    //
    // *Before any backend is reached*: `services` is what a worker may call, `grpc_services` is what
    // it may be asked to do, and both are per-backend because a worker facing the public and one
    // serving an internal tool are different trust boundaries. Checking after dispatch would mean
    // the boundary was advisory.
    //
    // *From this request's own snapshot*: the grants are part of the configuration generation, so a
    // reload that widens one is visible to the next request and a call in flight keeps the grant it
    // started under. Asking the dispatcher or the pool would answer with whatever the process
    // started with — the restart-only behaviour this replaced.
    //
    // *`UNIMPLEMENTED`, not a 404 or a 501*: gRPC's own code for "this server does not implement that
    // service", and the code a client already handles for every other non-reflective server. It is
    // also not transient, so a client does not retry a call that will never be served.
    //
    // The reason names the grant that would have been needed and the one that was missing, because
    // the operator reading the log is the person who has to fix the file — and `parse_grpc_path` is
    // asked directly rather than through the grant check so that "not a method path" and "the wrong
    // service" are told apart in the sentence rather than both reading as a refusal.
    if is_grpc {
        check_grpc_grant(front_end, &state, &backend, parts.uri.path())?;
    }

    // **A worker that can take a body of unknown length is handed it as it arrives**, and this is
    // the whole of request-body streaming.
    //
    // Streaming is not a property of the body but of *both* ends: the bytes can be forwarded
    // incrementally only if the party receiving them does not need the length first. A CGI process
    // does — its environment carries `CONTENT_LENGTH` and it will not read `STDIN` without it — so
    // `streams_request_bodies` answers `false` for every CGI backend, and those keep the buffered
    // path below byte for byte. An `upstream` took its own branch above and never reaches here.
    //
    // The memory is the point: without this a 1 GB upload is 1 GB of server heap before the
    // application sees a byte.
    //
    // **The capability is not the question.** `streams_request_bodies` answers "can this backend be
    // handed a body of unknown length", which is a property of the pool, not of this request. Every
    // request starts as `Payload::Streamed` (see `Payload`'s own note: the HTTP transport has no
    // other body type), so asking it alone opened a pump — and therefore took the blocking path
    // below — for a `GET /` with no body at all.
    //
    // Measured on a hello-world `attach` arm at c=100: the blocking pool grew from 20 threads idle
    // to 132 under load, at 8.4 futex and 4.25 `sched_switch` per request, and stopped gaining
    // throughput at ~62k where the same front-end serving `upstream` reached ~99k. A body that has
    // already ended cannot be streamed, so it is read here — `drain` returns an empty `Vec` without
    // awaiting a frame — and the request takes the hop-less path.
    let limit = front_end.limits.max_body_bytes;
    let body_timeout = front_end.limits.body_read_timeout;
    let streaming = front_end.dispatcher.streams_request_bodies(&backend);
    let (body, pump) = match body {
        Payload::Streamed(inner) if pumps_this_body(&inner, streaming) => {
            (None, Some(BodyPump::start(inner, limit, body_timeout)))
        }
        body => (Some(read_body(body, limit, body_timeout).await?), None),
    };

    // A route that proves its pattern names a script may skip the router's own `stat`:
    //
    // **Only for a plain path.** A path with another spelling (`%` escapes, `..`, `\`, trailing
    // dots) is resolved on disk so the script-dispatch guard can see which script the OS picked
    // and refuse one another route owns in a spelling the filesystem resolves.
    // `names_the_front_controller` checks that the path is plain itself, so the route branch is the
    // only one that needs the check: it is not paid twice on a route-less deployment.
    let route_skips_stat = route.is_some_and(|route| {
        // A route with no backend cannot reach one, so `interprets_path` has nothing to
        // answer about: `true` here means "does not interpret", which would skip the stat that
        // is the only thing resolving a files-only subtree.
        let interprets = route
            .backend
            .as_deref()
            .is_some_and(|name| front_end.dispatcher.interprets_path(name));
        volucer_core::config::skip_stat(route, interprets, &site.script_extensions)
    });
    let skips_stat = (route_skips_stat && volucer_core::path::is_plain(parts.uri.path()))
        || names_the_front_controller(parts.uri.path(), routing);

    // **How large a response this deployment is willing to buffer**, read once here rather than
    // inside the blocking task: it is a property of the configuration generation the request is
    // being served under, and a streamed response has to be started under the same one.
    let stream_threshold = front_end.limits.max_stream_bytes;
    // **The request is prepared on a blocking thread and answered without parking one.**
    //
    // Both halves are load-bearing, and each is the fix for a different measured cost:
    //
    // - *Preparation* stats the filesystem to resolve `SCRIPT_FILENAME`, which must not happen on a
    //   runtime thread, so it is handed to the blocking pool exactly as before.
    // - *The exchange* must not park a thread at all. A worker reads a request and writes a response
    //   on its own exchange thread; there is nothing for this process to do meanwhile, and parking a
    //   thread for it cost 31 µs of every request and one thread per in-flight connection. Measured:
    //   a `c=100` run carried 150 threads for 12 workers and stopped gaining throughput at the thread
    //   count. So the exchange is awaited instead.
    //
    // A request whose body is still arriving (`pump`) keeps the old path below: its body crosses to
    // the exchange thread a frame at a time by construction, so what it costs is the client's upload
    // rather than the server's throughput. So does a backend that cannot be awaited at all — see
    // `awaits_its_backend`, which is the gate the blocking path was always implicitly assuming.
    if pump.is_none() && awaits_its_backend {
        // Borrowed from `parts`, which stays alive for the whole awaited dispatch: the header
        // map, method, path and `Host` are read from the request in place rather than cloned
        // before a hop that does not need ownership.
        let answer = Answer {
            front_end,
            is_grpc,
            statics,
            request_headers: &parts.headers,
            static_method: &parts.method,
            static_path: parts.uri.path(),
            static_host: request_host(&parts.headers, &parts.uri),
            compression: site_compression,
        };
        dispatch_awaited(
            front_end,
            resolved_peer,
            &parts,
            body,
            routing,
            &site.routes,
            &site.script_extensions,
            skips_stat,
            cleartext,
            outbound_traceparent,
            strip_prefix,
            stream_threshold,
            &answer,
            cache_fill,
            default_backend,
            selected_backend,
        )
        .await
    } else {
        // The blocking path moves `parts` into a `spawn_blocking` closure, so the few facts the
        // answer tail reads are cloned here. This branch is the streamed-body or non-awaited
        // backend path; the awaited path above borrows them instead.
        let request_headers = parts.headers.clone();
        let static_method = parts.method.clone();
        let static_path = parts.uri.path().to_string();
        let static_host: Option<String> =
            request_host(&parts.headers, &parts.uri).map(str::to_string);
        let answer = Answer {
            front_end,
            is_grpc,
            statics,
            request_headers: &request_headers,
            static_method: &static_method,
            static_path: &static_path,
            static_host: static_host.as_deref(),
            compression: site_compression,
        };
        dispatch_blocking(
            front_end,
            resolved_peer,
            parts,
            body,
            routing,
            &site.routes,
            skips_stat,
            cleartext,
            strip_prefix,
            outbound_traceparent,
            pump,
            stream_threshold,
            &answer,
            cache_fill,
            default_backend,
            selected_backend,
        )
        .await
    }
}

/// What the tail of both dispatch paths needs about the request: the inputs `finish_response`
/// takes for a response that is not relayed.
///
/// A struct rather than the eight parameters that would otherwise be threaded through
/// `dispatch_awaited` and `dispatch_blocking` separately: both paths end in exactly this, and
/// the values are taken before `parts` moves into the dispatch task.
struct Answer<'a> {
    front_end: &'a Arc<FrontEnd>,
    is_grpc: bool,
    statics: &'a static_files::StaticFiles,
    request_headers: &'a hyper::HeaderMap,
    static_method: &'a hyper::Method,
    static_path: &'a str,
    static_host: Option<&'a str>,
    compression: &'a volucer_core::config::CompressionSetting,
}

impl Answer<'_> {
    /// Finish the response, then offer it to this request's cache fill.
    async fn finish(
        &self,
        response: volucer_fcgi::Response,
        cache_fill: Option<cache_path::CacheFill<'_>>,
    ) -> Result<Response<ResponseBody>> {
        let answered = finish_response(
            response,
            self.is_grpc,
            self.front_end,
            self.statics,
            self.request_headers,
            self.static_method,
            self.static_path,
            self.static_host,
            self.compression,
        )
        .await?;
        Ok(match cache_fill {
            // A gRPC reply is refused here rather than inside the cache: its encoding is negotiated inside the
            // protocol, and its status travels in trailers a stored entry has nowhere to put.
            Some(fill) if !self.is_grpc => {
                let status = status_u16(&answered);
                fill.store(answered, status, self.request_headers).await
            }
            _ => answered,
        })
    }
}

/// The access list's refusal, if this peer is not admitted.
///
/// Checked above even the rate limit: the call site states why the order is the one it is.
fn check_access(
    front_end: &FrontEnd,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<()> {
    if let Some(policy) = front_end.access.load().as_ref() {
        if !policy.is_empty() || policy.default_action() == volucer_core::Action::Deny {
            if let Some(refusal) = policy.refusal(resolved_peer) {
                return Err(forbidden(headers, &refusal));
            }
        }
    }
    Ok(())
}

/// The refusal of an address, by `[server.access]` or a `path_access` table.
///
/// A refused gRPC call is refused as a gRPC failure for the same reason a limited one is: the
/// protocol is known here and cannot be recovered by `error_response`, and an HTTP 403 is unreadable
/// to a gRPC client — it reports "unexpected HTTP status" and the operator sees nothing.
/// `PERMISSION_DENIED` is the code, and it is deliberately *not* retryable, which is what
/// distinguishes it from the rate limit's `RESOURCE_EXHAUSTED`.
fn forbidden(headers: &hyper::HeaderMap, refusal: &volucer_core::Refusal) -> HttpError {
    if volucer_upstream::is_grpc(headers) {
        return HttpError::Grpc {
            status: volucer_upstream::GrpcStatus::PermissionDenied,
            reason: refusal.to_string(),
        };
    }
    HttpError::Forbidden(refusal.to_string())
}

/// The deployment-wide rate limit, when one is configured.
fn check_process_rate_limit(
    front_end: &FrontEnd,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<()> {
    if let Some(limit) = front_end.rate_limit.load().as_ref() {
        check_limit(limit, headers, resolved_peer)?;
    }
    Ok(())
}

/// The site's `redirect_to_https` answer, when this request arrived in cleartext.
fn https_redirect(
    cleartext: bool,
    host: Option<&str>,
    parts: &hyper::http::request::Parts,
    site: &volucer_core::sites::ResolvedSite,
    front_end: &FrontEnd,
) -> Result<Option<Response<ResponseBody>>> {
    if cleartext && site.redirect_to_https {
        // **A listener with no port cannot redirect at all**, and a unix socket is that listener.
        // There is no `https://host:port` on a path, so there is nowhere to send the client: the
        // answer is the request as it stands rather than a `Location` naming a port that does not
        // exist. `None` here is the outer capability, not a missing port.
        let Some(https_port) = front_end.https_port else {
            // Refused configuration, not a runtime choice: `validate` refuses `redirect_to_https`
            // with nothing that serves cleartext, and this listener is cleartext. Reached only if a
            // site table was built by hand with the key set, so it falls through to serving.
            return Err(HttpError::BadGateway(
                "this listener has no port, so it cannot redirect to https; remove \
                 redirect_to_https for a site served over a unix socket"
                    .to_string(),
            ));
        };
        let authority =
            redirect_authority(host.unwrap_or_default(), https_port, front_end.server_port);
        let target = format!(
            "https://{authority}{}",
            parts
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/")
        );
        // The redirect is a cleartext answer, so it carries no `Strict-Transport-Security`: RFC 6797
        // §7.2 forbids the header on a non-secure transport, and the client learns the policy on the
        // TLS response that follows instead.
        return Ok(Some(
            Response::builder()
                .status(301)
                .header(hyper::header::LOCATION, target)
                .header(hyper::header::CONTENT_LENGTH, "0")
                .body(body_of(Bytes::new()))
                .expect("a 301 with a location is a valid response"),
        ));
    }
    Ok(None)
}

/// A route's redirect, when the matched route states one.
fn route_redirect(
    route: Option<&volucer_core::config::RouteConfig>,
    parts: &hyper::http::request::Parts,
) -> Result<Option<Response<ResponseBody>>> {
    let Some(redirect) = route.and_then(|route| route.redirect.as_ref()) else {
        return Ok(None);
    };
    // `location_for` rather than `location`: the route's own `path_prefix` is what `{rest}`
    // subtracts, and only the route knows it. The path handed over is the request's
    // path-and-query verbatim, which is what `{path}` and `{query}` expand to.
    let target = redirect.location_for(
        parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or(parts.uri.path()),
        route.and_then(|route| route.path_prefix.as_deref()),
    );
    let location = HeaderValue::from_str(&target).map_err(|_| {
        // Refused by `validate` for a control character, so this is a table built by hand.
        // Answered rather than panicking: a 500 names the value, and a panic would take the
        // connection task down with the request.
        HttpError::BadGateway(format!(
            "the route's redirect target {target:?} is not a valid Location header value"
        ))
    })?;
    Ok(Some(
        Response::builder()
            .status(redirect.status)
            .header(hyper::header::LOCATION, location)
            .header(hyper::header::CONTENT_LENGTH, "0")
            // `no-store` on a temporary redirect only: a `301`/`308` is *meant* to be cached — that
            // is what permanent means — but a `302`/`303`/`307` that a cache kept would outlive the
            // condition it described.
            .header(
                hyper::header::CACHE_CONTROL,
                if matches!(redirect.status, 301 | 308) {
                    "public"
                } else {
                    "no-store"
                },
            )
            .body(body_of(Bytes::new()))
            .expect("a redirect with a location is a valid response"),
    ))
}

/// The static layer's answer, if it has one, including the error page and the cache fill.
async fn static_answer(
    parts: &hyper::http::request::Parts,
    host: Option<&str>,
    route: Option<&volucer_core::config::RouteConfig>,
    statics: &static_files::StaticFiles,
    site_error_pages: &BTreeMap<u16, std::path::PathBuf>,
    cache_fill: &mut Option<cache_path::CacheFill<'_>>,
) -> Result<Option<Response<ResponseBody>>> {
    let static_request = static_files::Request {
        method: &parts.method,
        path: parts.uri.path(),
        headers: &parts.headers,
        host,
    };
    // A route that states `root` serves *this subtree* from that directory while its scripts still
    // resolve against the site's, which is why the root travels beside the site's layer rather than
    // replacing it. The route's own prefix is passed too: a root is a mount point, so the prefix is
    // stripped before the path is joined — nginx's `alias`, which is what the key exists to be.
    // `None` is the ordinary case: the site's own `document_root`, where the prefix is part of the path.
    let route_root =
        route.and_then(|route| route.root.as_deref().zip(route.path_prefix.as_deref()));
    let route_directory_listing = route.and_then(|route| route.directory_listing);
    let Some(answer) = static_files::respond_with_root(
        static_request,
        statics,
        route_root,
        route_directory_listing,
    )
    .await
    else {
        return Ok(None);
    };
    // **A configured page replaces the static layer's bare 404 and 403 too**, and this is
    // the code that matters most in practice: a missing file is the common way a deployment
    // reaches a 404 at all, and `static_files::respond` answers it with a status and no
    // body — deliberately, because that layer exists so PHP never sees a request for a file
    // that is not there. Substituting here rather than inside that layer keeps its contract
    // (every error it returns is a complete answer) and puts the decision where the
    // generation being served is in hand.
    let response = with_error_page(answer?, site_error_pages);
    // **A static answer is offered to the cache only when the policy opted in.** With
    // `allow_static = false` — the default — the file layer keeps its existing behaviour entirely: the
    // same `stat`, the same ETag, the same precompressed variant, and no entry that could outlive the
    // deploy that replaced the file.
    Ok(Some(
        match cache_fill.take().filter(|fill| fill.allows_static()) {
            Some(fill) => {
                let status = status_u16(&response);
                fill.store(response, status, &parts.headers).await
            }
            None => response,
        },
    ))
}

/// Attach the site's cache pool and header policy, then ask the cache.
async fn lookup_cache<'a>(
    state: &'a Reloaded,
    site: &volucer_core::sites::ResolvedSite,
    host: Option<&str>,
    cleartext: bool,
    restricted: bool,
    parts: &hyper::http::request::Parts,
    report: &'a cache_path::Report,
) -> cache_path::Decision<'a> {
    // **The pool and the header's policy are taken here, before the lookup.** Both are properties of the site, so a
    // request answered by a route redirect or by a file the policy refuses is counted and stamped like any other —
    // and neither of those reaches the lookup at all, which is exactly why this cannot be decided there.
    report.attach(state.pools().for_site(&site.name).cloned());
    if let Some(site_cache) = state.site_cache(&site.name) {
        if site_cache.diagnostic {
            report.enable();
        }
        // **The same switch that lets the origin's tags be read also stops them reaching a client**, and it is asked
        // here — before the lookup — because the responses that most need the strip are the ones a fill never sees.
        // A request carrying `Cookie` or `Authorization` is bypassed before any fill exists, so a strip in the fill
        // covered the stored copy and left the header on every logged-in user's response.
        if site_cache.enable_tags {
            report.hide_tags();
        }
    }
    // A restricted path is open only to some callers, so a shared entry would hand one caller's
    // response to another. Neither serve nor store it.
    if restricted {
        return cache_path::Decision::uncached();
    }
    cache_path::lookup(
        state.site_cache(&site.name),
        state.pools(),
        &site.name,
        if cleartext { "http" } else { "https" },
        host,
        state.generation(),
        &parts.method,
        parts.uri.path(),
        parts.uri.query().unwrap_or(""),
        &parts.headers,
        report,
    )
    .await
}

/// Offer the origin's answer to the cache, falling back to a stale entry if the origin failed.
async fn store_origin_answer(
    response: Result<Response<ResponseBody>>,
    cache_fill: Option<cache_path::CacheFill<'_>>,
    headers: Option<&hyper::HeaderMap>,
) -> Result<Response<ResponseBody>> {
    match (response, cache_fill) {
        (Ok(response), Some(fill)) => {
            let status = status_u16(&response);
            let headers = headers.expect("a fill implies a clone");
            Ok(fill.store(response, status, headers).await)
        }
        // **The origin could not be reached at all.** RFC 5861 §4's other half: `stale-if-error` covers a
        // connection failure as well as a `5xx`, and this is where that arrives — before any response exists,
        // so there is nothing for `store` to have been given. The entry the lookup carried is the answer, and
        // if it has aged out of its window the origin's failure stands.
        (Err(failure), Some(fill)) => match fill.stale_on_failure() {
            Some(stale) => Ok(stale),
            None => Err(failure),
        },
        (response, _) => response,
    }
}

/// Refuse a gRPC call this backend was not granted.
fn check_grpc_grant(
    front_end: &FrontEnd,
    state: &Reloaded,
    backend: &str,
    path: &str,
) -> Result<()> {
    if state.granted_grpc_call(backend, path).is_some() {
        return Ok(());
    }
    let reason = match volucer_core::config::parse_grpc_path(path) {
        None => format!(
            "{path:?} is not a gRPC method path; a call addresses its service as \
             `/pkg.Service/Method`"
        ),
        Some(_) if !front_end.dispatcher.accepts_grpc(backend) => format!(
            "backend {backend:?} is not a kind that can serve gRPC; only a worker backend \
             (including an attach) is handed method bytes"
        ),
        Some(call) => format!(
            "backend {backend:?} does not list the service {:?} in its grpc_services, so this \
             call was not delivered to it",
            call.service
        ),
    };
    Err(grpc_refusal(
        volucer_upstream::GrpcStatus::Unimplemented,
        reason,
    ))
}

/// The awaited dispatch: build the CGI request, await the exchange, and answer it.
#[allow(clippy::too_many_arguments)]
async fn dispatch_awaited(
    front_end: &Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    parts: &hyper::http::request::Parts,
    body: Option<Vec<u8>>,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    script_extensions: &volucer_core::ScriptExtensions,
    skips_stat: bool,
    cleartext: bool,
    outbound_traceparent: Option<String>,
    strip_prefix: Option<String>,
    stream_threshold: usize,
    answer: &Answer<'_>,
    cache_fill: Option<cache_path::CacheFill<'_>>,
    default_backend: &str,
    selected_backend: &mut Option<String>,
) -> Result<Response<ResponseBody>> {
    // **A request whose path cannot name a script is prepared and dispatched without leaving
    // the runtime thread.**
    //
    // `routes_without_a_stat` answers the one question the hop exists for — "will routing this
    // path touch the filesystem?" — from the path and the site's extensions alone. For a
    // front-controller deployment, which is every PHP application that is not a directory of
    // scripts, the answer for an application path is *no*: `/`, `/items`, `/api/orders` are
    // `PATH_INFO` for one front controller, and the router never stats any of them. So the
    // request is built and routed here and only the exchange is awaited, which removes the
    // `spawn_blocking` round trip — two thread wakeups — from every such request.
    //
    // The hop is kept for every path that really does have to be resolved on disk: a
    // script-shaped path that may name another script, a `..` traversal, a dotfile, and any
    // deployment with no front controller. That is the conservative direction — paying a
    // hand-off when unsure costs what it costs today, where moving a `stat` onto a runtime
    // thread would be a correctness problem rather than a performance one.
    //
    // **Three ways a path is known to need no `stat`.** It cannot name a script at all (the
    // front-controller case, unchanged); the matched route proves the extension (see
    // `volucer_core::config::skip_stat`, already true for a worker or an upstream); or it names
    // the site's front controller, where a miss and a hit resolve to the same script and only
    // the backend's own existence check differs. The last two are in `skips_stat`.
    let path_cannot_name_a_script =
        routes_without_a_stat(parts.uri.path(), routing, script_extensions);
    let routable_without_a_stat = path_cannot_name_a_script || skips_stat;

    let prepared = if routable_without_a_stat {
        // Nothing in `prepare_request` blocks on this path: the router is given a path it
        // cannot resolve or one that cannot be another script, so it reads no file (see
        // `cgi::route_or_dispatch` and `cgi::dispatch_fallback`), and the rest is encoding.
        prepare_request(
            parts,
            body,
            routing,
            routes,
            front_end.server_port,
            resolved_peer.map(|address| address.to_string()).as_deref(),
            outbound_traceparent.as_deref(),
            front_end,
            true,
            cleartext,
            strip_prefix.as_deref(),
            default_backend,
        )
    } else {
        // Taken before `front_end` is cloned into the closure: `Arc::clone` needs a reference,
        // and the closure shadows the name for the duration of the preparation.
        let prepare_front_end = Arc::clone(front_end);
        let prepare_routing = routing.clone();
        let prepare_routes = routes.to_vec();
        let prepare_parts = parts.clone();
        // **Moved, not cloned.** The `else` arm is the only one that runs here, and `body` is not
        // read afterwards in it — the original stayed alive for nothing, costing a full
        // upload-sized allocation and copy on every POST that reaches the blocking preparation
        // path.
        let prepare_body = body;
        let prepare_remote = resolved_peer.map(|address| address.to_string());
        let prepare_traceparent = outbound_traceparent.clone();
        let prepare_strip = strip_prefix.clone();
        let prepare_default = default_backend.to_string();
        tokio::task::spawn_blocking(move || {
            prepare_request(
                &prepare_parts,
                prepare_body,
                &prepare_routing,
                &prepare_routes,
                prepare_front_end.server_port,
                prepare_remote.as_deref(),
                prepare_traceparent.as_deref(),
                &prepare_front_end,
                skips_stat,
                cleartext,
                prepare_strip.as_deref(),
                &prepare_default,
            )
        })
        .await
        .unwrap_or_else(|err| {
            Err(BackendFailure::Request(HttpError::BadGateway(format!(
                "the dispatch task failed: {err}"
            ))))
        })
    };

    let delivery = match prepared {
        // **Moved, not borrowed.** This is the hot path — a front-controller request that needs no
        // `stat` — and `cgi_request` is not read again after this point, so handing it over costs a
        // move. The `clone()` this replaces was measured at 40 allocations and 1,225 ns on a
        // twenty-entry request, the largest single stage of host work around the interpreter.
        Ok((selected, cgi_request)) => {
            let outcome = front_end
                .dispatcher
                .dispatch_to_relayed_async(
                    &selected,
                    cgi_request,
                    stream_threshold,
                    volucer_fcgi::Relay::for_threshold(stream_threshold),
                )
                .await;
            // Set after the exchange so a backend failure is still counted against the backend
            // that failed, and by move rather than a clone: a deployment with no metrics consumer
            // pays nothing here.
            *selected_backend = Some(selected);
            outcome.map_err(BackendFailure::Backend)
        }
        Err(failure) => Err(failure),
    };

    let response = match delivery {
        Ok(volucer_server::Delivery::Buffered(response)) => response,
        Ok(volucer_server::Delivery::Relayed(relayed)) => {
            if !relayed.stderr().is_empty() {
                tracing::debug!(
                    stderr = %String::from_utf8_lossy(&relayed.stderr()).trim_end(),
                    "backend wrote to STDERR"
                );
            }
            // A relayed response is never stored: its length is unknown, which is the property that put it on
            // this path, and reading it to find out would turn a stream into an out-of-memory.
            // A streamed gRPC reply still needs the protocol's head and trailers.
            if answer.is_grpc {
                return response::grpc_stream_answer(relayed);
            }
            return relayed_response(relayed, answer.compression);
        }
        Err(BackendFailure::Request(err)) => return Err(err),
        Err(BackendFailure::Backend(err)) => return Err(map_backend_failure(err, answer.is_grpc)),
    };

    answer.finish(response, cache_fill).await
}

/// The blocking dispatch: build the CGI request on the blocking pool, dispatch to a backend
/// that cannot be awaited, and answer it.
#[allow(clippy::too_many_arguments)]
async fn dispatch_blocking(
    front_end: &Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    parts: hyper::http::request::Parts,
    body: Option<Vec<u8>>,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    skips_stat: bool,
    cleartext: bool,
    strip_prefix: Option<String>,
    outbound_traceparent: Option<String>,
    pump: Option<BodyPump>,
    stream_threshold: usize,
    answer: &Answer<'_>,
    cache_fill: Option<cache_path::CacheFill<'_>>,
    default_backend: &str,
    selected_backend: &mut Option<String>,
) -> Result<Response<ResponseBody>> {
    let routing = routing.clone();
    let routes = routes.to_vec();
    let default_backend = default_backend.to_string();
    let front_end = Arc::clone(front_end);
    let streaming_dispatch = pump.is_some();
    let blocking = tokio::task::spawn_blocking(
        move || -> (
            Option<String>,
            std::result::Result<volucer_server::Delivery, BackendFailure>,
        ) {
            // Formatted here, inside the blocking path, for the same reason the awaited one is
            // deferred: only the CGI environment reads a string.
            let remote_addr = resolved_peer.map(|address| address.to_string());
            let built = (|| -> std::result::Result<_, BackendFailure> {
            Ok(if streaming_dispatch {
                // The body is on the channel, so the frame carries only the client's own declared
                //length. `None` for a chunked upload, which then has no `CONTENT_LENGTH` — the
                //honest answer rather than a fabricated one.
                let declared_len = declared_body_len(&parts);
                if skips_stat {
                    to_cgi_routed_streaming(
                        &parts,
                        &routing,
                        &routes,
                        front_end.server_port,
                        remote_addr.as_deref(),
                        declared_len,
                    )?
                } else {
                    to_cgi_streaming(
                        &parts,
                        &routing,
                        &routes,
                        front_end.server_port,
                        remote_addr.as_deref(),
                        declared_len,
                    )?
                }
            } else if skips_stat {
                to_cgi_with_routes(
                    &parts,
                    body.unwrap_or_default(),
                    &routing,
                    &routes,
                    front_end.server_port,
                    remote_addr.as_deref(),
                    true,
                )?
            } else {
                to_cgi_with_routes(
                    &parts,
                    body.unwrap_or_default(),
                    &routing,
                    &routes,
                    front_end.server_port,
                    remote_addr.as_deref(),
                    false,
                )?
            })
            })();
            let cgi_request = match built {
                Ok(cgi_request) => cgi_request,
                // Nothing was dispatched, so there is no backend to charge the failure to.
                Err(err) => return (None, Err(err)),
            };
            let (selected, cgi_request) = finalize_cgi_request(
                &front_end,
                &routes,
                &default_backend,
                cleartext,
                strip_prefix.as_deref(),
                outbound_traceparent.as_deref(),
                cgi_request,
            );
            // The site's own table, so the routing decision above and the dispatch agree.
            //
            // Mapped rather than mapped to an HTTP status here, because *which* mapping applies depends
            // on the protocol and the protocol is not known on this side of the thread: a gRPC failure is
            // a 200 with a status in the trailers, and a `502` is unreadable to a gRPC client.
            //
            // **A large response is relayed rather than returned**, and the threshold is the
            // deployment's own. That is the only branch between the two: a caller that gets
            // `Relayed` has a header block and a body still being produced.
            let delivery = match pump {
                // The request body is on the channel, so the exchange thread pulls it a frame at a
                // time. `request_streaming` returns a complete *response*, so it is wrapped as
                // `Buffered` and the relay threshold above still applies to what came back.
                Some(pump) => front_end
                    .dispatcher
                    .dispatch_to_streaming(&selected, &cgi_request, pump.into_closure())
                    .map(volucer_server::Delivery::Buffered)
                    .map_err(BackendFailure::Backend),
                None => front_end
                    .dispatcher
                    .dispatch_to_relayed(
                        &selected,
                        &cgi_request,
                        stream_threshold,
                        volucer_fcgi::Relay::for_threshold(stream_threshold),
                    )
                    .map_err(BackendFailure::Backend),
            };
            // The backend is returned beside the outcome so a failed dispatch is still counted
            // against the backend that failed.
            (Some(selected), delivery)
        },
    );
    let response = match blocking.await {
        Ok((selected, result)) => {
            *selected_backend = selected;
            match result {
                Ok(response) => response,
                // A request that never reached a backend: a 404 and a 403 mean what they always
                // meant, because there is no call whose outcome a gRPC status could describe.
                Err(BackendFailure::Request(err)) => return Err(err),
                Err(BackendFailure::Backend(err)) => {
                    return Err(map_backend_failure(err, answer.is_grpc))
                }
            }
        }
        Err(err) => {
            return Err(HttpError::BadGateway(format!(
                "the dispatch task failed: {err}"
            )))
        }
    };
    // **A relayed response is answered from its head, then streamed from the channel.** It cannot be
    // either of the two branches below: the relay already refused a non-2xx response and a
    // `X-Sendfile` answer, so nothing here can be a sendfile; a 200 streamed reply to a gRPC call is
    // translated by `grpc_stream_answer`. A relayed head keeps any `Content-Length` the application
    // declared.
    let response = match response {
        volucer_server::Delivery::Buffered(response) => response,
        volucer_server::Delivery::Relayed(relayed) => {
            if !relayed.stderr().is_empty() {
                tracing::debug!(
                    stderr = %String::from_utf8_lossy(&relayed.stderr()).trim_end(),
                    "backend wrote to STDERR"
                );
            }
            if answer.is_grpc {
                return response::grpc_stream_answer(relayed);
            }
            return relayed_response(relayed, answer.compression);
        }
    };

    answer.finish(response, cache_fill).await
}
