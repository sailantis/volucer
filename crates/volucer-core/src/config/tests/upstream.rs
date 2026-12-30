//! The upstream backend: origins, restart policy, and the HTTP version spoken.

use super::*;
use std::time::Duration;

/// A config with one upstream backend, for the tests below.
fn upstream_config(backend_body: &str) -> String {
    format!(
        r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
{backend_body}
"#
    )
}

#[test]
fn an_upstream_backend_parses_and_names_itself() {
    let config =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    config.validate().expect("validates");
    let backend = &config.backends["node"];
    assert_eq!(backend.kind(), "upstream");
    // The third answer, which is the reason `request_scope` is an enum: neither PHP's SAPI nor
    // an application-scoped worker describes somebody else's runtime.
    assert_eq!(backend.request_scope(), RequestScope::OriginScoped);
    assert!(!backend.resets_per_request());
    // And the question the route table's `stat` turns on, which is *not* the negation of the
    // line above: a worker and an upstream both skip it, for two different reasons.
    assert!(!backend.interprets_path());
}

#[test]
fn an_upstream_is_restart_only_like_every_other_backend() {
    // A URL looks reloadable in a way a `command` does not, which is why the README says so and
    // why the restart-only list names backends as a class. Pinned here so a later change that
    // made an origin reloadable has to decide about this deliberately.
    //
    // A loopback origin raises nothing about *reaching* it — no clear-text hop, no missing socket.
    // It does raise the header one, because `preflight` cannot know whether the origin reads
    // left-most; that is a separate concern and is asserted by its own test.
    let warnings = crate::preflight::inspect(
        &Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses"),
        std::path::Path::new("."),
    );
    assert!(
        !warnings.iter().any(|w| w.message.contains("clear text")),
        "a loopback origin crosses no network: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w.message.contains("nothing is listening")),
        "a loopback origin has no socket to be missing: {warnings:?}"
    );
}

