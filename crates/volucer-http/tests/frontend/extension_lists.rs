//! `[server.static_files.extensions]`: which extensions this layer answers for.
//!
//! Three lists and one refusal, and the interesting cases are all about *which layer answers*:
//! `deny` must never reach the backend (that is the whole point — RoadRunner's `forbid` forwards to
//! PHP and so protects nothing), `skip` and `only` must hand the request on rather than refuse it,
//! and no list may ever override the script guard.
//!
//! Every test here starts a listener over an unreachable backend, so a `502` is positive evidence
//! that the request left the static layer, and a `403` is positive evidence that it did not.

use volucer_core::config::StaticConfig;

use crate::harness::*;

/// The static configuration with the given lists, serving switched on.
fn with_extensions(
    deny: Option<&[&str]>,
    skip: Option<&[&str]>,
    only: Option<&[&str]>,
) -> StaticConfig {
    let list = |values: Option<&[&str]>| {
        values.map(|values| {
            values
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>()
        })
    };
    StaticConfig {
        enabled: true,
        extensions: volucer_core::config::ExtensionOverrides {
            deny: list(deny),
            skip: list(skip),
            only: list(only),
            forbid: None,
        },
        ..StaticConfig::default()
    }
}

/// A refused extension is a `403` with no-store, and the backend is never asked.
///
/// The status and the header together are the contract: `403` says "this is an access decision"
/// rather than "there is no such file", and `no-store` is what stops a cache from keeping it —
/// `403` is not heuristically cacheable, which is exactly why it was chosen over `404` or `410`.
#[test]
fn a_denied_extension_is_refused_before_the_backend_is_consulted() {
    let root = static_root("denied");
    std::fs::write(root.join("dump.sql"), "INSERT INTO secrets VALUES (1);").expect("write");
    let Some(server) = static_server(&root, with_extensions(Some(&["sql"]), None, None)) else {
        return;
    };

    let response = get(&server.address, "/dump.sql");
    assert_eq!(
        response.status, 403,
        "a denied extension is an access decision, not a missing file: {response:?}"
    );
    assert_eq!(
        response.header("cache-control"),
        Some("no-store"),
        "a refusal must not be cached: {response:?}"
    );
    assert!(
        !response.text().contains("secrets"),
        "the refused file's contents leaked: {response:?}"
    );

    // Everything else is untouched: an extension in no list keeps behaving exactly as it did.
    let untouched = get(&server.address, "/assets/app.css");
    assert_eq!(
        untouched.status, 200,
        "an unlisted extension must still be served: {untouched:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Deny is case-insensitive, and matches on the suffix rather than on the name.
#[test]
fn a_denied_extension_matches_case_insensitively_and_by_suffix() {
    let root = static_root("denied-case");
    std::fs::write(root.join("dump.sql"), "secret").expect("write");
    let Some(server) = static_server(&root, with_extensions(Some(&["sql"]), None, None)) else {
        return;
    };

    for path in ["/dump.sql", "/DUMP.SQL", "/Dump.Sql"] {
        assert_eq!(
            get(&server.address, path).status,
            403,
            "{path} must be refused"
        );
    }
    // A file merely *containing* the extension is not one.
    std::fs::write(root.join("dump.sql.txt"), "fine").expect("write");
    assert_eq!(
        get(&server.address, "/dump.sql.txt").status,
        200,
        "only a real suffix match is a denial"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `skip` hands the request to the backend and produces no status of its own.
///
/// The `502` is the assertion: the backend is unreachable, so a reached backend is a failed
/// response. A `403` here would mean `skip` had been implemented as a refusal, which is RoadRunner's
/// `forbid` bug in the other direction.
#[test]
fn a_skipped_extension_reaches_the_backend_instead_of_being_served() {
    let root = static_root("skipped");
    let Some(server) = static_server(&root, with_extensions(None, Some(&["php"]), None)) else {
        return;
    };

    let response = get(&server.address, "/index.php");
    assert_eq!(
        response.status, 502,
        "a skipped extension goes to the backend, which is unreachable here: {response:?}"
    );
    assert!(
        !response.text().contains("SECRET-SOURCE"),
        "the script's source leaked: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// An allowlist narrows what this layer serves, and everything else is handed on.
///
/// The `502` on an unlisted path is deliberate and load-bearing: a front controller must still work,
/// so a path this layer declines is application input rather than a `404` from here.
#[test]
fn an_allowlist_hands_unlisted_extensions_to_the_backend() {
    let root = static_root("allowlist");
    std::fs::write(root.join("notes.txt"), "listed").expect("write");
    let Some(server) = static_server(&root, with_extensions(None, None, Some(&["css", "txt"])))
    else {
        return;
    };

    assert_eq!(
        get(&server.address, "/assets/app.css").status,
        200,
        "a listed extension is served"
    );
    assert_eq!(
        get(&server.address, "/notes.txt").status,
        200,
        "a listed extension is served"
    );
    assert_eq!(
        get(&server.address, "/assets/app.js").status,
        502,
        "an unlisted extension is the application's business, not a 404"
    );
    // A path with no extension is outside the allowlist too — which is what keeps a front
    // controller working, and is the case that would break if `only` answered 404.
    assert_eq!(
        get(&server.address, "/about").status,
        502,
        "a path with no extension must still reach the application"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// An empty allowlist is no allowlist, not an empty one.
///
/// The distinction is the reason the field is an `Option`: `only = []` in a file is an operator
/// writing an empty list on purpose, and reading that as "serve nothing" would take a working
/// deployment and stop every static file.
#[test]
fn an_empty_allowlist_means_no_allowlist() {
    let root = static_root("allowlist-empty");
    let Some(server) = static_server(&root, with_extensions(None, None, Some(&[]))) else {
        return;
    };

    assert_eq!(
        get(&server.address, "/assets/app.css").status,
        200,
        "an empty `only` must not refuse everything"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The three lists together: `deny` beats `skip`, and both are legal together.
///
/// Refusing the pair would be wrong — a file inherited from `[server]` may deny what a site skips —
/// so the only question is which answer the client gets, and it is the stronger one.
#[test]
fn deny_wins_over_skip_for_the_same_extension() {
    let root = static_root("deny-and-skip");
    std::fs::write(root.join("dump.sql"), "secret").expect("write");
    let Some(server) = static_server(
        &root,
        with_extensions(Some(&["sql", "php"]), Some(&["sql", "php"]), None),
    ) else {
        return;
    };

    assert_eq!(
        get(&server.address, "/dump.sql").status,
        403,
        "deny answers, not skip, when both name the extension"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// **No list can override the script guard.**
///
/// This is the security property the whole feature has to preserve: `only = [".php"]` must not turn
/// a script into a servable file, and `deny = [".php"]` may only make the guard's decline stronger.
#[test]
fn an_allowlist_naming_php_still_cannot_disclose_source() {
    let root = static_root("allowlist-php");
    let Some(server) = static_server(&root, with_extensions(None, None, Some(&["php", "css"])))
    else {
        return;
    };

    let response = get(&server.address, "/index.php");
    assert_ne!(
        response.status, 200,
        "a script must never be served as a file, whatever `only` says: {response:?}"
    );
    assert!(
        !response.text().contains("SECRET-SOURCE"),
        "the script's source leaked through an allowlist: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `deny = [".php"]` upgrades the guard's decline into a refusal, and still discloses nothing.
#[test]
fn denying_php_refuses_it_rather_than_handing_it_on() {
    let root = static_root("deny-php");
    let Some(server) = static_server(&root, with_extensions(Some(&["php"]), None, None)) else {
        return;
    };

    let response = get(&server.address, "/index.php");
    assert_eq!(
        response.status, 403,
        "a denied script is refused rather than dispatched: {response:?}"
    );
    assert!(!response.text().contains("SECRET-SOURCE"), "{response:?}");

    let _ = std::fs::remove_dir_all(&root);
}

/// The allowlist governs the directory index too, because `index.html` is a file like any other.
///
/// Asserted explicitly because it is the interaction an operator hits first: `only = [".css"]`
/// silently stops `/docs/` answering, and that must be a predictable consequence rather than a
/// surprise.
#[test]
fn the_allowlist_governs_the_directory_index() {
    let root = static_root("allowlist-index");
    let with_html = with_extensions(None, None, Some(&["css", "html"]));
    let Some(server) = static_server(&root, with_html) else {
        return;
    };
    assert_eq!(
        get(&server.address, "/assets/").status,
        200,
        "index.html is in the list, so a directory still answers"
    );
    drop(server);

    let without_html = with_extensions(None, None, Some(&["css"]));
    let Some(server) = static_server(&root, without_html) else {
        return;
    };
    assert_eq!(
        get(&server.address, "/assets/").status,
        502,
        "index.html is not in the list, so the directory is the application's"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A route root is subject to the same lists, checked against the **request** path.
///
/// The distinction matters: a route root strips its prefix before joining the path, so a list
/// matched against the stripped path would judge a file by a name the client never asked for.
#[test]
fn a_routes_extension_lists_apply_to_the_request_path() {
    let root = static_root("route-lists");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).expect("create the mount");
    std::fs::write(downloads.join("report.sql"), "secret").expect("write");

    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root:?}\n\
         [server.static_files]\nenabled = true\n\
         [server.static_files.extensions]\ndeny = [\".sql\"]\n\
         [[server.routes]]\npath_prefix = \"/downloads\"\nroot = {downloads:?}\npolicy = \"static\"\n",
        root = root.to_string_lossy(),
        downloads = downloads.to_string_lossy(),
    );
    let Some(server) = crate::harness::start_from_toml(&config) else {
        return;
    };

    assert_eq!(
        get(&server.address, "/downloads/report.sql").status,
        403,
        "a denied extension under a mount is still denied"
    );

    let _ = std::fs::remove_dir_all(&root);
}
