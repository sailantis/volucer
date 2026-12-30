//! `strip_prefix` on a route: the rewrite itself, and the four things it refuses.
//!
//! The rewrite is a pure function so the shapes can be pinned here rather than through a listener,
//! and the shapes matter: an off-by-one at the segment boundary turns `/analyticsX` into `X`, which
//! is a path no origin can route and no operator would think to look for.

use super::*;

fn config(text: &str) -> Config {
    Config::from_toml(text).expect("the TOML parses")
}

/// A configuration with one route to the named backend kind.
fn one_route(kind: &str) -> String {
    let backend = match kind {
        "worker" => "kind = \"worker\"\ncommand = \"php worker.php\"\nworkers = 1",
        "upstream" => "kind = \"upstream\"\norigin = \"http://127.0.0.1:3000\"",
        "external" => "kind = \"external\"\nsocket = \"127.0.0.1:9000\"",
        _ => panic!("the test names a kind this fixture knows"),
    };
    format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[[server.routes]]
path_prefix = "/analytics"
backend = "app"
strip_prefix = true
[backends.app]
{backend}
"#
    )
}

#[test]
fn the_prefix_is_removed_and_the_query_is_kept() {
    let strip = |path: &str| strip_route_prefix(path, Some("/analytics"));
    assert_eq!(strip("/analytics/api/send").as_deref(), Some("/api/send"));
    assert_eq!(
        strip("/analytics/api/send?x=1").as_deref(),
        Some("/api/send?x=1"),
        "a query belongs to the path the client asked for, not to the prefix"
    );
    // The prefix alone is the root, never the empty string: an origin cannot route `""`, and one
    // that mounts `/` expects `/`.
    assert_eq!(strip("/analytics").as_deref(), Some("/"));
    assert_eq!(strip("/analytics?x=1").as_deref(), Some("/?x=1"));
}

#[test]
fn a_prefix_that_would_end_mid_segment_is_not_a_match() {
    // The routing match accepted the request on a prefix alone; this is the one place that can
    // insist on a segment boundary. Without it `/analyticsX/y` becomes `X/y`.
    let strip = |path: &str| strip_route_prefix(path, Some("/analytics"));
    assert_eq!(strip("/analyticsX/y"), None);
    assert_eq!(strip("/other/y"), None);
    assert_eq!(strip("/"), None);
}

#[test]
fn a_trailing_slash_on_the_prefix_does_not_change_the_answer() {
    // `path_prefix = "/analytics/"` is not the documented spelling, but it strips by luck rather
    // than by rule if the trailing slash is not trimmed: `/analytics/api` would keep a leading `/`
    // that the operator did not mean to keep.
    assert_eq!(
        strip_route_prefix("/analytics/api", Some("/analytics/")).as_deref(),
        Some("/api")
    );
    assert_eq!(
        strip_route_prefix("/analytics", Some("/analytics/")).as_deref(),
        Some("/")
    );
}

#[test]
fn an_encoded_path_is_stripped_through_its_canonical_form() {
    // The route matched the canonical path, so the prefix is stripped from that same path and the
    // remainder is re-encoded for the backend — never the encoded prefix the operator asked to
    // remove.
    let strip = |path: &str| strip_route_prefix(path, Some("/analytics"));
    assert_eq!(strip("/%61nalytics/api/send").as_deref(), Some("/api/send"));
    assert_eq!(
        strip("/analytics/api%20send?x=1").as_deref(),
        Some("/api%20send?x=1")
    );
    assert_eq!(strip("/analytics/a/../b").as_deref(), Some("/b"));
    assert_eq!(strip("/analytics%2fapi").as_deref(), Some("/api"));
}

#[test]
fn a_route_without_the_key_or_without_a_prefix_changes_nothing() {
    assert_eq!(strip_route_prefix("/a/b", None), None);
    assert_eq!(
        strip_route_prefix("/a/b", Some("")),
        None,
        "an empty prefix would strip nothing and match everything"
    );
}

#[test]
fn a_worker_and_an_upstream_may_strip_and_a_script_resolver_may_not() {
    // The rule is about who reads the path. A worker and an upstream read it as a URL and do their
    // own routing; a CGI backend turns it into a `SCRIPT_FILENAME` through the document root, so a
    // stripped prefix would look for a file the client never named.
    for kind in ["worker", "upstream"] {
        config(&one_route(kind))
            .validate()
            .unwrap_or_else(|err| panic!("a {kind} backend may strip: {err}"));
    }

    let err = config(&one_route("external"))
        .validate()
        .expect_err("a script-resolving backend must refuse the key");
    let text = err.to_string();
    assert!(
        text.contains("resolves the path to a script") && text.contains("strip_prefix"),
        "the error must say why and name the key: {text}"
    );
}

#[test]
fn the_key_without_a_prefix_is_refused() {
    // Nothing to strip, so the line states an intention this server cannot carry out — and it is
    // accepted silently by a matcher that only looks at the *backend* half of the rule.
    let text = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[[server.routes]]
host = "example.test"
backend = "app"
strip_prefix = true
[backends.app]
kind = "worker"
command = "php worker.php"
workers = 1
"#;
    let err = config(text).validate().expect_err("a prefix is required");
    assert!(
        err.to_string().contains("nothing to strip"),
        "the error must say what is missing: {err}"
    );
}

#[test]
fn a_static_route_or_a_redirect_may_not_strip() {
    // A static route serves files under the document root before any backend is consulted, and a
    // redirect answers before either. In both cases the path is never rewritten, so the key would
    // be a line the deployment believes does something.
    let static_route = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = "/srv/app"
[[server.routes]]
path_prefix = "/files"
policy = "static"
strip_prefix = true
[backends.app]
kind = "worker"
command = "php worker.php"
workers = 1
"#;
    let err = config(static_route)
        .validate()
        .expect_err("policy static must refuse it");
    assert!(
        err.to_string().contains("policy \"static\""),
        "the error must name the policy: {err}"
    );

    let redirect = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[[server.routes]]
path_prefix = "/old"
strip_prefix = true
redirect = { status = 301, to = "/new{path}" }
[backends.app]
kind = "worker"
command = "php worker.php"
workers = 1
"#;
    let err = config(redirect)
        .validate()
        .expect_err("a redirect must refuse it");
    assert!(
        err.to_string().contains("forwards no path"),
        "the error must say a redirect forwards nothing: {err}"
    );
}