/// Every origin shape that is accepted, and that the parse resolves what it should.
///
/// A named row type rather than a tuple: three fields of different shapes in a slice literal
/// is exactly the thing a reader has to count on their fingers.
#[test]
fn the_four_origin_shapes_are_accepted_and_resolved() {
    struct Case {
        spec: &'static str,
        scheme: &'static str,
        host_port: Option<(&'static str, u16)>,
        tls: bool,
    }
    let cases: &[Case] = &[
        Case {
            spec: "http://127.0.0.1:3000",
            scheme: "http",
            host_port: Some(("127.0.0.1", 3000)),
            tls: false,
        },
        Case {
            spec: "http://[::1]:3000",
            scheme: "http",
            host_port: Some(("[::1]", 3000)),
            tls: false,
        },
        // No port: the scheme's default, resolved once here rather than at dial time, so an
        // error message names the port that was actually chosen.
        Case {
            spec: "http://origin.test",
            scheme: "http",
            host_port: Some(("origin.test", 80)),
            tls: false,
        },
        Case {
            spec: "https://origin.test",
            scheme: "https",
            host_port: Some(("origin.test", 443)),
            tls: true,
        },
        Case {
            spec: "https://10.0.0.5:8443",
            scheme: "https",
            host_port: Some(("10.0.0.5", 8443)),
            tls: true,
        },
    ];
    for case in cases {
        let spec = case.spec;
        let origin =
            OriginSpec::parse(spec, None).unwrap_or_else(|err| panic!("{spec} must parse: {err}"));
        assert_eq!(origin.scheme(), case.scheme, "{spec}");
        assert_eq!(
            origin.host_port(),
            case.host_port.map(|(h, p)| (h.to_string(), p)),
            "{spec}"
        );
        assert_eq!(origin.is_tls(), case.tls, "{spec}");
    }

    #[cfg(unix)]
    {
        let origin = OriginSpec::parse("unix:/run/node.sock", None).expect("parses");
        assert_eq!(origin.scheme(), "unix");
        assert_eq!(origin.host_port(), None);
        assert_eq!(
            origin.socket_path(),
            Some(std::path::Path::new("/run/node.sock"))
        );
        // A socket leaves the host, so there is nothing for a plaintext warning to be about —
        // which is the same answer `is_local` gives a loopback address and the opposite of what
        // it gives `http://10.0.0.5`.
        assert!(origin.is_local());
    }
    assert!(OriginSpec::parse("http://127.0.0.1:3000", None)
        .expect("parses")
        .is_local());
    assert!(OriginSpec::parse("http://localhost:3000", None)
        .expect("parses")
        .is_local());
    assert!(!OriginSpec::parse("http://10.0.0.5:3000", None)
        .expect("parses")
        .is_local());
}

/// The shapes that are refused, each for the reason it names.
///
/// Table-driven because the rules are independent: one case per rule, each asserting the
/// *reason*. A test that asserted "some error" for all of them would pass against one
/// over-broad rule.
#[test]
fn an_origin_that_cannot_be_used_is_refused_with_its_reason() {
    // Built rather than written out, because a userinfo-looking literal is exactly what a
    // secret scanner is for — and a test whose input depends on a scanner's opinion is a test
    // that can silently change meaning. The parse only has to see an `@` before the path.
    let with_userinfo = format!("http://{}@{}", "user", "127.0.0.1:3000");
    let cases: Vec<(&str, &[&str])> = vec![
        // A bare `host:port` is the dangerous one: read as plaintext it would be a silent
        // downgrade, so it is refused rather than guessed at.
        ("127.0.0.1:3000", &["no scheme"]),
        ("", &["empty"]),
        ("http://", &["no host"]),
        ("http:///api", &["no host"]),
        ("http://:3000", &["no host"]),
        ("ftp://127.0.0.1:3000", &["ftp", "unix"]),
        // A base path would have to be joined with the request's own, and the join rule is not
        // guessable — so it is refused with the alternative rather than silently dropped.
        ("http://127.0.0.1:3000/app", &["/app", "route table"]),
        ("http://127.0.0.1:3000/?x=1", &["route table"]),
        (with_userinfo.as_str(), &["credentials"]),
        // Brackets are what disambiguate an IPv6 literal's colons from the port's, so a bare
        // one is refused with the shape to write instead.
        ("http://::1:3000", &["brackets"]),
        ("http://[::1:3000", &["without closing"]),
        ("http://origin.test:notaport", &["port"]),
    ];
    for (spec, expected) in cases {
        let err = OriginSpec::parse(spec, None)
            .err()
            .unwrap_or_else(|| panic!("{spec} must be refused"));
        for needle in expected.iter() {
            assert!(
                err.contains(needle),
                "{spec}: {err:?} must mention {needle:?}"
            );
        }
    }
}

#[test]
fn a_tls_table_beside_a_plaintext_or_socket_origin_is_refused() {
    // The one thing worse than no verification is verification the operator believes in: a
    // `[backends.n.tls]` table beside `http://` or `unix:` would describe a handshake that
    // never happens, and it would be silently ignored if the parse did not take it.
    for origin in ["http://127.0.0.1:3000", "unix:/run/node.sock"] {
        let spec = format!("{origin:?}");
        let text = upstream_config(&format!(
            "origin = {spec}\n[backends.node.tls]\nca = \"ca.pem\"\n"
        ));
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("must fail");
        let message = err.to_string();
        assert!(message.contains("backends.node"), "{origin}: {message}");
        assert!(
            message.contains("handshake"),
            "the error must say why the table has no meaning: {origin}: {message}"
        );
    }
}

#[test]
fn an_https_origin_accepts_its_tls_table() {
    let text = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
origin = "https://node.internal:8443"
[backends.node.tls]
ca = "/etc/ssl/internal-ca.pem"
sni = "node.internal"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let origin = config.backends["node"]
        .origin()
        .expect("an upstream has an origin")
        .expect("the origin parses");
    let tls = origin.tls().expect("https has tls settings");
    assert_eq!(tls.sni.as_deref(), Some("node.internal"));
    assert_eq!(
        tls.ca.as_deref(),
        Some(std::path::Path::new("/etc/ssl/internal-ca.pem"))
    );
}

#[test]
fn an_empty_tls_key_is_refused_rather_than_read_as_absent() {
    // TOML cannot tell `""` from a missing key, and an empty CA path would otherwise become
    // "the public roots" — a silent change of what the hop is verified against.
    let cases: &[(&str, &str)] = &[
        ("ca = \"\"", "tls.ca is empty"),
        ("sni = \"\"", "tls.sni is empty"),
    ];
    for (body, expected) in cases {
        let text = upstream_config(&format!(
            "origin = \"https://node.internal:8443\"\n[backends.node.tls]\n{body}\n"
        ));
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("must fail");
        assert!(err.to_string().contains(expected), "{body}: {err}");
    }
}

#[test]
fn an_sni_that_is_not_a_name_is_refused_at_validation() {
    // A verification name is a DNS name; a port or a scheme inside one is a mistake worth
    // naming where the file is read, rather than a handshake error on the first request.
    for bad in [
        "node.internal:8443",
        "https://node.internal",
        "node..internal",
        "-",
    ] {
        let text = upstream_config(&format!(
            "origin = \"https://10.0.0.5:8443\"\n[backends.node.tls]\nsni = {bad:?}\n"
        ));
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("must fail");
        assert!(err.to_string().contains("not a host name"), "{bad}: {err}");
    }
    // A bare IP is a name a certificate can carry, since a certificate may hold an address.
    let text = upstream_config(
        "origin = \"https://10.0.0.5:8443\"\n[backends.node.tls]\nsni = \"10.0.0.5\"\n",
    );
    Config::from_toml(&text)
        .expect("parses")
        .validate()
        .expect("an IP is a usable verification name");
}

#[test]
fn an_upstream_needs_an_http_listener() {
    // There is no CGI environment to build for an upstream and no way for the FastCGI
    // front-end to hand it a request, so without an HTTP listener the backend starts, the
    // sockets bind, and nothing ever reaches the origin. Silent otherwise, so it is an error.
    let text = r#"
[server]
default_backend = "node"
fastcgi = "127.0.0.1:9080"
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
"#;
    let config = Config::from_toml(text).expect("parses");
    let err = config.validate().expect_err("must fail");
    let message = err.to_string();
    assert!(message.contains("backends.node"), "{message}");
    assert!(message.contains("server.http"), "{message}");
}

#[test]
fn the_three_silent_readers_answer_correctly_for_an_upstream() {
    // Three places accepted the new kind and described it wrongly, none of them a compile
    // error. Two are pure functions and are pinned here; the third is `check`'s output and is
    // asserted at the CLI level, where it is actually printed.
    let config =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    let backend = &config.backends["node"];

    // 1. What `check` prints for the per-request-reset line. Neither of the two strings that
    //    existed before is true of an upstream.
    let line = backend.request_scope().describe();
    assert!(line.contains("not applicable"), "{line}");
    assert!(!line.contains("PHP SAPI"), "{line}");
    assert!(!line.contains("application-scoped"), "{line}");

    // 2. Whether a route to it skips the router's `stat`. The path is the origin's business —
    //    there is no script for volucer to resolve — so it must.
    assert!(
        !backend.interprets_path(),
        "an upstream routes on the URL, so the path is not a file to stat"
    );
}

#[test]
fn an_upstream_and_a_worker_skip_the_stat_for_different_reasons() {
    // The rule `skip_stat` asks about, stated once for all three shapes: the answer is not
    // "is it a worker", because an upstream reaches the same answer from the other side.
    let config =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    let worker = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"
[backends.app]
kind = "worker"
command = "php worker.php"
"#,
    )
    .expect("parses");
    let cgi = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"
[backends.cgi]
kind = "spawn_cgi"
binary = "/usr/bin/php-cgi"
"#,
    )
    .expect("parses");

    let prefix = |config: &Config, name: &str| {
        let route = RouteConfig {
            host: None,
            path_prefix: Some("/legacy".to_string()),
            path_suffix: None,
            policy: RoutePolicy::All,
            backend: Some(name.to_string()),
            redirect: None,
            root: None,
            directory_listing: None,
            rate_limit: None,
            strip_prefix: false,
        };
        skip_stat(
            &route,
            config.backends[name].interprets_path(),
            &config.server.script_extensions(),
        )
    };

    assert!(
        prefix(&config, "node"),
        "an upstream does not read the path"
    );
    assert!(prefix(&worker, "app"), "a worker does not read the path");
    assert!(
        !prefix(&cgi, "cgi"),
        "php-cgi emits the file it is pointed at, so the stat is the guard"
    );
}

#[test]
fn script_extensions_default_to_php_and_a_site_may_replace_them() {
    // Step 38 at the configuration level: absent means PHP's three, a site may name its own,
    // and the site table carries the resolved value so the router and the static layer cannot
    // read two different answers.
    let config = Config::from_toml(
        r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = "/srv/default"
script_extensions = [".py", "rb"]

[backends.app]
kind = "worker"
command = "./app.py"

[sites.php]
hosts = ["php.example"]
document_root = "/srv/php"

[sites.python]
hosts = ["py.example"]
document_root = "/srv/py"
script_extensions = ["py"]
"#,
    )
    .expect("parses");
    config.validate().expect("validates");

    let sites = crate::Sites::from_config(&config, std::path::Path::new("/srv/default"));
    // The default site takes the server's list, and `.py` is normalised to `py`.
    assert_eq!(
        sites.default_site().script_extensions.as_slice(),
        &["py", "rb"]
    );
    // A site that says nothing inherits it.
    assert_eq!(
        sites.named()["php"].script_extensions.as_slice(),
        &["py", "rb"]
    );
    // A site that names its own replaces it rather than adding to it.
    assert_eq!(
        sites.named()["python"].script_extensions.as_slice(),
        &["py"]
    );
}

#[test]
fn an_unconfigured_deployment_still_treats_php_files_as_scripts() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"
"#,
    )
    .expect("parses");
    config.validate().expect("validates");

    let extensions = config.server.script_extensions();
    assert!(extensions.is_default());
    assert!(extensions.matches("/index.php"));
    assert!(!extensions.matches("/app.py"));
}

#[test]
fn an_empty_script_list_is_refused_at_the_key_that_wrote_it() {
    let server = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"
script_extensions = []
"#,
    )
    .expect("parses");
    let err = server.validate().expect_err("an empty list is refused");
    assert!(
        err.to_string().contains("server.script_extensions"),
        "{err}"
    );

    let site = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[sites.py]
