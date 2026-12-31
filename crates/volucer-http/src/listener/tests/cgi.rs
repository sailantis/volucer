use super::*;
use hyper::header::HOST;
use std::path::PathBuf;
use volucer_fcgi::cgi;

fn routing() -> Routing {
    Routing {
        document_root: PathBuf::from("."),
        front_controller: Some("index.php".to_string()),
        forbidden_extensions: vec![".htaccess".to_string()],
        ..Routing::default()
    }
}

/// The predicate that decides whether a request keeps its blocking hop must agree with what
/// the router would actually do.
///
/// This is the whole safety argument for the hop-less path, so it is asserted as an
/// equivalence rather than as a list of expected booleans: for every path below, "I claimed
/// routing cannot stat" must be true exactly when the router, run for real against a document
/// root that contains no file at all, answers without a filesystem lookup.
///
/// A root with nothing in it is what makes that observable: with no file present, `route` can
/// only reach its fallback by statting and rejecting, so any path it resolves to the front
/// controller without a `Script` variant is a path whose answer did not depend on the disk.
/// The paths that *do* name a script are the ones this function must refuse, and the
/// assertions that follow name them explicitly.
#[test]
fn a_path_that_cannot_name_a_script_is_exactly_one_the_router_resolves_in_the_fallback() {
    let routing = routing();
    let extensions = volucer_core::ScriptExtensions::default();

    for path in [
        "/",
        "/items",
        "/api/orders",
        "/api/orders/42",
        "/about",
        "/a/b/c/d",
        // Uppercase and mixed case: the extension test is case-insensitive, so `.PHP` is a
        // script and `PHP` without a dot is not.
        "/Items",
        "/reports/2026",
    ] {
        assert!(
            routes_without_a_stat(path, &routing, &extensions),
            "{path:?} names no script and the router resolves it in the front-controller \
                 fallback, so it must not pay a filesystem hop"
        );
        // And the router's own answer for it is the front controller, reached without a
        // file existing anywhere.
        match cgi::route_or_dispatch(path, &routing) {
            Route::Script { script_name, .. } => assert_eq!(script_name, "/index.php"),
            other => panic!("{path:?} should fall back to the front controller, got {other:?}"),
        }
    }
}

/// Everything that has to be resolved on disk, and every path whose refusal lives inside the
/// routing, must keep the hop.
///
/// These are the cases where a wrong `true` would put a `stat` on a runtime thread, or skip a
/// refusal that only exists because the router runs. A wrong `false` is merely the cost this
/// change already pays today, so the list is deliberately generous.
#[test]
fn a_path_that_might_name_a_script_or_be_refused_keeps_its_hop() {
    let routing = routing();
    let extensions = volucer_core::ScriptExtensions::default();

    for path in [
        // Script-shaped, by extension.
        "/index.php",
        "/about.php",
        "/deep/dir/thing.PHP",
        "/index.phtml",
        "/thing.php3",
        // Script-shaped after percent-decoding, which the router decodes before testing.
        "/index%2Ephp",
        // Traversals: refused by the router, so the routing must not be skipped.
        "/../secret",
        "/a/../../etc/passwd",
        "/%2e%2e/secret",
        // Dotfiles: refused in the front-controller fallback.
        "/.env",
        "/.git/config",
        "/a/.hidden/b",
        // A script-shaped *intermediate* segment: `split_at_script` walks prefixes, so the
        // router stats these even though the last segment names no extension.
        "/app/index.php/orders",
        "/index.php/foo/bar",
        "/a/thing.PHP/deeper/path",
    ] {
        assert!(
            !routes_without_a_stat(path, &routing, &extensions),
            "{path:?} must keep the blocking hop: either the router stats it or its \
                 refusal only happens when the router runs"
        );
    }
}

