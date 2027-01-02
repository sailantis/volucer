use super::*;

/// The pre-body gates (`[server.access]` and the process-wide rate limit) already ran for this
/// request. HTTP/3 reads its body before `prepare`, so it runs them first and marks the request;
/// `prepare` skips its own copy rather than spending a second rate-limit token.
#[derive(Clone, Copy)]
pub(crate) struct PreChecked;

/// Serve one request that arrived over a transport whose body is already in memory.
///
/// The HTTP/3 entry point, and the reason it exists rather than `http3.rs` calling [`handle`]:
/// [`handle`] is `hyper`-shaped — it takes the peer address the accept loop already had — while a
/// QUIC connection's remote address belongs to the connection, not to the request stream. So the
/// address is passed in here and the client-IP policy is applied at exactly the same point it is
/// applied for TCP: **once, from the request's own headers**, so `REMOTE_ADDR` and the access
/// log's `peer` cannot disagree.
///
/// `cleartext` is `false` and is not a parameter: QUIC has no cleartext mode, so a
/// `[server.redirect_to_https]` site must not redirect an HTTP/3 request — that would send the
/// client from a secure transport to the same name over TCP, which is a downgrade dressed as a
/// policy. The site table still sees `SiteProtocol::Https`, which is what its `protocols` list
/// should be matched against.
///
/// **HTTP/3 needs no `OnUpgrade`.** RFC 8441 over HTTP/3 is a `CONNECT` whose *request stream* is the
/// tunnel, and `h3` hands this function that stream for every request ? so a granted switch leaves
/// `handle` as an [`After::WebSocket3`] rather than a `Tunnel`, and the caller pumps the frames itself.
/// That is a different shape from the TCP path only because the transport is: `hyper` models an h2
/// switch as a future that resolves, and `h3` models it as a stream that already exists.
#[cfg(feature = "http3")]
pub(crate) async fn handle_http3(
    mut request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    peer: SocketAddr,
    local: Option<std::net::IpAddr>,
    client_cert: Option<volucer_worker::message::ClientCert>,
    // A refusal already known before the body could be read: the pre-body gates failed, or
    // reading the body produced 413/408. Rendered through the ordinary path so HSTS, site headers,
    // the id echo, the access log, the span and `HEAD` handling all apply.
    pre_body_failure: Option<HttpError>,
) -> Response<ResponseBody> {
    // The certificate the QUIC handshake verified, carried the same way the TCP listener carries
    // it: a request extension the CGI environment and the worker head read.
    if let Some(cert) = client_cert {
        request.extensions_mut().insert(cert);
    }
    // QUIC has no PROXY protocol: the connection's transport peer is the socket peer.
    let resolved = front_end.resolve_client(peer.ip(), request.headers());
    handle_over(
        request,
        front_end,
        Some(resolved),
        local,
        false,
        None,
        true,
        pre_body_failure,
    )
    .await
}

/// Serve one request, mapping any failure to an error page.
///
/// `resolved_peer` is the client's address as `[server.proxy]` resolved it, or `None` when the
/// transport has no peer address at all — a unix socket. It is an `Option` rather than a sentinel
/// because three readers use it and each has a different honest answer for its absence: the access
/// log writes no peer, the rate limiter keys on nothing rather than on a shared bucket, and
/// `REMOTE_ADDR` is omitted rather than handed an address that cannot exist.
pub(super) async fn handle(
    request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    // The client's half of a protocol switch, when this connection offered one. `None` for every
    // ordinary request, so the parameter is ignored by the whole path below except at the one
    // place a `101` is recognised.
    upgrade: Option<OnUpgrade>,
) -> Response<ResponseBody> {
    // **HTTP/3 switches without an `OnUpgrade`**, so the transport has to be told to `prepare`: an
    // extended `CONNECT` arriving there would otherwise be recognised as a switch and refused for
    // having no client half. `false` is the answer for every TCP request, which is what
    // `handle_http3` is the only caller to override.
    handle_over(
        request,
        front_end,
        resolved_peer,
        local,
        cleartext,
        upgrade,
        false,
        None,
    )
    .await
}

