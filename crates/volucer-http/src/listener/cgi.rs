use super::*;
use volucer_fcgi::cgi;

/// Build the CGI request and decide which backend serves it.
///
/// One function for both branches in [`prepare`]: the hop-less path calls it on a runtime thread and
/// the blocking path inside `spawn_blocking`, and the two must not be able to drift. Everything in
/// it is encoding — the router is given a path that either cannot name a script or the caller has
/// already decided must be resolved on a blocking thread — so it is only the *caller* that knows
/// whether blocking is acceptable.
///
/// The body is taken by value rather than borrowed: it is the request's own `Vec`, and both call
/// sites have already cloned it once if they needed to keep a copy.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_request(
    parts: &hyper::http::request::Parts,
    body: Option<Vec<u8>>,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    outbound_traceparent: Option<&str>,
    front_end: &FrontEnd,
    skips_stat: bool,
    cleartext: bool,
    strip_prefix: Option<&str>,
    default_backend: &str,
) -> std::result::Result<(String, volucer_fcgi::Request), BackendFailure> {
    let cgi_request = if skips_stat {
        to_cgi_with_routes(
            parts,
            body.unwrap_or_default(),
            routing,
            routes,
            server_port,
            remote_addr,
            true,
        )?
    } else {
        to_cgi_with_routes(
            parts,
            body.unwrap_or_default(),
            routing,
            routes,
            server_port,
            remote_addr,
            false,
        )?
    };
    Ok(finalize_cgi_request(
        front_end,
        routes,
        default_backend,
        cleartext,
        strip_prefix,
        outbound_traceparent,
        cgi_request,
    ))
}

/// The steps after the environment is built that every dispatch path must apply: the scheme, the
/// trace header, the backend choice, the prefix rewrite, the stripped headers and the RPC
/// parameters. Shared so the awaited and blocking paths cannot disagree.
pub(super) fn finalize_cgi_request(
    front_end: &FrontEnd,
    routes: &[volucer_core::config::RouteConfig],
    default_backend: &str,
    cleartext: bool,
    strip_prefix: Option<&str>,
    outbound_traceparent: Option<&str>,
    mut cgi_request: volucer_fcgi::Request,
) -> (String, volucer_fcgi::Request) {
    set_https_param(&mut cgi_request, cleartext);
    if let Some(traceparent) = outbound_traceparent {
        set_cgi_param(&mut cgi_request, "HTTP_TRACEPARENT", traceparent);
    }
    let selected = front_end
        .dispatcher
        .backend_for_routes_or(routes, &cgi_request, default_backend)
        .to_string();
    // **The path a `worker` or `attach` backend reads, rewritten once the route has decided.** The
    // CGI environment carries the target twice — `REQUEST_URI` is what the client asked for and
    // `PATH_INFO` is what the application dispatches on — and both have to move together or an
    // application that builds a URL from one and routes on the other disagrees with itself.
    //
    // `SCRIPT_FILENAME` and `SCRIPT_NAME` are deliberately untouched: `Config::validate` refuses
    // `strip_prefix` on a backend that resolves scripts, so a request reaching here named no file
    // for the router to have resolved. A backend kind that did would be a startup error, not a
    // request-time surprise.
    if let Some(target) = strip_prefix {
        set_cgi_param(&mut cgi_request, "REQUEST_URI", target);
        // The path half only: `PATH_INFO` is not a URI and a query in it would make an application
        // that appends it to a link produce `/api/send?x=1?y=2`.
        let path_only = target.split('?').next().unwrap_or(target);
        set_cgi_param(&mut cgi_request, "PATH_INFO", path_only);
    }
    // **The header the client may not assert, dropped before the backend reads it.** Applied here
    // rather than inside `to_cgi` because the list is a property of the *backend*, and the backend
    // is only known once the route table has chosen it — which happens on the line above. This is
    // also the one point both preparation branches pass through, so the hop-less path and the
    // `spawn_blocking` path cannot strip differently.
    //
    // The rule itself lives in `volucer-core` because the FastCGI front-end applies it to the same
    // names in the same CGI spelling, and one implementation is what makes "stripped" mean the same
    // thing on both protocols.
    let stripped = front_end.dispatcher.stripped_headers(&selected);
    let removed = volucer_core::strip::remove_from_params(&mut cgi_request.params, stripped);
    if removed > 0 {
        tracing::debug!(
            backend = %selected,
            removed,
            "dropped client-supplied request headers before dispatch"
        );
    }
    front_end
        .dispatcher
        .inject_rpc_params(&selected, &mut cgi_request);
    (selected, cgi_request)
}

