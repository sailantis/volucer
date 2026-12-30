//! Static files, body limits, rate limiting, environment, and the front controller.

use super::*;

#[test]
fn static_files_are_on_unless_a_deployment_says_otherwise() {
    let config = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("config parses");
    config.validate().expect("a listener alone is enough");
    let statics = config.server.statics();
    assert!(
        statics.enabled,
        "a site serves its own assets unless it says not to"
    );
    // A front controller is unaffected by the default: `/about` still reaches it, because
    // what changed is only the answer for a path that names a real, non-script file.
    assert!(statics.directory_index);
    assert_eq!(statics.max_multirange.as_u64(), 1024 * 1024);

    // And turning it off is one key.
    let off = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\nstatic_files = false\n")
        .expect("config parses");
    assert!(!off.server.statics().enabled);
}

/// A FastCGI-only deployment never serves static content, and `volucer` refuses to
/// start one that asks for it. Leaving the key out is not asking.
#[test]
fn a_fastcgi_only_deployment_may_leave_the_static_key_out() {
    let text = r#"
[server]
fastcgi = "127.0.0.1:9000"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config
        .validate()
        .expect("the default must not make a FastCGI-only config unshippable");

    // But an explicit request with no HTTP listener is a mistake worth reporting.
    for written in [
        "static_files = true\n",
        "static_files = { enabled = true }\n",
    ] {
        let text = format!("[server]\nfastcgi = \"127.0.0.1:9000\"\n{written}");
        let config = Config::from_toml(&text).expect("config parses");
        let err = config.validate().expect_err("must fail");
        assert!(err.to_string().contains("static"), "{written}: {err}");
    }
}

#[test]
fn parses_a_static_section() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.static_files]
enabled = true
precompressed = true
directory_index = false
cache_control = "public, max-age=31536000, immutable"
max_multirange = 4096
"#;
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("config validates");

    let statics = config.server.statics();
    assert!(statics.enabled);
    assert!(statics.precompressed);
    assert!(!statics.directory_index);
    assert_eq!(statics.cache_control, "public, max-age=31536000, immutable");
    assert_eq!(statics.max_multirange.as_u64(), 4096);
}

/// `dotfiles` was removed: a configuration that still names it fails to load, at the server table
/// and at a site table alike, and the message names the key and where it was written. Without that
/// the untagged `StaticsSetting` reports only that the table matched no variant.
#[test]
fn a_dotfiles_key_is_refused_by_name_wherever_it_is_written() {
    for (text, named) in [
        (
            "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files]\ndotfiles = \"deny\"\n",
            "server.static_files.dotfiles",
        ),
        (
            "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files]\ndotfiles = \"allow\"\n",
            "server.static_files.dotfiles",
        ),
        (
            "[server]\nhttp = \"127.0.0.1:8080\"\n[sites.a]\nhosts = [\"a.test\"]\n[sites.a.static_files]\ndotfiles = \"allow\"\n",
            "sites.a.static_files.dotfiles",
        ),
    ] {
        let err = Config::from_toml(text)
            .expect_err("a removed key must not load")
            .to_string();
        assert!(
            err.contains(named) && err.contains("delete the line"),
            "{text}: {err}"
        );
    }
}

/// The flat RoadRunner keys mean what the `extensions` table they name means, at the server and at a
/// site, so the same policy cannot be answered two ways depending on its spelling.
#[test]
fn flat_extension_lists_mean_what_the_table_form_means() {
    let server_flat = "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files]\n\
        forbid = [\".sql\"]\nallow = [\".css\", \".js\"]\nskip = [\".php\"]\n";
    let server_table = "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files.extensions]\n\
        deny = [\".sql\"]\nonly = [\".css\", \".js\"]\nskip = [\".php\"]\n";
    let flat = Config::from_toml(server_flat).expect("the flat keys parse");
    flat.validate().expect("the flat keys validate");
    let table = Config::from_toml(server_table).expect("the table form parses");
    table.validate().expect("the table form validates");
    assert_eq!(
        flat.server.statics().extension_policy(),
        table.server.statics().extension_policy(),
        "the flat keys must be read as the table they name"
    );

    let site_flat = "[server]\nhttp = \"127.0.0.1:8080\"\n[sites.shop]\nhosts = [\"shop.test\"]\n\
        document_root = \"/srv/shop\"\n[sites.shop.static_files]\nforbid = [\".bak\"]\n";
    let site_table = "[server]\nhttp = \"127.0.0.1:8080\"\n[sites.shop]\nhosts = [\"shop.test\"]\n\
        document_root = \"/srv/shop\"\n[sites.shop.static_files.extensions]\ndeny = [\".bak\"]\n";
    let policy = |text: &str| {
        let config = Config::from_toml(text).expect("the site parses");
        config.validate().expect("the site validates");
        config.sites["shop"]
            .static_files
            .as_ref()
            .expect("the site states static_files")
            .resolved()
            .extension_policy()
    };
    assert_eq!(
        policy(site_flat),
        policy(site_table),
        "a site's flat keys must be read as the table they name"
    );
}

