//! The access log, the proxy table and the request-id header.

use super::*;

#[test]
fn an_access_log_table_parses_with_its_defaults() {
    // The defaults are the interesting part: a deployment that writes only a path gets nginx's
    // format and `X-Request-Id` adoption without asking, and both are what an operator expects.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "/var/log/volucer/access.log"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let log = config.server.access_log.expect("the table is present");
    assert_eq!(log.path, PathBuf::from("/var/log/volucer/access.log"));
    assert_eq!(log.format, AccessLogFormat::Combined);
    assert_eq!(log.request_id_header, "X-Request-Id");
}

#[test]
fn an_access_log_path_resolves_against_the_config_directory() {
    // The rule `[server.tls]`'s certificate follows, asserted rather than assumed: a relative
    // path must not depend on where the process was started, or two deployments of one config
    // log to different places.
    let relative = resolve_access_log_path(Path::new("logs/access.log"), Path::new("/etc/volucer"));
    assert_eq!(relative, PathBuf::from("/etc/volucer/logs/access.log"));
    // An absolute path is left alone, which is the case a systemd unit writes.
    let absolute = resolve_access_log_path(Path::new("/var/log/a.log"), Path::new("/etc/volucer"));
    assert_eq!(absolute, PathBuf::from("/var/log/a.log"));
}

/// **`-` is the process's stdout, not a file named `-` beside the configuration.**
///
/// The failure this prevents is quiet in the worst way: `config_dir.join("-")` is a perfectly
/// writable path, so the server would start, log to a file nobody opens, and a container's own log
/// would be empty — indistinguishable from logging being off. `is_stdout_log` is the one predicate
/// the resolver and the sink choice share, so the two cannot disagree about what `-` means.
#[test]
fn a_dash_log_path_is_stdout_and_is_not_resolved_against_the_config_directory() {
    assert!(is_stdout_log(Path::new("-")));
    // Only the bare dash. A file genuinely named `-` is written `./-` or by absolute path, and a
    // deployment that means a file must be able to say so.
    assert!(!is_stdout_log(Path::new("./-")));
    assert!(!is_stdout_log(Path::new("/var/log/app/-")));

    assert_eq!(
        resolve_access_log_path(Path::new("-"), Path::new("/etc/volucer")),
        PathBuf::from("-"),
        "a dash is a stream, not a relative file name"
    );
}

/// A `-` destination parses and validates, and an empty one is refused by name.
#[test]
fn a_stdout_access_log_is_configurable_and_an_empty_path_is_refused() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "-"
format = "json"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("stdout is a valid destination");
    assert_eq!(
        config.server.access_log.expect("present").path,
        PathBuf::from("-")
    );

    // An empty path is a key an operator wrote expecting a destination. It used to be accepted and
    // then reported at startup as a file that could not be written, which named no file because
    // there was none.
    let text = text.replace("path = \"-\"", "path = \"\"");
    let config = Config::from_toml(&text).expect("parses");
    let err = config
        .validate()
        .expect_err("an empty path must be refused");
    assert!(err.to_string().contains("empty `path`"), "{err}");
    assert!(
        err.to_string().contains("\"-\""),
        "the refusal has to name the spelling that means stdout: {err}"
    );
}

#[test]
fn a_proxy_table_parses_and_an_absent_one_means_the_feature_is_off() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.proxy]
trusted_subnets = ["127.0.0.1", "10.0.0.0/8"]
trusted_headers = ["X-Forwarded-For"]
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let policy = config.server.client_ip().expect("the ranges parse");
    assert!(policy.is_enabled());
    assert!(policy.trusts("127.0.0.1".parse().unwrap()));
    assert!(policy.trusts("10.4.5.6".parse().unwrap()));
    assert!(!policy.trusts("203.0.113.7".parse().unwrap()));
    assert_eq!(policy.header_names(), vec!["X-Forwarded-For"]);

    // The default, and the one that matters: no table, no header consulting, every request
    // resolves to its own peer. An existing deployment is not changed by upgrading.
    let bare = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("parses");
    bare.validate().expect("valid");
    assert!(!bare.server.client_ip().expect("off").is_enabled());
}

#[test]
fn a_proxy_range_that_does_not_parse_stops_the_server_rather_than_being_dropped() {
    // The failure has a direction here: a dropped range is a proxy whose headers are suddenly
    // disbelieved, so a rate limit keyed on the address throttles every user at once and nothing
    // in the logs says why. Refusing to start is the only safe answer.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.proxy]
trusted_subnets = ["10.0.0.0/8", "10.0.0.0/99"]
"#;
    let config = Config::from_toml(text).expect("parses");
    let err = config.validate().expect_err("a bad range is refused");
    let message = err.to_string();
    assert!(
        message.contains("trusted_subnets") && message.contains("/99"),
        "the message must name the entry, got: {message}"
    );
}