/// Build the CGI request a backend understands.
///
/// The request is expressed as the CGI environment plus a body, which is what
/// every backend in the configuration already speaks. Doing it here rather than
/// teaching each front-end its own dialect is what makes `dispatch` one path.
///
/// Public, with `Parts` in the signature, so that the allocation cost of translating one
/// request can be measured in a test binary of its own — a `#[global_allocator]` is
/// per-binary, and this is the only place the translation can be driven from outside.
#[doc(hidden)]
pub fn to_cgi(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_with_routes(parts, body, routing, &[], server_port, remote_addr, false)
}

/// Build the CGI request for a path that has already been proved not to need a `stat`.
///
/// Identical to [`to_cgi`] except that the routing is stat-free — see
/// [`cgi::route_or_dispatch`] for why that is safe. Called only when a route's `skip_stat`
/// says so or when the caller has checked the path itself (it cannot name a script, or it
/// names the front controller), because doing it unconditionally would send every unmatched
/// path to a backend.
#[doc(hidden)]
pub fn to_cgi_routed(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    server_port: Option<u16>,
    remote_addr: Option<&str>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_with_routes(parts, body, routing, &[], server_port, remote_addr, true)
}

/// Whether routing this request can be answered without touching the filesystem.
///
/// The router calls `is_file` to decide which script a path names, and that is the only reason
/// the front-end hands a whole request to a blocking thread. Most requests cannot name a script
/// at all: a path whose last segment has no script extension is application input, and the front
/// controller — not the path — decides which file runs. Asking *that* before the hand-off is what
/// lets such a request be prepared on the runtime thread instead, and it is deliberately the same
/// predicate the router itself applies first, in [`cgi::route`], so the two cannot disagree about
/// which paths are "looks like a script" and which are not.
///
/// # Why this is safe to decide from the path alone
///
/// The answer depends only on the request's path and the site's configured extensions — no I/O, no
/// clock, no mutable state — so evaluating it here and again inside the router gives the same
/// answer. It is a *permission*, not an optimisation that changes what the router does:
/// [`to_cgi_routed`] is still what runs, and it still routes; this only says the routing will not
/// block.
///
/// A path that names no front controller is `false`, because then a script-shaped path really does
/// have to be resolved on disk before the answer is known.
///
/// # The three cases it must refuse
///
/// - **A path that could name a script.** `cgi::route` stats it, so the hop stays. This is the
///   conservative direction: a wrong `false` costs a thread hand-off, a wrong `true` would move a
///   `stat` onto a runtime thread.
/// - **A path with `..` in it.** `climbs_out` refuses it before any stat, but the refusal has to
///   be reachable, and answering `true` here would skip the very routing that produces it.
/// - **A path with a dotfile segment.** `cgi::route_or_dispatch` refuses it in its fallback, and
///   that fallback is reached *through* the routing this would skip.
///
/// # Every segment, not just the last
///
/// `cgi::split_at_script` walks the path's boundaries looking for a *prefix* that names a script,
/// which is what makes `/index.php/foo/bar` resolve `SCRIPT_NAME = /index.php` and
/// `PATH_INFO = /foo/bar`. It therefore stats a path whose **last** segment has no extension at
/// all — `/app/index.php/orders` ends in `orders` — whenever an earlier segment is script-shaped.
/// Checking only the final segment would have waved that through and moved its `stat` onto a
/// runtime thread, so every segment is tested here.
pub(crate) fn routes_without_a_stat(
    path: &str,
    routing: &Routing,
    extensions: &volucer_core::ScriptExtensions,
) -> bool {
    // No front controller: an unmatched path is a 404 the router only learns by statting.
    if routing.front_controller.is_none() {
        return false;
    }

    // A path with another spelling keeps the hop: the canonical route match has selected the
    // backend, and the script-dispatch guard in `build_cgi` needs the resolved script this stat
    // produces to check the spelling the OS resolves.
    if !volucer_core::path::is_plain(path) {
        return false;
    }

    let path = path.split(['?', '#']).next().unwrap_or(path);
    // Refusals happen before the stat, but they happen *inside* the routing, which is the thing
    // being skipped — so a path that would be refused keeps its hop.
    if cgi::climbs_out(path) {
        return false;
    }
    // Plain means no `%` escapes, so the decoded path is the path itself.
    let relative = path.trim_start_matches('/');

    // A segment is a prefix boundary for `split_at_script` and the last one is what `route` tests
    // first, so this is the same set of candidates the router will walk.
    let mut statable = false;
    for segment in relative.split('/') {
        if segment.starts_with('.') {
            return false;
        }
        if extensions.matches(segment) {
            statable = true;
        }
    }
    !statable
}