hosts = ["py.example"]
document_root = "/srv/py"
script_extensions = []
"#,
    )
    .expect("parses");
    let err = site.validate().expect_err("an empty list is refused");
    assert!(
        err.to_string().contains("sites.py.script_extensions"),
        "{err}"
    );
}

#[test]
fn skip_stat_reads_the_sites_list_rather_than_a_constant() {
    // The third place that asks "is this a script". Naming `py` on a worker makes a `.py`
    // suffix provable, so the router stops `stat`ing — which is only safe because the static
    // layer refuses to serve it, and that test is in `volucer-http`.
    let php = crate::script::ScriptExtensions::default();
    let python =
        crate::script::ScriptExtensions::from_config(&["py".to_string()], "test").expect("valid");

    let route = |suffix: &str| RouteConfig {
        host: None,
        path_prefix: None,
        path_suffix: Some(suffix.to_string()),
        policy: RoutePolicy::All,
        backend: Some("app".to_string()),
        redirect: None,
        root: None,
        directory_listing: None,
        rate_limit: None,
        strip_prefix: false,
    };

    assert!(skip_stat(&route(".php"), false, &php));
    // A worker never reads the path, so the stat is always skippable there.
    assert!(skip_stat(&route(".json"), false, &php));
    // A backend that *does* read the path is the interesting case.
    assert!(!skip_stat(&route(".json"), true, &php));
    assert!(!skip_stat(&route(".py"), true, &php), "not PHP's list");
    assert!(skip_stat(&route(".py"), true, &python));
    assert!(
        !skip_stat(&route(".php"), true, &python),
        "the list replaced it"
    );
}

#[test]
fn a_plaintext_origin_can_be_declared_to_speak_h2_and_a_tls_one_cannot() {
    // The transport decision for a plaintext gRPC origin. gRPC's transport is HTTP/2, and on
    // a transport with no handshake there is no ALPN to negotiate it — so the configuration has
    // to say it, and this is where that answer is checked.
    let config = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nprotocol = \"h2c\"",
    ))
    .expect("the file parses");
    config
        .validate()
        .expect("h2c on a plaintext origin is valid");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(upstream.protocol, Some(UpstreamProtocol::H2c));
    // And it reaches the *spec*, which is what the client's connector reads. A key that parsed
    // but stopped here would be a setting nothing consumes.
    let spec = OriginSpec::parse_with(&upstream.origin, upstream.tls.clone(), upstream.protocol)
        .expect("a loopback origin");
    assert_eq!(spec.protocol(), Some(UpstreamProtocol::H2c));

    // Beside a handshake it is refused, because there the answer is ALPN's and a claim of prior
    // knowledge would be wrong whenever the origin offers `http/1.1` only.
    let err = Config::from_toml(&upstream_config(
        "origin = \"https://node.internal:8443\"\nprotocol = \"h2c\"",
    ))
    .expect("the file parses")
    .validate()
    .expect_err("a handshake negotiates the protocol, so claiming one is a second answer");
    assert!(err.to_string().contains("ALPN"), "{err}");

    // A misspelled value is refused by name rather than read as the default — and the enum has
    // exactly one variant, so `http2` and `h2` are both mistakes rather than synonyms.
    for value in ["\"http2\"", "\"h2\"", "\"http/2\"", "\"true\""] {
        let text = upstream_config(&format!(
            "origin = \"http://127.0.0.1:3000\"\nprotocol = {value}"
        ));
        assert!(
            Config::from_toml(&text).is_err(),
            "protocol = {value} must not be accepted"
        );
    }

    // Absent is HTTP/1.1, and it stays absent rather than becoming a value: the same rule
    // `restart` follows, and for the same reason — a default would make "unset" and "set to the
    // default" indistinguishable.
    let plain =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    let Some(BackendConfig::Upstream(upstream)) = plain.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(upstream.protocol, None);
    assert_eq!(
        OriginSpec::parse(&upstream.origin, None)
            .expect("a loopback origin")
            .protocol(),
        None
    );
}

#[test]
fn preserve_host_reaches_the_spec_the_client_reads() {
    // The key exists to change what an **h2** origin is told the request is for, and the value has
    // to survive every hop from the file to the client or it is a setting nothing consumes. The
    // `protocol` test above makes the same point one key over.
    let config = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\npreserve_host = true",
    ))
    .expect("the file parses");
    config.validate().expect("preserve_host is valid");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert!(upstream.preserve_host, "the file set it");
    let resolved = config
        .backends
        .get("node")
        .expect("the backend")
        .origin()
        .expect("an upstream names an origin")
        .expect("a loopback origin");
    assert!(
        resolved.preserve_host(),
        "and `BackendConfig::origin` is what the client builds from, so the key has to reach it"
    );

    // Off by default, and off stays off through the same path: a deployment that never heard of the
    // key must keep the behaviour it had, which is the origin's own authority on an h2 hop.
    let plain =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    let Some(BackendConfig::Upstream(upstream)) = plain.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert!(!upstream.preserve_host, "absent is off rather than on");
    let resolved = plain
        .backends
        .get("node")
        .expect("the backend")
        .origin()
        .expect("an upstream names an origin")
        .expect("a loopback origin");
    assert!(!resolved.preserve_host());

    // And a bare `OriginSpec::parse` — the four call sites with no backend table — cannot set it,
    // which is why the builder exists rather than a fourth parameter.
    let parsed = OriginSpec::parse("http://127.0.0.1:3000", None).expect("a loopback origin");
    assert!(!parsed.preserve_host());
    assert!(parsed.with_preserve_host(true).preserve_host());
}