#[test]
fn an_unknown_key_inside_the_proxy_table_is_refused() {
    // `deny_unknown_fields`, for the reason every other table has it: a misspelled key that is
    // ignored is a trust list that does not say what the operator thinks it says.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.proxy]
trusted_subnet = ["10.0.0.0/8"]
"#;
    let err = Config::from_toml(text).expect_err("the typo is refused");
    assert!(!err.to_string().is_empty());
}

#[test]
fn an_empty_request_id_header_is_allowed_and_means_never_adopt() {
    // The nginx behaviour, reachable by configuration rather than by a second boolean: an
    // operator gets `$request_id`'s always-generate semantics by emptying one string.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "access.log"
request_id_header = ""
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("an empty header is a decision, not a mistake");
    assert_eq!(
        config.server.access_log.expect("present").request_id_header,
        ""
    );
}

#[test]
fn an_unusable_request_id_header_is_refused_by_name() {
    // A header name with a space or colon is not a header: `hyper` would reject it at the point
    // the front-end tried to use it, where the failure looks like "adoption silently never
    // happens" rather than like a typo. Refused at load, with the key named.
    for bad in ["X Request Id", "X-Request-Id:", "X-Request-Id ", "X\tId"] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\nrequest_id_header = \"{bad}\"\n"
        );
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("must fail");
        assert!(
            err.to_string().contains("request_id_header"),
            "{bad:?} gave {err}"
        );
    }
    // And a legal one passes, so the check is not refusing everything.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\nrequest_id_header = \"X-Trace-Id\"\n";
    Config::from_toml(text)
        .expect("parses")
        .validate()
        .expect("a legal header name");
}

#[test]
fn the_access_log_format_is_read_strictly() {
    // A typo must be a parse error rather than a quiet fallback: an operator whose queries
    // expect JSON and who got `combined` has a silently broken pipeline, which is worse than a
    // refusal that names the key.
    let good = "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\nformat = \"json\"\n";
    let config = Config::from_toml(good).expect("parses");
    assert_eq!(
        config.server.access_log.expect("present").format,
        AccessLogFormat::Json
    );
    for bad in ["clf", "JSONL", "combined "] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\nformat = \"{bad}\"\n"
        );
        assert!(
            Config::from_toml(&text).is_err(),
            "{bad:?} was accepted as a format"
        );
    }
}

#[test]
fn an_unknown_key_inside_the_access_log_table_is_refused() {
    // `deny_unknown_fields` on the new table, checked because it is what makes a typo like
    // `pth` a startup error instead of a log that goes nowhere.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\npth = \"typo\"\n";
    assert!(Config::from_toml(text).is_err());
}

#[test]
fn a_bare_access_log_boolean_is_not_a_table_and_is_refused() {
    // The `[server.tls]` rule: a table, not a flag. `access_log = true` would be a statement
    // with no destination, and the two would be able to disagree.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\naccess_log = true\n";
    assert!(Config::from_toml(text).is_err());
}

/// A custom format parses, requires a template, refuses a template with combined/json, and refuses
/// an unknown or malformed template variable with the list of known names.
#[test]
fn a_custom_access_log_format_requires_a_valid_template() {
    let good = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "access.log"
format = "custom"
template = '$remote_addr "$request" $status $$literal'
"#;
    let config = Config::from_toml(good).expect("parses");
    config.validate().expect("a valid custom template");
    let log = config.server.access_log.expect("present");
    assert_eq!(log.format, AccessLogFormat::Custom);
    assert_eq!(
        log.template.as_deref(),
        Some(r#"$remote_addr "$request" $status $$literal"#)
    );

    let missing = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "access.log"
format = "custom"
"#;
    let err = Config::from_toml(missing)
        .expect("parses")
        .validate()
        .expect_err("custom needs a template");
    assert!(err.to_string().contains("`template` is missing"), "{err}");

    for format in ["combined", "json"] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\n\
             format = \"{format}\"\ntemplate = \"$status\"\n"
        );
        let err = Config::from_toml(&text)
            .expect("parses")
            .validate()
            .expect_err("template is only for custom");
        let message = err.to_string();
        assert!(
            message.contains("template") && message.contains("only used with format = \"custom\""),
            "{format}: {message}"
        );
    }

    let cases: &[(&str, &str)] = &[
        ("''", "is empty"),
        ("'status=$'", "bare `$`"),
        ("'$ status'", "followed by"),
        ("'$status $nope'", "unknown variable $nope"),
    ];
    for (template, needle) in cases {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n\n[server.access_log]\npath = \"a.log\"\n\
             format = \"custom\"\ntemplate = {template}\n"
        );
        let err = Config::from_toml(&text)
            .expect("parses")
            .validate()
            .expect_err("malformed template must be refused");
        let message = err.to_string();
        assert!(
            message.contains("server.access_log.template") && message.contains(needle),
            "{template}: expected {needle:?}: {message}"
        );
        if needle.contains("unknown variable") {
            assert!(
                message.contains("$remote_addr") && message.contains("$trace_id"),
                "the error lists the known variables: {message}"
            );
        }
    }
}