/// Whether this path names the site's front controller exactly, so resolving it cannot pick
/// another script.
///
/// `/per_request.php` with `front_controller = "per_request.php"` is a script-shaped path, and
/// [`routes_without_a_stat`] therefore refuses it: in general a script-shaped path needs a
/// `stat` to decide whether the file exists, and without one the router falls back to the front
/// controller with the path as `PATH_INFO`. For the front controller's own path that difference
/// is empty — the script is the same file either way — so the stat only decides whether the
/// backend reports the missing script. That is the backend's own check anyway (see
/// [`cgi::route_or_dispatch`]), which is what lets a deployment whose application is addressed
/// by its script's name skip the hop too.
pub(crate) fn names_the_front_controller(path: &str, routing: &Routing) -> bool {
    let Some(front) = &routing.front_controller else {
        return false;
    };
    if !volucer_core::path::is_plain(path) {
        return false;
    }
    let path = path.split(['?', '#']).next().unwrap_or(path);
    // Plain means no `%` escapes, so the decoded path is the path itself.
    // Equality with the configured controller is itself proof the path cannot climb out: the
    // controller is validated as a relative path with no `..` or backslash component, so a
    // decoded path that equals it has neither.
    path.trim_start_matches('/') == front.trim_start_matches('/')
}

/// Build the CGI request for a **streamed** body, whose length is the client's own declaration.
///
/// Identical to [`to_cgi`] except for two things that follow from the body not being in hand:
///
/// - `RequestInfo::body_len` is the client's `Content-Length`, or `0` when it sent none (a chunked
///   upload). `build_params_for` therefore emits a `CONTENT_LENGTH` exactly when the client declared
///   one, which is the honest answer — PHP's SDK builds the same value from the bytes it receives,
///   and inventing a number here would make the two disagree.
/// - `volucer_fcgi::Request::body` is empty, because the bytes are still on the socket. The worker
///   path never reads it; a CGI backend is never offered a streamed request at all (see
///   `Backend::streams_request_bodies`).
#[doc(hidden)]
pub fn to_cgi_routed_streaming(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_streaming_with(
        parts,
        routing,
        routes,
        server_port,
        remote_addr,
        declared_len,
        true,
    )
}

#[doc(hidden)]
pub fn to_cgi_streaming(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
) -> Result<volucer_fcgi::Request> {
    to_cgi_streaming_with(
        parts,
        routing,
        routes,
        server_port,
        remote_addr,
        declared_len,
        false,
    )
}

fn to_cgi_streaming_with(
    parts: &hyper::http::request::Parts,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    declared_len: Option<u64>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let len = declared_len
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0);
    build_cgi(
        parts,
        Vec::new(),
        len,
        routing,
        routes,
        server_port,
        remote_addr,
        allow_no_script,
    )
}

pub(super) fn to_cgi_with_routes(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let body_len = body.len();
    build_cgi(
        parts,
        body,
        body_len,
        routing,
        routes,
        server_port,
        remote_addr,
        allow_no_script,
    )
}