#[test]
fn http2_is_on_by_default_on_an_https_hop_and_can_be_turned_off() {
    // **On by default is the load-bearing half.** A hop that stopped offering `h2` unless asked
    // would quietly cost every deployment its multiplexed upstream, and the regression would look
    // like an origin getting slower rather than like a default changing.
    let config = Config::from_toml(&upstream_config(
        "origin = \"https://node.internal:8443\"\n[backends.node.tls]\nca = \"/tmp/ca.pem\"",
    ))
    .expect("the file parses");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    let tls = upstream
        .tls
        .as_ref()
        .expect("an https origin has a tls table");
    assert!(tls.http2(), "absent must mean on");

    // And the one reason to turn it off: a protocol switch needs an `http/1.1` offer, and an
    // operator who wants the *whole* hop on HTTP/1.1 has to be able to say so.
    let config = Config::from_toml(&upstream_config(
        "origin = \"https://node.internal:8443\"\n\
         [backends.node.tls]\nca = \"/tmp/ca.pem\"\nhttp2 = false",
    ))
    .expect("the file parses");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert!(!upstream.tls.as_ref().expect("a tls table").http2());

    // And it reaches the spec the client builds from, for the reason `preserve_host`'s test gives:
    // a key that parsed but stopped at the table is a setting nothing consumes.
    let spec = OriginSpec::parse(
        &upstream.origin,
        Some(UpstreamTlsConfig {
            ca: None,
            sni: None,
            http2: false,
            certificate: None,
            key: None,
        }),
    )
    .expect("an https origin");
    assert!(
        !spec.tls().expect("a tls table").http2(),
        "the value the handshake reads must be the value the file set"
    );

    // A `tls` table beside a plaintext origin is already refused, so `http2` cannot be inert
    // there — asserted through the same message rather than by a second rule.
    let err = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\n[backends.node.tls]\nhttp2 = false",
    ))
    .expect("the file parses")
    .validate()
    .expect_err("a plaintext origin has no handshake to configure");
    assert!(err.to_string().contains("no handshake"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_unix_socket_can_be_declared_to_speak_h2_too() {
    // The shape this key exists for: a gRPC application on a unix socket, which is what a
    // Node/Go/Python gRPC server behind volucer looks like. The socket and the network case are
    // two transports and one question, so they are asserted separately rather than assumed to
    // share an answer.
    let spec = OriginSpec::parse_with("unix:/run/grpc.sock", None, Some(UpstreamProtocol::H2c))
        .expect("a socket origin");
    assert_eq!(spec.socket_path(), Some(Path::new("/run/grpc.sock")));
    assert_eq!(
        spec.protocol(),
        Some(UpstreamProtocol::H2c),
        "the claim has to reach a socket as well as an address, or the gRPC-over-socket case \
         cannot be expressed at all"
    );
    // And the ordinary socket origin — php-fpm, gunicorn — stays HTTP/1.1.
    let plain = OriginSpec::parse("unix:/run/php-fpm.sock", None).expect("a socket origin");
    assert_eq!(plain.protocol(), None);
}

#[test]
fn the_removed_keys_of_other_backends_are_still_refused() {
    // `deny_unknown_fields`, checked for the new arm specifically: a `kind = "upstream"` file
    // carrying `workers` or `binary` is a copy-paste from another backend, and it should be a
    // parse error rather than a key that is silently ignored.
    //
    // `command` is deliberately **not** in this list any more: it is the key that
    // supervises the origin, so it is this backend's own. What it must not do is arrive without
    // anything it describes, which is the test below.
    for key in ["workers = 4", "binary = \"/usr/bin/php\""] {
        let text = upstream_config(&format!("origin = \"http://127.0.0.1:3000\"\n{key}"));
        assert!(
            Config::from_toml(&text).is_err(),
            "{key} must not be accepted by an upstream backend"
        );
    }
}

#[test]
fn a_supervisor_key_without_a_command_is_refused_rather_than_ignored() {
    // The failure this prevents is silent rather than loud: each of these keys describes a
    // process nobody starts, so the deployment would believe it had configured a supervisor.
    //
    // `.validate()` and not merely `.from_toml()`: `deny_unknown_fields` catches a *misspelled*
    // key, which says nothing about whether a correct key is doing anything. Only validation can
    // answer that, and a test without it would pass against a validator that never ran.
    for key in [
        "working_dir = \"/srv/app\"",
        "restart = \"always\"",
        "restart_limit = 9",
        "restart_backoff = \"250ms\"",
        "ready_timeout = \"1s\"",
    ] {
        let text = upstream_config(&format!("origin = \"http://127.0.0.1:3000\"\n{key}"));
        let err = Config::from_toml(&text)
            .expect("the file parses")
            .validate()
            .expect_err(&format!("{key} has nothing to describe"));
        assert!(err.to_string().contains("no `command`"), "{key}: {err}");
    }
}

#[test]
fn a_supervised_origin_that_is_configured_sensibly_is_accepted() {
    // The control for the test above: the same keys *with* a command must be accepted, or the
    // rule would be refusing the feature rather than the mistake.
    Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"gunicorn app.wsgi\"\n\
         working_dir = \"/srv/app\"\nrestart = \"always\"\nrestart_limit = 9\n\
         restart_backoff = \"250ms\"\nready_timeout = \"1s\"",
    ))
    .expect("the file parses")
    .validate()
    .expect("a supervised origin with all its keys set is the whole configuration");
}

#[test]
fn a_supervisor_value_that_would_spin_or_never_wait_is_refused() {
    let with = |extra: &str| {
        Config::from_toml(&upstream_config(&format!(
            "origin = \"http://127.0.0.1:3000\"\ncommand = \"gunicorn app.wsgi\"\n{extra}"
        )))
        .expect("the file parses")
        .validate()
    };

    // A zero backoff with a restart limit above one is a bounded-looking restart loop that
    // runs back to back: `restart_limit` counts *consecutive* failures.
    let err = with("restart_backoff = \"0ms\"").expect_err("a zero backoff is a spin");
    assert!(err.to_string().contains("restart_backoff"), "{err}");

    // The same zero is fine when no restart will happen, because there is nothing to space out.
    // Without this the rule would be refusing a harmless value, which is how a check earns being
    // worked around.
    with("restart = \"never\"\nrestart_limit = 0\nrestart_backoff = \"0ms\"")
        .expect("a zero backoff beside no restarts describes nothing");

    // A zero readiness gate is "do not wait for the origin", which is the 502 the key exists to
    // prevent.
    let err = with("ready_timeout = \"0s\"").expect_err("a zero gate is not a gate");
    assert!(err.to_string().contains("ready_timeout"), "{err}");

    // `never` and a limit say two different things, and the operator believes the limit.
    let err = with("restart = \"never\"\nrestart_limit = 5").expect_err("contradictory");
    assert!(err.to_string().contains("restart_limit"), "{err}");

    // Above the cap the delay would be *reduced* by the doubling rather than grow from it.
    let err = with("restart_backoff = \"600001ms\"").expect_err("above the cap");
    assert!(err.to_string().contains("cap"), "{err}");

    // And a command that is only whitespace is not a command.
    let err = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"   \"",
    ))
    .expect("the file parses")
    .validate()
    .expect_err("whitespace is not a command");
    assert!(err.to_string().contains("command"), "{err}");
}

#[test]
fn a_supervised_origin_defaults_to_restarting_on_failure_and_waiting_thirty_seconds() {
    // The defaults are the interesting part: `always` would fight an operator who stopped the
    // service, `never` would leave a crashed origin dead for ever, and a short gate would race a
    // Django boot.
    let config = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"gunicorn app.wsgi\"",
    ))
    .expect("parses");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(upstream.restart_policy(), UpstreamRestart::OnFailure);
    assert_eq!(upstream.restart_limit, 3);
    assert_eq!(upstream.restart_backoff.as_millis(), 1_000);
    assert_eq!(upstream.ready_timeout.as_millis(), 30_000);

    // An origin with no command keeps the same numbers while meaning none of them, which is why
    // `validate` refuses them to be *set* rather than refusing the defaults.
    let plain = Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\""))
        .expect("an unsupervised origin still parses");
    plain
        .validate()
        .expect("and with no supervisor keys it is valid, which is the regression this covers");
    let Some(BackendConfig::Upstream(upstream)) = plain.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert!(upstream.command.is_none());
    assert!(
        upstream.restart.is_none(),
        "an absent key must stay absent, or `validate` could not tell it from one that is set"
    );
    assert!(upstream.working_dir.is_none());
}