/// [`handle`], with the transport named.
#[allow(clippy::too_many_arguments)]
async fn handle_over(
    request: Request<Payload>,
    front_end: Arc<FrontEnd>,
    resolved_peer: Option<std::net::IpAddr>,
    local: Option<std::net::IpAddr>,
    cleartext: bool,
    upgrade: Option<OnUpgrade>,
    on_http3: bool,
    pre_body_failure: Option<HttpError>,
) -> Response<ResponseBody> {
    // Identity first, before anything can fail. A request that is rejected, redirected or 404s
    // still needs an id — those are precisely the requests an operator correlates against a
    // client's report — so this is taken before `prepare`, not inside it.
    //
    // Gated, because minting an identity is 40 random bytes and two `Instant::now()` calls, and the
    // ordinary deployment consumes none of it: an access log is opt-in, spans are opt-in, and an id
    // header is opt-in. `begin` itself stays unconditional in its contract — its tests pin that it
    // always resolves a caller's id and trace — so the decision to skip it lives here, where the
    // consumers are known.
    let identity = front_end.observe.needs_request_identity();
    // The site is resolved here as well as in `prepare`, and only when observability consumes an
    // identity: it decides which site's access log and request-id adoption header apply. Doing it
    // before `begin` is what lets a request rejected before `prepare` reaches site resolution —
    // a global rate limit or access rule — still be logged to its site's log under its id header.
    let site_name = identity.then(|| {
        let state = front_end.state();
        let host = request_host(request.headers(), request.uri());
        let protocol = if cleartext {
            SiteProtocol::Http
        } else {
            SiteProtocol::Https
        };
        state
            .resolve_request(host, local, protocol)
            .site
            .name
            .clone()
    });
    let id_header = front_end.observe.id_header_for_site(site_name.as_deref());
    let context = identity.then(|| {
        front_end.observe.begin_with_header(
            id_header,
            || id_header.and_then(|name| header_str(request.headers(), name)),
            || header_str(request.headers(), volucer_observe::TRACEPARENT_HEADER),
        )
    });
    // The request parts are needed for the record afterwards, so they are taken now rather than
    // inside `prepare`: consuming the request there would leave nothing to log.
    //
    // All six are behind `is_active`, because they are read by nothing else. `prepare` takes only
    // the `context`, and the `context` reaches the CGI environment through
    // `outbound_traceparent`, never through these. They used to be six unconditional `String`
    // allocations per request — 2% of the front-end's CPU at 17 bytes, and in `perf` as `_rjem_malloc`,
    // `memset` and `memmove`, for a record that a deployment without an access log never writes.
    let active = front_end.observe.is_active();
    let method = active.then(|| request.method().as_str().to_owned());
    let target = active.then(|| {
        request
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string())
    });
    let protocol = active.then(|| format!("{:?}", request.version()));
    // Taken from the headers *or* the URI, because an HTTP/2 or HTTP/3 request carries the name
    // in `:authority` and has no `Host` at all — see [`request_host`].
    let host = active.then(|| request_host(request.headers(), request.uri()).map(str::to_owned));
    let user_agent = active.then(|| header_str(request.headers(), "user-agent").map(str::to_owned));
    let referer = active.then(|| header_str(request.headers(), "referer").map(str::to_owned));

    let mut hsts: Option<volucer_core::config::HstsPolicy> = None;
    let cache_report = cache_path::Report::new();
    // **The method, before `prepare` consumes the request.** A `HEAD` must be answered with the header section and
    // no body on every transport, and only HTTP/1.1 enforces that for us: `hyper`'s h1 role drops the frames itself
    // (`proto/h1/role.rs`), and its h2 role does not — it forwards every data frame the body produces. So a `HEAD`
    // answered by a producer that supplies a body (a static file's `GET` path, an origin's reply, a cache entry)
    // wrote that body over HTTP/2 and HTTP/3, where the client either discards it or reports a protocol error.
    // Taken here rather than in `prepare` because this is the one point every response passes through.
    let head_request = request.method() == hyper::Method::HEAD;
    // Which site answered, and the generation it was resolved from. Both are filled in by `prepare`
    // once the table is resolved, so the page for an error this request produced is that site's —
    // from that *same* snapshot, rather than from whatever `FrontEnd::state()` holds when the error
    // is rendered. A reload landing in between would otherwise pair one generation's site name with
    // another generation's page, or lose the page entirely if the site was removed. `None` for a
    // failure before resolution, which belongs to no site and takes the default's pages.
    let mut resolved_error_pages: Option<(Arc<Reloaded>, String)> = None;
    let mut admission = Admission::default();
    // Filled in by `prepare` only when the request actually reached a backend, and recorded below
    // once the final status is known. `None` for a static file, a cache hit, a redirect or a
    // failure before dispatch — none of which is a backend's request.
    let mut selected_backend: Option<String> = None;
    // Only when something consumes metrics: every other deployment avoids the clock read.
    let metrics_started = front_end
        .dispatcher
        .request_metrics_enabled()
        .then(std::time::Instant::now);
    let prepared = match pre_body_failure {
        Some(err) => Err(err),
        None => {
            prepare(
                request,
                &front_end,
                resolved_peer,
                local,
                cleartext,
                &mut hsts,
                &cache_report,
                &mut resolved_error_pages,
                &mut admission,
                &mut selected_backend,
                // The request's identity, taken in `handle` before anything could fail. `None` when
                // observability consumes none, so the path costs no clock read, no random and no header
                // scan; every reader below is already behind a guard that implies `Some`.
                context.as_ref(),
                // **Cloned, because the tunnel test below needs the original.** `OnUpgrade` is a cheap
                // handle over a shared oneshot rather than the connection itself, so this is a refcount
                // bump: the first holder to await it consumes the resolution and any later poll sees the
                // same result. That is what lets `handle` both hand it to `prepare` and keep it for the
                // splice it decides to start.
                upgrade.clone(),
                on_http3,
            )
            .await
        }
    };
    let mut response = match prepared {
        Ok(response) => {
            front_end.stats.requests.fetch_add(1, Ordering::Relaxed);
            response
        }
        Err(err) => {
            front_end.stats.failed.fetch_add(1, Ordering::Relaxed);
            // A `401` is the first half of every browser's login and not something to warn about.
            if matches!(
                err,
                HttpError::Unauthorized { .. }
                    | HttpError::Grpc {
                        status: volucer_upstream::GrpcStatus::Unauthenticated,
                        ..
                    }
            ) {
                tracing::debug!(status = err.status(), %err, "http request refused");
            } else {
                tracing::warn!(status = err.status(), %err, "http request failed");
            }
            // **The page comes from the snapshot the site was resolved from**, held by `prepare`
            // rather than re-loaded here. Re-reading `FrontEnd::state()` would let a reload land
            // between "which site" and "which page" and pair one generation's site with another's
            // table — or drop the page if the site was removed. A failure before resolution has no
            // site and therefore no snapshot, and takes the deployment's own pages from whichever
            // generation is current, which is the only claim such a failure can make.
            let page = match &resolved_error_pages {
                Some((state, site)) => state
                    .error_page(site, err.status())
                    .map(std::path::PathBuf::from),
                None => front_end
                    .state()
                    .error_page(volucer_watch::DEFAULT_SITE_KEY, err.status())
                    .map(std::path::PathBuf::from),
            };
            error_response(&err, page.as_deref())
        }
    };
    // Recorded once the status is final — after the error mapping and before any of the rewrites
    // below, which do not change it. A request that never selected a backend is not counted.
    if let (Some(started), Some(backend)) = (metrics_started, selected_backend.as_deref()) {
        front_end.dispatcher.record_request(
            backend,
            response.status().as_u16(),
            started.elapsed().as_secs_f64(),
        );
    }

    // **A granted protocol switch leaves the ordinary response path entirely.** `hyper` has already
    // written the `101` and finished framing this connection; the body is a raw socket, and every
    // rule below — `Strict-Transport-Security`, `Alt-Svc`, the span, the access log — describes a
    // response that is *complete* when it is returned.
    //
    // The `Tunnel` is therefore left in the extensions for [`serve_connection`] to take out and
    // await. **Not spawned from here**: `serve_connection` is the future the accept loop owns, so a
    // splice awaited there keeps the connection's slot — `stats.connections`, the registry entry,
    // one unit of `max_connections` — for the tunnel's whole life. Spawning would release all three
    // the instant the head was written, and the ceiling would stop bounding the sockets it exists
    // to bound.
    if response.extensions().get::<Tunnel>().is_some() {
        return response;
    }

    // **The id is echoed on every answer, including error pages.** A client that sends an id and
    // cannot find it on the response has no way to quote it, and an error is the case where they
    // most need to. Written after the handler so it cannot be overwritten by a backend that
    // happened to send its own.
    //
    // Gated on the same condition `begin` used to skip minting: a deployment with no id header gets
    // an all-zero placeholder id from `begin`, and rendering 32 hex characters per request to echo
    // a header nobody configured is the kind of cost that only shows up in a benchmark.
    if let (Some(name), Some(context)) = (
        front_end.observe.id_header_for_site(site_name.as_deref()),
        context.as_ref(),
    ) {
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            let rendered = context.id.as_str();
            if let Ok(value) = HeaderValue::from_str(rendered.as_ref()) {
                response.headers_mut().insert(name, value);
            }
        }
    }
    // **`Strict-Transport-Security`, on every answer over TLS.** Here rather than in `prepare`
    // because this is the one point every response passes through — including the ones
    // `error_response` built from an `Err`, which matters: a policy belongs to the *name*, so a 404
    // or a 500 has as much business telling the browser about it as a 200 does. `nginx` spells this
    // `add_header … always`, and it is the behaviour an operator migrating from it expects.
    //
    // `hsts` is `None` for a cleartext connection, which is not a missing case but the rule: RFC
    // 6797 §7.2 forbids the header over a non-secure transport. It is also `None` for a site with no
    // policy, and for the redirect answer, which returns before `prepare` resolves anything — also
    // correct, since a redirect is cleartext by definition.
    if let Some(policy) = &hsts {
        if let Ok(value) = HeaderValue::from_str(&policy.header_value()) {
            response
                .headers_mut()
                .insert(STRICT_TRANSPORT_SECURITY, value);
        }
    }

    // **`[headers]`**, of the site that answered, or of the default site for a failure that belongs
    // to none. After the policy above, so a table can override it, and before the rewrite below, so
    // none can undo it.
    let current;
    let (state, site) = match &resolved_error_pages {
        Some((state, site)) => (state, site.as_str()),
        None => {
            current = front_end.state();
            (&current, volucer_watch::DEFAULT_SITE_KEY)
        }
    };
    let sites = state.sites();
    let site_cfg = if site == volucer_watch::DEFAULT_SITE_KEY || sites.named().is_empty() {
        sites.default_site()
    } else {
        sites
            .named()
            .get(site)
            .unwrap_or_else(|| sites.default_site())
    };
    if !site_cfg.headers.is_empty() {
        apply_response_headers(response.headers_mut(), &site_cfg.headers);
    }

    if admission.restricted {
        keep_private(response.headers_mut());
    }

    // **`Alt-Svc`, so a browser learns the HTTP/3 endpoint exists.** Written here for the same
    // reason `Strict-Transport-Security` is: this is the one point every response passes through,
    // including the error pages `error_response` built from an `Err`.
    //
    // Two conditions, and both are requirements rather than preferences. **Only over a secure
    // transport**: a browser ignores `Alt-Svc` from a cleartext response, so writing it there is a
    // header that costs bytes and teaches nobody. **Only when `[server.http3]` is configured** —
    // `alt_svc` is `None` otherwise, and a deployment that does not serve HTTP/3 must not tell
    // clients to look for it, because a failed QUIC attempt is a visible delay for every visitor.
    if let Some(value) = &front_end.alt_svc {
        if !cleartext {
            response
                .headers_mut()
                .entry(ALT_SVC)
                .or_insert_with(|| value.clone());
        }
    }

    // **A `HEAD` answer carries no body, whatever the producer supplied.** RFC 9110 §9.3.2: the response must be
    // the `GET` response's header section, and the payload is omitted entirely. HTTP/1.1 enforces this in the
    // protocol layer — `hyper`'s h1 role counts the bytes and drops them — but HTTP/2 and HTTP/3 do not, so before
    // this the body went out as data frames on both. A client either discards it (wasting the bytes the request
    // existed to avoid) or, for h3, reports a protocol error.
    //
    // **`Content-Length` is left as it is**, and that is the whole point of the header section being identical: it
    // describes the bytes a `GET` would have returned. The static layer's own `head_response` does the same, and
    // this is the backstop for every other producer.
    //
    // Placed before the span and the access log so the byte count those record is the one actually sent.
    if head_request {
        response = discard_body(response);
    }

    // **The cache's word, when this deployment asked for one.** Written here for the same reason
    // `Strict-Transport-Security` and the id echo are: this is the one point every response passes through, so the
    // word reaches a redirect, a static file, a worker's answer, a relayed body, a gRPC reply and an error page alike.
    // A response the cache already spoke for keeps that word; every other one is settled from what the request
    // recorded, and a request that recorded nothing is `UNCACHED` — the honest answer rather than an absent header.
    cache_report.finish(&mut response);

    // The server span, when a `[telemetry]` table asked for one. **After the id echo and before the
    // access log**, so the exported span's status is the one the client sees — the same value the
    // log records — rather than the status a backend returned before the front-end rewrote it.
    //
    // Gated on the span recorder rather than on `is_active()`: `record_server_span` is a no-op
    // without one, but `target` and `method` are only built when a record is being written, and
    // `is_active()` is true for an access-log-only deployment that exports no spans.
    //
    // The path is logged, not the query: a query string is unbounded and often a secret, and this is
    // a *trace* attribute that a backend indexes.
    if front_end.observe.has_spans() {
        if let (Some(path), Some(context)) = (
            target.as_deref().and_then(|t| t.split('?').next()),
            context.as_ref(),
        ) {
            front_end.observe.record_server_span(
                context,
                context.started_at,
                std::time::SystemTime::now(),
                volucer_observe::ServerSpanAttributes {
                    method: method.as_deref().unwrap_or_default(),
                    path,
                    host: host.as_ref().and_then(|h| h.as_deref()),
                    status: response.status().as_u16(),
                    name: "http.request",
                    status_message: None,
                    extra: &[],
                },
            );
        }
    }

    // `is_active` and not `is_enabled`: the two sinks are separately configured, and a deployment
    // with `[telemetry]` and no `[server.access_log]` — the ordinary way to try tracing first — must
    // still export spans. The access log keeps its own guard below.
    if front_end.observe.is_active() {
        // The body's exact length when the body knows it, and `0` when it does not. A `Full<Bytes>`
        // answer from a backend knows it; a streamed static file or an origin's `Incoming` does not,
        // and the count only exists after the write. Wrapping every response body in a counter to
        // get the real figure would put a task on the hot path for one log field, so this reports
        // what is known and the README says which bodies report zero.
        let bytes_sent = response.body().size_hint().exact().unwrap_or(0);
        let log = front_end.observe.access_log_for(site_name.as_deref());
        // The OTLP log export is its own sink: independent of whether this site writes a file
        // log, and excluded per site by `otlp_logs = false` (already folded into this check).
        let exports_log = front_end.observe.exports_logs_for(site_name.as_deref());
        if log.is_enabled() || exports_log {
            // Rendered inside the guard: the hex forms are allocations, and a deployment with
            // tracing but no access log and no log export must not pay for ones it discards.
            let context = context.as_ref().expect("an access log implies an identity");
            let id = context.id.as_str();
            let trace_id = context.trace.trace_id_hex();
            let span_id = context.trace.span_id_hex();
            let record = volucer_observe::access_log::Record {
                id: id.as_ref(),
                method: method.as_deref().unwrap_or_default(),
                target: target.as_deref().unwrap_or("/"),
                protocol: protocol.as_deref().unwrap_or_default(),
                peer: resolved_peer,
                remote_user: admission.user.as_deref(),
                host: host.as_ref().and_then(|h| h.as_deref()),
                user_agent: user_agent.as_ref().and_then(|u| u.as_deref()),
                referer: referer.as_ref().and_then(|r| r.as_deref()),
                status: response.status().as_u16(),
                total_seconds: context.elapsed_seconds(),
                origin_seconds: None,
                bytes_sent,
                trace_id: Some(&trace_id),
                span_id: Some(&span_id),
            };
            if log.is_enabled() {
                log.record(&record);
            }
            if exports_log {
                if let Some(recorder) = front_end.observe.log_recorder() {
                    recorder.record(&record, site_name.as_deref());
                }
            }
        }
    }
    // **`Date`, when the answer does not already carry one.** `hyper` would have added it — it is
    // required of an origin server by RFC 9110 §6.6.1 — but its implementation reads
    // `SystemTime::now()` on *every poll* of the connection future, which on this host is a kernel
    // clock read several times per request. `serve_connection` disables that and this writes the
    // same header from a value refreshed once a second.
    if !response.headers().contains_key(hyper::header::DATE) {
        response
            .headers_mut()
            .insert(hyper::header::DATE, crate::date::current());
    }
    response
}