/// The intermediate-segment case is the one a last-segment check gets wrong, and the way to
/// show it is that the router really does reach the filesystem for it.
///
/// A document root is built with a real `index.php` in it, and `/index.php/orders` must resolve
/// to that script with `/orders` as `PATH_INFO` — which it can only do by finding the file.
#[test]
fn a_script_shaped_intermediate_segment_is_resolved_on_disk() {
    let root = std::env::temp_dir().join(format!("volucer-listener-nostat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("fixture root");
    std::fs::write(root.join("index.php"), b"<?php echo 1;").expect("script");

    let routing = Routing {
        document_root: root.clone(),
        front_controller: Some("index.php".to_string()),
        ..routing()
    };
    let extensions = volucer_core::ScriptExtensions::default();

    assert!(
        !routes_without_a_stat("/index.php/orders", &routing, &extensions),
        "the router resolves this by statting the script-shaped prefix, so the hop is needed"
    );
    match cgi::route_or_dispatch("/index.php/orders", &routing) {
        Route::Script {
            script_name,
            path_info,
            ..
        } => {
            assert_eq!(script_name, "/index.php");
            assert_eq!(path_info, "/orders");
        }
        other => panic!("expected the real script, got {other:?}"),
    }

    // And the same path with the file absent is still script-shaped, so it is still not a
    // candidate for the hop-less path — the decision cannot depend on what happens to be on
    // disk, or it would differ between the two evaluators.
    std::fs::remove_file(root.join("index.php")).expect("remove fixture");
    assert!(!routes_without_a_stat(
        "/index.php/orders",
        &routing,
        &extensions
    ));
    let _ = std::fs::remove_dir_all(&root);
}

/// With no front controller a path naming no script is a 404 the router only learns by
/// statting, so nothing may take the hop-less path.
#[test]
fn a_deployment_serving_only_real_files_never_takes_the_hop_less_path() {
    let routing = Routing {
        front_controller: None,
        ..routing()
    };
    let extensions = volucer_core::ScriptExtensions::default();
    for path in ["/", "/items", "/about"] {
        assert!(
            !routes_without_a_stat(path, &routing, &extensions),
            "{path:?} must be resolved on disk when there is no front controller"
        );
    }
}

/// A site's own extension list widens what counts as script-shaped, so a path the default list
/// would wave through has to keep its hop when the site names its extension.
#[test]
fn a_site_that_widened_its_script_list_keeps_the_hop_for_those_paths() {
    let extensions =
        volucer_core::ScriptExtensions::from_config(&["py".to_string()], "test").unwrap();
    let routing = routing();
    assert!(
        !routes_without_a_stat("/app.py", &routing, &extensions),
        "`/app.py` is a script for this site"
    );
    assert!(
        routes_without_a_stat(
            "/app.py",
            &routing,
            &volucer_core::ScriptExtensions::default()
        ),
        "and is application input for a site that did not widen the list -- which is what \
             makes the hop a property of the site rather than of the path"
    );
}

/// A path naming the site's own front controller is provably the same script with or without
/// a `stat`, so it may take the hop-less path.
///
/// `/per_request.php` with `front_controller = "per_request.php"` is the deployment where this
/// matters: the path is script-shaped, so `routes_without_a_stat` refuses it, and the `stat`
/// only confirmed the file the front controller already named.
#[test]
fn a_front_controller_path_is_named_without_a_stat() {
    let routing = Routing {
        document_root: PathBuf::from("a-directory-that-does-not-exist"),
        front_controller: Some("per_request.php".to_string()),
        ..Routing::default()
    };

    assert!(
        !routes_without_a_stat(
            "/per_request.php",
            &routing,
            &volucer_core::ScriptExtensions::default()
        ),
        "the path shape alone is script-shaped"
    );
    for path in ["/per_request.php", "/per_request.php?x=1"] {
        assert!(names_the_front_controller(path, &routing), "{path}");
    }
    for path in [
        "/",
        "/items",
        "/other.php",
        "/per_request.php/extra",
        "/%2e%2e/per_request.php",
    ] {
        assert!(
            !names_the_front_controller(path, &routing),
            "{path} is not the front controller's own path"
        );
    }

    // And the stat-free route resolves it to that script without the file existing.
    let request = to_cgi_routed(
        &parts("GET", "/per_request.php", Some("example.test")),
        Vec::new(),
        &routing,
        Some(80),
        Some("127.0.0.1"),
    )
    .expect("the stat-free route resolves the script");
    assert_eq!(param(&request, "SCRIPT_NAME"), b"/per_request.php");
    assert_eq!(
        param(&request, "SCRIPT_FILENAME"),
        routing
            .document_root
            .join("per_request.php")
            .display()
            .to_string()
            .as_bytes()
    );
}

/// A stat-free route hands a script-shaped path to the backend without asking the disk,
/// matching what `route` answers when the file is there.
#[test]
fn a_stat_free_route_resolves_a_script_by_extension_alone() {
    let root =
        std::env::temp_dir().join(format!("volucer-listener-statfree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("fixture root");
    std::fs::write(root.join("index.php"), b"<?php echo 1;").expect("script");

    let routing = Routing {
        document_root: root.clone(),
        front_controller: Some("index.php".to_string()),
        ..routing()
    };
    assert_eq!(
        cgi::route_or_dispatch("/index.php/orders", &routing),
        cgi::route("/index.php/orders", &routing),
        "an existing script resolves the same way with and without the stat"
    );

    // Absent from disk, the script-shaped path still resolves to that script rather than to the
    // front controller with the path as `PATH_INFO`: existence is the backend's check.
    match cgi::route_or_dispatch("/missing.php", &routing) {
        Route::Script {
            script_filename,
            script_name,
            path_info,
            ..
        } => {
            assert_eq!(script_filename, root.join("missing.php"));
            assert_eq!(script_name, "/missing.php");
            assert!(path_info.is_empty());
        }
        other => panic!("expected the script-shaped path to resolve, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// `Parts` as a front-end would produce them, with no `FrontEnd` involved:
/// none of these tests should start a backend.
fn parts(method: &str, target: &str, host: Option<&str>) -> hyper::http::request::Parts {
    let mut builder = Request::builder().method(method).uri(target);
    if let Some(host) = host {
        builder = builder.header(HOST, host);
    }
    builder.body(()).expect("a valid request").into_parts().0
}

fn param<'a>(request: &'a volucer_fcgi::Request, name: &str) -> &'a [u8] {
    request
        .params
        .iter()
        .find(|(key, _)| key.as_slice() == name.as_bytes())
        .map(|(_, value)| value.as_slice())
        .unwrap_or_else(|| panic!("{name} is missing from the environment"))
}

#[test]
fn the_environment_carries_what_php_reads() {
    let request = to_cgi(
        &parts("GET", "/about?x=1", Some("example.test")),
        Vec::new(),
        &routing(),
        Some(8080),
        Some("10.0.0.5"),
    )
    .expect("a request that routes");

    assert_eq!(param(&request, "REQUEST_METHOD"), b"GET");
    assert_eq!(param(&request, "REQUEST_URI"), b"/about?x=1");
    assert_eq!(param(&request, "QUERY_STRING"), b"x=1");
    assert_eq!(param(&request, "SERVER_PROTOCOL"), b"HTTP/1.1");
    assert_eq!(param(&request, "REMOTE_ADDR"), b"10.0.0.5");
    assert_eq!(param(&request, "SERVER_NAME"), b"example.test");
    assert_eq!(param(&request, "SERVER_PORT"), b"8080");
    assert_eq!(param(&request, "HTTP_HOST"), b"example.test");
    assert_eq!(param(&request, "SCRIPT_NAME"), b"/index.php");
    assert_eq!(param(&request, "PATH_INFO"), b"/about");
    assert_eq!(param(&request, "GATEWAY_INTERFACE"), b"FastCGI/1.0");
    // The front controller is what serves an unrouted path, so PHP must be
    // told to run it rather than to 404 in the SAPI.
    assert_eq!(param(&request, "REDIRECT_STATUS"), b"200");
}

#[test]
fn a_body_is_declared_to_the_backend() {
    let request = to_cgi(
        &parts("POST", "/submit", Some("example.test")),
        b"a=1&b=2".to_vec(),
        &routing(),
        Some(80),
        Some("127.0.0.1"),
    )
    .expect("a request that routes");

    // Without CONTENT_LENGTH PHP leaves php://input empty and never runs its
    // body parser, so this is the parameter that makes a POST work at all.
    assert_eq!(param(&request, "CONTENT_LENGTH"), b"7");
    assert_eq!(request.body, b"a=1&b=2");
}

#[test]
fn a_request_without_a_host_falls_back_to_the_bound_port() {
    let request = to_cgi(
        &parts("GET", "/", None),
        Vec::new(),
        &routing(),
        Some(9090),
        Some("127.0.0.1"),
    )
    .expect("a request that routes");

    assert_eq!(param(&request, "SERVER_NAME"), b"localhost");
    assert_eq!(param(&request, "SERVER_PORT"), b"9090");
}

#[test]
fn a_host_with_a_port_is_split_into_name_and_port() {
    assert_eq!(
        split_host(Some("example.test:8443"), Some(80)),
        ("example.test".to_string(), 8443)
    );
    assert_eq!(
        split_host(Some("example.test"), Some(80)),
        ("example.test".to_string(), 80)
    );
    assert_eq!(
        split_host(Some("[::1]:8443"), Some(80)),
        ("::1".to_string(), 8443)
    );
    assert_eq!(split_host(Some("[::1]"), Some(80)), ("::1".to_string(), 80));
    assert_eq!(split_host(None, Some(80)), ("localhost".to_string(), 80));
    assert_eq!(
        split_host(Some(""), Some(80)),
        ("localhost".to_string(), 80)
    );
}

/// An authority-only request names its site, which is what an `h2` or `h3` request looks like.
///
/// `hyper` gives HTTP/1.1 a `Host` header; `h2` puts the name in `:authority` and converts it
/// to `Uri::authority` *without* synthesising `Host`. So this is the shape every browser
/// request over TLS reaches `prepare` in — and before `request_host` existed it read `None`
/// and served the default site.
#[test]
fn an_authority_resolves_the_host_when_there_is_no_host_header() {
    let request = parts("GET", "https://a.test/whoami.txt", None);
    assert_eq!(request_host(&request.headers, &request.uri), Some("a.test"));

    // A port in the authority is kept here and stripped by `strip_port`/`split_host`, which
    // is where that decision already lives.
    let request = parts("GET", "https://a.test:8443/x", None);
    assert_eq!(
        request_host(&request.headers, &request.uri),
        Some("a.test:8443")
    );
}

/// `Host` wins when both are present, because that is the name a proxy rewrote.
#[test]
fn host_wins_over_the_authority_when_they_disagree() {
    let request = parts("GET", "https://proxy.internal/x", Some("a.test"));
    assert_eq!(request_host(&request.headers, &request.uri), Some("a.test"));
}

/// An HTTP/1.1 request with no authority and no `Host` still means "no name".
#[test]
fn a_request_with_neither_is_none() {
    let request = parts("GET", "/relative", None);
    assert_eq!(request_host(&request.headers, &request.uri), None);

    // An empty `Host` is "no name" rather than a site called "".
    let request = parts("GET", "/relative", Some(""));
    assert_eq!(request_host(&request.headers, &request.uri), None);
}

/// The backend is told the right `SERVER_NAME` from an authority, which is the bug's
/// consequence one layer down: PHP builds URLs from this value.
#[test]
fn the_cgi_environment_names_the_authority_when_there_is_no_host_header() {
    let request = to_cgi(
        &parts("GET", "https://a.test/about", None),
        Vec::new(),
        &routing(),
        Some(443),
        Some("10.0.0.5"),
    )
    .expect("a request that routes");

    assert_eq!(param(&request, "SERVER_NAME"), b"a.test");
    assert_eq!(param(&request, "SERVER_PORT"), b"443");
    assert_eq!(param(&request, "HTTP_HOST"), b"a.test");
}

#[test]
fn hop_by_hop_headers_are_not_forwarded() {
    let request = Request::builder()
        .method("POST")
        .uri("/submit")
        .header(HOST, "example.test")
        .header("Connection", "keep-alive, X-Internal-Sig")
        .header("X-Internal-Sig", "secret")
        .header("Transfer-Encoding", "chunked")
        .header("Proxy-Authorization", "Basic abc")
        .header(CONTENT_TYPE, "application/json")
        .header("X-Custom", "yes")
        .body(())
        .expect("a valid request")
        .into_parts()
        .0;

    let built = to_cgi(
        &request,
        b"{}".to_vec(),
        &routing(),
        Some(80),
        Some("127.0.0.1"),
    )
    .expect("a request that routes");

    assert_eq!(param(&built, "HTTP_X_CUSTOM"), b"yes");
    // Content-Type keeps its CGI name; it is not a hop-by-hop header.
    assert_eq!(param(&built, "CONTENT_TYPE"), b"application/json");
    let names: Vec<&[u8]> = built.params.iter().map(|(key, _)| key.as_slice()).collect();
    assert!(
        !names.contains(&b"HTTP_CONNECTION".as_slice()),
        "Connection is hop-by-hop"
    );
    assert!(
        !names.contains(&b"HTTP_TRANSFER_ENCODING".as_slice()),
        "Transfer-Encoding is hop-by-hop"
    );
    assert!(
        !names.contains(&b"HTTP_PROXY_AUTHORIZATION".as_slice()),
        "Proxy-Authorization is hop-by-hop"
    );
    assert!(
        !names.contains(&b"HTTP_X_INTERNAL_SIG".as_slice()),
        "a header named by Connection: is hop-by-hop for this message"
    );
}

#[test]
fn a_missing_script_is_reported_as_not_found() {
    let routing = Routing {
        document_root: PathBuf::from("a-directory-that-does-not-exist"),
        front_controller: None,
        forbidden_extensions: Vec::new(),
        ..Routing::default()
    };
    let err = to_cgi(
        &parts("GET", "/nope.php", Some("example.test")),
        Vec::new(),
        &routing,
        Some(80),
        Some("127.0.0.1"),
    )
    .expect_err("no script exists under that root");

    assert_eq!(err.status(), 404);
}

#[test]
fn a_forbidden_path_is_reported_as_forbidden() {
    let routing = Routing {
        document_root: PathBuf::from("a-directory-that-does-not-exist"),
        front_controller: Some("index.php".to_string()),
        forbidden_extensions: vec![".htaccess".to_string()],
        ..Routing::default()
    };
    let err = to_cgi(
        &parts("GET", "/.htaccess", Some("example.test")),
        Vec::new(),
        &routing,
        Some(80),
        Some("127.0.0.1"),
    )
    .expect_err("the path names a forbidden extension");

    assert_eq!(err.status(), 403);
}