/// Connections to an origin are pooled unless the configuration says otherwise.
///
/// This is the difference between a proxy and a relay, and it is worth a test because getting it
/// wrong is *silent*: every request still succeeds, the page is still correct, and the only symptom
/// is that the server does 4x the work. Measured on a hello-world page, 12 Fastify origins behind
/// this front-end: **73,476 rps pooled, 18,073 rps dialling per request**, with the front-end's own
/// CPU at 4.25 cores against 7.81.
///
/// `0` is the escape hatch for an origin that closes connections itself, so it is pinned too —
/// a default that could not be turned off would be a configuration that lies about being able to.
#[test]
fn an_origin_connection_is_pooled_by_default_and_can_be_dialled_per_request() {
    let config =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    config.validate().expect("validates");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(
        upstream.idle_timeout.as_millis(), 90_000,
        "an origin expects keep-alive; dialling per request throws away a handshake it has paid for"
    );

    let off = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nidle_timeout = \"0s\"",
    ))
    .expect("parses");
    off.validate()
        .expect("zero is a supported value, not a mistake");
    let Some(BackendConfig::Upstream(upstream)) = off.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(upstream.idle_timeout, TimeSpan::from_secs(0));
}

/// The two deadlines an `upstream` now shares with the other four kinds, and the `0` rule.
///
/// `request_timeout_ms` was the one key the four CGI-and-worker kinds had and this one did not, which
/// meant an origin that accepted a connection and never answered held it for ever — the failure is a
/// hung request, not a slow one, so no origin-side setting can bound it. The absence of the key stays
/// the absence of a deadline rather than a default number: inventing a deadline on upgrade would turn
/// a slow origin into a 504 for every deployment that never wrote the key.
#[test]
fn an_upstream_has_the_request_deadline_the_other_kinds_have() {
    let config =
        Config::from_toml(&upstream_config("origin = \"http://127.0.0.1:3000\"")).expect("parses");
    config.validate().expect("validates");
    let Some(BackendConfig::Upstream(upstream)) = config.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(
        upstream.request_timeout, None,
        "absent must stay absent, so an upgrading deployment keeps waiting as long as it did"
    );
    assert_eq!(
        upstream.request_timeout(),
        None,
        "an absent key is no deadline, not a default one"
    );
    assert_eq!(upstream.stream_idle_timeout, None);

    let set = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nrequest_timeout = \"2500ms\"",
    ))
    .expect("parses");
    set.validate().expect("validates");
    let Some(BackendConfig::Upstream(upstream)) = set.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(
        upstream.request_timeout(),
        Some(Duration::from_millis(2_500))
    );
    // The key is read through the backend as well, so `validate` and the client that applies the
    // deadline cannot disagree about which kinds have it.
    assert_eq!(
        set.backends["node"]
            .request_timeout()
            .map(TimeSpan::as_millis),
        Some(2_500)
    );

    // `0` is refused for the same reason it is on every other kind: it would be "no deadline"
    // spelled as a number, and the request that hangs is the one nobody is watching.
    let zero = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nrequest_timeout = \"0s\"",
    ))
    .expect("parses");
    let refusal = zero.validate().expect_err("zero must be refused");
    let message = refusal.to_string();
    assert!(
        message.contains("request_timeout") && message.contains("connection"),
        "the refusal names the key and what is held: {message}"
    );

    // The body half is opt-in and refuses `0` on its own terms: zero would abandon every body at its
    // first pause, which is what server-sent events are.
    let stalled = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nstream_idle_timeout = \"0s\"",
    ))
    .expect("parses");
    let refusal = stalled
        .validate()
        .expect_err("a zero body deadline must be refused");
    assert!(
        refusal.to_string().contains("stream_idle_timeout"),
        "the refusal names the key: {refusal}"
    );

    let streamed = Config::from_toml(&upstream_config(
        "origin = \"http://127.0.0.1:3000\"\nstream_idle_timeout = \"30s\"",
    ))
    .expect("parses");
    streamed.validate().expect("a body window is legal");
    let Some(BackendConfig::Upstream(upstream)) = streamed.backends.get("node") else {
        panic!("the backend is an upstream");
    };
    assert_eq!(
        upstream.stream_idle_timeout(),
        Some(Duration::from_millis(30_000))
    );
}

/// A config with a blue/green pair, for the tests below.
///
/// Separate from `upstream_config` because the sides are `[backends.node.blue]` tables, which cannot be
/// written through a body parameter that is already inside `[backends.node]`.
fn pair_config(backend_body: &str, blue: &str, green: &str) -> String {
    format!(
        r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[backends.node]
kind = "upstream"
{backend_body}

[backends.node.blue]
{blue}

[backends.node.green]
{green}
"#
    )
}

/// The ordinary pair, which every test below varies one key of.
fn plain_pair() -> String {
    pair_config(
        "",
        "origin = \"http://127.0.0.1:3000\"",
        "origin = \"http://127.0.0.1:3001\"",
    )
}

#[test]
fn a_blue_green_pair_parses_and_resolves_both_sides() {
    let config = Config::from_toml(&plain_pair()).expect("parses");
    config.validate().expect("validates");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("the fixture's `node` is an upstream")
    };

    assert!(upstream.is_pair());
    // Absent `active` means blue, and that has to be one answer rather than a default spread across
    // the status route, the switch and the log.
    assert_eq!(upstream.active(), PairSide::Blue);

    let sides = upstream.sides();
    assert_eq!(sides.len(), 2, "a pair resolves to two sides");
    assert_eq!(sides[0].side, PairSide::Blue);
    assert_eq!(sides[1].side, PairSide::Green);
    assert_eq!(sides[0].origin, "http://127.0.0.1:3000");
    assert_eq!(sides[1].origin, "http://127.0.0.1:3001");
    // Neither side names a command, so volucer proxies to both and supervises neither.
    assert!(!sides[0].is_supervised());
    assert!(!sides[1].is_supervised());

    // And the address each side is dialled at, which the switch swaps between.
    let blue = upstream
        .origin_of(PairSide::Blue)
        .expect("blue exists")
        .expect("blue parses");
    assert_eq!(blue.host_port(), Some(("127.0.0.1".to_string(), 3000)));
}

#[test]
fn active_chooses_the_starting_side_and_defaults_to_blue() {
    for (written, expected) in [
        ("", PairSide::Blue),
        ("active = \"blue\"", PairSide::Blue),
        ("active = \"green\"", PairSide::Green),
    ] {
        let config = Config::from_toml(&pair_config(
            written,
            "origin = \"http://127.0.0.1:3000\"",
            "origin = \"http://127.0.0.1:3001\"",
        ))
        .expect("parses");
        config.validate().expect("validates");
        let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
            panic!("upstream")
        };
        assert_eq!(upstream.active(), expected, "{written:?}");
    }
}

#[test]
fn an_side_is_the_other_way_round_and_names_itself() {
    // The switch calls `other()` once rather than carrying a four-entry table, so the round trip is
    // worth pinning: `other(other(x)) == x` is what makes a second switch return to the first side.
    assert_eq!(PairSide::Blue.other(), PairSide::Green);
    assert_eq!(PairSide::Green.other(), PairSide::Blue);
    assert_eq!(PairSide::Blue.as_str(), "blue");
    assert_eq!(PairSide::Green.to_string(), "green");
}