/// One request header as text, if it is present and is valid UTF-8.
///
/// A header with an invalid byte is not a reason to refuse the request: it simply cannot be a
/// request id or a trace context, so `None` is the honest answer.
fn header_str<'a>(headers: &'a hyper::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Ask one rate limit whether this request may proceed.
///
/// `Ok(())` admits it, `Err` is the refusal the caller returns. Shared by the process-wide limit
/// (consulted before routing) and by the site and route limits (consulted after), which is the point:
/// a second gate that computed its identity, its gRPC mapping or its `Retry-After` differently from
/// the first would be a second policy rather than a second limit.
///
/// **A limited gRPC call is refused as a gRPC failure, not as an HTTP 429.** The protocol is known
/// here and cannot be recovered later — `error_response` sees only the error — so the branch is
/// decided while the headers are still in hand. `RESOURCE_EXHAUSTED` is the specification's retryable
/// code, which is the same instruction the HTTP side's `Retry-After` carries; a 429 is unreadable to
/// a gRPC client, which reports "unexpected HTTP status" and never retries. `Retry-After` has no gRPC
/// equivalent and is not lost: it goes to the log with the rest of the failure.
pub(super) fn check_limit(
    limit: &volucer_core::RateLimitPolicy,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<()> {
    let identity = match limit.key() {
        volucer_core::KeyMode::Global => Some(volucer_core::Identity::Global),
        volucer_core::KeyMode::Ip => resolved_peer.map(volucer_core::Identity::Address),
        volucer_core::KeyMode::Header => Some(volucer_core::Identity::Header(
            limit
                .header()
                .and_then(|name| header_str(headers, name))
                .unwrap_or_default(),
        )),
    };
    // An IP-keyed limit with no peer address has no identity, so there is no bucket and no decision
    // to make. The alternative would be one bucket shared by every caller on a unix socket, which
    // reads as a working per-caller limit and is a global one.
    let Some(verdict) = identity.map(|identity| limit.check(identity, Instant::now())) else {
        return Ok(());
    };
    let volucer_core::Verdict::Limited { retry_after, .. } = verdict else {
        return Ok(());
    };

    if volucer_upstream::is_grpc(headers) {
        return Err(HttpError::Grpc {
            status: volucer_upstream::GrpcStatus::ResourceExhausted,
            reason: format!(
                "the {} rate limit refused this call; retry in {}s",
                limit.key().as_str(),
                retry_after.as_secs().max(1)
            ),
        });
    }
    Err(HttpError::RateLimited {
        key: limit.key(),
        retry_after,
    })
}

/// The name this request was addressed to: `Host`, or the URI's authority when there is no
/// `Host`.
///
/// **`Host` alone is not enough, and that was a live bug.** `hyper` gives HTTP/1.1 a `Host`
/// header, but HTTP/2 and HTTP/3 carry the name in the `:authority` pseudo-header, and `h2`
/// converts that into [`Uri::authority`] *without* synthesising a `Host`
/// (`h2/src/server.rs`, `convert_poll_message`). So every browser request over `h2` — which is
/// every browser request to a TLS listener — read `None` here and fell through to the default
/// site, serving another site's document root. Invisible until now because the only assertion on
/// the `h2` path was that a SETTINGS frame arrives.
///
/// **`Host` wins when both are present and disagree.** A proxy that rewrites the name a request
/// is for writes `Host` and leaves the authority alone, so the authority it forwarded is the
/// proxy's own address rather than the site's. RFC 9113 §8.3.1 says a server *should* treat such
/// a request as malformed; this server resolves it in favour of `Host` instead, because the
/// alternative is a 400 for a request every reverse proxy in front of this one is entitled to
/// produce, and the *site* a request reaches is the security-relevant half. The authority is
/// still used when there is no `Host`, which is the h2 and h3 case this exists for.
///
/// Returned borrowed from the request rather than as an owned `String`: this runs on every
/// request, and the callers either read it or hand it straight to `select_route`.
pub(crate) fn request_host<'a>(
    headers: &'a hyper::HeaderMap,
    uri: &'a hyper::Uri,
) -> Option<&'a str> {
    headers
        .get(hyper::header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| uri.authority().map(hyper::http::uri::Authority::as_str))
        // An empty `Host` means "no name", not a site called "". `resolve_request` treats the two
        // the same, but `split_host` would otherwise hand the backend an empty `SERVER_NAME`.
        .filter(|host| !host.trim().is_empty())
}

