//! The checks a name or a table is held to.
//!
//! Each is called from more than one table — a route from `[server.routes]` and from a site's own, a
//! metric name from the table and from the prefix it is prepended to — which is why they are free
//! functions here rather than a method on one owner.

use super::*;

/// Whether `name` is a header name `hyper` will accept.
///
/// An RFC 9110 `token`: no spaces, no colons, no control characters, no non-ASCII. Checked here
/// because `hyper` accepts a bad name at construction of a `HeaderName` only via `from_bytes`, which
/// returns an error — and a caller that ignored it would silently never read or write the header.
pub(super) fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Whether `prefix` may be prepended to the metrics this server provides.
///
/// A Prometheus metric name is `[a-zA-Z_:][a-zA-Z0-9_:]*`, so a *prefix* must be a (possibly empty)
/// run of those characters that is also a valid start — which means it may not begin with a digit.
/// Colons are deliberately not offered: they are reserved for recording rules, and a deployment
/// that used one would find its metrics rewritten out from under it by whatever rule happened to
/// match. An empty prefix is legal and means "no prefix", which is what an absent key already means
/// — so the two spellings agree rather than one being an error.
pub(super) fn is_metric_name_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `name` may be a metric name.
///
/// Prometheus's rule is `[a-zA-Z_:][a-zA-Z0-9_:]*`, but **colons are refused here** even though the
/// prefix rule above already refuses them, and the reason is different enough to say: a colon is
/// reserved for recording rules, and a metric an application declares is the last thing that should
/// be rewritten out from under it by whatever rule happened to match. The server's own names do not
/// use one either, so nothing in this process needs the character.
///
/// Distinct from [`is_metric_name_prefix`] rather than a reuse: a prefix may be empty, and a name may
/// not. Sharing one predicate would either accept an empty name or reject an absent prefix.
pub(super) fn is_metric_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a byte may appear in an HTTP header name, per RFC 9110's `token`.
///
/// A local predicate rather than a dependency: `telemetry.headers` is validated before any header
/// type exists, because `volucer-core` is the leaf crate and cannot name `hyper`'s `HeaderName`. The
/// check is the `token` production — the characters an unquoted field name is made of — which is
/// exactly what would reject a key an operator copy-pasted from a vendor's documentation with a
/// space or a colon in it.
pub(super) const fn is_header_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Whether `name` is a shape a certificate can be verified against.
///
/// Deliberately stricter than DNS allows: no leading or trailing dot, no empty label, and no
/// characters outside letters, digits, `-` and `_`. A name that is *more* permissive than this
/// would be accepted here and then fail rustls' own `ServerName` parse at startup, which reports
/// the failure from a place that cannot say which key it came from.
pub(super) fn is_dns_name(name: &str) -> bool {
    // A single trailing dot is a valid absolute name in DNS but rustls' `ServerName` refuses it,
    // and a certificate's SAN never carries it either, so refusing it here says so once.
    if name.is_empty() || name.len() > 253 || name.ends_with('.') || name.starts_with('.') {
        return false;
    }
    name.split('.').all(|label| {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        // A label may not begin or end with a hyphen — DNS's own rule, and the reason a bare `-`
        // is not a host name. Enforced rather than left to `ServerName`, so the error names the
        // key it came from.
        let mut bytes = label.bytes();
        let first = bytes.next().expect("a non-empty label has a first byte");
        let last = label.as_bytes()[label.len() - 1];
        let edge = |b: u8| b.is_ascii_alphanumeric();
        if !edge(first) || !edge(last) {
            return false;
        }
        bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Validate one route, whichever table it came from.
///
/// `where_` is the table's name as a reader would write it (`routes` or
/// `sites.<name>.routes`), so a message names the entry that owns the mistake
/// rather than an index into something the reader cannot see.
pub(super) fn validate_route(
    route: &RouteConfig,
    where_: &str,
    index: usize,
    backends: &BTreeMap<String, BackendConfig>,
) -> Result<()> {
    // A route that can reach a backend without naming one would have to fall back to the
    // site's `default_backend`, which is a different table's setting — so it is refused at the
    // route that omitted it rather than resolved somewhere the operator did not look. Only
    // `static` may leave it out, because it never dispatches.
    let backend = match (route.policy, &route.backend) {
        // A redirect reaches no backend, so naming one is a line the deployment believes does
        // something. Refused rather than ignored: a route that both redirects and dispatches would
        // have to pick, and picking silently is how a migration sends half its traffic to a page it
        // meant to retire.
        (_, Some(_)) if route.redirect.is_some() => {
            return Err(Error::Config(format!(
            "{where_}[{index}] has both `redirect` and `backend`. A redirect answers the request \
                 itself and never dispatches, so `backend` would do nothing; remove one of them"
        )))
        }
        (_, _) if route.redirect.is_some() => None,
        (RoutePolicy::Static, None) => None,
        (_, Some(name)) => Some(name),
        (policy, None) => {
            return Err(Error::Config(format!(
                "{where_}[{index}].backend is required for policy {:?}: a route that can reach \
                 a backend must name the one it reaches; only policy \"static\" may omit it",
                policy.as_str()
            )))
        }
    };

    // A redirect makes `policy` inert for the same reason it makes `backend` inert: the request is
    // answered before either layer is consulted. Refused rather than ignored, so a route cannot
    // appear to state two things and honour one.
    if route.redirect.is_some() && route.policy != RoutePolicy::default() {
        return Err(Error::Config(format!(
            "{where_}[{index}] has both `redirect` and policy {:?}. A redirect answers before the \
             static layer and the backend are consulted, so the policy would do nothing; remove it",
            route.policy.as_str()
        )));
    }

    if let Some(redirect) = &route.redirect {
        validate_redirect(redirect, where_, index, route)?;
    }

    if let Some(name) = backend {
        if !backends.contains_key(name) {
            return Err(Error::Config(format!(
                "{where_}[{index}].backend {name:?} does not match any configured backend"
            )));
        }
    }
    validate_strip_prefix(
        route,
        where_,
        index,
        backend.and_then(|name| backends.get(name)),
    )?;
    if route.path_prefix.is_none() && route.path_suffix.is_none() && route.host.is_none() {
        return Err(Error::Config(format!(
            "{where_}[{index}] has no path_prefix, path_suffix or host, so it would match every \
             request; set default_backend instead"
        )));
    }
    if let Some(prefix) = &route.path_prefix {
        if !prefix.starts_with('/') {
            return Err(Error::Config(format!(
                "{where_}[{index}].path_prefix {prefix:?} must start with '/'"
            )));
        }
        validate_route_pattern(prefix, "path_prefix", where_, index)?;
    }
    if let Some(suffix) = &route.path_suffix {
        // A suffix that does not start with `.` or `/` matches far more than it
        // looks like it does — `"php"` matches `/notphp` — so it is refused rather
        // than left to be discovered as a routing surprise.
        if !(suffix.starts_with('.') || suffix.starts_with('/')) {
            return Err(Error::Config(format!(
                "{where_}[{index}].path_suffix {suffix:?} must start with '.' or '/', so that it \
                 cannot match an unrelated path by accident"
            )));
        }
        validate_route_pattern(suffix, "path_suffix", where_, index)?;
    }
    if let Some(host) = &route.host {
        validate_host_pattern(host, &format!("{where_}[{index}].host"))?;
    }
    if let Some(root) = &route.root {
        validate_route_root(root, where_, index, route)?;
    }
    if route.directory_listing.is_some() {
        if route.redirect.is_some() {
            return Err(Error::Config(format!(
                "{where_}[{index}] has both `directory_listing` and `redirect`. A redirect answers \
                 the request itself and never serves a file, so `directory_listing` would do \
                 nothing; remove one of them"
            )));
        }
        if route.policy == RoutePolicy::Backend {
            return Err(Error::Config(format!(
                "{where_}[{index}] has both `directory_listing` and policy \"backend\". The static \
                 layer is not consulted for a backend-only route, so `directory_listing` would do \
                 nothing; remove the policy, or the key"
            )));
        }
    }
    // A limit on this route. Built here so a `rate = 0` is a startup message naming the entry rather
    // than a limit that silently throttles nobody - or everybody.
    if let Some(limit) = &route.rate_limit {
        limit
            .policy(&format!("{where_}[{index}].rate_limit"))
            .map_err(Error::Config)?;
    }
    Ok(())
}

/// Validate a route's `path_prefix` or `path_suffix` as a canonical path fragment.
///
/// Routes match the **canonical** request path — percent-decoded, dot segments and separators
/// resolved, trailing dots and spaces trimmed — so a pattern written with `%`, a query, a fragment,
/// a backslash, a `.`/`..` segment, an empty segment or a trailing dot or space could never match.
/// Refused at `check` rather than left as a route that silently selects nothing.
fn validate_route_pattern(value: &str, key: &str, where_: &str, index: usize) -> Result<()> {
    let non_canonical = value.contains(['%', '?', '#', '\\', '\0'])
        || value.contains("//")
        || value
            .split('/')
            .any(|part| part == "." || part == ".." || part.ends_with(['.', ' ']));
    if non_canonical {
        return Err(Error::Config(format!(
            "{where_}[{index}].{key} {value:?} is not a canonical path. Routes match the decoded, \
             dot-resolved request path, so `%`, `?`, `#`, `\\`, `.`/`..` or empty segments, and \
             segments ending in a dot or a space can never match; write the decoded form"
        )));
    }
    Ok(())
}

/// A route's identity for a message, in the terms an operator reads its own file in.
///
/// Used where an index alone would be ambiguous: a site's own routes and the `[server]` routes are
/// two lists, so "routes[2]" could be either. The prefix and host are what the operator wrote on the
/// line, so quoting them reaches the line faster than counting does.
pub(super) fn route_label(route: &RouteConfig) -> String {
    let mut parts = Vec::new();
    if let Some(prefix) = &route.path_prefix {
        parts.push(format!("path_prefix = {prefix:?}"));
    }
    if let Some(suffix) = &route.path_suffix {
        parts.push(format!("path_suffix = {suffix:?}"));
    }
    if let Some(host) = &route.host {
        parts.push(format!("host = {host:?}"));
    }
    if parts.is_empty() {
        "no matcher".to_string()
    } else {
        parts.join(", ")
    }
}

/// Check a route's `strip_prefix`.
///
/// Four refusals, and each is a way the key would otherwise be accepted and do nothing — or do
/// something the operator cannot explain:
///
/// - **No `path_prefix`.** There is nothing to strip, so the line states an intention this server
///   cannot carry out.
/// - **A `static` route.** The static layer resolves a file under the document root *before* a
///   backend is consulted, so the path it serves is the path the client asked for; stripping would
///   apply to a request that never reaches a backend.
/// - **A redirect.** It answers before any layer, so there is no path to forward.
/// - **A backend that resolves scripts.** A `spawn_cgi` or `external` backend turns the path into a
///   `SCRIPT_FILENAME` through the document root, so a stripped prefix would stat a file that is not
///   the one the client named — a 404 with no visible cause, or worse, a different script.
fn validate_strip_prefix(
    route: &RouteConfig,
    where_: &str,
    index: usize,
    backend: Option<&BackendConfig>,
) -> Result<()> {
    if !route.strip_prefix {
        return Ok(());
    }
    if route.path_prefix.is_none() {
        return Err(Error::Config(format!(
            "{where_}[{index}] sets `strip_prefix` with no `path_prefix`, so there is nothing to \
             strip; add the prefix this route is mounted at, or remove the key"
        )));
    }
    if route.redirect.is_some() {
        return Err(Error::Config(format!(
            "{where_}[{index}] sets `strip_prefix` beside a `redirect`. A redirect answers the \
             request itself and forwards no path, so `strip_prefix` would do nothing; remove it"
        )));
    }
    if route.policy == RoutePolicy::Static {
        return Err(Error::Config(format!(
            "{where_}[{index}] sets `strip_prefix` with policy \"static\", which serves files from \
             the document root and consults no backend — so the path is never rewritten. Remove the \
             key, or route to a backend"
        )));
    }
    if let Some(backend) = backend {
        // A backend that *cannot be resolved* is the other check's business; this asks only about
        // the ones that exist, so one mistake does not produce two messages.
        if backend.interprets_path() {
            return Err(Error::Config(format!(
                "{where_}[{index}] sets `strip_prefix` on a route to a `{}` backend, which resolves \
                 the path to a script under the document root — a stripped prefix would look for a \
                 file the client did not name. `strip_prefix` is for a backend that reads the path as \
                 a URL: `worker`, `attach` or `upstream`",
                backend.kind()
            )));
        }
    }
    Ok(())
}

/// Remove a route's `path_prefix` from a request path, or hand it back unchanged.
///
/// `path` is a path with an optional query (`/analytics/api/send?x=1`), which is the shape both
/// front-ends have: the HTTP one builds it from `Uri::path_and_query`, and the FastCGI one reads
/// `REQUEST_URI` verbatim. The query is preserved and never touched — a prefix has no query in it,
/// so splitting on `?` first is what keeps a path that merely *looks* like it contains one correct.
///
/// Returns `None` when there is nothing to change, which is the common case: a route without
/// `strip_prefix`, or a path that does not actually start with the prefix. Callers treat that as
/// "leave the request alone" rather than "set an empty path".
///
/// # The three shapes, all pinned by tests
///
/// - `/analytics/api/send` with prefix `/analytics` becomes `/api/send`.
/// - `/analytics` alone becomes `/` — **never the empty string**, because a request line with no
///   target is not a request any origin accepts, and an application that mounts `/` expects `/`.
/// - `/analyticsX/y` is left alone. The match is on a *segment* boundary: a stripped prefix that
///   ended mid-segment would turn `/analyticsX/y` into `X/y`, which is neither what the client asked
///   for nor what the operator meant. The routing match has already accepted the request by prefix
///   alone, so this is the one place that can insist on the boundary.
pub fn strip_route_prefix(path: &str, prefix: Option<&str>) -> Option<String> {
    let prefix = prefix?;
    // The prefix is validated at startup to start with `/` and not to end with one, but a trailing
    // slash written by hand would otherwise strip `/analytics/` from `/analytics/api` only by luck.
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return None;
    }

    // **The canonical path is what was matched**, so it is what is stripped: `/%61nalytics/api`
    // matched the `/analytics` route, and the backend must receive `/api` rather than the encoded
    // prefix the operator asked to remove. The remainder is re-encoded so it is a valid request
    // target. The query is the client's and is preserved verbatim.
    let canonical = crate::path::canonical_path(path);
    let rest = match canonical.strip_prefix(prefix) {
        Some("") => "/",
        Some(rest) if rest.starts_with('/') => rest,
        _ => return None,
    };

    let mut out = crate::path::percent_encode_path(rest);
    if let Some((_, query)) = path.split_once('?') {
        out.push('?');
        out.push_str(query);
    }
    Some(out)
}

/// Validate a route's `root`.
///
/// Four failures, all of them things that would otherwise be discovered as a request-time 404 from a
/// layer the operator believed was configured:
///
/// - **A relative path.** It would have to resolve against the configuration file's directory, and the
///   site table that builds the static layer has no such directory — so the only honest answer is to
///   require the absolute path an operator can check with `ls`.
/// - **A path that is not there, or is not a directory.** Refused by name rather than skipped: a skipped
///   root is a feature that silently 404s.
/// - **No `path_prefix`.** A root is a mount *at* a prefix: the prefix is what is stripped before the
///   path is joined, so a root without one has no mount point. The request path would silently resolve
///   against the site's root instead, which is the "looks configured, does nothing" shape.
/// - **A route that never serves a file.** `policy = "backend"` (or a redirect) means the static layer is
///   not consulted for this subtree, so the root would do nothing.
fn validate_route_root(
    root: &std::path::Path,
    where_: &str,
    index: usize,
    route: &RouteConfig,
) -> Result<()> {
    if !root.is_absolute() {
        return Err(Error::Config(format!(
            "{where_}[{index}].root is {}, which is not an absolute path. A relative root would have \
             to resolve against the configuration file's directory, which this table does not have; \
             write the directory an operator can check, e.g. \"/srv/files\"",
            root.display()
        )));
    }
    if route.path_prefix.is_none() {
        return Err(Error::Config(format!(
            "{where_}[{index}] states `root` without a `path_prefix`, so there is no point at which to \
             mount it: the prefix is what the root replaces. Add the `path_prefix` this directory is \
             served at, e.g. \"/downloads\""
        )));
    }
    if !root.is_dir() {
        return Err(Error::Config(format!(
            "{where_}[{index}].root is {}, which is not a directory. Refused rather than skipped: a \
             root that is not there is a feature that silently 404s",
            root.display()
        )));
    }
    if route.redirect.is_some() {
        return Err(Error::Config(format!(
            "{where_}[{index}] has both `root` and `redirect`. A redirect answers the request itself and \
             never serves a file, so `root` would do nothing; remove one of them"
        )));
    }
    if route.policy == RoutePolicy::Backend {
        return Err(Error::Config(format!(
            "{where_}[{index}] has both `root` and policy \"backend\". The static layer is not \
             consulted for a backend-only route, so `root` would do nothing; remove the policy, or \
             the root"
        )));
    }
    Ok(())
}

/// Validate a route's `redirect` table.
///
/// The three things that can be wrong are all things a client cannot recover from, which is why none
/// of them is left to request time:
///
/// - **A status `Location` cannot express.** Only `301`, `302`, `303`, `307` and `308` are
///   redirections; `300`, `304` and `305` live in the 3xx range and mean something else, and a
///   `200` in a `redirect` is a route that would answer successfully and never redirect.
/// - **A `to` that is neither an absolute `http`/`https` URL nor a path.** A `Location` of
///   `example.com/x` is read as a *relative* path by every client, so it silently resolves to
///   `/example.com/x` on the deploying host — a redirect to nothing, discovered in production.
/// - **A `{path}` that leads back to the path it was given.** `path_prefix = "/app"` with
///   `to = "/app{path}"` is an infinite loop that a browser hides from the operator and a scraper
///   follows for ever.
fn validate_redirect(
    redirect: &RedirectConfig,
    where_: &str,
    index: usize,
    route: &RouteConfig,
) -> Result<()> {
    const STATUSES: [u16; 5] = [301, 302, 303, 307, 308];
    if !STATUSES.contains(&redirect.status) {
        return Err(Error::Config(format!(
            "{where_}[{index}].redirect.status is {}, which is not a redirection. Use one of 301 \
             (permanent), 302 (found), 303 (see other, and the method becomes GET), 307 or 308 \
             (temporary or permanent, and the method is preserved)",
            redirect.status
        )));
    }

    let to = redirect.to.trim();
    if to.is_empty() {
        return Err(Error::Config(format!(
            "{where_}[{index}].redirect.to is empty; name a path or an absolute URL"
        )));
    }

    // Three shapes are allowed: an absolute `http`/`https` URL, a root-relative path, and a relative
    // target that begins with `{path}` — the last of which is how `"{path}"` alone and
    // `"https://new.example{path}"` both work.
    let absolute = to.starts_with("http://") || to.starts_with("https://");
    let root_relative = to.starts_with('/');
    if !absolute && !root_relative {
        return Err(Error::Config(format!(
            "{where_}[{index}].redirect.to is {to:?}, which is neither an absolute http(s) URL nor \
             a path beginning with '/'. A client reads a bare host as a relative path, so it would \
             resolve to this deployment's own host"
        )));
    }

    // A control character in a header value is a response-splitting attempt; a client would never
    // have sent one and an operator cannot have meant one.
    if to.chars().any(|ch| ch.is_control()) {
        return Err(Error::Config(format!(
            "{where_}[{index}].redirect.to contains a control character, which cannot appear in a \
             Location header"
        )));
    }

    // The loop check. A redirect loops when the `Location` it produces for a request under its own
    // prefix is a request the *same route* matches — which for a target made of the prefix and then a
    // token that re-adds it is every request.
    //
    // The check is deliberately about the *route's own pattern* rather than about the whole table: a
    // redirect to a different route's subtree is a legitimate migration, and only sending a client
    // back to the pattern it just matched is provably a loop.
    //
    // It no longer refuses `prefix + {path}` as "the path it asked for", because it is not: `/old{path}`
    // sends `/old/x` to `/old/old/x`, which grows rather than repeats. That was a real loop for a
    // scraper and is still refused — `{path}` re-adds the prefix, so the target is under it — but the
    // message now says what happens instead of describing a self-loop that does not occur.
    if let Some(prefix) = &route.path_prefix {
        if to.contains("{rest}") && !to.is_empty() {
            // `{rest}` *removes* the prefix, so the only way it can loop is a target that puts the
            // prefix straight back: `/old` → `/old{rest}` is a fixed point, because `{rest}` of a path
            // under `/old` is exactly what the template prepends.
            if let Some(tail) = to.strip_prefix(prefix.as_str()) {
                if tail.starts_with("{rest}") {
                    return Err(Error::Config(format!(
                        "{where_}[{index}].redirect.to is {to:?}, which removes the prefix {prefix:?} \
                         with {{rest}} and then puts it back: every request under it would be \
                         redirected to itself for ever. Change the target, or use {{path}} if the \
                         prefix is meant to be kept"
                    )));
                }
            }
        }
        if to.contains("{path}") {
            // `{path}` starts with `prefix`, so a target that begins with the prefix lands under it:
            // `/old{path}` maps `/old/x` to `/old/old/x`, which the same route matches again. Not a
            // fixed point but a loop all the same, and one no client will break out of.
            if let Some(tail) = to.strip_prefix(prefix.as_str()) {
                if tail.starts_with("{path}") {
                    return Err(Error::Config(format!(
                        "{where_}[{index}].redirect.to is {to:?}, which keeps the prefix {prefix:?} \
                         inside the path {{path}} and prepends it again: every request would be \
                         redirected to a path this route matches, for ever. Use {{rest}} to drop the \
                         prefix, or name a target outside {prefix:?}"
                    )));
                }
            }
        }
        // The same loop with a constant target: every matched path redirects to `to`, and if `to` is
        // itself under `prefix` then the redirect lands on this route again.
        if redirect.is_constant() {
            let target_path = to.trim_end_matches('/');
            let prefix_path = prefix.trim_end_matches('/');
            if target_path == prefix_path || target_path.starts_with(&format!("{prefix_path}/")) {
                return Err(Error::Config(format!(
                    "{where_}[{index}].redirect.to is {to:?}, which is itself under the route's own \
                     path_prefix {prefix:?}: the redirect would land on this route again and never \
                     reach a page"
                )));
            }
        }
    }

    // `{rest}` is "the request path after this route's prefix", so a route with no prefix has nothing
    // to subtract. Refused rather than expanded to the whole path, which would look like it worked.
    if to.contains("{rest}") && route.path_prefix.is_none() {
        return Err(Error::Config(format!(
            "{where_}[{index}].redirect.to names {{rest}}, but the route states no path_prefix to \
             remove it from; add a path_prefix, or use {{path}} for the whole path"
        )));
    }

    Ok(())
}

/// Validate a host pattern, as `*.example.com` or a bare name.
pub(super) fn validate_host_pattern(pattern: &str, where_: &str) -> Result<()> {
    if pattern.is_empty() {
        return Err(Error::Config(format!(
            "{where_} is empty; name a host, or remove the route"
        )));
    }
    // The port is not part of the pattern: a `Host` header carries one, but the
    // name a site or route claims does not, and accepting one would make
    // `a.test:8080` and `a.test` two different sites that look the same.
    let name = pattern.strip_prefix("*.").unwrap_or(pattern);
    if name.is_empty() || name.contains(':') || name.contains('/') {
        return Err(Error::Config(format!(
            "{where_} {pattern:?} must be a bare host name without a port, optionally with a \
             leading \"*.\""
        )));
    }
    // `*.` must leave at least one label, or the wildcard claims the whole of a
    // top-level domain.
    if pattern.starts_with("*.") && !name.contains('.') {
        return Err(Error::Config(format!(
            "{where_} {pattern:?} would match every host under {name:?}; a wildcard needs at \
             least two labels after it, e.g. \"*.example.com\""
        )));
    }
    Ok(())
}

/// Validate a front controller, as a relative path below the document root.
pub(super) fn validate_front_controller(controller: &FrontController, where_: &str) -> Result<()> {
    let front = match controller {
        // `false` means "only real files", which is what the key being absent
        // already means in a site table — so it is redundant but not wrong, and
        // saying it explicitly is how a reader checks the deployment's intent.
        FrontController::FilesOnly(false) => return Ok(()),
        // `true` is not a path and has no sensible reading: it would have to mean
        // some particular script, and guessing which one is exactly the ambiguity
        // the empty-string rule exists to avoid.
        FrontController::FilesOnly(true) => {
            return Err(Error::Config(format!(
                "{where_} = true is not a path; name the script, e.g. \"index.php\", or write \
                 `false` to serve only real files"
            )))
        }
        FrontController::Path(path) => path.as_str(),
    };
    if front.trim().is_empty() {
        return Err(Error::Config(format!(
            "{where_} is empty; write `false` to serve only real files, or name a script"
        )));
    }
    let front = front.trim_start();
    if front.starts_with('/')
        || front.contains('\\')
        || Path::new(front).components().any(|part| {
            !matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(Error::Config(format!(
            "{where_} must be a relative path below the document root, e.g. \"index.php\" or \
             \"public/index.php\" — an absolute path, a `..` component or a backslash would \
             escape it, and `false` means \"only real files\""
        )));
    }
    Ok(())
}

/// Validate the resolvable parts of a static-file setting.
///
/// The flat `forbid`/`allow`/`skip` keys are folded into a *copy* of the `extensions` table here,
/// which is what makes "written in two places" a startup error. The copy is discarded: resolution
/// reads both spellings through [`StaticConfig::extension_policy`], so a validation that must not
/// mutate the parsed configuration still leaves one code path answering the question.
pub(super) fn validate_statics(statics: &StaticConfig, where_: &str) -> Result<()> {
    if statics.cache_control.trim().is_empty() {
        return Err(Error::Config(format!(
            "{where_}.cache_control is empty; set a value or remove the key"
        )));
    }
    if statics.max_multirange.is_zero() {
        return Err(Error::Config(format!(
            "{where_}.max_multirange is zero, which refuses every multi-range request; \
             set a value or remove the key"
        )));
    }
    statics.validate_extensions(where_)?;
    super::static_files::validate_mime_types(&statics.mime_types, where_)
}

impl StaticConfig {
    /// Validate the extension lists wherever they were written.
    ///
    /// Two rules, and both must be enforced here rather than at request time: a list that names a
    /// path is a typo, and `deny` beside `only` is a self-contradicting definition. The second is
    /// checked on the table as *written*, because after inheritance a site's `skip` can land beside
    /// a `deny` it inherited — which is legal and must stay legal.
    pub(crate) fn validate_extensions(&self, where_: &str) -> Result<()> {
        let mut written = self.extensions.clone();
        written.fold_legacy(
            self.forbid.as_ref(),
            self.allow.as_ref(),
            self.skip.as_ref(),
            where_,
        )?;

        let table = format!("{where_}.extensions");
        let deny = written
            .deny_list()
            .map(|list| crate::extensions::Extensions::from_config(list, &format!("{table}.deny")))
            .transpose()?
            .unwrap_or_default();
        let skip = written
            .skip
            .as_ref()
            .map(|list| crate::extensions::Extensions::from_config(list, &format!("{table}.skip")))
            .transpose()?
            .unwrap_or_default();
        let only = written
            .only
            .as_ref()
            .map(|list| crate::extensions::Extensions::from_config(list, &format!("{table}.only")))
            .transpose()?;

        crate::extensions::ExtensionPolicy { deny, skip, only }.validate(&table)
    }
}