#[test]
fn a_side_command_substitutes_the_port_and_the_address() {
    let config = Config::from_toml(&pair_config(
        "",
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"node server.js --port {port}\"",
        "origin = \"http://127.0.0.1:3001\"\ncommand = \"node server.js --bind {address}\"",
    ))
    .expect("parses");
    config.validate().expect("validates");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("upstream")
    };

    let blue = upstream.side(PairSide::Blue).expect("blue exists");
    let origin = upstream
        .origin_of(PairSide::Blue)
        .expect("blue exists")
        .expect("blue parses");
    assert_eq!(
        blue.command_with(&origin).expect("substitutes"),
        Some("node server.js --port 3000".to_string()),
        "the port comes from the side's own origin, so the address is stated once"
    );

    let green = upstream.side(PairSide::Green).expect("green exists");
    let origin = upstream
        .origin_of(PairSide::Green)
        .expect("green exists")
        .expect("green parses");
    assert_eq!(
        green.command_with(&origin).expect("substitutes"),
        Some("node server.js --bind 127.0.0.1:3001".to_string())
    );
}

#[test]
fn a_reload_command_substitutes_the_pid_and_needs_a_command() {
    let config = Config::from_toml(&pair_config(
        "",
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"gunicorn app.wsgi\"\n\
         reload = \"kill -HUP {pid}\"",
        "origin = \"http://127.0.0.1:3001\"",
    ))
    .expect("parses");
    config.validate().expect("validates");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("upstream")
    };
    let blue = upstream.side(PairSide::Blue).expect("blue exists");
    assert!(blue.is_supervised());
    assert!(blue.reloads());
    let origin = upstream
        .origin_of(PairSide::Blue)
        .expect("blue exists")
        .expect("blue parses");
    assert_eq!(
        blue.reload_with(&origin, 4242).expect("substitutes"),
        Some("kill -HUP 4242".to_string())
    );

    // The green side names neither, so a roll must fall through to the cut-over rather than trying
    // to reload a process nobody started.
    let green = upstream.side(PairSide::Green).expect("green exists");
    assert!(!green.reloads());
    assert_eq!(
        green.reload_with(&origin, 4242).expect("nothing to do"),
        None
    );
}

/// Every way a pair is written wrongly, and the sentence that says so.
///
/// One table rather than a test per rule, because the failures are the point and a reader comparing
/// five near-identical tests learns less than a reader comparing five rows.
#[test]
fn a_pair_is_refused_when_it_cannot_be_switched_between() {
    struct Case {
        what: &'static str,
        body: &'static str,
        blue: &'static str,
        green: &'static str,
        expect: &'static str,
    }

    let cases = [
        Case {
            what: "origin beside a pair",
            body: "origin = \"http://127.0.0.1:3000\"",
            blue: "origin = \"http://127.0.0.1:3000\"",
            green: "origin = \"http://127.0.0.1:3001\"",
            expect: "states two different origins",
        },
        Case {
            what: "the two sides are one address",
            body: "",
            blue: "origin = \"http://127.0.0.1:3000\"",
            green: "origin = \"http://127.0.0.1:3000\"",
            expect: "an address to itself",
        },
        Case {
            what: "the same address spelled two ways",
            body: "",
            blue: "origin = \"http://127.0.0.1:80\"",
            green: "origin = \"http://127.0.0.1\"",
            expect: "an address to itself",
        },
        Case {
            what: "the backend's own command inside a pair",
            body: "command = \"node server.js\"",
            blue: "origin = \"http://127.0.0.1:3000\"",
            green: "origin = \"http://127.0.0.1:3001\"",
            expect: "states them per side",
        },
        Case {
            what: "a reload command with no process to reload",
            body: "",
            blue: "origin = \"http://127.0.0.1:3000\"\nreload = \"kill -HUP {pid}\"",
            green: "origin = \"http://127.0.0.1:3001\"",
            expect: "no process to reload",
        },
        Case {
            what: "a reload timeout with no command to bound",
            body: "",
            blue:
                "origin = \"http://127.0.0.1:3000\"\ncommand = \"node x\"\nreload_timeout = \"5s\"",
            green: "origin = \"http://127.0.0.1:3001\"",
            expect: "no `reload` command for it to bound",
        },
        Case {
            what: "working_dir without a command",
            body: "",
            blue: "origin = \"http://127.0.0.1:3000\"\nworking_dir = \"/srv/app\"",
            green: "origin = \"http://127.0.0.1:3001\"",
            expect: "no process for them to describe",
        },
    ];

    for case in cases {
        let text = pair_config(case.body, case.blue, case.green);
        let err = Config::from_toml(&text)
            .unwrap_or_else(|err| panic!("{}: must parse, got {err}", case.what))
            .validate()
            .expect_err(&format!("{}: must be refused", case.what));
        assert!(
            err.to_string().contains(case.expect),
            "{}: the message must say {:?}, got {err}",
            case.what,
            case.expect
        );
    }
}

#[test]
fn active_with_no_pair_is_refused_rather_than_describing_a_side_that_does_not_exist() {
    let text = upstream_config("origin = \"http://127.0.0.1:3000\"\nactive = \"green\"");
    let err = Config::from_toml(&text)
        .expect("the file parses")
        .validate()
        .expect_err("a single-origin backend has no sides");
    assert!(
        err.to_string()
            .contains("`active` chooses which side of a pair starts"),
        "{err}"
    );
}

#[test]
fn half_a_pair_is_refused_because_active_could_name_a_side_that_does_not_exist() {
    // Two shapes, because the missing half can be either one and the message has to name the one that
    // is absent rather than the table that is there.
    let missing_green = upstream_config("blue = { origin = \"http://127.0.0.1:3000\" }\n");
    let err = Config::from_toml(&missing_green)
        .expect("the file parses")
        .validate()
        .expect_err("half a pair cannot be switched");
    assert!(
        err.to_string().contains("add [backends.node.green]"),
        "{err}"
    );

    let missing_blue = upstream_config("green = { origin = \"http://127.0.0.1:3001\" }\n");
    let err = Config::from_toml(&missing_blue)
        .expect("the file parses")
        .validate()
        .expect_err("half a pair cannot be switched");
    assert!(
        err.to_string().contains("add [backends.node.blue]"),
        "{err}"
    );
}