/// A list written both flat and in `extensions` is refused, at the server and at a site, as the
/// docs state: the two spellings would otherwise be two answers to one question.
#[test]
fn a_list_written_flat_and_in_the_table_is_refused() {
    for text in [
        "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files]\nforbid = [\".sql\"]\n\
         [server.static_files.extensions]\ndeny = [\".bak\"]\n",
        "[server]\nhttp = \"127.0.0.1:8080\"\n[server.static_files]\nskip = [\".php\"]\n\
         [server.static_files.extensions]\nskip = [\".phtml\"]\n",
        "[server]\nhttp = \"127.0.0.1:8080\"\n[sites.shop]\nhosts = [\"shop.test\"]\n\
         document_root = \"/srv/shop\"\n[sites.shop.static_files]\nallow = [\".css\"]\n\
         [sites.shop.static_files.extensions]\n\
         only = [\".js\"]\n",
    ] {
        let config = Config::from_toml(text).expect("the keys parse");
        let err = config
            .validate()
            .expect_err("a list written twice must not validate")
            .to_string();
        assert!(err.contains("write it once"), "{text}: {err}");
    }
}

/// A site that states one extension list keeps the server's other lists, each key inherited on its
/// own, as the docs say. Before this, a site's `skip` replaced the server's whole policy, so a site
/// served `.sql` that the server refused.
#[test]
fn a_site_inherits_the_extension_lists_it_does_not_state() {
    let policy = |server: &str, site: &str| {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n{server}\n[sites.shop]\nhosts = [\"shop.test\"]\n\
             document_root = \"/srv/shop\"\n[sites.shop.static_files]\n{site}\n"
        );
        let config = Config::from_toml(&text).expect("the configuration parses");
        config.validate().expect("the configuration validates");
        config.sites["shop"]
            .static_files
            .as_ref()
            .expect("the site states static_files")
            .applied_to(&config.server.statics())
            .extension_policy()
    };

    let denied = policy(
        "[server.static_files]\nforbid = [\".sql\"]",
        "skip = [\".php\"]",
    );
    assert_eq!(
        denied.decide("/dump.sql"),
        crate::extensions::ExtensionVerdict::Deny,
        "the server's deny must survive a site's skip"
    );
    assert_eq!(
        denied.decide("/index.php"),
        crate::extensions::ExtensionVerdict::Skip
    );

    let allowed = policy(
        "[server.static_files.extensions]\nonly = [\".css\"]",
        "skip = [\".php\"]",
    );
    assert_eq!(
        allowed.decide("/app.js"),
        crate::extensions::ExtensionVerdict::OutsideOnly,
        "the server's allowlist must survive a site's skip"
    );
}

/// A site's own `deny` beside its own `only` is still refused, because that rule is about what the
/// site wrote, not about what it inherits.
#[test]
fn a_site_still_refuses_a_deny_and_only_it_states_itself() {
    let config = Config::from_toml(
        "[server]\nhttp = \"127.0.0.1:8080\"\n[sites.shop]\nhosts = [\"shop.test\"]\n\
         document_root = \"/srv/shop\"\n[sites.shop.static_files.extensions]\n\
         deny = [\".css\"]\nonly = [\".css\"]\n",
    )
    .expect("the configuration parses");
    let err = config
        .validate()
        .expect_err("the site contradicts itself")
        .to_string();
    assert!(
        err.contains("sites.shop") && err.contains("both `deny` and `only`"),
        "{err}"
    );
}