/// Set one CGI parameter on a request that is about to be dispatched, replacing any entry of the
/// same name.
///
/// **Replacing rather than appending is the whole point.** `build_params` has already turned the
/// client's `traceparent` header into `HTTP_TRACEPARENT`, and a second entry of the same name would
/// leave the backend's parent decided by whichever the application reads first — an ambiguity that
/// would show up as a trace that is sometimes joined correctly and sometimes not.
///
/// Written as bytes rather than through a `String` round trip because the value is a rendered
/// header, not text a caller assembled, and the parameter block is bytes on the wire.
pub(super) fn set_cgi_param(request: &mut volucer_fcgi::Request, name: &str, value: &str) {
    let key = name.as_bytes();
    let value = value.as_bytes();
    match request
        .params
        .iter_mut()
        .find(|(existing, _)| existing.as_slice() == key)
    {
        Some(pair) => pair.1 = value.to_vec(),
        None => request.params.push((key.to_vec(), value.to_vec())),
    }
}

/// Record the scheme the connection actually used as CGI's `HTTPS`.
///
/// A backend reads `HTTPS` to choose secure cookies and absolute URLs, so it must come from the
/// listener's TLS state and never from a client header.
pub(super) fn set_https_param(request: &mut volucer_fcgi::Request, cleartext: bool) {
    if !cleartext {
        set_cgi_param(request, "HTTPS", "on");
    }
}

