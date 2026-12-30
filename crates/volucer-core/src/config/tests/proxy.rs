//! `[server.proxy] forwarded_for` and a backend's `strip_headers`.
//!
//! Both are validated rather than merely deserialised, and the reason is the same for each: a
//! removal list or a mode that is accepted but does nothing is a line an operator believes is
//! protecting them. The assertions here are therefore about *refusals* as much as about parsing.

use super::*;

/// A configuration with one upstream and whatever `[server.proxy]` body the test wants.
fn config(proxy: &str, backend: &str) -> String {
    format!(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[server.proxy]
{proxy}
[backends.app]
kind = "upstream"
origin = "http://127.0.0.1:3000"
{backend}
"#
    )
}

#[test]
fn forwarded_for_defaults_to_the_mode_that_changes_nothing() {
    let parsed = Config::from_toml(&config(r#"trusted_subnets = ["127.0.0.1"]"#, ""))
        .expect("the configuration parses");
    assert_eq!(
        parsed.server.forwarded_for(),
        ForwardedFor::Append,
        "an absent key must keep the client's value, which is the behaviour that shipped before it"
    );
}

#[test]
fn forwarded_for_is_read_in_the_snake_case_spelling() {
    let parsed = Config::from_toml(&config(
        "trusted_subnets = [\"127.0.0.1\"]\nforwarded_for = \"replace\"",
        "",
    ))
    .expect("the configuration parses");
    assert_eq!(parsed.server.forwarded_for(), ForwardedFor::Replace);
}

#[test]
fn an_unknown_mode_is_refused_rather_than_silently_appended_to() {
    // The failure this prevents: a typo (`"replace "`, `"strip"`, `"overwrite"`) quietly leaving the
    // deployment in the mode it was trying to leave, so an origin that reads left-most stays
    // spoofable while the file says otherwise.
    let err = Config::from_toml(&config(
        "trusted_subnets = [\"127.0.0.1\"]\nforwarded_for = \"overwrite\"",
        "",
    ))
    .expect_err("an unknown mode must not parse");
    let text = err.to_string();
    assert!(
        text.contains("forwarded_for") || text.contains("overwrite"),
        "the error must name what is wrong: {text}"
    );
}

#[test]
fn a_strip_list_keeps_insertion_order_and_is_reachable_through_the_backend() {
    let parsed = Config::from_toml(&config(
        "",
        r#"strip_headers = ["CF-Connecting-IP", "True-Client-IP"]"#,
    ))
    .expect("the configuration parses");
    parsed.validate().expect("the names are valid");

    let upstream = parsed.backends.get("app").expect("the backend exists");
    assert_eq!(
        upstream.strip_headers(),
        ["CF-Connecting-IP".to_string(), "True-Client-IP".to_string()],
        "the order is the operator's, so `check` can print the file as written"
    );
}

#[test]
fn replace_contributes_the_standard_family_to_every_backends_list() {
    // The composition rule: `replace` is a server-wide statement about the address this server
    // resolved, so it must reach every backend without each table repeating it. A `strip_headers`
    // entry is added on top rather than instead.
    let parsed = Config::from_toml(&config(
        "trusted_subnets = [\"127.0.0.1\"]\nforwarded_for = \"replace\"",
        r#"strip_headers = ["CF-Connecting-IP"]"#,
    ))
    .expect("the configuration parses");

    let backend = parsed.backends.get("app").expect("the backend exists");
    let names = parsed.server.stripped_headers(backend);
    for expected in ADDRESS_HEADERS {
        assert!(
            names.iter().any(|name| name == expected),
            "{expected} must be dropped under `replace`, got: {names:?}"
        );
    }
    assert!(names.iter().any(|name| name == "CF-Connecting-IP"));
}

#[test]
fn append_contributes_nothing_and_leaves_only_the_operators_list() {
    // The negative control for the test above: without `replace`, the server adds no names, so a
    // deployment that configured nothing gets an empty list and the request path costs one length
    // check.
    let parsed = Config::from_toml(&config(
        "trusted_subnets = [\"127.0.0.1\"]",
        r#"strip_headers = ["CF-Connecting-IP"]"#,
    ))
    .expect("the configuration parses");
    let backend = parsed.backends.get("app").expect("the backend exists");
    assert_eq!(
        parsed.server.stripped_headers(backend),
        ["CF-Connecting-IP".to_string()]
    );
}

#[test]
fn a_blank_or_malformed_name_is_refused_by_name() {
    // A blank entry matches no header, so the operator's belief that a name is stripped survives
    // every run while the header keeps arriving. There is no warning that would find this later.
    for bad in [
        r#"strip_headers = [""]"#,
        r#"strip_headers = ["   "]"#,
        r#"strip_headers = ["bad name"]"#,
        r#"strip_headers = ["bad:name"]"#,
    ] {
        let parsed = Config::from_toml(&config("", bad)).expect("the TOML parses");
        let err = parsed
            .validate()
            .expect_err("a malformed name must be refused");
        assert!(
            err.to_string().contains("strip_headers"),
            "{bad} must be refused by key name: {err}"
        );
    }
}

#[test]
fn a_name_this_server_must_send_is_refused() {
    // Stripping `Host` would remove what *this* server set, and the backend would answer a request
    // it cannot route. Each of these is a name an operator could reasonably reach for and be wrong
    // about, so each is refused with its own reason rather than one generic message.
    for (header, reason) in [
        ("Host", "site"),
        ("Content-Type", "body"),
        ("Content-Length", "body"),
        ("Connection", "hop-by-hop"),
    ] {
        let spec = format!("strip_headers = [{header:?}]");
        let parsed = Config::from_toml(&config("", &spec)).expect("the TOML parses");
        let err = parsed
            .validate()
            .expect_err("a name this server sends must be refused");
        let text = err.to_string();
        assert!(
            text.contains(reason),
            "{header} must be refused with a reason mentioning {reason:?}: {text}"
        );
    }
}

#[test]
fn one_header_named_twice_is_refused_however_it_is_spelled() {
    // A header name is case-insensitive, so two spellings are one header. Keeping both would mean
    // one line disagrees with the other and only the first matches.
    let parsed = Config::from_toml(&config("", r#"strip_headers = ["X-Real-Ip", "x-real-ip"]"#))
        .expect("the TOML parses");
    let err = parsed.validate().expect_err("a repeat must be refused");
    assert!(
        err.to_string().contains("twice"),
        "the error must say the name is repeated: {err}"
    );
}

#[test]
fn strip_headers_exists_on_every_backend_kind() {
    // The rule is one rule: a name stripped on one kind and not another would leave the hole open
    // the day a deployment changed backend kind. Asserted through the accessor every kind shares,
    // rather than one test per table, so a new kind cannot be added without answering it.
    let text = r#"
[server]
default_backend = "w"
http = "127.0.0.1:8080"
[backends.w]
kind = "worker"
command = "php worker.php"
workers = 1
strip_headers = ["CF-Connecting-IP"]
[backends.e]
kind = "external"
socket = "127.0.0.1:9000"
strip_headers = ["CF-Connecting-IP"]
[backends.c]
kind = "spawn_cgi"
binary = "/usr/bin/php-cgi"
base_port = 9001
strip_headers = ["CF-Connecting-IP"]
[backends.a]
kind = "attach"
relay = "unix:/run/workers.sock"
workers = 1
strip_headers = ["CF-Connecting-IP"]
[backends.u]
kind = "upstream"
origin = "http://127.0.0.1:3000"
strip_headers = ["CF-Connecting-IP"]
"#;
    let parsed = Config::from_toml(text).expect("the configuration parses");
    for name in ["w", "e", "c", "a", "u"] {
        let backend = parsed.backends.get(name).expect("the backend exists");
        assert_eq!(
            backend.strip_headers(),
            ["CF-Connecting-IP".to_string()],
            "backends.{name} must carry the list"
        );
    }
}

#[test]
fn proxy_protocol_is_off_by_default_and_can_be_enabled_for_a_tcp_listener() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let parsed = Config::from_toml(text).expect("the configuration parses");
    parsed.validate().expect("valid");
    assert!(!parsed.server.proxy_protocol);

    let text = r#"
[server]
http = "127.0.0.1:8080"
proxy_protocol = true
"#;
    let parsed = Config::from_toml(text).expect("the configuration parses");
    parsed.validate().expect("valid");
    assert!(parsed.server.proxy_protocol);
}

#[test]
fn proxy_protocol_without_a_tcp_http_listener_is_refused() {
    // FastCGI only: there is no TCP HTTP listener for the header to apply to.
    let parsed =
        Config::from_toml("[server]\nfastcgi = \"127.0.0.1:9000\"\nproxy_protocol = true\n")
            .expect("the configuration parses");
    let err = parsed.validate().expect_err("must be refused");
    assert!(
        err.to_string().contains("server.proxy_protocol"),
        "the refusal must name the key: {err}"
    );

    // A unix HTTP socket is also not a TCP listener. Unix only, because on Windows the unix
    // listener itself is refused earlier with a different message.
    #[cfg(unix)]
    {
        let parsed = Config::from_toml(
            "[server]\nhttp = \"unix:/run/volucer/http.sock\"\nproxy_protocol = true\n",
        )
        .expect("the configuration parses");
        let err = parsed.validate().expect_err("must be refused");
        assert!(
            err.to_string().contains("server.proxy_protocol"),
            "the refusal must name the key: {err}"
        );
    }
}