#[test]
fn rejects_static_content_with_nowhere_to_serve_it() {
    let text = r#"
[server]
fastcgi = "127.0.0.1:9000"
[server.static_files]
enabled = true
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("no server.http"), "{err}");
}

#[test]
fn rejects_an_empty_cache_control_and_a_zero_multirange_limit() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.static_files]
enabled = true
cache_control = "  "
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("cache_control"), "{err}");

    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.static_files]
enabled = true
max_multirange = 0
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("max_multirange"), "{err}");
}

#[test]
fn a_body_limit_that_is_absent_or_stated_is_one_answer() {
    // The point of the key is that the answer must not depend on *which* front-end asks,
    // so it is resolved once, here, and both callers read it.
    let text = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(config.server.max_body_bytes(), DEFAULT_MAX_BODY_BYTES);
    assert_eq!(config.server.max_body_bytes(), 32 * 1024 * 1024);
    config.validate().expect("an absent key is valid");

    let text = r#"
[server]
http = "127.0.0.1:8080"
max_body = 1048576
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(config.server.max_body_bytes(), 1_048_576);
    config.validate().expect("a stated limit is valid");
}

#[test]
fn a_zero_body_limit_is_refused_rather_than_read_as_unlimited() {
    // Zero cannot mean "no limit": RoadRunner's `max_request_size` says "zero means no
    // limit" and volucer's does not, so the *names* differ too. Reading a zero as unlimited
    // is the one interpretation that turns a typo into an unbounded allocation.
    let text = r#"
[server]
http = "127.0.0.1:8080"
max_body = 0
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("max_body"), "{err}");
    assert!(err.to_string().contains("32 MiB"), "{err}");
}

#[test]
fn a_misspelled_body_limit_key_is_rejected_rather_than_ignored() {
    // `deny_unknown_fields` on `ServerConfig` is what makes the unit in the name safe: a
    // deployment that copies RoadRunner's `max_request_size` gets an error, not a server that
    // silently keeps the default while reading as configured.
    let text = r#"
[server]
http = "127.0.0.1:8080"
max_request_size = 256
"#;
    let err = Config::from_toml(text).expect_err("an unknown key must be refused");
    assert!(err.to_string().contains("max_request_size"), "{err}");
}

#[test]
fn a_rate_limit_table_that_is_absent_is_an_off_limiter() {
    // Off is `None`, not a policy that allows everything: a front-end with no policy does one
    // `Option` check and never touches a map or a clock.
    let text = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert!(config.server.rate_limiter().expect("valid").is_none());
    config.validate().expect("an absent table is valid");
}

#[test]
fn a_stated_rate_limit_resolves_its_defaults() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.rate_limit]
rate = 60
interval = "1m"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("valid");
    let limiter = config
        .server
        .rate_limiter()
        .expect("valid")
        .expect("a table is a limiter");

    // Defaults, asserted together because each is a departure from either RoadRunner or the
    // obvious reading, and a future edit could change any of them silently.
    assert_eq!(limiter.key(), crate::ratelimit::KeyMode::Ip);
    assert_eq!(limiter.burst(), 60, "the burst defaults to the rate");
    assert_eq!(limiter.max_entries(), crate::ratelimit::DEFAULT_MAX_ENTRIES);
    assert_eq!(limiter.per_second(), 1.0, "60 requests per 60 seconds");

    // And the default interval is one second, so `rate` alone means "per second".
    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.rate_limit]
rate = 5
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(
        config
            .server
            .rate_limiter()
            .expect("valid")
            .expect("a limiter")
            .per_second(),
        5.0
    );
}