/// The shared half of every `to_cgi*`: the environment, the route, and the frame.
///
/// `body_len` is passed rather than read from `body` because the streamed case has an empty body and
/// a length the client declared — the two are genuinely separate facts, and conflating them is how a
/// streamed request would end up telling PHP it had no body.
#[allow(clippy::too_many_arguments)]
fn build_cgi(
    parts: &hyper::http::request::Parts,
    body: Vec<u8>,
    body_len: usize,
    routing: &Routing,
    routes: &[volucer_core::config::RouteConfig],
    server_port: Option<u16>,
    remote_addr: Option<&str>,
    allow_no_script: bool,
) -> Result<volucer_fcgi::Request> {
    let path = parts.uri.path();
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let query = parts.uri.query().unwrap_or("");

    // Resolved once, before building the environment, so a missing or forbidden path
    // can be told apart from a backend failure. `build_params` would report both as a
    // bad request, which is right for FastCGI and wrong for HTTP: a path that names no
    // script is a 404.
    //
    // The answer is then handed to `build_params_for`, which does not route again. Doing
    // it twice walked the path and called `is_file` on its candidates a second time on
    // every request, for a result already in hand.
    let route = match if allow_no_script {
        cgi::route_or_dispatch(path, routing)
    } else {
        cgi::route(path, routing)
    } {
        Route::NotFound => return Err(HttpError::NotFound(path.to_string())),
        Route::Forbidden => return Err(HttpError::Forbidden(path.to_string())),
        resolved => resolved,
    };

    let host = request_host(&parts.headers, &parts.uri);
    if let Route::Script { resolved: true, .. } = &route {
        check_resolved_script(routes, host, path)?;
    }
    let (server_name, server_port) = split_host(host, server_port);

    let body_len_used = body_len;
    // RFC 9110 §7.6.1's second half: names the request's own `Connection:` header says are
    // hop-local. Read before the filter, so a header the front proxy marked private does not reach
    // the backend (the upstream path applies the same rule).
    let connection_named = volucer_upstream::client::connection_named(&parts.headers);
    let mut headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| {
            !is_hop_by_hop(name.as_str()) && !connection_named.iter().any(|named| named == name)
        })
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();

    // **The authority becomes a synthetic `Host`.** `HTTP_HOST` is not something this crate can
    // omit: it is what PHP reads (`$_SERVER['HTTP_HOST']`) to build absolute URLs and to decide
    // which virtual host it is serving, and `sites`/`routes` matching below depends on the name
    // existing. An `h2` or `h3` request carries no `Host` header at all — the name is in
    // `:authority` — so without this line such a request reached the application with
    // `SERVER_NAME` set and `HTTP_HOST` absent, which is a state no HTTP/1.1 request can produce.
    //
    // Only when absent: a real `Host` is the name a proxy rewrote and outranks the authority (see
    // [`request_host`]), so it is never overwritten.
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        if let Some(authority) = parts.uri.authority() {
            headers.push(("Host".to_string(), authority.as_str().to_string()));
        }
    }

    let info = RequestInfo {
        method: parts.method.as_str().to_string(),
        uri: target.to_string(),
        query_string: query.to_string(),
        protocol: protocol_name(parts.version).to_string(),
        headers,
        remote_addr: remote_addr.map(str::to_string),
        server_name,
        server_port,
        body_len: body_len_used,
        // The scheme is not known to this translation; the dispatch path adds `HTTPS=on` from the
        // listener's TLS state with `set_https_param`.
        https: false,
    };

    let mut params = cgi::build_params_for(&info, routing, &route).map_err(map_cgi_error)?;
    // Only when this server checked the password. A client cannot write either name: its headers
    // arrive as `HTTP_*`.
    if let Some(remote) = parts.extensions.get::<RemoteUser>() {
        params.push((b"AUTH_TYPE".to_vec(), remote.auth_type.as_bytes().to_vec()));
        params.push((b"REMOTE_USER".to_vec(), remote.user.as_bytes().to_vec()));
    }
    // The client certificate the TLS handshake verified, under the variables nginx writes so an
    // application written for nginx reads the same names. A client cannot write these: its headers
    // arrive as `HTTP_*`.
    if let Some(cert) = parts
        .extensions
        .get::<volucer_worker::message::ClientCert>()
    {
        params.push((b"SSL_CLIENT_VERIFY".to_vec(), b"SUCCESS".to_vec()));
        params.push((
            b"SSL_CLIENT_S_DN".to_vec(),
            cert.subject.as_bytes().to_vec(),
        ));
        if let Some(cn) = &cert.cn {
            params.push((b"SSL_CLIENT_S_DN_CN".to_vec(), cn.as_bytes().to_vec()));
        }
    }

    Ok(volucer_fcgi::Request {
        params,
        body,
        // The front-end decides keep-alive from its own protocol, so the
        // backend is always asked to stay up.
        keep_conn: true,
        // **Never an event.** This is the FastCGI front-end's translation of an HTTP request, and a
        // FastCGI exchange has no upgraded socket behind it — a WebSocket endpoint naming this backend
        // is refused by name at validation. Stated rather than defaulted so the one place that builds a
        // `Request` without an event says why.
        websocket: None,
    })
}