/// The HTTP side of [`volucer_core::HeaderLookup`].
///
/// A newtype rather than an `impl` on `HeaderMap`, because `HeaderMap` is `hyper`'s type and the
/// trait is ours: the orphan rule would refuse it, and wrapping keeps the resolution rule in
/// `volucer-core` with one set of tests covering both front-ends.
pub(crate) struct HttpHeaders<'a>(pub(super) &'a hyper::HeaderMap);

impl<'a> HttpHeaders<'a> {
    /// The lookup for one request's headers.
    pub(crate) fn new(headers: &'a hyper::HeaderMap) -> Self {
        HttpHeaders(headers)
    }
}

impl volucer_core::HeaderLookup for HttpHeaders<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        // `HeaderMap`'s own lookup is case-insensitive, so the canonicalisation the policy did is
        // for deduplication and for the FastCGI side rather than for correctness here.
        header_str(self.0, name)
    }

    fn header_values(&self, name: &str) -> Vec<&str> {
        self.0
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect()
    }
}

/// The authority a redirect should name.
///
/// The `Host` header carries the *client's* spelling, including whatever port it reached us on —
/// and a redirect must not send the client to `https://host:80`, which is the port it just used.
/// So the port is replaced rather than kept: the target's own port when one is configured, the
/// listener's own when TLS shares this port, and none at all when it is the default 443 (a bare
/// authority is what a browser expects, and `:443` in a URL is noise).
///
/// `own_port` is `None` on a listener with no port — a unix socket. That cannot be reached here,
/// because such a listener has no redirect capability at all and `prepare` returns before building
/// a target; it is `Option` so the arithmetic above cannot be handed a number that does not exist.
pub(super) fn redirect_authority(
    host: &str,
    https_port: Option<u16>,
    own_port: Option<u16>,
) -> String {
    // Everything before the port, so an IPv6 literal's brackets and colons survive.
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            name
        }
        _ => host,
    };
    let name = if name.is_empty() { "localhost" } else { name };

    let Some(port) = https_port.or(own_port) else {
        return name.to_string();
    };
    if port == 443 {
        name.to_string()
    } else {
        format!("{name}:{port}")
    }
}

/// `[headers]` on a response about to leave.
fn apply_response_headers(headers: &mut hyper::HeaderMap, rules: &volucer_core::ResponseHeaders) {
    use volucer_core::HeaderRule;

    for (name, rule) in rules.rules() {
        // Both conversions were checked when the configuration was loaded.
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        match rule {
            HeaderRule::Remove => {
                headers.remove(name);
            }
            HeaderRule::Set(value) => {
                if let Ok(value) = HeaderValue::from_str(value) {
                    headers.insert(name, value);
                }
            }
            HeaderRule::Default(value) => {
                if let Ok(value) = HeaderValue::from_str(value) {
                    headers.entry(name).or_insert(value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(request: &volucer_fcgi::Request) -> Vec<String> {
        request
            .params
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    String::from_utf8_lossy(key),
                    String::from_utf8_lossy(value)
                )
            })
            .collect()
    }

    #[test]
    fn https_is_reported_only_when_the_connection_is_tls() {
        let mut request = volucer_fcgi::Request::default();
        set_https_param(&mut request, true);
        assert!(!params(&request).iter().any(|p| p.starts_with("HTTPS=")));

        set_https_param(&mut request, false);
        assert!(params(&request).contains(&"HTTPS=on".to_string()));
    }
}