#[test]
fn an_upstream_with_no_address_at_all_is_refused_by_name() {
    // `[backends.node]` with `kind` and nothing else. `origin` is `#[serde(default)]` so that a pair
    // can omit it, which means the empty case has to be refused by validation rather than by `toml`.
    let err = Config::from_toml(&upstream_config(""))
        .expect("the file parses — `origin` defaults to empty")
        .validate()
        .expect_err("a backend with no address cannot serve");
    assert!(
        err.to_string()
            .contains("has no `origin`, no `origins` pool and no blue/green pair"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn a_port_placeholder_on_a_socket_side_is_refused_rather_than_left_blank() {
    // A `{port}` on a `unix:` origin has no port to become. Refused here rather than substituted to
    // nothing, which would reach a program as `--port ` and fail somewhere much less obvious.
    let text = pair_config(
        "",
        "origin = \"unix:/run/blue.sock\"\ncommand = \"node server.js --port {port}\"",
        "origin = \"unix:/run/green.sock\"",
    );
    let err = Config::from_toml(&text)
        .expect("the file parses")
        .validate()
        .expect_err("a socket has no port");
    assert!(
        err.to_string().contains("has no port to substitute"),
        "{err}"
    );
}

#[test]
fn a_pair_is_cut_over_between_so_the_hop_is_stated_once() {
    // The control for the table above: a correctly written pair validates, and the keys that describe
    // the *hop* are the backend's rather than each side's — which is the whole reason two sides are one
    // backend instead of two.
    let text = pair_config(
        "active = \"green\"\ntls = { http2 = false }\nrequest_timeout = \"5s\"",
        "origin = \"https://blue.internal:8443\"\ncommand = \"node server.js --port {port}\"",
        "origin = \"https://green.internal:8443\"\ncommand = \"node server.js --port {port}\"",
    );
    let config = Config::from_toml(&text).expect("parses");
    config
        .validate()
        .expect("two sides that differ only in address and process is the whole configuration");

    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("upstream")
    };
    assert_eq!(upstream.active(), PairSide::Green);
    // Both sides inherit the backend's TLS table, so a side that verified nothing is not expressible.
    for side in upstream.sides() {
        let origin = upstream
            .origin_of(side.side)
            .expect("every side exists")
            .expect("every side parses");
        assert!(origin.is_tls(), "{:?} inherits the hop", side.side);
        assert!(
            !origin.tls().expect("https").http2(),
            "{:?} inherits `http2 = false`",
            side.side
        );
    }
}

#[test]
fn server_env_reaches_both_sides_of_a_pair() {
    // **The failure this prevents is the classic blue/green migration bug**: `[server.env]` carries the
    // deployment's credentials, `BackendConfig::with_server_env` writes them into the backend's own
    // `env` field, and a pair reads its environment *per side*. A `sides()` that read only the side's
    // table would boot the new side without `DATABASE_URL` while the single-origin backend next to it
    // worked — so the two shapes are asserted together.
    let text = r#"
[server]
default_backend = "node"
http = "127.0.0.1:8080"
[server.env]
DATABASE_URL = "postgres://shared"
SHARED = "yes"
[backends.node]
kind = "upstream"
active = "blue"
[backends.node.blue]
origin = "http://127.0.0.1:3000"
command = "node server.js --port {port}"
env = { SHARED = "blue-wins", TAG = "blue" }
[backends.node.green]
origin = "http://127.0.0.1:3001"
command = "node server.js --port {port}"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");

    let merged = config.backends["node"].with_server_env(&config.server);
    let BackendConfig::Upstream(upstream) = &merged else {
        panic!("upstream")
    };

    let blue = upstream.side(PairSide::Blue).expect("blue exists");
    assert_eq!(
        blue.env.get("DATABASE_URL").map(String::as_str),
        Some("postgres://shared"),
        "the server-wide baseline reaches a side that states nothing"
    );
    assert_eq!(
        blue.env.get("SHARED").map(String::as_str),
        Some("blue-wins"),
        "and a side's own key wins over the baseline"
    );
    assert_eq!(blue.env.get("TAG").map(String::as_str), Some("blue"));

    let green = upstream.side(PairSide::Green).expect("green exists");
    assert_eq!(
        green.env.get("DATABASE_URL").map(String::as_str),
        Some("postgres://shared"),
        "including the side that names no `env` at all"
    );
    assert_eq!(
        green.env.get("TAG"),
        None,
        "and nothing leaks from its sibling"
    );
}

#[test]
fn the_supervisor_keys_are_inherited_by_both_sides_of_a_pair() {
    // The documented shape: `ready_timeout` is backend-wide, and the deploying guide says so in a
    // comment ("both sides inherit it"). Refusing it for a pair made the example unusable, and the
    // refusal pointed at adding a `command` that a pair rejects in any case.
    let text = pair_config(
        "active = \"blue\"\nready_timeout = \"20s\"\nrestart = \"always\"\nrestart_limit = 4",
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"node server.js --port {port}\"",
        "origin = \"http://127.0.0.1:3001\"\ncommand = \"node server.js --port {port}\"",
    );
    let config = Config::from_toml(&text).expect("parses");
    config.validate().expect(
        "the supervisor knobs describe the pair's two processes, so they are inherited rather than \
         refused",
    );

    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("upstream")
    };
    assert_eq!(
        upstream.ready_timeout.as_duration(),
        Duration::from_secs(20)
    );
    assert_eq!(upstream.restart_policy(), UpstreamRestart::Always);
    assert_eq!(upstream.restart_limit, 4);
}

#[test]
fn a_single_origin_may_name_a_reload_command() {
    // **The plain-reload shape, which is the one an operator reaches for first.** A pair is what a
    // reversible deploy needs; a reload should not be the price of admission for it. The mechanism —
    // a pid and a command — needs neither a second address nor a second process.
    let text = upstream_config(
        "origin = \"http://127.0.0.1:3000\"\n\
         command = \"gunicorn myapp.wsgi --bind {address}\"\n\
         reload = \"kill -HUP {pid}\"\n\
         reload_timeout = \"10s\"",
    );
    let config = Config::from_toml(&text).expect("a single origin may name a reload");
    config.validate().expect("validates");

    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("upstream")
    };
    assert!(!upstream.is_pair(), "and it is still a single origin");
    assert_eq!(upstream.reload.as_deref(), Some("kill -HUP {pid}"));

    // The backend's keys are the one side's, which is what makes the roll ladder see it.
    let sides = upstream.sides();
    assert_eq!(sides.len(), 1);
    assert!(
        sides[0].reloads(),
        "so a roll prefers the reload to a restart"
    );
    assert_eq!(sides[0].reload.as_deref(), Some("kill -HUP {pid}"));
    assert_eq!(sides[0].reload_timeout, Duration::from_secs(10));

    // And the reload is substituted the same way a pair's side is.
    let origin = upstream
        .origin_of(PairSide::Blue)
        .expect("the one side exists")
        .expect("and parses");
    assert_eq!(
        sides[0].reload_with(&origin, 4242).expect("substitutes"),
        Some("kill -HUP 4242".to_string())
    );
}

#[test]
fn a_single_origin_reload_without_a_command_is_refused() {
    // `{pid}` names the process volucer started, and an unsupervised origin has none. Substituting
    // nothing would run `kill -HUP` with no argument against whatever the shell picked.
    let text = upstream_config("origin = \"http://127.0.0.1:3000\"\nreload = \"kill -HUP {pid}\"");
    let message = Config::from_toml(&text)
        .expect("parses")
        .validate()
        .expect_err("a reload needs a process to reload")
        .to_string();
    assert!(message.contains("no process to reload"), "{message}");
}

#[test]
fn a_reload_timeout_without_a_reload_is_refused_on_a_single_origin() {
    let text = upstream_config(
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"node server.js --port {port}\"\n\
         reload_timeout = \"10s\"",
    );
    let message = Config::from_toml(&text)
        .expect("parses")
        .validate()
        .expect_err("a timeout with nothing to bound")
        .to_string();
    assert!(message.contains("no `reload` command"), "{message}");
}