/// Refuse a resolved script whose path another route owns in a spelling the OS resolves.
///
/// Canonical route matching (`select_route_indexed`) already closes percent-encoded and
/// dot-segment spellings on every platform. What remains is the filesystem itself: on Windows and
/// macOS `/Uploads/shell.php` names `uploads/shell.php`, which a static-only `/uploads` route owns
/// while the case-sensitive route table selects no route for the request — so the script resolver
/// would find the file under the static-only subtree and PHP would run it.
///
/// Only a **resolved script** is checked: a front-controller path is application input, not a file
/// the OS resolved, and refusing `/Uploads/about` would take a case-sensitive application URL away
/// from the front controller. A Windows 8.3 short name (`ADMIN~1`) cannot be mapped to its long
/// name by text, so it is refused rather than guessed at.
fn check_resolved_script(
    routes: &[volucer_core::config::RouteConfig],
    host: Option<&str>,
    request_path: &str,
) -> Result<()> {
    let case_insensitive = cfg!(any(windows, target_os = "macos"));
    if routes.is_empty() || !case_insensitive {
        return Ok(());
    }
    if cfg!(windows) && volucer_core::path::has_short_name(request_path) {
        tracing::debug!(
            path = %request_path,
            "refusing a script named by a Windows 8.3 short name: routes cannot match it"
        );
        return Err(HttpError::NotFound(request_path.to_string()));
    }
    let selected = volucer_core::config::select_route_indexed(routes, host, request_path)
        .map(|(_, index)| index);
    for spelling in volucer_core::path::os_spellings(request_path, true) {
        let other = volucer_core::config::select_route_indexed(routes, host, &spelling)
            .map(|(_, index)| index);
        if other != selected {
            tracing::debug!(
                path = %request_path,
                %spelling,
                "refusing a script: another route owns its path in a spelling the filesystem resolves"
            );
            return Err(HttpError::NotFound(request_path.to_string()));
        }
    }
    Ok(())
}

/// Split a `Host` header into a name and a port.
///
/// A `Host` without a port is the common case, and an IPv6 literal needs its
/// brackets stripped before the port can be found, so the naive `rsplit_once`
/// is not enough on its own.
///
/// `fallback_port` is `None` on a listener with no port, and the answer is then a bare name rather
/// than one with an invented number: `SERVER_PORT` becomes `80` (the CGI default, which is what an
/// application that reads it as a number already expects), while the host stays exactly as the client
/// wrote it.
pub(super) fn split_host(host: Option<&str>, fallback_port: Option<u16>) -> (String, u16) {
    let Some(host) = host else {
        return ("localhost".to_string(), fallback_port.unwrap_or(80));
    };
    let host = host.trim();
    if host.is_empty() {
        return ("localhost".to_string(), fallback_port.unwrap_or(80));
    }

    if let Some(rest) = host.strip_prefix('[') {
        // `[::1]:8080` or `[::1]`
        if let Some((address, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|port| port.parse().ok())
                .unwrap_or_else(|| fallback_port.unwrap_or(80));
            return (address.to_string(), port);
        }
        return (host.to_string(), fallback_port.unwrap_or(80));
    }

    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => (
            name.to_string(),
            port.parse().unwrap_or_else(|_| fallback_port.unwrap_or(80)),
        ),
        _ => (host.to_string(), fallback_port.unwrap_or(80)),
    }
}

/// The CGI name for an HTTP version.
pub(super) fn protocol_name(version: hyper::Version) -> &'static str {
    match version {
        hyper::Version::HTTP_09 => "HTTP/0.9",
        hyper::Version::HTTP_10 => "HTTP/1.0",
        hyper::Version::HTTP_2 => "HTTP/2.0",
        hyper::Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

/// Headers that belong to one hop and must not be forwarded.
///
/// One list for both backend kinds: `volucer-upstream`'s, which includes `Proxy-Authenticate` and
/// `Proxy-Authorization`. `Host` is deliberately absent: it becomes `HTTP_HOST`, which is what PHP
/// reads and what the route table matches on. `Content-Type` is absent too — it becomes
/// `CONTENT_TYPE`, which `build_params` does.
pub(super) fn is_hop_by_hop(name: &str) -> bool {
    volucer_upstream::client::is_hop_by_hop(name)
}