#[test]
fn an_unusable_rate_limit_is_refused_by_the_same_constructor_the_server_uses() {
    // `validate` calls `rate_limiter()`, so these four assertions are about the file being
    // refused *and* about the reason reaching the operator — not about a second copy of the
    // rules that could drift from the one the listener applies.
    let cases = [
        // A rate of zero, which is the shape a template renders when a variable is empty.
        ("[server.rate_limit]\nrate = 0\n", "rate"),
        // A header named beside a key that does not read one.
        (
            "[server.rate_limit]\nrate = 1\nheader = \"X-Client-Id\"\n",
            "header",
        ),
        // A header key with no name, where the name is the identity.
        (
            "[server.rate_limit]\nrate = 1\nkey = \"header\"\n",
            "header",
        ),
    ];
    for (table, needle) in cases {
        let text = format!("[server]\nhttp = \"127.0.0.1:8080\"\n{table}");
        let parsed = Config::from_toml(&text).expect("the TOML itself is well-formed");
        let err = parsed.validate().expect_err("must fail");
        assert!(
            err.to_string().contains(needle),
            "the refusal must name {needle:?}: {err}"
        );
        assert!(
            err.to_string().contains("server.rate_limit"),
            "and the table it came from: {err}"
        );
    }

    // A table with no `rate` at all is refused by the deserializer rather than by `validate`,
    // because `rate` has no default: a rate limit whose rate defaulted would be a table that
    // appears to protect something. It is asserted here because it is the same question — a
    // table that is all defaults must not silently mean "no limit" — with a different half of
    // the code answering it.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n[server.rate_limit]\n";
    let err = Config::from_toml(text).expect_err("a rate is required");
    assert!(err.to_string().contains("rate"), "{err}");
}

#[test]
fn a_rate_limit_key_mode_is_parsed_strictly() {
    // A typo must not silently choose a mode: `key = "ip "` or `key = "address"` would
    // otherwise limit something the operator did not write, and a per-caller limit that
    // became a global one is the failure that matters here.
    for bad in ["ip ", "address", "IP_HEADER", ""] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n[server.rate_limit]\nrate = 1\nkey = {bad:?}\n"
        );
        assert!(
            Config::from_toml(&text).is_err(),
            "key = {bad:?} must not parse"
        );
    }

    // RoadRunner's `header` mode is the one value that is not a default, and it is accepted
    // with the key it requires.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n[server.rate_limit]\nrate = 1\n\
                key = \"header\"\nheader = \"X-Client-Id\"\n";
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("valid");
}

#[test]
fn an_unknown_static_key_is_rejected_rather_than_ignored() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
[server.static_files]
enable = true
"#;
    // A typo that silently leaves static serving off would be a confusing
    // bug to diagnose from the outside, which is why the section denies
    // unknown fields like the rest of the model.
    assert!(Config::from_toml(text).is_err());
}

#[test]
fn a_deployment_can_be_described_entirely_in_the_file() {
    // The point of these keys: a systemd unit or a container image should not
    // have to carry a command line to say where the application lives.
    let text = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
document_root = "./public"
front_controller = "public/index.php"
[backends.app]
kind = "worker"
command = "php worker.php"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("config validates");
    assert_eq!(
        config.server.document_root.as_deref(),
        Some(Path::new("./public"))
    );
    assert_eq!(
        config.server.resolve_front_controller(None).as_deref(),
        Some("public/index.php")
    );
}

#[test]
fn the_command_line_front_controller_wins_over_the_file() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
front_controller = "index.php"
"#;
    let config = Config::from_toml(text).expect("config parses");

    assert_eq!(
        config
            .server
            .resolve_front_controller(Some("app.php"))
            .as_deref(),
        Some("app.php")
    );
    // An empty flag is not "unset": it is the operator asking for files only.
    assert_eq!(config.server.resolve_front_controller(Some("   ")), None);
}