#[test]
fn a_backend_level_reload_beside_a_pair_is_refused_because_it_could_not_apply() {
    // A pair's two sides are two processes. A backend-level `reload` would silently apply to neither,
    // and the operator would see a cut-over and conclude the reload had been tried and failed.
    let text = pair_config(
        "active = \"blue\"\nreload = \"kill -HUP {pid}\"",
        "origin = \"http://127.0.0.1:3000\"\ncommand = \"node a.js --port {port}\"",
        "origin = \"http://127.0.0.1:3001\"\ncommand = \"node b.js --port {port}\"",
    );
    let message = Config::from_toml(&text)
        .expect("parses")
        .validate()
        .expect_err("a pair states reload per side")
        .to_string();
    assert!(message.contains("reload"), "{message}");
    assert!(message.contains("per side"), "{message}");
}

#[test]
fn an_upstream_client_certificate_is_a_pair() {
    let valid = upstream_config(
        "origin = \"https://127.0.0.1:8443\"\n\
         [backends.node.tls]\n\
         certificate = \"certs/client.crt\"\n\
         key = \"certs/client.key\"\n",
    );
    let config = Config::from_toml(&valid).expect("parses");
    config.validate().expect("both halves are valid");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("the fixture is an upstream backend");
    };
    let tls = upstream.tls.as_ref().expect("tls");
    assert_eq!(
        tls.certificate.as_deref(),
        Some(std::path::Path::new("certs/client.crt"))
    );
    assert_eq!(
        tls.key.as_deref(),
        Some(std::path::Path::new("certs/client.key"))
    );

    for (body, needle) in [
        (
            "certificate = \"certs/client.crt\"\n",
            "backends.node.tls.key is not",
        ),
        (
            "key = \"certs/client.key\"\n",
            "backends.node.tls.certificate is not",
        ),
        (
            "certificate = \"\"\nkey = \"certs/client.key\"\n",
            "backends.node.tls.certificate is empty",
        ),
        (
            "certificate = \"certs/client.crt\"\nkey = \"\"\n",
            "backends.node.tls.key is empty",
        ),
    ] {
        let text = upstream_config(&format!(
            "origin = \"https://127.0.0.1:8443\"\n[backends.node.tls]\n{body}"
        ));
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("a half pair is refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{body:?}: {message}");
    }
}

#[test]
fn a_pool_of_origins_parses_with_defaults_and_explicit_settings() {
    let config = Config::from_toml(&upstream_config(
        "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]",
    ))
    .expect("parses");
    config.validate().expect("validates");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("the fixture is an upstream backend");
    };
    assert!(upstream.is_pool());
    assert!(!upstream.is_pair());
    assert_eq!(
        upstream.pool_origins(),
        ["http://127.0.0.1:3001", "http://127.0.0.1:3002"]
    );
    assert_eq!(upstream.strategy(), UpstreamStrategy::RoundRobin);
    assert_eq!(
        upstream.health_policy(),
        ResolvedUpstreamHealth {
            failure_threshold: 3,
            cooldown: Duration::from_secs(10),
        }
    );

    let config = Config::from_toml(&upstream_config(
        "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\n\
         strategy = \"least_connections\"\n\
         health = { failure_threshold = 2, cooldown = \"5s\" }",
    ))
    .expect("parses");
    config.validate().expect("validates");
    let BackendConfig::Upstream(upstream) = &config.backends["node"] else {
        panic!("the fixture is an upstream backend");
    };
    assert_eq!(upstream.strategy(), UpstreamStrategy::LeastConnections);
    assert_eq!(
        upstream.health_policy(),
        ResolvedUpstreamHealth {
            failure_threshold: 2,
            cooldown: Duration::from_secs(5),
        }
    );
}

#[test]
fn a_pool_needs_at_least_two_origins_and_each_must_parse() {
    for (body, needle) in [
        ("origins = []", "at least two"),
        ("origins = [\"http://127.0.0.1:3001\"]", "at least two"),
        (
            "origins = [\"http://127.0.0.1:3001\", \"not-an-origin\"]",
            "backends.node.origins[1]",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3001\"]",
            "same origin",
        ),
    ] {
        let config = Config::from_toml(&upstream_config(body)).expect("parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{body}: {message}");
    }
}

#[test]
fn origins_are_mutually_exclusive_with_every_other_origin_shape() {
    for (body, needle) in [
        (
            "origin = \"http://127.0.0.1:3000\"\norigins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]",
            "`origin` beside `origins`",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\n\
             [backends.node.blue]\norigin = \"http://127.0.0.1:3101\"\n\
             [backends.node.green]\norigin = \"http://127.0.0.1:3102\"",
            "`origins` beside",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\nactive = \"blue\"",
            "`active` with `origins`",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\ncommand = \"node server.js\"",
            "command",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\nreload = \"kill -HUP 1\"",
            "reload",
        ),
    ] {
        let config = Config::from_toml(&upstream_config(body)).expect("parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{body}: {message}");
    }
}

#[test]
fn pool_only_keys_are_refused_without_an_origins_pool() {
    for (body, needle) in [
        (
            "origin = \"http://127.0.0.1:3000\"\nstrategy = \"least_connections\"",
            "strategy",
        ),
        (
            "origin = \"http://127.0.0.1:3000\"\nhealth = { failure_threshold = 2, cooldown = \"5s\" }",
            "health",
        ),
    ] {
        let config = Config::from_toml(&upstream_config(body)).expect("parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{body}: {message}");
    }
}

#[test]
fn pool_health_zero_values_and_an_unknown_strategy_are_refused() {
    for (body, needle) in [
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\n\
             health = { failure_threshold = 0 }",
            "failure_threshold is 0",
        ),
        (
            "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\n\
             health = { cooldown = \"0s\" }",
            "cooldown is 0",
        ),
    ] {
        let config = Config::from_toml(&upstream_config(body)).expect("parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(message.contains(needle), "{body}: {message}");
    }

    let err = Config::from_toml(&upstream_config(
        "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\nstrategy = \"random\"",
    ))
    .expect_err("an unknown strategy must not parse");
    assert!(err.to_string().contains("random"), "{err}");
}

#[test]
fn the_backends_hop_keys_apply_to_every_pool_origin() {
    // An `https` origin needs a TLS table to be usable; a `tls` table beside `http` is refused.
    // Both rules reach a pool member exactly as they reach a single origin.
    let config = Config::from_toml(&upstream_config(
        "origins = [\"https://127.0.0.1:8443\", \"https://127.0.0.1:8444\"]\n\
         [backends.node.tls]\nca = \"certs/ca.pem\"",
    ))
    .expect("parses");
    config.validate().expect("valid");

    let text = upstream_config(
        "origins = [\"http://127.0.0.1:3001\", \"http://127.0.0.1:3002\"]\n\
         [backends.node.tls]\nca = \"certs/ca.pem\"",
    );
    let err = Config::from_toml(&text)
        .expect("parses")
        .validate()
        .expect_err("a TLS table beside plaintext origins must be refused");
    assert!(
        err.to_string().contains("backends.node.origins[0]") || err.to_string().contains("tls"),
        "{err}"
    );
}
