//! Routes against the spellings a request can use.
//!
//! A route decides more than which backend answers: `policy = "static"` keeps the backend away from
//! a subtree, a route `rate_limit` bounds one endpoint, a `redirect` retires a prefix, and
//! `strip_prefix` rewrites what the backend sees. Every one of those decisions is made from the
//! request path — and a path has more than one spelling: `%75` is `u`, `//` is `/`, `%2e` is `.`, and
//! on a case-insensitive filesystem `Uploads` is `uploads`. A route matcher that compares only the
//! raw text therefore guards one spelling and leaves the others to whichever layer resolves the
//! path next — which, for a path naming a script, is the PHP backend.
//!
//! These tests pin both halves: the route table matches the decoded, dot-resolved path, and a script
//! the OS resolves under a spelling another route owns is refused rather than run.

use std::io::BufReader;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::harness::*;

/// A FastCGI backend that counts its calls and answers with the script it was asked to run.
fn counting_backend() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                while let Ok(Some(request)) =
                    volucer_server::frontend::read_request(&mut reader, 1 << 20)
                {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let param = |name: &str| {
                        String::from_utf8_lossy(request.param(name).unwrap_or_default())
                            .into_owned()
                    };
                    let answer = format!(
                        "Status: 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\n\r\n\
                         script={} uri={}",
                        param("SCRIPT_FILENAME"),
                        param("REQUEST_URI"),
                    );
                    let written = volucer_server::frontend::write_response(
                        reader.get_mut(),
                        1,
                        answer.as_bytes(),
                        b"",
                        true,
                    );
                    if written.is_err() || !request.keep_conn {
                        break;
                    }
                }
            });
        }
    });
    (address, calls)
}

/// A port nothing listens on, for a default backend that must fail loudly if a request reaches it.
fn closed_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let address = listener.local_addr().expect("address").to_string();
    drop(listener);
    address
}

/// A document root with a script under `/uploads`, which a static-only route owns.
fn route_root(name: &str) -> std::path::PathBuf {
    let root = static_root(name);
    std::fs::create_dir_all(root.join("uploads")).expect("create uploads");
    std::fs::write(
        root.join("uploads/shell.php"),
        "<?php echo 'SECRET-SOURCE';",
    )
    .expect("write the script under uploads");
    std::fs::create_dir_all(root.join("other")).expect("create other");
    std::fs::write(root.join("other/run.php"), "<?php echo 'other';")
        .expect("write another script");
    root
}

#[test]
fn an_encoded_prefix_cannot_escape_a_static_only_route() {
    // `/uploads` is files-only: the backend must never run a script from it. `%75` is `u`, so every
    // spelling below names `uploads/shell.php` to the script resolver. Before the route table
    // matched the decoded path, none of them matched the route, the default backend was chosen, and
    // PHP ran the script under the static-only subtree.
    let (backend, calls) = counting_backend();
    let root = route_root("routes-static");
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "echo"

[[server.routes]]
path_prefix = "/uploads"
policy = "static"

[backends.echo]
kind = "external"
socket = {backend:?}
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    for path in [
        "/%75ploads/shell.php",
        "/uploads%2fshell.php",
        "/%75ploads%2fshell.php",
        "//uploads/shell.php",
        "/uploads/shell.php%2e",
    ] {
        let answer = get(&server.address, path);
        // `//` is refused by the static layer itself (`403`); the others miss it (`404`). Both are
        // under the static-only route and neither reaches the backend.
        assert!(
            matches!(answer.status, 403 | 404),
            "{path} must stay under the static-only route: {answer:?}"
        );
    }
    // A dot-segment is refused by the static layer, but still under the static-only route.
    let dot = get(&server.address, "/public/../uploads/shell.php");
    assert!(
        matches!(dot.status, 403 | 404),
        "a dot-segment spelling must not reach the backend: {dot:?}"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "the backend must never be asked to run a script under a static-only route"
    );
}

