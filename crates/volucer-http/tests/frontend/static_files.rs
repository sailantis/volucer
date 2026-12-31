//! Files served from disk, and the site table that decides whose disk.
//!
//! No PHP is needed and most of these start a listener over an unreachable backend, so a correct
//! answer can only have come from the file server. The two halves that need the most care are the
//! error-page lookup — a page that cannot be read must not change the status — and the reload tests,
//! which assert that one request sees one configuration.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_fcgi::Routing;
use volucer_http::HttpLimits;
use volucer_server::Dispatcher;

use crate::harness::*;

/// Two roots asked for under the same name must not be the same directory.
///
/// This is the regression test for a real intermittent failure: `rate_limited_server` calls
/// [`static_root`] with a fixed `"rate-limit"`, and two tests use it, so before the per-call counter
/// both got one path — and the second call deleted the first's files from under a running test. It
/// surfaced as `NotFound` on a write, under parallel load only, which is the shape of a flake nobody
/// can reproduce on demand.
///
/// Asserted on the *paths*, which is what actually broke, rather than by racing the two servers: the
/// bug is the shared name, and a test that only sometimes catches a shared name is the flake again.
#[test]
fn roots_named_the_same_are_still_separate() {
    let first = static_root("collides");
    let second = static_root("collides");

    assert_ne!(
        first, second,
        "two roots asked for under one name are the same directory, so the second call's \
         `remove_dir_all` would delete the first test's files"
    );
    // And both are usable, which is the property a running test depends on.
    assert!(first.join("assets/app.css").exists(), "{first:?}");
    assert!(second.join("assets/app.css").exists(), "{second:?}");
    // The second call must not have deleted the first's files, which is what it did before.
    assert!(
        first.join("index.html").exists(),
        "creating the second root removed files the first still depends on: {first:?}"
    );

    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
}

/// A request with arbitrary headers, ending at EOF.
fn request_with(address: &str, request: &str) -> Exchange {
    exchange(address, request.as_bytes())
}

