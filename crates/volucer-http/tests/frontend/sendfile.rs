//! `X-Sendfile` and the access list.
//!
//! Both are refusals that have to happen in the right order and name the right reason: a sendfile
//! outside the allow-list is a `403` rather than a `404`, and the access list is checked before the
//! rate limit so a denied address does not spend a token. `a_denied_grpc_call_...` pins the half
//! that would otherwise regress silently, because a gRPC client reads a status code and not a 403.

use std::path::PathBuf;
use std::sync::Arc;

use volucer_fcgi::Routing;
use volucer_http::HttpLimits;
use volucer_server::Dispatcher;

use crate::harness::*;

/// A directory under the temp root with one file in it, returned with the file's path.
fn sendfile_root(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("volucer-sendfile-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the root");
    let file = dir.join("report.bin");
    std::fs::write(&file, b"the file the backend named").expect("write the file");
    (dir, file)
}

#[test]
fn an_allowed_sendfile_serves_the_file_with_ranges_and_validators() {
    // The whole point: the body is a file, so it gets everything the static layer already does —
    // `ETag`, `Accept-Ranges`, `Content-Length`, and a conditional request that answers 304 without
    // a byte. A feature that sent the bytes with no validators would be *almost* this, and the
    // difference is what a 1 GB download actually needs.
    let (root, file) = sendfile_root("allowed");
    let response: &'static str = Box::leak(
        format!(
            "Status: 200 OK\r\nContent-Type: application/octet-stream\r\nX-Sendfile: {}\r\n\r\n",
            file.display()
        )
        .into_boxed_str(),
    );

    let Some(server) = sendfile_server(response, Some(vec![root.clone()])) else {
        return;
    };

    let served = get(&server.address, "/download");
    assert_eq!(served.status, 200, "{served:?}");
    assert_eq!(
        served.body, b"the file the backend named",
        "the body must be the file's bytes, not the backend's"
    );
    let header = |name: &str| {
        served
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert!(
        header("etag").is_some(),
        "a file gets a validator: {served:?}"
    );
    assert_eq!(header("accept-ranges").as_deref(), Some("bytes"));
    assert!(
        !header("x-sendfile").is_some_and(|v| !v.is_empty()),
        "the header must never reach the client: {served:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_sendfile_outside_the_allow_list_is_a_403_and_not_the_file() {
    // The security test. The path exists and is readable by this process; the only thing refusing it
    // is the allow-list. Without this assertion the feature is an arbitrary-file-read primitive.
    let (root, _) = sendfile_root("allowed-only");
    let (other, secret) = sendfile_root("outside");
    let response: &'static str = Box::leak(
        format!(
            "Status: 200 OK\r\nContent-Type: application/octet-stream\r\nX-Sendfile: {}\r\n\r\n",
            secret.display()
        )
        .into_boxed_str(),
    );

    let Some(server) = sendfile_server(response, Some(vec![root.clone()])) else {
        return;
    };

    let refused = get(&server.address, "/download");
    assert_eq!(
        refused.status, 403,
        "a path outside every root must be refused: {refused:?}"
    );
    assert!(
        !String::from_utf8_lossy(&refused.body).contains("outside"),
        "the reason belongs in the log, not in the response: {refused:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn an_unconfigured_sendfile_is_refused_rather_than_ignored() {
    // The header must not be published even when the feature is off: a filesystem path in a client's
    // address bar is a disclosure, and an application that believed a proxy in front would honour it
    // would otherwise leak the path it meant to keep internal. Refused rather than "ignored" because
    // a silently dropped header plus the backend's own empty body is a 200 with no content, which is
    // a far worse failure to debug.
    let (root, file) = sendfile_root("unconfigured");
    let response: &'static str = Box::leak(
        format!(
            "Status: 200 OK\r\nContent-Type: application/octet-stream\r\nX-Sendfile: {}\r\n\r\n",
            file.display()
        )
        .into_boxed_str(),
    );

    let Some(server) = sendfile_server(response, None) else {
        return;
    };

    let refused = get(&server.address, "/download");
    assert_eq!(refused.status, 403, "{refused:?}");
    assert!(
        !String::from_utf8_lossy(&refused.body).contains("report.bin"),
        "neither the path nor its name may reach the client: {refused:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

//
// `[server.access]` is consulted above the rate limit, and the two are told apart by what a client
// is meant to do with the answer: a 429 is "come back", a 403 is "not you". These tests pin that
// order and the default, because both are the security property rather than an implementation
// detail — a list that ran after the limiter would spend an allowance a blocked caller can never
// use, and a default that refused would take a deployment offline on a half-written list.

#[test]
fn a_denied_address_is_a_403_before_anything_else_happens() {
    // The local test client reaches this server from `127.0.0.1`, so denying the whole v4 loopback
    // range is the one way to be sure the request really is refused rather than merely unserved: the
    // file it asks for exists and the static layer would answer a 200.
    let Some(server) = access_controlled_server(access_policy(
        &[(volucer_core::Action::Deny, "127.0.0.0/8")],
        volucer_core::Action::Allow,
    )) else {
        return;
    };

    let refused = get(&server.address, "/assets/app.css");
    assert_eq!(
        refused.status, 403,
        "a denied address must be a 403, not a 404 or a 502: {refused:?}"
    );
    // The reason names the rule the operator wrote, so the log answers "which line blocked this
    // client" without them reading the whole list.
    assert!(
        String::from_utf8_lossy(&refused.body).contains("127.0.0.0/8"),
        "the refusal must name the rule that decided: {refused:?}"
    );
}

#[test]
fn an_allowed_address_is_served_and_the_default_admits() {
    // The negative control for the test above: the same server, one rule narrower than the client,
    // answers normally. Without this, a 403 for every request would pass the test above.
    let Some(server) = access_controlled_server(access_policy(
        &[(volucer_core::Action::Deny, "10.0.0.0/8")],
        volucer_core::Action::Allow,
    )) else {
        return;
    };

    let served = get(&server.address, "/assets/app.css");
    assert_eq!(
        served.status, 200,
        "a client outside every rule must be admitted under default = allow: {served:?}"
    );
}

#[test]
fn the_access_list_is_checked_before_the_rate_limit() {
    // Both are refusals, so a status alone cannot tell which ran first — a 429 here would mean the
    // limiter spent a token on a request the list was always going to refuse, and a caller an
    // operator has permanently blocked was told to come back.
    let root = static_root("access-before-limit");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    // A burst of one, which a single request spends. If the list ran second, the first request
    // would be *limited* rather than denied — and the assertion below would read 429.
    .with_rate_limit(Arc::new(volucer_http::RateLimitCell::new(Some(
        slow_limit(1),
    ))))
    .with_access(Arc::new(volucer_http::AccessCell::new(Some(
        access_policy(
            &[(volucer_core::Action::Deny, "127.0.0.0/8")],
            volucer_core::Action::Allow,
        ),
    ))));

    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        return;
    };

    // Every one of these is refused by the list. A 429 on any of them means the limiter ran first.
    for _ in 0..3 {
        let refused = get(&server.address, "/assets/app.css");
        assert_eq!(
            refused.status, 403,
            "the access list must be consulted before the rate limit, or a blocked caller spends \
             an allowance it can never use: {refused:?}"
        );
    }
}

#[test]
fn a_denied_grpc_call_is_permission_denied_rather_than_a_403() {
    // A gRPC client reads the outcome from the trailer section, so a 403 reaches it as "unexpected
    // HTTP status" and the operator's refusal is invisible. `PERMISSION_DENIED` is code 7 and is
    // explicitly non-retryable, which is what tells a client this is not the rate limit's "come
    // back later" beside it.
    let Some(server) = access_controlled_server(access_policy(
        &[(volucer_core::Action::Deny, "127.0.0.0/8")],
        volucer_core::Action::Allow,
    )) else {
        return;
    };

    let refused = post_grpc(&server.address, "/pkg.Service/Method");
    assert!(
        refused.contains("grpc-status: 7"),
        "a denied gRPC call must be PERMISSION_DENIED: {refused}"
    );
    assert!(
        !refused.contains("403"),
        "a gRPC failure must not use an HTTP error status: {refused}"
    );
}

#[test]
fn a_reloaded_access_list_takes_effect_on_the_next_request() {
    // The list is reloadable for the same reason the rate limit is: an operator who blocks a range
    // during an incident expects the next request to be refused, not the next restart. The cell is
    // shared, so replacing it through one handle moves every front-end that holds it.
    let cell = Arc::new(volucer_http::AccessCell::new(Some(access_policy(
        &[],
        volucer_core::Action::Allow,
    ))));

    let root = static_root("access-reload");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_access(Arc::clone(&cell));

    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        return;
    };

    assert_eq!(get(&server.address, "/assets/app.css").status, 200);

    cell.replace(Some(access_policy(
        &[(volucer_core::Action::Deny, "127.0.0.0/8")],
        volucer_core::Action::Allow,
    )));

    assert_eq!(
        get(&server.address, "/assets/app.css").status,
        403,
        "a reloaded list must move both front-ends' next request, not the next restart's"
    );
}