#[test]
fn an_encoded_prefix_cannot_escape_a_route_rate_limit() {
    // The same mismatch sidestepped a route's rate limit: `/%61pi/...` is `/api/...` to the
    // application and to the script resolver, so the limit on the route must see it too.
    let (backend, calls) = counting_backend();
    let root = route_root("routes-limit");
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "echo"

[[server.routes]]
path_prefix = "/api"
backend = "echo"
rate_limit = {{ rate = 1, interval = "1h", key = "ip" }}

[backends.echo]
kind = "external"
socket = {backend:?}
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let first = get(&server.address, "/api/one");
    assert_eq!(
        first.status, 200,
        "the first request spends the token: {first:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let second = get(&server.address, "/api/two");
    assert_eq!(second.status, 429, "the token is spent: {second:?}");

    for path in ["/%61pi/three", "/api%2ffour", "//api/five"] {
        let answer = get(&server.address, path);
        assert_eq!(
            answer.status, 429,
            "{path} is the same route and must be limited: {answer:?}"
        );
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "no spelling of the route may reach the backend after the token is spent"
    );
}

#[test]
fn an_encoded_prefix_still_reaches_a_redirect_route() {
    // A redirect is a security boundary in reverse — a retired prefix must move clients on — and
    // it too is decided from the path. The remainder is re-encoded for `Location`, so a decoded
    // space does not become an illegal header.
    let (backend, _calls) = counting_backend();
    let root = route_root("routes-redirect");
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "echo"

[[server.routes]]
path_prefix = "/old"
redirect = {{ status = 301, to = "/new{{rest}}" }}

[backends.echo]
kind = "external"
socket = {backend:?}
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let answer = get(&server.address, "/%6fld/x?a=1");
    assert_eq!(answer.status, 301, "{answer:?}");
    assert_eq!(
        answer.header("location"),
        Some("/new/x?a=1"),
        "the encoded prefix is the route's prefix: {answer:?}"
    );

    let spaced = get(&server.address, "/old/a%20b?x=1");
    assert_eq!(spaced.status, 301, "{spaced:?}");
    assert_eq!(
        spaced.header("location"),
        Some("/new/a%20b?x=1"),
        "`{{rest}}` is percent-encoded for a Location header: {spaced:?}"
    );
}

#[test]
fn an_encoded_suffix_reaches_its_route_and_loses_to_a_static_route() {
    // `.php` routes every script to `echo`; `/uploads` is static-only. `/uploads%2fshell.php` ends
    // in `.php` literally, so the suffix route matched the raw text while the script resolver
    // decoded the path into the static-only subtree. The canonical path selects whichever route the
    // decoded path selects — `/uploads` comes first, so the tie goes to it.
    let (backend, calls) = counting_backend();
    let root = route_root("routes-suffix");
    let closed = closed_port();
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "closed"

[[server.routes]]
path_prefix = "/uploads"
policy = "static"

[[server.routes]]
path_suffix = ".php"
backend = "echo"

[backends.echo]
kind = "external"
socket = {backend:?}

[backends.closed]
kind = "external"
socket = {closed:?}
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let plain = get(&server.address, "/other/run.php");
    assert_eq!(
        plain.status, 200,
        "a real script reaches its route: {plain:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let encoded = get(&server.address, "/other/run%2ephp");
    assert_eq!(
        encoded.status, 200,
        "an encoded suffix is the same script: {encoded:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    for path in ["/uploads/shell.php", "/uploads%2fshell.php"] {
        let answer = get(&server.address, path);
        assert_eq!(
            answer.status, 404,
            "{path} is under the static-only route and must not run: {answer:?}"
        );
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "neither spelling of the static-only path reaches the backend"
    );
}

#[test]
fn a_case_variant_script_under_a_static_route_is_refused_where_the_os_resolves_it() {
    // On a case-insensitive filesystem `/Uploads/shell.php` names the same file as
    // `/uploads/shell.php`, and the route table (case-sensitive, like nginx's locations) selects no
    // route for it. The script resolver then finds the file under the static-only route and would
    // hand it to PHP — so dispatch refuses a resolved script whose case-folded path another route
    // owns. On a case-sensitive filesystem the file is simply not there and the front controller
    // answers the path as application input, which is unchanged.
    let (backend, calls) = counting_backend();
    let root = route_root("routes-case");
    let case_insensitive =
        root.join("UPLOADS/shell.php").is_file() || root.join("Uploads/shell.php").is_file();
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "echo"

[[server.routes]]
path_prefix = "/uploads"
policy = "static"

[backends.echo]
kind = "external"
socket = {backend:?}
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let answer = get(&server.address, "/Uploads/shell.php");
    if case_insensitive {
        assert_eq!(
            answer.status, 404,
            "a case variant of a script under a static-only route must be refused: {answer:?}"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "the backend must not run a script the OS resolved under a static-only route"
        );
    } else {
        assert_eq!(
            answer.status, 200,
            "on a case-sensitive filesystem this is front-controller input: {answer:?}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn strip_prefix_rewrites_the_canonical_path_for_the_backend() {
    // `strip_prefix` removes the prefix the route matched. When the prefix matched only after
    // decoding, the rewrite has to use that same canonical path or the backend is handed a prefix
    // the operator asked to strip — and the result is percent-encoded so it is a valid request
    // target.
    let origin = Origin::start(OriginBehaviour::EchoTarget);
    let root = route_root("routes-strip");
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "node"

[[server.routes]]
path_prefix = "/analytics"
policy = "backend"
backend = "node"
strip_prefix = true

[backends.node]
kind = "upstream"
origin = "http://{origin}"
"#,
        root = root.to_string_lossy(),
        origin = origin.address,
    )) else {
        return;
    };

    for (path, expected) in [
        ("/%61nalytics/api/send?x=1", "/api/send?x=1"),
        ("/analytics/api%20send", "/api%20send"),
        ("/analytics%2fapi", "/api"),
        ("/analytics/a/../b", "/b"),
    ] {
        let answer = get(&server.address, path);
        assert_eq!(answer.status, 200, "{path}: {answer:?}");
        assert_eq!(
            answer.text(),
            expected,
            "{path} must reach the origin as {expected}"
        );
    }
}