/// A site's `access_log` table replaces the server's as a whole, `false` disables it, and absence
/// inherits; a site's own table is validated and errors name the site.
#[test]
fn a_site_access_log_inherits_replaces_or_disables_and_is_validated() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "server.log"
format = "json"

[sites.alpha]
hosts = ["alpha.test"]
document_root = "/srv/alpha"

[sites.alpha.access_log]
path = "alpha.log"
format = "custom"
template = "$request_method $status"
request_id_header = "X-Alpha-Id"

[sites.beta]
hosts = ["beta.test"]
document_root = "/srv/beta"
access_log = false

[sites.gamma]
hosts = ["gamma.test"]
document_root = "/srv/gamma"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid site access logs");
    let alpha = config.sites["alpha"]
        .access_log
        .as_ref()
        .expect("alpha table");
    match alpha {
        TableOrOff::Table(log) => {
            assert_eq!(log.path, PathBuf::from("alpha.log"));
            assert_eq!(log.format, AccessLogFormat::Custom);
            assert_eq!(log.request_id_header, "X-Alpha-Id");
        }
        other => panic!("expected a table, got {other:?}"),
    }
    assert!(matches!(
        config.sites["beta"].access_log,
        Some(TableOrOff::Off)
    ));
    assert!(config.sites["gamma"].access_log.is_none());

    // `true` is refused by the table-or-off parser, with the key named.
    let err = Config::from_toml(
        "[server]\nhttp = \"127.0.0.1:8080\"\n\n[sites.alpha]\nhosts = [\"a.test\"]\n\
         document_root = \"/srv/a\"\naccess_log = true\n",
    )
    .expect_err("access_log = true turns nothing on");
    assert!(
        err.to_string().contains("access_log") && err.to_string().contains("table"),
        "{err}"
    );

    // A malformed site table names the site in the error.
    let bad = r#"
[server]
http = "127.0.0.1:8080"

[sites.alpha]
hosts = ["alpha.test"]
document_root = "/srv/alpha"

[sites.alpha.access_log]
path = "alpha.log"
format = "custom"
template = "$nope"
"#;
    let err = Config::from_toml(bad)
        .expect("parses")
        .validate()
        .expect_err("unknown site template variable");
    let message = err.to_string();
    assert!(
        message.contains("sites.alpha.access_log.template")
            && message.contains("unknown variable $nope"),
        "{message}"
    );

    let empty_path = r#"
[server]
http = "127.0.0.1:8080"

[sites.alpha]
hosts = ["alpha.test"]
document_root = "/srv/alpha"

[sites.alpha.access_log]
path = ""
"#;
    let err = Config::from_toml(empty_path)
        .expect("parses")
        .validate()
        .expect_err("empty site log path");
    assert!(
        err.to_string().contains("sites.alpha.access_log")
            && err.to_string().contains("empty `path`"),
        "{err}"
    );
}

/// `queue_capacity` opts a log into batched writes; unset keeps the synchronous default, and zero
/// is refused because a queue that can hold nothing would drop every record.
#[test]
fn a_queue_capacity_opts_an_access_log_into_batched_writes() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "-"
format = "json"
queue_capacity = 8192

[sites.alpha]
hosts = ["alpha.test"]
document_root = "/srv/alpha"

[sites.alpha.access_log]
path = "alpha.log"
queue_capacity = 512
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let server = config.server.access_log.expect("the table is present");
    assert_eq!(server.queue_capacity, Some(8192));
    match config.sites["alpha"].access_log.as_ref().expect("table") {
        TableOrOff::Table(log) => assert_eq!(log.queue_capacity, Some(512)),
        other => panic!("expected a table, got {other:?}"),
    }

    // Unset is the synchronous default, not zero or a default capacity.
    let sync = r#"
[server]
http = "127.0.0.1:8080"

[server.access_log]
path = "logs/access.log"
"#;
    let config = Config::from_toml(sync).expect("parses");
    config.validate().expect("valid");
    assert_eq!(
        config.server.access_log.expect("present").queue_capacity,
        None
    );

    // Zero is refused and the message says how to ask for synchronous writes instead.
    let zero = text.replace("queue_capacity = 8192", "queue_capacity = 0");
    let config = Config::from_toml(&zero).expect("parses");
    let err = config
        .validate()
        .expect_err("queue_capacity = 0 must be refused");
    assert!(
        err.to_string().contains("server.access_log.queue_capacity")
            && err.to_string().contains("synchronous"),
        "{err}"
    );

    // The site table's zero names the site.
    let site_zero = text.replace("queue_capacity = 512", "queue_capacity = 0");
    let config = Config::from_toml(&site_zero).expect("parses");
    let err = config
        .validate()
        .expect_err("site queue_capacity = 0 must be refused");
    assert!(
        err.to_string()
            .contains("sites.alpha.access_log.queue_capacity"),
        "{err}"
    );
}