/// `[server.env]` is a baseline, and a backend's own value wins over it.
///
/// The precedence is the whole content of the feature: written the other way round, a deployment
/// that moved one backend onto a different database could not express it, which is the case
/// [`JobsPoolConfig::env`] documents as ordinary rather than exotic.
#[test]
fn a_backends_own_env_wins_over_the_servers_baseline() {
    let text = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[server.env]
APP_ENV = "production"
DATABASE_URL = "postgres://shared/db"
[backends.app]
kind = "worker"
command = "php worker.php"
[backends.app.env]
DATABASE_URL = "postgres://its-own/db"
[backends.cgi]
kind = "spawn_cgi"
binary = "/usr/bin/php-cgi"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("config validates");

    let BackendConfig::Worker(worker) = &config.backends["app"].with_server_env(&config.server)
    else {
        panic!("the fixture's `app` is a worker")
    };
    assert_eq!(
        worker.env.get("APP_ENV").map(String::as_str),
        Some("production"),
        "the baseline reaches a backend that does not name the key"
    );
    assert_eq!(
        worker.env.get("DATABASE_URL").map(String::as_str),
        Some("postgres://its-own/db"),
        "and the backend's own value wins"
    );

    // `spawn_cgi` has the key too, and it is the kind that had no way to configure its
    // application at all before it.
    let BackendConfig::SpawnCgi(cgi) = &config.backends["cgi"].with_server_env(&config.server)
    else {
        panic!("the fixture's `cgi` is a spawn_cgi backend")
    };
    assert_eq!(
        cgi.env.get("APP_ENV").map(String::as_str),
        Some("production")
    );

    // The configuration itself is untouched: `config.describe` reports what the file says.
    let BackendConfig::Worker(as_written) = &config.backends["app"] else {
        unreachable!()
    };
    assert!(
        !as_written.env.contains_key("APP_ENV"),
        "the merge is a copy, not a rewrite of the parsed configuration"
    );
}

/// An `env` key a process cannot be started with is a configuration error, not a spawn failure.
///
/// `Command::env` accepts anything and fails at spawn with an `InvalidInput` that names no key,
/// which is a startup failure an operator cannot trace to a line in their file.
#[test]
fn an_unusable_env_entry_is_refused_by_name() {
    let base = "[server]\ndefault_backend = \"app\"\nhttp = \"127.0.0.1:8080\"\n\
                [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n";
    // Each case names the table *and* declares whatever makes that table reachable, because a
    // table that never loads is a fixture that says nothing.
    for (table, extra) in [
        ("server.env", "[server.env]\n\"A=B\" = \"x\"\n".to_string()),
        (
            "backends.app.env",
            "[backends.app.env]\n\"A=B\" = \"x\"\n".to_string(),
        ),
        (
            "jobs.pool.env",
            "[jobs]\nconsume = [\"emails\"]\n\
             [jobs.pipelines.emails]\ndriver = \"memory\"\n\
             [jobs.pool]\ncommand = \"php consumer.php\"\n\
             [jobs.pool.env]\n\"A=B\" = \"x\"\n"
                .to_string(),
        ),
    ] {
        let config = Config::from_toml(&format!("{base}{extra}"))
            .expect("the file parses; the entry is the mistake");
        let err = config.validate().expect_err(table);
        assert!(err.to_string().contains(table), "{table}: {err}");
    }
}

#[test]
fn the_front_controller_defaults_to_index_php() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(
        config.server.resolve_front_controller(None).as_deref(),
        Some("index.php")
    );
}

#[test]
fn rejects_an_empty_config_file_paths_and_a_front_controller_above_the_root() {
    // An empty string in TOML is indistinguishable from an absent key, so
    // "only real .php files" must be said on the command line, not here.
    let text = r#"
[server]
http = "127.0.0.1:8080"
front_controller = ""
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("front_controller"), "{err}");

    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = ""
"#;
    let config = Config::from_toml(text).expect("config parses");
    let err = config.validate().expect_err("must fail");
    assert!(err.to_string().contains("document_root"), "{err}");

    for front in ["/etc/passwd", "../index.php", "a\\b.php"] {
        let text = format!("[server]\nhttp = \"127.0.0.1:8080\"\nfront_controller = {front:?}\n");
        let config = Config::from_toml(&text).expect("config parses");
        let err = config.validate().expect_err("must fail");
        assert!(
            err.to_string().contains("below the document root"),
            "{front}: {err}"
        );
    }
}