// ------------------------------------------------------------ redirects
//
// A route's `redirect` answers before the static layer and before any backend, and it is the only
// place a deployment can retire a URL without a PHP script. These tests pin the three things that
// make it safe: it wins over a file that still exists at the old path, `{path}` expands to the
// request's own path-and-query, and the status decides what a cache may keep.

#[test]
fn a_sendfile_uses_the_configured_mime_types() {
    let dir = std::env::temp_dir().join(format!("volucer-sendfile-mime-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the root");
    let file = dir.join("report.manifest");
    std::fs::write(&file, b"manifest bytes").expect("write the file");
    let response: &'static str = Box::leak(
        format!(
            "Status: 200 OK\r\nContent-Type: application/octet-stream\r\nX-Sendfile: {}\r\n\r\n",
            file.display()
        )
        .into_boxed_str(),
    );
    let mut mime_types = std::collections::BTreeMap::new();
    mime_types.insert(
        "manifest".to_string(),
        "application/manifest+json".to_string(),
    );
    let statics = volucer_core::config::StaticConfig {
        enabled: true,
        mime_types,
        ..Default::default()
    };

    let Some(server) = sendfile_server_with_statics(response, Some(vec![dir.clone()]), statics)
    else {
        return;
    };

    let served = get(&server.address, "/download");
    assert_eq!(served.status, 200, "{served:?}");
    let content_type = served
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str());
    assert_eq!(content_type, Some("application/manifest+json"));

    let _ = std::fs::remove_dir_all(&dir);
}