#[test]
fn a_file_is_served_without_a_backend() {
    let root = static_root("serve");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/assets/app.css");

    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.text(), "body { margin: 0 }");
    assert_eq!(
        response.header("content-type"),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(
        response.header("content-length"),
        Some(response.body.len().to_string().as_str())
    );
    assert_eq!(response.header("accept-ranges"), Some("bytes"));
    assert_eq!(
        response.header("cache-control"),
        Some("public, max-age=3600")
    );
    assert!(
        response.header("etag").is_some(),
        "a file needs a validator to be cacheable"
    );
    assert!(response.header("last-modified").is_some());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_path_that_names_no_file_still_reaches_the_backend() {
    let root = static_root("fallthrough");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    // `/about` is not a file, so it goes to the front controller — and the
    // backend here is unreachable, which is how this test proves the request
    // really was dispatched rather than answered from the filesystem.
    let response = get(&server.address, "/about");
    assert_eq!(response.status, 502, "{response:?}");

    // A real PHP file is not the static layer's business either: it is a script,
    // and the backend decides what happens.
    let response = get(&server.address, "/index.php");
    assert_eq!(response.status, 502, "{response:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_head_request_describes_the_file_without_sending_it() {
    let root = static_root("head");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = request_with(
        &server.address,
        "HEAD /assets/app.css HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );

    assert_eq!(response.status, 200, "{response:?}");
    assert!(response.body.is_empty(), "a HEAD has no body");
    assert_eq!(
        response.header("content-length"),
        Some("18"),
        "but it still declares the length it would have sent"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unchanged_file_is_a_304_with_no_body() {
    let root = static_root("conditional");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let first = get(&server.address, "/assets/app.css");
    let tag = first.header("etag").expect("an etag").to_string();

    let response = request_with(
        &server.address,
        &format!(
            "GET /assets/app.css HTTP/1.1\r\nHost: example.test\r\nIf-None-Match: {tag}\r\nConnection: close\r\n\r\n"
        ),
    );

    assert_eq!(response.status, 304, "{response:?}");
    assert!(response.body.is_empty(), "a 304 carries no body");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_range_request_returns_just_those_bytes() {
    let root = static_root("range");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = request_with(
        &server.address,
        "GET /big.bin HTTP/1.1\r\nHost: example.test\r\nRange: bytes=0-9\r\nConnection: close\r\n\r\n",
    );

    assert_eq!(response.status, 206, "{response:?}");
    assert_eq!(response.header("content-range"), Some("bytes 0-9/262144"));
    assert_eq!(response.header("content-length"), Some("10"));
    assert_eq!(response.body, vec![b'x'; 10]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_range_past_the_end_is_a_416() {
    let root = static_root("unsatisfiable");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = request_with(
        &server.address,
        "GET /assets/app.css HTTP/1.1\r\nHost: example.test\r\nRange: bytes=9999-\r\nConnection: close\r\n\r\n",
    );

    assert_eq!(response.status, 416, "{response:?}");
    assert_eq!(
        response.header("content-range"),
        Some("bytes */18"),
        "the client is told what would have worked"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_directory_without_its_slash_redirects() {
    let root = static_root("redirect");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/assets");

    assert_eq!(response.status, 301, "{response:?}");
    assert_eq!(
        response.header("location"),
        Some("//example.test/assets/"),
        "the client's own Host is used, so the redirect stays on it"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_dotfile_is_not_served_and_is_not_reported_as_missing() {
    let root = static_root("dotfile");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/.env");

    // 404 rather than 403: whether a file exists is not a client's business, and
    // a 403 would confirm it is there.
    assert_eq!(response.status, 404, "{response:?}");
    // And `no-store`, because a 404 with no caching directive is heuristically cacheable — a URL
    // that misses once would keep missing for a client long after the file is deployed.
    assert_eq!(
        response.header("cache-control"),
        Some("no-store"),
        "a refusal must not be storable: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Two sites send two different 404 pages**, which is what the per-site key is for.
///
/// Without it a multi-site deployment shares one table, so two brands answer with one brand's page.
/// The assertion is the client-visible one: the same listener, the same missing path, two hosts.
#[test]
fn two_sites_answer_with_their_own_error_pages() {
    let base = static_root("error-page-sites");
    let page_a = base.join("a-404.html");
    let page_b = base.join("b-404.html");
    std::fs::write(&page_a, "site A").expect("write A's page");
    std::fs::write(&page_b, "site B").expect("write B's page");

    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {default:?}
serve_only = "static"
[server.error_pages]
"404" = {page_a:?}

[sites.b]
hosts = ["b.test"]
document_root = {default:?}
[sites.b.error_pages]
"404" = {page_b:?}
"#,
        default = base.to_string_lossy(),
        page_a = page_a.to_string_lossy(),
        page_b = page_b.to_string_lossy(),
    );
    let config = Config::from_toml(&text).expect("the test's configuration parses");
    config.validate().expect("valid");
    let routing = Routing {
        document_root: base.clone(),
        front_controller: None,
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, &base));

    // Resolved through the same function `serve` uses, so the test pins the wiring rather than a
    // hand-built map that could agree with itself and not with the process.
    let pages = [
        (
            "<default>".to_string(),
            config.server.error_pages.expanded(&base),
        ),
        (
            "b".to_string(),
            sites.named()["b"].error_pages.expanded(&base),
        ),
    ]
    .into_iter()
    .collect();

    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_error_pages(pages);
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        return;
    };

    let a = get_as(&server.address, "a.test", "/missing");
    assert_eq!(a.status, 404, "{a:?}");
    assert_eq!(a.text(), "site A");

    let b = get_as(&server.address, "b.test", "/missing");
    assert_eq!(b.status, 404, "{b:?}");
    assert_eq!(
        b.text(),
        "site B",
        "a site's own page has to be the one its clients receive"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_traversal_is_refused_with_no_store() {
    let root = static_root("traversal-store");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/../Cargo.toml");
    assert_eq!(response.status, 403, "{response:?}");
    assert_eq!(
        response.header("cache-control"),
        Some("no-store"),
        "a refusal must not be storable: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A configured page is sent for a file that is not there, typed by its own extension.**
///
/// The case the whole feature exists for: an operator wrote `"404" = "pages/404.html"` and expects
/// it on the request that actually 404s — which on a files-only site is a file that is not there.
#[test]
fn a_configured_page_answers_a_missing_file_and_is_typed_by_extension() {
    let root = static_root("error-page");
    let pages = static_root("error-page-pages");
    std::fs::write(pages.join("404.html"), "<h1>gone</h1>").expect("write the page");
    std::fs::write(pages.join("403.json"), r#"{"error":"forbidden"}"#).expect("write the page");
    std::fs::write(pages.join("410.txt"), "gone for good").expect("write the page");

    let mut error_pages = std::collections::BTreeMap::new();
    for (status, name) in [(404u16, "404.html"), (403, "403.json"), (410, "410.txt")] {
        error_pages.insert(status, pages.join(name));
    }

    let config = Config::from_toml(&format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {:?}\nserve_only = \"static\"\n",
        root.to_string_lossy()
    ))
    .expect("the test's configuration parses");
    config.validate().expect("valid");
    let routing = Routing {
        document_root: root.clone(),
        front_controller: None,
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, &root));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_error_pages(
        [("<default>".to_string(), error_pages)]
            .into_iter()
            .collect(),
    );
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        return;
    };

    let missing = get(&server.address, "/no-such-file");
    assert_eq!(missing.status, 404, "{missing:?}");
    assert_eq!(
        missing.header("content-type"),
        Some("text/html; charset=utf-8"),
        "the page's own extension decides the type: {missing:?}"
    );
    assert_eq!(missing.text(), "<h1>gone</h1>");
    assert_eq!(
        missing.header("cache-control"),
        Some("no-store"),
        "a substituted page is still an error a cache must not keep: {missing:?}"
    );

    // A dotfile is a 404 the static layer refuses, so it gets the same page.
    let dotfile = get(&server.address, "/.env");
    assert_eq!(dotfile.status, 404, "{dotfile:?}");
    assert_eq!(dotfile.text(), "<h1>gone</h1>");

    // And a `json` page is answered as JSON, which is what makes this usable for an API site.
    let forbidden = get(&server.address, "/../etc/passwd");
    assert_eq!(forbidden.status, 403, "{forbidden:?}");
    assert_eq!(
        forbidden.header("content-type"),
        Some("application/json"),
        "{forbidden:?}"
    );
    assert_eq!(forbidden.text(), r#"{"error":"forbidden"}"#);

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&pages);
}

/// **A page that cannot be read falls back to plain text with the status preserved.**
///
/// The status is the answer and the body is decoration: a page deleted after `check` passed must not
/// turn a `404` into a `500`, and it must not produce an empty body either — which is the worst of
/// the three outcomes, because a client cannot tell an empty page from a truncated response.
#[test]
fn an_unreadable_page_falls_back_to_plain_text_and_keeps_the_status() {
    let root = static_root("error-page-missing");
    let mut error_pages = std::collections::BTreeMap::new();
    error_pages.insert(
        404u16,
        std::env::temp_dir().join("volucer-no-such-page-anywhere.html"),
    );

    let config = Config::from_toml(&format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {:?}\nserve_only = \"static\"\n",
        root.to_string_lossy()
    ))
    .expect("parses");
    config.validate().expect("valid");
    let routing = Routing {
        document_root: root.clone(),
        front_controller: None,
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(Sites::from_config(&config, &root));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_error_pages(
        [("<default>".to_string(), error_pages)]
            .into_iter()
            .collect(),
    );
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        return;
    };

    let response = get(&server.address, "/nothing-here");
    assert_eq!(response.status, 404, "{response:?}");
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8"),
        "{response:?}"
    );
    assert!(
        !response.body.is_empty(),
        "an error page that cannot be read must still answer with something: {response:?}"
    );
    assert!(
        response.text().contains("404"),
        "and the body has to say what the status says: {}",
        response.text()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// With static serving **off**, a non-script file must not reach PHP either.
///
/// The backend here is unreachable, so a 502 is the proof that routing declined
/// to use the file as a script. Before this was fixed, routing matched *any*
/// existing file and handed it to php-cgi, which does not check that a script is
/// PHP: given `/.env` or `/config.json` it emitted the contents verbatim with a
/// 200. The static layer's own refusals do not cover this, because the request
/// never reached it — `POST` never does, and nor does anything at all when the
/// layer is disabled.
#[test]
fn a_non_script_file_is_not_dispatched_to_php() {
    let root = static_root("nonscript");
    // The fixture has `.env`; add a plain non-PHP data file next to it.
    std::fs::write(root.join("config.json"), "{\"secret\":1}").expect("write config.json");

    let Some(server) = static_server(&root, Default::default()) else {
        return;
    };

    for path in ["/config.json", "/assets/app.css"] {
        let response = get(&server.address, path);
        assert_eq!(
            response.status, 502,
            "{path} must reach the backend as application input, not be read as a script: {response:?}"
        );
        assert!(
            !response.text().contains("secret") && !response.text().contains("SECRET"),
            "{path} leaked file contents: {response:?}"
        );
    }

    // A dotfile is hidden outright, not passed on as input.
    let response = get(&server.address, "/.env");
    assert_eq!(response.status, 404, "{response:?}");
    assert!(
        !response.text().contains("SECRET"),
        "the dotfile's contents leaked: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_traversal_is_refused() {
    let root = static_root("traversal");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/../Cargo.toml");
    assert!(
        response.status == 403 || response.status == 404,
        "a traversal must not be served: {response:?}"
    );
    assert!(
        !response.text().contains("volucer"),
        "and must not leak a file above the root"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_precompressed_variant_is_served_when_it_is_accepted() {
    let root = static_root("precompressed");
    let config = volucer_core::config::StaticConfig {
        enabled: true,
        precompressed: true,
        ..Default::default()
    };
    let Some(server) = static_server(&root, config) else {
        return;
    };

    let response = request_with(
        &server.address,
        "GET /assets/app.js HTTP/1.1\r\nHost: example.test\r\nAccept-Encoding: gzip, br\r\nConnection: close\r\n\r\n",
    );

    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.text(), "brotli-bytes");
    assert_eq!(response.header("content-encoding"), Some("br"));
    assert_eq!(
        response.header("content-type"),
        Some("text/javascript; charset=utf-8"),
        "the content type is the original file's, not the variant's extension"
    );
    assert_eq!(
        response.header("vary"),
        Some("accept-encoding"),
        "a cache has to key on the encoding"
    );

    // A client that does not accept it gets the original.
    let response = request_with(
        &server.address,
        "GET /assets/app.js HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(response.text(), "console.log(1)");
    assert_eq!(response.header("content-encoding"), None);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn static_serving_is_inert_until_it_is_enabled() {
    let root = static_root("disabled");
    // The same document root, but serving switched off: every request must reach
    // the backend, exactly as it did before this layer existed.
    let Some(server) = static_server(&root, Default::default()) else {
        return;
    };

    let response = get(&server.address, "/assets/app.css");
    assert_eq!(
        response.status, 502,
        "a disabled static layer must not answer at all: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_large_file_arrives_whole() {
    let root = static_root("large");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    // 256 KiB is four times the streaming block size, so this crosses the
    // boundary where a hand-written body would drop or duplicate a block.
    let response = get(&server.address, "/big.bin");

    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.body.len(), 256 * 1024);
    assert!(response.body.iter().all(|byte| *byte == b'x'));

    let _ = std::fs::remove_dir_all(&root);
}

/// A script must never be handed over as a file.
///
/// This is the one failure in this layer that is a *disclosure* rather than a
/// wrong answer, and it is silent by nature: PHP source is a valid body, so the
/// only symptom is that the client received the program instead of its output.
/// The backend here is unreachable, so a 502 is the proof that the layer
/// declined and left the decision to the layer that executes scripts.
#[test]
fn a_php_script_is_never_served_as_a_file() {
    let root = static_root("phpguard");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/index.php");

    assert_eq!(
        response.status, 502,
        "a .php path must reach the backend, never the file server: {response:?}"
    );
    assert!(
        !response.text().contains("SECRET-SOURCE"),
        "the script's source was disclosed: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The extension rule is the routing layer's, not a second list.
///
/// A path that names a script *and* then more path is the `PATH_INFO` case, and
/// it is the one nginx users rely on every day; it has to reach PHP too.
#[test]
fn a_php_script_with_path_info_still_reaches_the_backend() {
    let root = static_root("phpinfo");
    let Some(server) = static_server(&root, static_config()) else {
        return;
    };

    let response = get(&server.address, "/index.php/deep/route");

    assert_eq!(
        response.status, 502,
        "PATH_INFO must reach the backend: {response:?}"
    );
    assert!(
        !response.text().contains("SECRET-SOURCE"),
        "the script's source was disclosed: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Two sites in one process: the same path answers differently per `Host`.
///
/// This is the whole feature, and it is asserted with static content because that is what
/// makes the difference visible without a backend: the document root is chosen by the
/// `Host` header before anything else is decided, so `/whoami.txt` cannot be the same file
/// for two hosts.
#[test]
fn two_sites_in_one_process_serve_different_roots() {
    let base = std::env::temp_dir().join(format!("volucer-sites-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for (name, body) in [
        ("a", "site-a"),
        ("b", "site-b"),
        ("default", "site-default"),
    ] {
        std::fs::create_dir_all(base.join(name)).expect("create a site root");
        std::fs::write(base.join(name).join("whoami.txt"), body).expect("write the marker");
    }

    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {default:?}
static_files = {{ enabled = true }}

[sites.a]
hosts = ["a.test", "*.a.test"]
document_root = {a:?}
static_files = {{ enabled = true }}

[sites.b]
hosts = ["b.test"]
document_root = {b:?}
static_files = {{ enabled = true }}
"#,
        default = base.join("default").to_string_lossy(),
        a = base.join("a").to_string_lossy(),
        b = base.join("b").to_string_lossy(),
    );
    let config = volucer_core::config::Config::from_toml(&text).expect("config parses");
    let sites = Arc::new(Sites::from_config(&config, &base.join("default")));
    let routing = Routing {
        document_root: base.join("default"),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher =
        Dispatcher::from_config(&unreachable_config(), routing).expect("no process is started");

    let Some(server) = Server::start_sites(dispatcher, sites, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();

    let answer = |host: &str| {
        let response = get_as(&address, host, "/whoami.txt");
        assert_eq!(response.status, 200, "{host}: {response:?}");
        response.text()
    };

    assert_eq!(answer("a.test"), "site-a");
    assert_eq!(answer("b.test"), "site-b");
    // The wildcard belongs to `a`, and is matched without regard to case or port.
    assert_eq!(answer("x.a.test"), "site-a");
    assert_eq!(answer("A.TEST:8080"), "site-a");
    // An unlisted host is the default site's.
    assert_eq!(answer("elsewhere.test"), "site-default");

    // A path naming no file belongs to the matching site's front controller, which is
    // unreachable here — 502 rather than a 404 or another site's content.
    let missing = get_as(&address, "b.test", "/no-such-file");
    assert_eq!(missing.status, 502, "{missing:?}");

    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

/// A reload changes what the next request is served, with no restart and no dropped listener.
///
/// This is the end-to-end claim the whole reload mechanism exists to make, so it is asserted
/// the way a client would see it: the *same* address and the *same* listener, answering from a
/// different document root after a reload — not by inspecting the state that was installed.
#[test]
fn a_reload_changes_what_the_next_request_is_served() {
    let base = std::env::temp_dir().join(format!("volucer-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let before = base.join("before");
    let after = base.join("after");
    for root in [&before, &after] {
        std::fs::create_dir_all(root).expect("create a site root");
    }
    std::fs::write(before.join("whoami.txt"), "before").expect("write the marker");
    std::fs::write(after.join("whoami.txt"), "after").expect("write the marker");

    // Two configs differing in exactly one setting, which is the control: the reload has to
    // be attributable to the document root rather than to everything about the config.
    let config_for = |root: &Path| {
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
static_files = {{ enabled = true }}
"#,
            root = root.to_string_lossy(),
        );
        let config = volucer_core::config::Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        config
    };

    let first = config_for(&before);
    let sites = Arc::new(Sites::from_config(&first, &before));
    let dispatcher = Dispatcher::from_config(&unreachable_config(), front_controller_routing())
        .expect("no process is started");

    let Some(server) = Server::start_sites(dispatcher, sites, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();

    assert_eq!(
        get_as(&address, "any.test", "/whoami.txt").text(),
        "before",
        "the first request must be served from the starting root"
    );

    // Replace the site table. The listener keeps running: nothing is rebound, and the accept
    // loop is never told anything happened.
    let second = config_for(&after);
    let replaced = server.reload.apply(
        Sites::from_config(&second, &after),
        std::sync::Arc::new(volucer_http::GrpcGrantsMap::new()),
        std::collections::BTreeMap::new(),
    );

    // The handle reports what it actually replaced, which is what lets a caller log a change
    // rather than only that a reload was attempted.
    assert_eq!(
        replaced.sites().default_site().document_root,
        before,
        "apply must report the state it replaced, not the one it installed"
    );

    assert_eq!(
        get_as(&address, "any.test", "/whoami.txt").text(),
        "after",
        "the next request must be served from the new root, on the same listener"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

/// A request that is already in flight keeps the configuration it started under.
///
/// The counterpart to the test above, and the reason a snapshot is taken once per request:
/// without it a request could resolve its site against one table and route against another,
/// which would surface as a site serving the wrong document root — once, under load, and
/// blamed on the filesystem.
#[test]
fn a_snapshot_survives_a_reload_landing_mid_request() {
    // Driven through the state type directly rather than through a socket, because the
    // assertion is about *which value a holder sees*, and a race with a real reload cannot be
    // scheduled from a test. The socket-level behaviour is the test above.
    let base = std::env::temp_dir().join(format!("volucer-snapshot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create a root");

    let config_for = |marker: &str| {
        std::fs::create_dir_all(base.join(marker)).expect("create a site root");
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
static_files = {{ enabled = true }}
"#,
            root = base.join(marker).to_string_lossy(),
        );
        let config = volucer_core::config::Config::from_toml(&text).expect("config parses");
        Sites::from_config(&config, &base.join(marker))
    };

    let first = Arc::new(config_for("one"));
    let state = volucer_http::Swappable::new(volucer_http::Reloaded::from_sites(
        first,
        Some(8080),
        std::sync::Arc::new(volucer_http::GrpcGrantsMap::new()),
        std::collections::BTreeMap::new(),
    ));
    // What a request does: take one snapshot and hold it.
    let in_flight = state.load();
    let previous = state.replace(volucer_http::Reloaded::from_sites(
        Arc::new(config_for("two")),
        Some(8080),
        std::sync::Arc::new(volucer_http::GrpcGrantsMap::new()),
        std::collections::BTreeMap::new(),
    ));

    assert_eq!(
        in_flight.sites().default_site().document_root,
        base.join("one"),
        "the in-flight request must keep the root it started with"
    );
    assert_eq!(
        previous.sites().default_site().document_root,
        base.join("one"),
        "the replaced state is the one the request is still using"
    );
    assert_eq!(
        state.load().sites().default_site().document_root,
        base.join("two"),
        "the next request takes the new root"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// A reload landing *while requests are in flight* is still one configuration per request.
///
/// The sequential test above pins that a reload reaches the *next* request, and the held-snapshot
/// test under it pins that a request keeps the generation it started under. Neither covers what
/// this one does, and the gap is not academic: the state a front-end serves from is a site table,
/// a routing map and a static layer, and it is **one** `Swappable<Reloaded>` rather than three
/// `Swappable`s because three swaps are not one snapshot — a request could take the new routing
/// map and the old site table, resolve a site the map is not for, and be served from the wrong
/// document root. That failure would appear once, under load, and be blamed on the filesystem.
///
/// So the assertion is the invariant, sampled while a reload is being applied: the site a sample
/// resolves, its routing and its static layer must all name the same document root. The two
/// generations are built so that **each of the three is individually identifiable** — the
/// default site's root, the named site's root, and the static layer's root are three different
/// directories — because an invariant between three values that are always equal cannot fail.
///
/// The sampling technique is validated by `three_separate_swaps_be_observed_mid_generation` in
/// `volucer-watch`, which runs the same loop against the three parts *deliberately* separated and
/// observes the disagreement. Without that, a clean run here would mean nothing.
///
/// Two things run at once: requesters driving a real listener, and samplers reading the handle.
/// The reload happens once, between them.
#[test]
fn a_reload_under_concurrent_requests_is_one_configuration_per_request() {
    let base = std::env::temp_dir().join(format!("volucer-concurrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let first = base.join("first");
    let second = base.join("second");
    // The default site's root, the named site's root and the static layer's root are all distinct
    // — `first`, `first/app` and the file that is only in one of them — so a sample that mixed two
    // generations would have to disagree about something rather than about nothing.
    for root in [&first, &second] {
        std::fs::create_dir_all(root.join("app")).expect("create a site root");
        std::fs::write(
            root.join("app/whoami.txt"),
            root.file_name().unwrap().to_string_lossy().to_string(),
        )
        .expect("write the marker");
    }

    let config_for = |root: &Path| {
        let text = format!(
            r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
static_files = {{ enabled = true }}

[sites.app]
hosts = ["app.test"]
document_root = {app:?}
"#,
            root = root.to_string_lossy(),
            app = root.join("app").to_string_lossy(),
        );
        let config = volucer_core::config::Config::from_toml(&text).expect("config parses");
        config.validate().expect("config validates");
        config
    };

    let one = config_for(&first);
    let sites = Arc::new(Sites::from_config(&one, &first));
    let dispatcher = Dispatcher::from_config(&unreachable_config(), front_controller_routing())
        .expect("no process is started");

    let Some(server) = Server::start_sites(dispatcher, sites, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();
    let reload = server.reload.clone();

    let stop = std::sync::atomic::AtomicBool::new(false);
    let bodies = std::sync::Mutex::new(Vec::new());
    let samples = std::sync::atomic::AtomicUsize::new(0);
    let answers = std::sync::atomic::AtomicUsize::new(0);
    // **The property the post-reload wait is stated in terms of: a request served from the new
    // generation.** A counter would be satisfied by a round trip that started before the swap and
    // finished after it, which is the one interleaving indistinguishable from a reload that never
    // happened.
    let second_seen = std::sync::atomic::AtomicBool::new(false);

    let samples_before = std::thread::scope(|scope| {
        // The invariant sampler. Every trip reads a site, its routing and its static layer *from
        // one snapshot* and checks they describe the same place. A mixture is the only way those
        // three can disagree, and they can only disagree if the one pointer becomes three.
        for _ in 0..2 {
            let reload = reload.clone();
            let stop = &stop;
            let samples = &samples;
            scope.spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let snapshot = reload.current();
                    for host in [Some("app.test"), None] {
                        let resolved = snapshot.resolve(host);
                        let site = resolved.site.document_root.clone();
                        assert_eq!(
                            resolved.routing.document_root, site,
                            "the routing came from a different generation than the site it \
                             resolved: a request would stat one root and render another"
                        );
                        assert_eq!(
                            resolved.statics.document_root, site,
                            "the static layer came from a different generation than the site it \
                             resolved: a request would resolve one root and read another"
                        );
                    }
                    samples.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }

        // Real requests on the same listener, throughout. What these add is that the reload does
        // not *break* a request: a rebuild that left a map without an entry for the site it
        // resolved would fail here rather than in a sampler.
        for _ in 0..4 {
            let address = address.clone();
            let stop = &stop;
            let bodies = &bodies;
            let answers = &answers;
            let second_seen = &second_seen;
            scope.spawn(move || {
                let mut local = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let answer = get_as(&address, "app.test", "/whoami.txt");
                    let body = answer.text();
                    if body == "second" {
                        second_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    local.push((answer.status, body));
                    answers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                bodies.lock().expect("not poisoned").extend(local);
            });
        }

        // Let every reader get into its loop, then apply the reload between them.
        //
        // **The sleeps and the two thresholds this used to assert (`samples > 100`,
        // `bodies.len() > 20`) were all statements about how fast the machine is, and they were the
        // flake.** Eight concurrent copies of this suite failed two or three times per round on
        // runs that were entirely correct: the reload landed, every answer was `200` and every body
        // was `first` or `second`, and the test called the run broken because a loaded box
        // completed fewer than twenty round trips in 200 ms. What the test actually needs is that
        // work happened on *both sides* of the reload, and that is a fact that can be waited for
        // rather than guessed at.
        //
        // So: a completed request **and** a completed sample, each proving a different half. The
        // request proves the old generation was actually being served; the sample proves the
        // invariant loop was already racing. Waiting on only one of them is how this test reported
        // `first=false second=true` — the reload landed before a single request had returned.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while (samples.load(std::sync::atomic::Ordering::Relaxed) == 0
            || answers.load(std::sync::atomic::Ordering::Relaxed) == 0)
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let samples_before = samples.load(std::sync::atomic::Ordering::Relaxed);
        let answers_before = answers.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            samples_before > 0 && answers_before > 0,
            "30s produced no work to race against: {samples_before} sample(s), {answers_before} answer(s)"
        );
        let _replaced = reload.apply(
            Sites::from_config(&config_for(&second), &second),
            std::sync::Arc::new(volucer_http::GrpcGrantsMap::new()),
            std::collections::BTreeMap::new(),
        );
        // **Then wait for the reload to be observable, which is a request that ran under it.**
        // Waiting on a counter alone would be satisfied by a round trip that started before the swap
        // and finished after it — the one interleaving indistinguishable from a reload that never
        // happened. The bound is generous because this wait is expected to end in microseconds and
        // an oversubscribed machine may take a moment to schedule the request thread at all; what
        // it must not do is end before the *property* is true, which is why the condition is the
        // property and not a duration.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !second_seen.load(std::sync::atomic::Ordering::Relaxed)
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        samples_before
    });

    let samples = samples.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        samples > samples_before,
        "the sampler must have been running on both sides of the reload, or the invariant above \
         proves nothing: {samples_before} before, {samples} in total"
    );

    let bodies = bodies.into_inner().expect("not poisoned");

    // **A request is served from one generation or the other, and both are seen.** The previous
    // assertion accepted either body, which means a reload that never reached a single request
    // would pass it — `first` alone satisfies it. The two names exist precisely so that "the reload
    // took effect" is observable here, and the sequential test above is not the only place it can
    // be checked.
    let saw_first = bodies.iter().any(|(_, body)| body == "first");
    let saw_second = bodies.iter().any(|(_, body)| body == "second");
    assert!(
        saw_first && saw_second,
        "the requests must span the reload — one saw `first` and another `second` — or this \
         asserts nothing. {} answer(s), first={saw_first} second={saw_second}",
        bodies.len()
    );
    for (status, body) in &bodies {
        assert_eq!(
            *status, 200,
            "a reload must not break a request in flight: {body:?}"
        );
        assert!(
            body == "first" || body == "second",
            "a request was served body {body:?}, which neither generation's document root holds \
             — the site resolved against one generation and served from another"
        );
    }

    // And the reload took effect, which is what keeps the assertions above from passing against a
    // reload that applied nothing at all — a vacuous assertion.
    assert_eq!(
        get_as(&address, "app.test", "/whoami.txt").text(),
        "second",
        "the reload must be in effect by the end, or the invariants above prove nothing"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// The upstream request path: streaming, the body cap, and concurrency.
//
// These live here rather than in `volucer`'s CLI tests because they need an in-process listener
// with a lowered `HttpLimits` and an origin whose behaviour a test can change — and because an
// upstream needs no PHP, so unlike most of this file they always run rather than skipping.
// ---------------------------------------------------------------------------

#[test]
fn operator_mime_types_apply_to_static_files_and_unknowns_stay_octet_stream() {
    let root = static_root("mime-types");
    std::fs::write(root.join("site.webmanifest"), "{}").expect("write manifest");
    let mut mime_types = std::collections::BTreeMap::new();
    mime_types.insert(
        "webmanifest".to_string(),
        "application/manifest+json".to_string(),
    );
    mime_types.insert("css".to_string(), "text/x-custom".to_string());
    let config = volucer_core::config::StaticConfig {
        enabled: true,
        mime_types,
        ..Default::default()
    };
    let Some(server) = static_server(&root, config) else {
        return;
    };

    let manifest = get(&server.address, "/site.webmanifest");
    assert_eq!(manifest.status, 200, "{manifest:?}");
    assert_eq!(
        manifest.header("content-type"),
        Some("application/manifest+json")
    );

    let css = get(&server.address, "/assets/app.css");
    assert_eq!(css.header("content-type"), Some("text/x-custom"));

    let js = get(&server.address, "/assets/app.js");
    assert_eq!(
        js.header("content-type"),
        Some("text/javascript; charset=utf-8"),
        "a built-in the operator did not override stays"
    );

    let unknown = get(&server.address, "/big.bin");
    assert_eq!(unknown.status, 200, "{unknown:?}");
    assert_eq!(
        unknown.header("content-type"),
        Some("application/octet-stream")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_site_mime_map_overrides_the_server_map_and_inherits_the_rest() {
    let base = std::env::temp_dir().join(format!("volucer-mime-sites-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for root in [base.join("default"), base.join("other")] {
        std::fs::create_dir_all(&root).expect("create a site root");
        std::fs::write(root.join("site.webmanifest"), "{}").expect("write manifest");
        std::fs::write(root.join("style.css"), "body{}").expect("write css");
        std::fs::write(root.join("payload.x-custom"), "x").expect("write custom");
    }
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {default:?}

[server.static_files]
enabled = true

[server.static_files.mime_types]
webmanifest = "application/manifest+json"
"x-custom" = "application/x-server"

[sites.other]
hosts = ["other.test"]
document_root = {other:?}

[sites.other.static_files.mime_types]
".WEBMANIFEST" = "application/x-site-override"
css = "text/x-site-css"
"#,
        default = base.join("default").to_string_lossy(),
        other = base.join("other").to_string_lossy(),
    );
    let config = volucer_core::config::Config::from_toml(&text).expect("config parses");
    config.validate().expect("config validates");
    let sites = Arc::new(Sites::from_config(&config, &base.join("default")));
    let routing = Routing {
        document_root: base.join("default"),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher =
        Dispatcher::from_config(&unreachable_config(), routing).expect("no process is started");
    let Some(server) = Server::start_sites(dispatcher, sites, HttpLimits::default()) else {
        return;
    };
    let address = server.address.clone();

    let type_of = |host: &str, path: &str| {
        let response = get_as(&address, host, path);
        assert_eq!(response.status, 200, "{host}{path}: {response:?}");
        response.header("content-type").map(str::to_string)
    };

    assert_eq!(
        type_of("example.test", "/site.webmanifest").as_deref(),
        Some("application/manifest+json")
    );
    assert_eq!(
        type_of("example.test", "/payload.x-custom").as_deref(),
        Some("application/x-server")
    );
    assert_eq!(
        type_of("example.test", "/style.css").as_deref(),
        Some("text/css; charset=utf-8"),
        "the server did not override css, so the built-in remains"
    );

    assert_eq!(
        type_of("other.test", "/site.webmanifest").as_deref(),
        Some("application/x-site-override"),
        "the site's spelling with a dot and capitals overrides the server's webmanifest"
    );
    assert_eq!(
        type_of("other.test", "/payload.x-custom").as_deref(),
        Some("application/x-server"),
        "an extension the site did not mention is inherited from the server map"
    );
    assert_eq!(
        type_of("other.test", "/style.css").as_deref(),
        Some("text/x-site-css")
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

fn listing_config(listing: bool) -> volucer_core::config::StaticConfig {
    volucer_core::config::StaticConfig {
        enabled: true,
        directory_listing: listing,
        ..Default::default()
    }
}

fn write_listing_file(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, body).expect("write file");
}

#[test]
fn listing_is_off_by_default_and_a_directory_falls_through() {
    let root = static_root("listing-off");
    std::fs::create_dir_all(root.join("empty")).expect("create empty dir");
    let Some(server) = static_server(&root, listing_config(false)) else {
        return;
    };

    for path in ["/empty/", "/empty"] {
        let response = get(&server.address, path);
        assert_eq!(
            response.status, 502,
            "{path} must reach the backend when listing is off: {response:?}"
        );
        assert!(!response.text().contains("Index of"), "{response:?}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_enabled_listing_answers_with_html_headers_and_sorted_links() {
    let root = static_root("listing-on");
    write_listing_file(&root, "docs/b.txt", "b");
    write_listing_file(&root, "docs/a.txt", "a");
    write_listing_file(&root, "docs/sub/nested.txt", "nested");
    let Some(server) = static_server(&root, listing_config(true)) else {
        return;
    };

    let response = get(&server.address, "/docs/");
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(
        response.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(
        response.header("content-length"),
        Some(response.body.len().to_string().as_str())
    );
    let body = response.text();
    assert!(body.starts_with("<!doctype html>"), "{body}");
    assert!(body.contains("<meta charset=\"utf-8\">"), "{body}");
    assert!(body.contains("<style>\n"), "{body}");
    assert!(body.contains("<title>Index of /docs/</title>"), "{body}");
    assert!(body.contains("<h1>Index of /docs/</h1>"), "{body}");
    assert!(
        body.contains("<tr><td><a href=\"../\">../</a></td>"),
        "{body}"
    );
    let sub = body.find("href=\"sub/\">sub/</a>").expect("sub dir");
    let a = body.find("href=\"a.txt\">a.txt</a>").expect("a.txt");
    let b = body.find("href=\"b.txt\">b.txt</a>").expect("b.txt");
    assert!(
        sub < a && a < b,
        "directories first then files by name: {body}"
    );
    assert!(
        body.contains("<th>Name</th><th class=\"size\">Size</th><th>Modified</th>"),
        "size and modified columns are shown: {body}"
    );
    assert!(body.contains(">1 B</td>"), "files show sizes: {body}");
    assert!(
        body.contains("<td class=\"size\">\u{2014}</td>"),
        "directories show no size: {body}"
    );
    assert!(
        body.contains("<td class=\"time\">") && body.contains(" GMT</td>"),
        "files show a UTC modified time: {body}"
    );

    let bare = get(&server.address, "/docs");
    assert_eq!(bare.status, 301, "{bare:?}");
    assert_eq!(bare.header("location"), Some("//example.test/docs/"));

    let head = crate::harness::exchange(
        &server.address,
        b"HEAD /docs/ HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(head.status, 200, "{head:?}");
    assert_eq!(
        head.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(head.header("cache-control"), Some("no-store"));
    assert_eq!(
        head.header("content-length"),
        Some(response.body.len().to_string().as_str()),
        "HEAD keeps the length of the listing it would send"
    );
    assert!(head.body.is_empty(), "HEAD sends no listing body");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_json_listing_answers_with_entries_for_tools() {
    let root = static_root("listing-json");
    write_listing_file(&root, "docs/a.txt", "hello");
    write_listing_file(&root, "docs/.secret", "hidden");
    write_listing_file(&root, "docs/sub/nested.txt", "nested");
    let config = volucer_core::config::StaticConfig {
        enabled: true,
        directory_listing: true,
        directory_listing_format: volucer_core::config::ListFormat::Json,
        ..Default::default()
    };
    let Some(server) = static_server(&root, config) else {
        return;
    };

    let response = get(&server.address, "/docs/");
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(
        response.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(response.header("cache-control"), Some("no-store"));
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(&response.text()).expect("valid JSON array");
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry["name"].as_str().expect("name is a string"))
        .collect();
    assert_eq!(names, vec!["sub", "a.txt"], "dirs first, dotfile hidden");
    assert_eq!(entries[0]["type"], "directory");
    assert_eq!(entries[0]["size"], serde_json::Value::Null);
    assert_eq!(entries[1]["type"], "file");
    assert_eq!(entries[1]["size"], 5);
    assert!(entries[1]["modified"].is_u64(), "modified is unix seconds");
    assert!(
        !response.text().contains("\"..\""),
        "no parent entry in JSON: {:?}",
        response.text()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_listing_escapes_names_and_percent_encodes_hrefs() {
    let root = static_root("listing-escape");
    write_listing_file(&root, "docs/a & b.txt", "x");
    write_listing_file(&root, "docs/100% #1.txt", "x");
    write_listing_file(&root, "docs/caf\u{e9}.txt", "x");
    let Some(server) = static_server(&root, listing_config(true)) else {
        return;
    };

    let response = get(&server.address, "/docs/");
    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    assert!(
        body.contains("<a href=\"a%20&amp;%20b.txt\">a &amp; b.txt</a>"),
        "{body}"
    );
    assert!(
        body.contains("<a href=\"100%25%20%231.txt\">100% #1.txt</a>"),
        "{body}"
    );
    assert!(
        body.contains("<a href=\"caf%C3%A9.txt\">caf\u{e9}.txt</a>"),
        "{body}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_listing_leaves_out_what_the_static_layer_would_not_serve() {
    let root = static_root("listing-filter");
    write_listing_file(&root, "docs/.secret", "hidden");
    write_listing_file(&root, "docs/index.php", "<?php");
    write_listing_file(&root, "docs/bad.sql", "sql");
    write_listing_file(&root, "docs/skip.bin", "bin");
    write_listing_file(&root, "docs/app.js", "js");
    write_listing_file(&root, "docs/only.css", "css");
    write_listing_file(&root, "docs/ok.txt", "txt");
    write_listing_file(&root, "docs/sub/nested.txt", "nested");
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[server.static_files]
enabled = true
directory_listing = true

[server.static_files.extensions]
deny = [".sql"]
skip = [".bin"]
only = [".txt", ".css"]
"#,
        root = root.to_string_lossy()
    );
    let Some(server) = start_from_toml(&text) else {
        return;
    };

    let response = get(&server.address, "/docs/");
    assert_eq!(response.status, 200, "{response:?}");
    let body = response.text();
    for present in ["sub/", "only.css", "ok.txt"] {
        assert!(body.contains(present), "{present} should be listed: {body}");
    }
    for absent in [".secret", "index.php", "bad.sql", "skip.bin", "app.js"] {
        assert!(
            !body.contains(absent),
            "{absent} must not be listed: {body}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_index_file_wins_over_listing_and_the_names_are_tried_in_order() {
    let root = static_root("index-order");
    write_listing_file(&root, "docs/index.htm", "from-htm");
    write_listing_file(&root, "docs/index.html", "from-html");
    write_listing_file(&root, "docs/other.txt", "other");

    let first = volucer_core::config::StaticConfig {
        enabled: true,
        directory_listing: true,
        index_files: vec!["index.htm".to_string(), "index.html".to_string()],
        ..Default::default()
    };
    let Some(server) = static_server(&root, first) else {
        return;
    };
    let response = get(&server.address, "/docs/");
    assert_eq!(response.status, 200, "{response:?}");
    assert_eq!(response.text(), "from-htm", "the first existing index wins");
    drop(server);

    let second = volucer_core::config::StaticConfig {
        enabled: true,
        directory_listing: true,
        index_files: vec!["index.html".to_string(), "index.htm".to_string()],
        ..Default::default()
    };
    let Some(server) = static_server(&root, second) else {
        return;
    };
    let response = get(&server.address, "/docs/");
    assert_eq!(response.text(), "from-html", "the listed order decides");
    drop(server);

    let missing_first = volucer_core::config::StaticConfig {
        enabled: true,
        directory_listing: true,
        index_files: vec!["missing.html".to_string(), "index.htm".to_string()],
        ..Default::default()
    };
    let Some(server) = static_server(&root, missing_first) else {
        return;
    };
    let response = get(&server.address, "/docs/");
    assert_eq!(response.text(), "from-htm", "a missing index is skipped");
    drop(server);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn directory_index_off_serves_the_listing_and_a_root_listing_has_no_parent_link() {
    let root = static_root("listing-noindex");
    write_listing_file(&root, "docs/index.html", "the index page");
    write_listing_file(&root, "docs/file.txt", "file");
    let config = volucer_core::config::StaticConfig {
        enabled: true,
        directory_index: false,
        directory_listing: true,
        ..Default::default()
    };
    let Some(server) = static_server(&root, config) else {
        return;
    };

    let docs = get(&server.address, "/docs/");
    assert_eq!(docs.status, 200, "{docs:?}");
    let body = docs.text();
    assert!(body.contains("Index of /docs/"), "{body}");
    assert!(
        body.contains("href=\"index.html\"") && body.contains("href=\"file.txt\""),
        "index.html is listed as an ordinary file when directory_index is off: {body}"
    );
    assert!(
        body.contains("<tr><td><a href=\"../\">../</a></td>"),
        "a subdirectory listing has a parent link: {body}"
    );

    let bare = get(&server.address, "/docs");
    assert_eq!(
        bare.status, 301,
        "a listable directory redirects to its slash"
    );
    assert_eq!(bare.header("location"), Some("//example.test/docs/"));

    let root_listing = get(&server.address, "/");
    assert_eq!(root_listing.status, 200, "{root_listing:?}");
    let body = root_listing.text();
    assert!(body.contains("Index of /"), "{body}");
    assert!(
        !body.contains("href=\"../\""),
        "the document root listing has no parent link: {body}"
    );
    assert!(body.contains("href=\"assets/\""), "{body}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_route_can_turn_listing_off_or_on_for_its_subtree() {
    let root = static_root("listing-route");
    write_listing_file(&root, "private/secret.txt", "secret");
    write_listing_file(&root, "open/visible.txt", "visible");

    // The site has listing on, and the route turns it off for `/private`.
    let off_text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[server.static_files]
enabled = true
directory_listing = true

[[server.routes]]
path_prefix = "/private"
policy = "static"
directory_listing = false
"#,
        root = root.to_string_lossy()
    );
    let Some(server) = start_from_toml(&off_text) else {
        return;
    };
    let private = get(&server.address, "/private/");
    assert_eq!(
        private.status, 404,
        "the route override turns listing off; policy = static answers 404: {private:?}"
    );
    assert!(!private.text().contains("secret.txt"), "{private:?}");
    let open = get(&server.address, "/open/");
    assert_eq!(
        open.status, 200,
        "listing still applies outside the route: {open:?}"
    );
    assert!(open.text().contains("visible.txt"), "{open:?}");
    drop(server);

    // The site has listing off, and the route turns it on for `/open`.
    let on_text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[server.static_files]
enabled = true

[[server.routes]]
path_prefix = "/open"
policy = "static"
directory_listing = true
"#,
        root = root.to_string_lossy()
    );
    let Some(server) = start_from_toml(&on_text) else {
        return;
    };
    let open = get(&server.address, "/open/");
    assert_eq!(open.status, 200, "{open:?}");
    assert!(open.text().contains("visible.txt"), "{open:?}");
    let bare = get(&server.address, "/open");
    assert_eq!(
        bare.status, 301,
        "a route-listed directory redirects too: {bare:?}"
    );
    assert_eq!(bare.header("location"), Some("//example.test/open/"));
    drop(server);

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_answers_403_with_no_store() {
    use std::os::unix::fs::PermissionsExt;

    let root = static_root("listing-unreadable");
    write_listing_file(&root, "locked/secret.txt", "secret");
    let locked = root.join("locked");
    let Some(server) = static_server(&root, listing_config(true)) else {
        return;
    };
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("make the directory unreadable");
    // Root (the Linux CI container) ignores permission bits; there is nothing to assert there.
    if std::fs::read_dir(&locked).is_ok() {
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let response = get(&server.address, "/locked/");
    let status = response.status;
    let cache_control = response.header("cache-control").map(str::to_string);
    let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
    assert_eq!(status, 403, "{response:?}");
    assert_eq!(cache_control.as_deref(), Some("no-store"));
    assert!(!response.text().contains("secret.txt"), "{response:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_denied_index_name_is_skipped_when_a_later_index_exists() {
    let root = static_root("index-deny");
    write_listing_file(&root, "docs/index.htm", "from-htm");
    write_listing_file(&root, "blocked/index.html", "blocked index");
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}

[server.static_files]
enabled = true
index_files = ["index.html", "index.htm"]

[server.static_files.extensions]
deny = [".html"]
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let served = get(&server.address, "/docs/");
    assert_eq!(served.status, 200, "{served:?}");
    assert_eq!(
        served.text(),
        "from-htm",
        "a missing denied index name must not shadow the next index"
    );

    let refused = get(&server.address, "/blocked/");
    assert_eq!(
        refused.status, 403,
        "a denied index that actually exists is still refused: {refused:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