/// The drain budget is resolved once, so both front-ends cannot disagree about it.
///
/// Same rule as `max_body_bytes` above, and for the same reason: a stop is one signal, and an HTTP
/// listener draining for thirty seconds while the FastCGI listener drains for zero would be a
/// deployment where half the in-flight requests survive the same event.
#[test]
fn the_shutdown_budget_is_one_answer_for_both_front_ends() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(
        config.server.shutdown_timeout(),
        std::time::Duration::from_millis(DEFAULT_SHUTDOWN_TIMEOUT_MS)
    );
    assert_eq!(
        DEFAULT_SHUTDOWN_TIMEOUT_MS, 30_000,
        "docker stop's own default"
    );
    config.validate().expect("an absent key is valid");

    let text = r#"
[server]
http = "127.0.0.1:8080"
shutdown_timeout = "2500ms"
"#;
    let config = Config::from_toml(text).expect("config parses");
    assert_eq!(
        config.server.shutdown_timeout(),
        std::time::Duration::from_millis(2_500)
    );
    config.validate().expect("a stated budget is valid");
}

/// Zero is *accepted* here, unlike every other limit — it is the deliberate "do not wait" opt-out.
///
/// The distinction from `max_body = 0` is worth pinning: a zero body limit is never what was
/// meant, whereas a zero drain budget is a deployment saying it would rather recycle instantly than
/// hold a supervisor for thirty seconds. A validator that refused it would take away the only way to
/// express that.
#[test]
fn a_zero_shutdown_budget_is_accepted_as_do_not_wait() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
shutdown_timeout = "0s"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config
        .validate()
        .expect("zero means do not wait, which is a valid choice");
    assert!(config.server.shutdown_timeout().is_zero());
}

/// Operator MIME types are normalised (case and optional leading dot), validated, and overlaid per
/// site: a site replaces the extensions it names and inherits the rest.
#[test]
fn operator_mime_types_normalise_validate_and_overlay_per_site() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.static_files]
enabled = true

[server.static_files.mime_types]
webmanifest = "application/manifest+json"
".X-Custom" = "application/x-server"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.static_files.mime_types]
".WEBMANIFEST" = "application/x-site"
"#;
    let config = Config::from_toml(text).expect("config parses");
    config.validate().expect("valid MIME types");

    let server = config.server.statics();
    assert_eq!(
        server.mime_types.get("webmanifest").map(String::as_str),
        Some("application/manifest+json")
    );
    assert_eq!(
        server.mime_types.get("x-custom").map(String::as_str),
        Some("application/x-server")
    );
    assert!(!server.mime_types.contains_key(".webmanifest"));

    let sites = crate::config::Config::from_toml(text)
        .map(|config| crate::sites::Sites::from_config(&config, Path::new("/srv/app")))
        .expect("sites build");
    let corp = sites.resolve_str("corp.internal");
    assert_eq!(
        corp.static_files
            .mime_types
            .get("webmanifest")
            .map(String::as_str),
        Some("application/x-site"),
        "the site's entry overrides the server's after normalisation"
    );
    assert_eq!(
        corp.static_files
            .mime_types
            .get("x-custom")
            .map(String::as_str),
        Some("application/x-server"),
        "the server's other entries are inherited"
    );
    assert!(
        !corp.static_files.mime_types.contains_key(".webmanifest"),
        "normalised keys only"
    );
}

