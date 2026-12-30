//! `[server.forward_auth]` and `[sites.<name>.forward_auth]`.

use std::path::Path;

use super::*;
use crate::sites::Sites;

fn parse(text: &str) -> Config {
    Config::from_toml(text).expect("parses")
}

const BASE: &str = r#"
[server]
http = "127.0.0.1:8080"
static_files = true
front_controller = "index.php"

[server.forward_auth]
origin = "http://127.0.0.1:9000"
path = "/verify"
"#;

#[test]
fn a_forward_auth_table_parses_validates_and_builds_a_policy() {
    let config = parse(&format!(
        "{BASE}paths = [\"/admin\"]\nexcept = [\"/admin/health\"]\n\
         copy_headers = [\"X-Auth-User\", \"X-Auth-Role\"]\nuser_header = \"X-Auth-User\"\n"
    ));
    config.validate().expect("valid");
    let sites = Sites::from_config(&config, Path::new("/srv/app"));
    let policy = sites
        .default_site()
        .forward_auth
        .as_ref()
        .expect("a default policy");
    assert_eq!(policy.path(), "/verify");
    assert_eq!(policy.timeout(), std::time::Duration::from_secs(5));
    assert_eq!(policy.copy_headers(), ["X-Auth-User", "X-Auth-Role"]);
    assert_eq!(policy.user_header(), Some("X-Auth-User"));
    let scripts = crate::script::ScriptExtensions::php();
    assert!(policy.covers("/admin/users", &scripts));
    assert!(!policy.covers("/admin/health", &scripts));
    assert!(!policy.covers("/public", &scripts));
}

#[test]
fn a_site_inherits_replaces_or_turns_off_the_servers_table() {
    let text = format!(
        "{BASE}\n[sites.plain]\nhosts = [\"plain.test\"]\ndocument_root = \"/srv/plain\"\n\n\
         [sites.open]\nhosts = [\"open.test\"]\ndocument_root = \"/srv/open\"\n\
         forward_auth = false\n\n\
         [sites.own]\nhosts = [\"own.test\"]\ndocument_root = \"/srv/own\"\n\n\
         [sites.own.forward_auth]\norigin = \"http://127.0.0.1:9001\"\npath = \"/auth\"\n"
    );
    let config = parse(&text);
    config.validate().expect("valid");
    let sites = Sites::from_config(&config, Path::new("/srv/default"));

    assert_eq!(
        sites
            .resolve_str("plain.test")
            .forward_auth
            .as_ref()
            .unwrap()
            .path(),
        "/verify",
        "a site that states nothing inherits the server's table"
    );
    assert!(sites.resolve_str("open.test").forward_auth.is_none());
    let own = sites.resolve_str("own.test").forward_auth.clone().unwrap();
    assert_eq!(own.path(), "/auth");
    match own.origin() {
        OriginSpec::Network { host, port, .. } => {
            // The site's origin, not the server's.
            assert_eq!((host.as_str(), *port), ("127.0.0.1", 9001));
        }
        #[cfg(unix)]
        OriginSpec::Socket { .. } => panic!("expected a network origin"),
    }
}

#[test]
fn a_forward_auth_table_that_cannot_work_is_refused_by_name() {
    let base = r#"
[server]
http = "127.0.0.1:8080"

[server.forward_auth]
"#;
    for (keys, needle) in [
        ("origin = \"127.0.0.1:9000\"\npath = \"/verify\"\n", "origin"),
        ("origin = \"http://127.0.0.1:9000\"\n", ".path"),
        ("origin = \"http://127.0.0.1:9000\"\npath = \"verify\"\n", ".path"),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify?x=1\"\n",
            ".path",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify\"\ntimeout = \"0s\"\n",
            ".timeout",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify\"\ncopy_headers = [\"Bad Header\"]\n",
            ".copy_headers",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify\"\nuser_header = \"Bad Header\"\n",
            ".user_header",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify\"\nuser_header = \"Content-Length\"\n",
            "frames the response",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/prüfen\"\n",
            "not valid in a URI path",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify/{user}\"\n",
            "not valid in a URI path",
        ),
        (
            "origin = \"http://127.0.0.1:9000\"\npath = \"/verify\"\npaths = [\"admin\"]\n",
            "start with `/`",
        ),
    ] {
        let err = parse(&format!("{base}{keys}"))
            .validate()
            .expect_err("a bad forward_auth table must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{keys:?}: {message}");
    }
}

#[test]
fn a_forward_auth_tls_table_is_checked_like_an_upstreams() {
    for (tls, needle) in [
        (
            "tls = { certificate = \"certs/client.crt\" }",
            ".tls.key is not",
        ),
        ("tls = { ca = \"\" }", ".tls.ca is empty"),
    ] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n\n\
             [server.forward_auth]\norigin = \"https://127.0.0.1:9000\"\npath = \"/verify\"\n{tls}\n"
        );
        let err = parse(&text)
            .validate()
            .expect_err("a bad forward_auth tls table must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{tls:?}: {message}");
    }
}

/// The forward-auth path must be URI-safe at check time, so covered requests never fail closed
/// at runtime; and validation messages do not carry source indentation.
#[test]
fn a_forward_auth_path_is_checked_against_uri_characters() {
    parse(&format!("{BASE}\n"))
        .validate()
        .expect("a plain path is valid");

    let percent = parse(&BASE.replace("path = \"/verify\"", "path = \"/verify%20now\""));
    percent.validate().expect("a percent-encoded path is valid");

    for (path, needle) in [
        ("/prüfen", "not valid in a URI path"),
        ("/verify/{user}", "not valid in a URI path"),
        (
            "/verify now",
            "no query, fragment, space or control character",
        ),
    ] {
        let config = parse(&BASE.replace("path = \"/verify\"", &format!("path = {path:?}")));
        let message = config.validate().expect_err("must be refused").to_string();
        assert!(message.contains(needle), "{path:?}: {message}");
        assert!(!message.contains("  "), "garbled spacing: {message:?}");
    }

    let config = parse(&format!("{BASE}\ntimeout = \"0s\"\n"));
    let message = config
        .validate()
        .expect_err("zero timeout refused")
        .to_string();
    assert!(message.contains(".timeout"), "{message}");
    assert!(!message.contains("  "), "garbled spacing: {message:?}");
}