/// A malformed MIME table is refused at `check`, naming the table and the entry: unsafe keys,
/// duplicates after normalisation, empty values and control characters.
#[test]
fn invalid_operator_mime_types_are_refused_by_name() {
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"[server.static_files.mime_types]
"" = "text/plain""#,
            "empty extension",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
"." = "text/plain""#,
            "empty extension",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
"..webmanifest" = "text/plain""#,
            "dot inside",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
"a.b" = "text/plain""#,
            "dot inside",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
"bad ext" = "text/plain""#,
            "not an extension",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
"a/b" = "text/plain""#,
            "not an extension",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
webmanifest = """#,
            "is empty",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
webmanifest = "   ""#,
            "is empty",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
webmanifest = "text/html\nX: y""#,
            "control characters",
            "server.static_files",
        ),
        (
            r#"[server.static_files.mime_types]
webmanifest = "application/manifest+json"
".WEBMANIFEST" = "application/x-other""#,
            "twice",
            "server.static_files",
        ),
    ];
    for (table, needle, where_) in cases {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\n{table}\n"
        );
        let config = Config::from_toml(&text).expect("TOML parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(
            message.contains(needle) && message.contains(where_),
            "{table}: expected {needle:?} and {where_:?}: {message}"
        );
    }

    // And the same rules apply to a site's table, with the site named.
    let site = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.static_files.mime_types]
"a.b" = "text/plain"
"#;
    let config = Config::from_toml(site).expect("TOML parses");
    let err = config.validate().expect_err("must be refused");
    let message = err.to_string();
    assert!(
        message.contains("sites.corp.static_files") && message.contains("dot inside"),
        "{message}"
    );
}

/// `index_files` defaults to `index.html`, `directory_listing` to off, and both inherit or override
/// per site like every other static setting.
#[test]
fn index_files_and_directory_listing_default_parse_and_inherit() {
    let defaults = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("parses");
    let statics = defaults.server.statics();
    assert_eq!(statics.index_files, vec!["index.html".to_string()]);
    assert!(!statics.directory_listing);

    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.static_files]
enabled = true
index_files = ["index.htm", "index.html"]
directory_listing = true

[sites.inherit]
hosts = ["inherit.test"]
document_root = "/srv/inherit"

[sites.override]
hosts = ["override.test"]
document_root = "/srv/override"

[sites.override.static_files]
index_files = ["home.html"]
directory_listing = false
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let sites = crate::sites::Sites::from_config(&config, Path::new("/srv/app"));

    let inherited = sites.resolve_str("inherit.test");
    assert_eq!(
        inherited.static_files.index_files,
        vec!["index.htm".to_string(), "index.html".to_string()]
    );
    assert!(inherited.static_files.directory_listing);

    let overridden = sites.resolve_str("override.test");
    assert_eq!(
        overridden.static_files.index_files,
        vec!["home.html".to_string()]
    );
    assert!(!overridden.static_files.directory_listing);
}

/// `directory_listing_format` defaults to `html`, accepts `json`, inherits/overrides per site, and
/// an unknown value is refused at parse time.
#[test]
fn directory_listing_format_defaults_inherits_and_refuses_unknown() {
    let defaults = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("parses");
    assert_eq!(
        defaults.server.statics().directory_listing_format,
        crate::config::ListFormat::Html
    );

    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.static_files]
enabled = true
directory_listing = true
directory_listing_format = "json"

[sites.inherit]
hosts = ["inherit.test"]
document_root = "/srv/inherit"

[sites.override]
hosts = ["override.test"]
document_root = "/srv/override"

[sites.override.static_files]
directory_listing_format = "html"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let sites = crate::sites::Sites::from_config(&config, Path::new("/srv/app"));
    assert_eq!(
        sites
            .resolve_str("inherit.test")
            .static_files
            .directory_listing_format,
        crate::config::ListFormat::Json
    );
    assert_eq!(
        sites
            .resolve_str("override.test")
            .static_files
            .directory_listing_format,
        crate::config::ListFormat::Html
    );

    let bad = "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\n\
               [server.static_files]\nenabled = true\ndirectory_listing_format = \"xml\"\n";
    let err = Config::from_toml(bad).expect_err("unknown format is refused");
    let message = err.to_string();
    assert!(
        message.contains("server.static_files"),
        "the refusal names the table: {message}"
    );
}

/// A malformed `index_files` list is refused at `check`, naming the table and why; a name that is a
/// script extension of the site is refused too, including an inherited name beside a site that
/// widened `script_extensions`.
#[test]
fn invalid_index_files_are_refused_by_name() {
    let cases: &[(&str, &str)] = &[
        ("index_files = []\n", "is empty"),
        ("index_files = [\"\"]\n", "empty name"),
        ("index_files = [\".index.html\"]\n", "starts with a dot"),
        ("index_files = [\"a/b\"]\n", "path rather than one file"),
        ("index_files = [\"a\\\\b\"]\n", "path rather than one file"),
        ("index_files = [\"a%20b\"]\n", "`%`"),
        ("index_files = [\"a..b\"]\n", "`..`"),
        ("index_files = [\"a\\u0000b\"]\n", "NUL"),
        ("index_files = [\"a\\nb\"]\n", "control character"),
        ("index_files = [\"index.php\"]\n", "script extension"),
    ];
    for (line, needle) in cases {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\n\
             [server.static_files]\n{line}"
        );
        let config = Config::from_toml(&text).expect("TOML parses");
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(
            message.contains("server.static_files.index_files") && message.contains(needle),
            "{line}: expected {needle:?}: {message}"
        );
    }

    // A site's default/inherited index name conflicts when the site treats that extension as a
    // script: the static layer could never serve the index.
    let widened = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"
script_extensions = [".html"]
"#;
    let config = Config::from_toml(widened).expect("parses");
    let err = config
        .validate()
        .expect_err("inherited index.html is a script here");
    let message = err.to_string();
    assert!(
        message.contains("sites.corp.static_files.index_files")
            && message.contains("script extension"),
        "{message}"
    );

    // A site's own list is checked too.
    let own = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.static_files]
index_files = ["default.py"]
"#;
    let config = Config::from_toml(own).expect("parses");
    config
        .validate()
        .expect("py is neither the default script list nor a malformed name");
}

/// A route's `directory_listing` override is accepted on a route that serves files, and refused
/// beside a redirect or a backend-only policy where the static layer is never consulted.
#[test]
fn a_route_directory_listing_override_is_accepted_and_refused_beside_inert_keys() {
    let accepted = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[[server.routes]]
path_prefix = "/docs"
policy = "static"
directory_listing = true

[[server.routes]]
path_prefix = "/private"
policy = "static"
directory_listing = false
"#;
    Config::from_toml(accepted)
        .expect("parses")
        .validate()
        .expect("a listing override on a files-serving route is valid");

    let beside_redirect = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[[server.routes]]
path_prefix = "/old"
redirect = { status = 301, to = "/new" }
directory_listing = true
"#;
    let err = Config::from_toml(beside_redirect)
        .expect("parses")
        .validate()
        .expect_err("a redirect never serves a directory");
    let message = err.to_string();
    assert!(
        message.contains("directory_listing") && message.contains("redirect"),
        "{message}"
    );

    let backend_only = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "worker"
command = "php worker.php"

[[server.routes]]
path_prefix = "/app"
backend = "app"
policy = "backend"
directory_listing = true
"#;
    let err = Config::from_toml(backend_only)
        .expect("parses")
        .validate()
        .expect_err("a backend-only route never consults the static layer");
    let message = err.to_string();
    assert!(
        message.contains("directory_listing") && message.contains("backend"),
        "{message}"
    );
}

/// `index_files` only matters when the static layer and directory indexes are both on, so a
/// disabled layer must not be refused over an inherited index name that happens to match a script.
#[test]
fn index_files_are_not_validated_when_no_directory_index_can_run() {
    for (where_, text) in [
        (
            "server static_files = false",
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\
             static_files = false\nscript_extensions = [\"php\", \"html\"]\n",
        ),
        (
            "server directory_index = false",
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\
             script_extensions = [\"php\", \"html\"]\n\n[server.static_files]\n\
             directory_index = false\n",
        ),
    ] {
        let config = Config::from_toml(text).unwrap_or_else(|err| panic!("{where_}: {err}"));
        config
            .validate()
            .unwrap_or_else(|err| panic!("{where_} must validate: {err}"));
    }

    let site = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"
static_files = false

[sites.app]
hosts = ["app.test"]
document_root = "/srv/app-site"
script_extensions = ["php", "html"]
"#;
    Config::from_toml(site)
        .expect("parses")
        .validate()
        .expect("an inherited index name does not matter for a site with the static layer off");

    let no_index = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[sites.app]
hosts = ["app.test"]
document_root = "/srv/app-site"
script_extensions = ["php", "html"]
static_files = { directory_index = false }
"#;
    Config::from_toml(no_index)
        .expect("parses")
        .validate()
        .expect("a site with directory_index off does not care about index names");

    // The control: with both enabled, the inherited default still fails.
    let enabled = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"
script_extensions = ["php", "html"]
"#;
    let err = Config::from_toml(enabled)
        .expect("parses")
        .validate()
        .expect_err("index.html is a script extension here");
    assert!(err.to_string().contains("script extension"), "{err}");
}
