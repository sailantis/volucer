//! Tests for the command-line front end.
//
//! Split from `main.rs` so a change to a command has a test file beside it rather than
//! one 4,400-line scope away. `super` used to mean the crate root because these modules
//! lived inside `main.rs`; here the file *is* that scope, so the glob is `crate::*` and
//! resolves to the same names.

use crate::commands::workers::{advice_for, describe_sweep, restart_query, why_incomplete};
use crate::config_path::{first_existing, key_segments, literal, named_by};
use crate::resolution::{certificate_lifetime, contention_line};
use crate::*;
use volucer_core::config::BackendConfig;

/// An override is typed by TOML, and a listener that is not TOML is still a string.
///
/// The pair this pins is the one that broke: `str::parse::<toml::Value>` reads a whole
/// *document*, so `8` and `127.0.0.1:8080` both failed there and every override became a string
/// — which surfaced as `http: "\"127.0.0.1:8080\""` in the error, a quoted listener, and as
/// `workers = "8"` failing the type check. Both halves are asserted because a fix for the first
/// that broke the second would be the same bug with the sign flipped.
#[test]
fn an_override_is_typed_like_the_file_it_lands_in() {
    assert_eq!(literal("8"), toml::Value::Integer(8));
    assert_eq!(literal("true"), toml::Value::Boolean(true));
    assert_eq!(literal("0.5"), toml::Value::Float(0.5));
    assert_eq!(literal("\"quoted\""), toml::Value::String("quoted".into()));
    assert_eq!(
        literal("127.0.0.1:8080"),
        toml::Value::String("127.0.0.1:8080".into()),
        "a listener is not TOML, so it is the string it looks like"
    );
    assert_eq!(
        literal("unix:/run/app.sock"),
        toml::Value::String("unix:/run/app.sock".into())
    );
}

/// A dotted pair builds the tables it needs, and a pair that contradicts an earlier one is
/// refused rather than silently ordered.
///
/// The refusal matters because both forms are *writable*: `-o server=1 -o server.http=…` would
/// otherwise choose by argument order, which is the kind of precedence an operator cannot see in
/// the file they are reasoning about.
#[test]
fn an_override_builds_tables_and_refuses_to_replace_a_value() {
    let mut table = toml::Table::new();
    apply_override(&mut table, "backends.app.kind=worker").expect("a nested key is created");
    apply_override(&mut table, "backends.app.command=\"php worker.php\"")
        .expect("a quoted value is a string");
    apply_override(&mut table, "backends.app.workers=3").expect("a sibling is added");

    let config = Config::from_table(table.clone()).expect("the table deserializes");
    match config.backends.get("app").expect("the backend exists") {
        volucer_core::BackendConfig::Worker(worker) => {
            assert_eq!(
                worker.workers, 3,
                "`workers=3` must be a number, not a string"
            );
            assert_eq!(worker.command, "php worker.php");
        }
        other => panic!("`kind = worker` must build a worker: {other:?}"),
    }

    let mut table = toml::Table::new();
    apply_override(&mut table, "server=1").expect("a scalar is a valid override");
    let err = apply_override(&mut table, "server.http=127.0.0.1:8080")
        .expect_err("a value cannot be walked through");
    assert!(
        err.to_string().contains("server"),
        "the refusal must name the key it could not pass through: {err}"
    );
}

/// A unit value works unquoted on the command line, and the *parser* is what refuses a bad one.
///
/// `max_bytes=128MiB` is not TOML, so [`literal`] falls back to a string, and the string is exactly
/// what `ByteSize`/`TimeSpan` deserialize — so the unquoted form and `'max_bytes="128MiB"'` reach one
/// parser and produce one answer. That equivalence is what this test pins, because the alternative
/// (refusing the unquoted form so that an operator must quote) would make `=128` succeed while
/// `=128MiB` failed, contradicting the rule every other non-TOML value follows: a listener and a
/// `unix:` path are strings for the same reason.
///
/// The four refusals are asserted too, and each is the *quantity parser's* message rather than
/// `invalid type: string`. That distinction is the whole value of the fallback: `"128MB"` quoted
/// would have been refused identically, so quoting was never what protected anybody.
#[test]
fn a_unit_value_is_read_unquoted_and_a_bad_one_is_named_by_the_parser() {
    let parse = |pairs: &[&str]| {
        let mut table = toml::Table::new();
        for pair in pairs {
            apply_override(&mut table, pair).expect("the grammar accepts the pair");
        }
        Config::from_table(table)
    };

    // The unquoted form, and the quoted one, are one value.
    let unquoted = parse(&[
        "server.http=127.0.0.1:8080",
        "server.cache.enabled=true",
        "server.cache.max_bytes=128MiB",
    ])
    .expect("an unquoted unit value is a string, and a byte size is a string");
    assert_eq!(
        unquoted.server.cache.max_bytes.as_u64(),
        128 * 1024 * 1024,
        "the fallback must still be parsed as a size, not stored as text"
    );
    let quoted = parse(&[
        "server.http=127.0.0.1:8080",
        "server.cache.enabled=true",
        r#"server.cache.max_bytes="128MiB""#,
    ])
    .expect("the quoted form is the same value");
    assert_eq!(
        unquoted.server.cache.max_bytes, quoted.server.cache.max_bytes,
        "two spellings of one setting cannot be two numbers"
    );

    // A bare integer is still bytes, exactly as in a file.
    let bytes = parse(&[
        "server.http=127.0.0.1:8080",
        "server.cache.enabled=true",
        "server.cache.max_bytes=134217728",
        "server.cache.max_object_bytes=1048576",
    ])
    .expect("a bare integer is the canonical spelling");
    assert_eq!(bytes.server.cache.max_bytes.as_u64(), 134_217_728);

    // And the refusals are the parser's, naming what to write instead.
    let refusal = |pair: &str| {
        let mut table = toml::Table::new();
        apply_override(&mut table, "server.http=127.0.0.1:8080").expect("a listener");
        apply_override(&mut table, "server.cache.enabled=true").expect("the switch");
        apply_override(&mut table, pair).expect("the grammar accepts any text");
        Config::from_table(table)
            .expect_err("a value the parser refuses must not reach a request path")
            .to_string()
    };

    let si = refusal("server.cache.max_bytes=128MB");
    assert!(
        si.contains("decimal SI unit MB") && si.contains("\"128MiB\""),
        "an SI unit is refused by name with the exact conversion: {si}"
    );
    // Quoting it would have produced this identical message, which is why the unquoted form is
    // not the hazard the plan was worried about.
    assert_eq!(si, refusal(r#"server.cache.max_bytes="128MB""#));

    let typo = refusal("server.cache.max_bytes=128Mib");
    assert!(
        typo.contains("unknown unit \"Mib\""),
        "a mistyped unit is named rather than silently read: {typo}"
    );

    let bare_duration = refusal("server.cache.default_ttl=15");
    assert!(
        bare_duration.contains("must state its unit") && bare_duration.contains("\"15s\""),
        "a bare duration names both readings, because some old keys meant ms and some s: \
         {bare_duration}"
    );

    let wrong_family = refusal("server.cache.max_bytes=2m");
    assert!(
        wrong_family.contains("a time unit (minutes)") && wrong_family.contains("`2M`"),
        "a duration unit in a byte field is refused by the name of what it means there: \
         {wrong_family}"
    );
}

/// A bracketed index reaches into an array of tables, which is what a dotted key cannot do.
///
/// The case that motivated it: `-o 'server.routes=[…]'` replaces the whole array, so amending
/// one route of twenty had no spelling. Every assertion is on the *table*, before
/// deserialization, because the grammar is the part being pinned — and the deserialization at
/// the end is what proves the segments landed where a file's `[[server.routes]]` would have.
#[test]
fn an_index_reaches_into_an_array_of_tables() {
    let mut table = toml::Table::new();
    apply_override(&mut table, "server.http=127.0.0.1:8080").expect("a listener is not an array");
    apply_override(&mut table, r#"server.routes[0].path_prefix="/api""#)
        .expect("the empty array it has to create is its own");
    apply_override(&mut table, r#"server.routes[0].backend="app""#).expect("a sibling");
    apply_override(&mut table, r#"server.routes[1].path_prefix="/admin""#)
        .expect("one past the end appends");

    let config = Config::from_table(table.clone()).expect("the table deserializes");
    assert_eq!(config.server.http.as_deref(), Some("127.0.0.1:8080"));
    assert_eq!(config.server.routes.len(), 2, "one appended, one amended");
    assert_eq!(config.server.routes[0].path_prefix.as_deref(), Some("/api"));
    assert_eq!(
        config.server.routes[1].path_prefix.as_deref(),
        Some("/admin")
    );
    assert_eq!(
        config.server.routes[0].backend.as_deref(),
        Some("app"),
        "the second pair must amend element 0, not replace it"
    );

    // `[1]` on a fresh table is a gap, and a gap is refused: an element invented in the middle
    // would be a route nobody wrote.
    let mut table = toml::Table::new();
    let err = apply_override(&mut table, "server.routes[1].backend=app")
        .expect_err("an index past the end plus one is not an append");
    assert!(err.to_string().contains("gap"), "{err}");

    // And a table cannot be indexed, nor an array walked without one. Both are refused by the
    // schema rather than here — this function is deliberately schema-blind, so it builds what
    // it is told and the one strict deserializer says the type is wrong.
    let mut table = toml::Table::new();
    apply_override(&mut table, "server[0].http=127.0.0.1:8080").expect("the grammar allows it");
    assert!(
        Config::from_table(table).is_err(),
        "`server` is a table, so an index into it must fail validation"
    );
    let mut table = toml::Table::new();
    apply_override(&mut table, r#"server.routes={path_prefix="/api"}"#).expect("a table value");
    assert!(
        Config::from_table(table).is_err(),
        "`routes` is a sequence, so a table of one must fail validation"
    );
}

/// A quoted segment is how a map key that holds a dot is written, and it is the one place a
/// bracket is a literal character rather than an index.
#[test]
fn a_quoted_segment_is_literal() {
    let mut table = toml::Table::new();
    apply_override(&mut table, r#"server.env."APP.NAME"=x"#).expect("a quoted key");
    apply_override(&mut table, r#"server.env."routes[0]"=literal"#)
        .expect("a bracket in a quoted key is a character");
    apply_override(&mut table, r#"server.env.APP_ENV=prod"#).expect("a plain key still works");

    let env = table["server"]["env"].as_table().expect("env is a table");
    assert_eq!(env["APP.NAME"].as_str(), Some("x"));
    assert_eq!(env["routes[0]"].as_str(), Some("literal"));
    assert_eq!(env["APP_ENV"].as_str(), Some("prod"));
    assert!(
        table["server"].get("routes").is_none(),
        "a quoted bracket must not invent an array"
    );
}

/// The key grammar says which spellings it takes and names the one that is wrong.
///
/// `[01]` and a trailing dot are here so that the accepted set is stated rather than assumed:
/// leading zeros are just a number, and a dot promises a segment that is not there.
#[test]
fn a_key_segment_is_a_name_or_an_index() {
    let cases: &[(&str, &[KeySegment])] = &[
        (
            "server.http",
            &[
                KeySegment::Key("server".into()),
                KeySegment::Key("http".into()),
            ],
        ),
        (
            "server.routes[02].backend",
            &[
                KeySegment::Key("server".into()),
                KeySegment::Key("routes".into()),
                KeySegment::Index(2),
                KeySegment::Key("backend".into()),
            ],
        ),
        (
            r#"server.env."a.b""#,
            &[
                KeySegment::Key("server".into()),
                KeySegment::Key("env".into()),
                KeySegment::Key("a.b".into()),
            ],
        ),
        (
            r#"server.env."a\"b""#,
            &[
                KeySegment::Key("server".into()),
                KeySegment::Key("env".into()),
                KeySegment::Key(r#"a"b"#.into()),
            ],
        ),
    ];
    for (key, expected) in cases {
        let segments = key_segments(key).unwrap_or_else(|err| panic!("key {key:?}: {err}"));
        assert_eq!(segments, *expected, "key {key:?}");
    }

    for key in [
        "server..http",
        "server.",
        ".server",
        "server.http]",
        "server.routes[]",
        "server.routes[-1]",
        "server.routes[a]",
        r#"server.env.a"b""#,
        r#"server.env."unterminated"#,
    ] {
        assert!(key_segments(key).is_err(), "key {key:?} must be refused");
    }
}

/// A value that opens like TOML and did not parse is refused as a *syntax* error, not silently
/// read as a string.
///
/// `['a' => 'b']` is the PHP spelling and `[{"a": "b"}]` the JSON one; both would otherwise
/// become a string and fail later with "invalid type: string" — a message that names neither
/// the mistake nor the fix. A quoted value is still a string, so `-o 'x="[time]"'` keeps
/// working.
#[test]
fn a_structured_value_that_is_not_toml_names_the_syntax_it_expected() {
    let mut table = toml::Table::new();
    for pair in [
        r#"server.routes=['a' => 'b']"#,
        r#"server.routes=[{"a": "b"}]"#,
        "server.routes=[{path_prefix=/api}]",
        "server.routes={",
    ] {
        let err = apply_override(&mut table, pair).expect_err("PHP and JSON are not read");
        let message = err.to_string();
        assert!(message.contains("TOML"), "{pair}: {message}");
    }

    let mut table = toml::Table::new();
    apply_override(&mut table, r#"server.env.LITERAL="[time]""#).expect("quoted is a string");
    assert_eq!(
        table["server"]["env"]["LITERAL"].as_str(),
        Some("[time]"),
        "a quoted value must reach the table as text, not be refused as malformed TOML"
    );
}

/// A pair that is not `KEY=VALUE`, or names no key, is an error rather than a no-op.
#[test]
fn a_malformed_override_names_what_is_wrong() {
    let mut table = toml::Table::new();
    for pair in ["server.http", "=127.0.0.1:8080", "server..http=8080"] {
        let err = apply_override(&mut table, pair).expect_err("a malformed pair is refused");
        assert!(
            err.to_string().contains("override"),
            "the message must say it is an override that is wrong: {err}"
        );
    }
}

/// An include cannot be added from the command line, and the refusal says where it can.
///
/// The pair would otherwise land on a table whose files have already been read, and be refused
/// as `unknown field 'include'` — a message about a key that exists in every other file. This
/// is the one place a documented key is refused, so it gets its own test.
#[test]
fn an_override_cannot_add_an_include() {
    let mut table = toml::Table::new();
    for pair in ["include=base.toml", "include_dir=conf.d", "include.0=x"] {
        let err = apply_override(&mut table, pair).expect_err("an include is refused");
        assert!(
            err.to_string().contains("cannot add an include"),
            "the message must say what the key cannot do: {err}"
        );
        assert!(
            err.to_string().contains("configuration file"),
            "and where it can be written instead: {err}"
        );
    }
    assert!(table.is_empty(), "a refused pair must leave no key behind");

    // And a key that merely starts with `include` is not swept up by the refusal.
    apply_override(&mut table, "server.include_timeout=5")
        .expect("only the directive names are refused");
}

/// A directory of its own per test, so nothing here writes the process's working directory.
fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the temp directory");
    dir
}

/// The default names are tried in order, and a directory holding neither yields nothing.
///
/// The second half is the half that makes a fileless deployment possible: `None` is what `serve`
/// reads as "the command line is the whole configuration", so a rule that invented a path here
/// would turn every container with no file into a startup error.
#[test]
fn the_default_names_are_tried_in_the_documented_order() {
    let dir = temp_dir("defaults");

    assert_eq!(
        first_existing(&dir, &DEFAULT_CONFIG_NAMES),
        None,
        "an empty directory names no file"
    );

    std::fs::write(dir.join(".volucer.toml"), "[server]\n").expect("write the dotfile");
    assert_eq!(
        first_existing(&dir, &DEFAULT_CONFIG_NAMES),
        Some(dir.join(".volucer.toml")),
        "the dotfile is found when it is the only one"
    );

    std::fs::write(dir.join("volucer.toml"), "[server]\n").expect("write the documented name");
    assert_eq!(
        first_existing(&dir, &DEFAULT_CONFIG_NAMES),
        Some(dir.join("volucer.toml")),
        "with both present the documented name wins, so an existing deployment is unchanged"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `-c` beats both variables, the subcommand's own variable beats `VOLUCER_CONFIG`, and
/// `VOLUCER_CONFIG` beats the defaults.
///
/// One rule for four subcommands, so it is asserted once rather than four times: a probe that
/// resolved differently from `serve` would pass a health check against a configuration the
/// server is not running.
#[test]
fn the_configuration_sources_are_tried_in_precedence_order() {
    // A directory with no default file, so the environment is the only source left and the
    // assertions cannot accidentally pass because a fixture happened to exist.
    let dir = temp_dir("precedence");
    let lookup = |name: &str| -> Option<OsString> {
        match name {
            "VOLUCER_CONFIG" => Some(OsString::from("general.toml")),
            "VOLUCER_HEALTH_CONFIG" => Some(OsString::from("probe.toml")),
            _ => None,
        }
    };

    assert_eq!(
        resolve_config_path(Some(PathBuf::from("named.toml")), None, &lookup),
        Some(PathBuf::from("named.toml")),
        "-c always means what it says"
    );
    assert_eq!(
        resolve_config_path(None, Some("VOLUCER_HEALTH_CONFIG"), &lookup),
        Some(PathBuf::from("probe.toml")),
        "a subcommand's own variable is more specific than the shared one"
    );
    assert_eq!(
        resolve_config_path(None, None, &lookup),
        Some(PathBuf::from("general.toml")),
        "serve has no variable of its own, so it reads VOLUCER_CONFIG"
    );

    // Nothing named at all: the answer is `None`, which `serve` reads as fileless.
    let nothing = |_: &str| -> Option<OsString> { None };
    assert_eq!(
        resolve_config_path(None, Some("VOLUCER_HEALTH_CONFIG"), &nothing),
        None,
        "with no variable and no default file, nothing is named"
    );

    // An empty value is unset, not the path `""` — a shell variable interpolated from nothing
    // must not become a file name.
    let empty =
        |name: &str| -> Option<OsString> { (name == "VOLUCER_CONFIG").then(|| OsString::from("")) };
    assert_eq!(
        resolve_config_path(None, None, &empty),
        None,
        "VOLUCER_CONFIG=\"\" names no file"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The environment is read through one seam, so the four subcommands cannot disagree.
#[test]
fn the_environment_names_a_file_and_an_empty_value_does_not() {
    let lookup = |name: &str| -> Option<OsString> {
        match name {
            "SET" => Some(OsString::from("a.toml")),
            "EMPTY" => Some(OsString::from("")),
            _ => None,
        }
    };

    assert_eq!(named_by(&lookup, "SET"), Some(PathBuf::from("a.toml")));
    assert_eq!(named_by(&lookup, "EMPTY"), None);
    assert_eq!(named_by(&lookup, "UNSET"), None);
}

/// `--listen` becomes a quoted `server.http` pair, placed before every `-o`.
///
/// Asserted on the assembled pairs rather than on a running server: the precedence rule is one
/// ordering decision, and a test that started a process to see it would fail for a port reason
/// and say nothing about the order.
#[test]
fn the_listen_sugar_precedes_the_overrides() {
    let source = Source::resolve(
        None,
        Some("127.0.0.1:8080".to_string()),
        Some("unix:/run/app.sock".to_string()),
        vec!["server.http=127.0.0.1:9090".to_string()],
    );

    assert_eq!(
        source.pairs,
        vec![
            "server.http=\"127.0.0.1:8080\"".to_string(),
            "server.fastcgi=\"unix:/run/app.sock\"".to_string(),
            "server.http=127.0.0.1:9090".to_string(),
        ],
        "the sugar is applied first, so an explicit -o wins"
    );
    // The last pair is the one a table keeps, which is the whole of the precedence rule.
    let mut table = toml::Table::new();
    for pair in &source.pairs {
        apply_override(&mut table, pair).expect("each pair applies");
    }
    let config = Config::from_table(table).expect("the table deserializes");
    assert_eq!(config.server.http.as_deref(), Some("127.0.0.1:9090"));
    assert_eq!(
        config.server.fastcgi.as_deref(),
        Some("unix:/run/app.sock"),
        "the fastcgi sugar is untouched by the http override"
    );
}

/// The quick-start group is three statements plus a count, written before every `-o`.
///
/// Asserted on the assembled pairs, like the `--listen` test: the ordering *is* the precedence
/// rule, and a process-based test would fail for a port reason and say nothing about it.
#[test]
fn the_php_cgi_sugar_names_a_default_backend_and_its_size() {
    let source = Source::resolve_with_backends(
        None,
        Some("127.0.0.1:8080".to_string()),
        None,
        vec!["backends.cgi.workers=9".to_string()],
        Backends::PhpCgi("C:/php-8.3.31/php-cgi.exe".to_string()),
        Sizing {
            workers: Some(5),
            concurrency: None,
        },
    );

    assert_eq!(
        source.pairs,
        vec![
            "server.http=\"127.0.0.1:8080\"".to_string(),
            "server.default_backend=\"cgi\"".to_string(),
            "backends.cgi.kind=\"spawn_cgi\"".to_string(),
            "backends.cgi.binary=\"C:/php-8.3.31/php-cgi.exe\"".to_string(),
            "backends.cgi.workers=5".to_string(),
            "backends.cgi.workers=9".to_string(),
        ],
        "the sugar precedes the overrides, so an explicit -o wins"
    );
}

/// The whole point of the short command: the pairs alone describe a deployment `serve` will
/// accept, with no file and no further flags.
#[test]
fn the_php_cgi_sugar_alone_is_a_valid_configuration() {
    let source = Source::resolve_with_backends(
        None,
        Some("127.0.0.1:8080".to_string()),
        None,
        Vec::new(),
        Backends::PhpCgi("php-cgi".to_string()),
        Sizing {
            workers: Some(5),
            concurrency: None,
        },
    );

    let mut table = toml::Table::new();
    for pair in &source.pairs {
        apply_override(&mut table, pair).expect("each pair applies");
    }
    let config = Config::from_table(table).expect("the table deserializes");
    config.validate().expect("and validates");

    assert_eq!(config.server.default_backend.as_deref(), Some("cgi"));
    match config.backends.get("cgi").expect("the backend exists") {
        BackendConfig::SpawnCgi(cgi) => {
            assert_eq!(cgi.binary.as_deref(), Some(Path::new("php-cgi")));
            assert_eq!(cgi.workers, 5);
            assert!(cgi.command.is_none(), "binary and command are exclusive");
        }
        other => panic!("expected a spawn_cgi backend, got {other:?}"),
    }
}

/// Worker mode is the same three statements, with `worker` where `spawn_cgi` was.
#[test]
fn the_worker_sugar_produces_a_worker_backend_with_its_command() {
    let source = Source::resolve_with_backends(
        None,
        Some("127.0.0.1:8080".to_string()),
        None,
        Vec::new(),
        Backends::Worker("php worker.php".to_string()),
        Sizing {
            workers: Some(5),
            concurrency: None,
        },
    );

    let mut table = toml::Table::new();
    for pair in &source.pairs {
        apply_override(&mut table, pair).expect("each pair applies");
    }
    let config = Config::from_table(table).expect("the table deserializes");
    config.validate().expect("and validates");

    assert_eq!(config.server.default_backend.as_deref(), Some("app"));
    match config.backends.get("app").expect("the backend exists") {
        BackendConfig::Worker(worker) => {
            assert_eq!(worker.command, "php worker.php");
            assert_eq!(worker.workers, 5);
        }
        other => panic!("expected a worker backend, got {other:?}"),
    }
}

/// The non-PHP FastCGI flag: a `command` slot with `{address}`, and one slot by default —
/// plus the front controller it has to clear, because a WSGI program is not `index.php`.
#[test]
fn the_fcgi_sugar_sets_a_command_slot_and_clears_the_front_controller() {
    let source = Source::resolve_with_backends(
        None,
        Some("127.0.0.1:8080".to_string()),
        None,
        Vec::new(),
        Backends::Fcgi("python fcgi_app.py --bind {address}".to_string()),
        Sizing::default(),
    );

    let mut table = toml::Table::new();
    for pair in &source.pairs {
        apply_override(&mut table, pair).expect("each pair applies");
    }
    let config = Config::from_table(table).expect("the table deserializes");
    config.validate().expect("and validates");

    assert_eq!(config.server.default_backend.as_deref(), Some("app"));
    match config.backends.get("app").expect("the backend exists") {
        BackendConfig::SpawnCgi(cgi) => {
            assert_eq!(
                cgi.command.as_deref(),
                Some("python fcgi_app.py --bind {address}")
            );
            assert!(cgi.binary.is_none(), "binary and command are exclusive");
            assert_eq!(cgi.workers, 1, "one slot until concurrency is widened");
        }
        other => panic!("expected a spawn_cgi backend, got {other:?}"),
    }
    // The empty string is the documented spelling of "no front controller", and it is what
    // keeps a WSGI deployment from resolving every unknown path to a missing `index.php`.
    // It cannot live in the table — `Config::validate` refuses that — so it is supplied as a
    // flag, which is the same path an explicit `--front-controller` takes.
    assert_eq!(
        implied_front_controller(&Backends::Fcgi(
            "python fcgi_app.py --bind {address}".to_string()
        )),
        Some("")
    );
    assert_eq!(
        implied_front_controller(&Backends::PhpCgi("php-cgi".to_string())),
        None,
        "a PHP deployment keeps index.php"
    );
    assert_eq!(implied_front_controller(&Backends::None), None);
    assert_eq!(
        config.server.resolve_front_controller(None).as_deref(),
        Some("index.php")
    );
}

/// `--concurrency` widens a `--fcgi` slot without changing how many slots there are.
///
/// The two are different numbers, and that is the whole reason the flag exists: `--workers` is
/// slots, `--concurrency` is requests held open to each one. A FastCGI server that forks four
/// children behind one slot needs `concurrency = 4` for the pool to reach all four.
#[test]
fn the_concurrency_flag_widens_an_fcgi_slot() {
    let source = Source::resolve_with_backends(
        None,
        Some("127.0.0.1:8080".to_string()),
        None,
        Vec::new(),
        Backends::Fcgi("python fcgi_app.py --bind {address}".to_string()),
        Sizing {
            workers: Some(2),
            concurrency: Some(4),
        },
    );

    let mut table = toml::Table::new();
    for pair in &source.pairs {
        apply_override(&mut table, pair).expect("each pair applies");
    }
    let config = Config::from_table(table).expect("the table deserializes");
    config.validate().expect("and validates");

    match config.backends.get("app").expect("the backend exists") {
        BackendConfig::SpawnCgi(cgi) => {
            assert_eq!(cgi.workers, 2, "two slots");
            assert_eq!(cgi.concurrency, 4, "four requests each");
        }
        other => panic!("expected a spawn_cgi backend, got {other:?}"),
    }
}

/// `--concurrency` describes a `spawn_cgi` slot, so it is refused for the other two backends.
///
/// A `worker` answers one request at a time by construction and `php-cgi` spells the same
/// number `children`, so accepting the flag there would either do nothing or mean something
/// else — and `backends.cgi.concurrency` beside `binary` is a configuration error anyway. The
/// refusal is ours rather than clap's, because `requires` is satisfied by *presence* and
/// `--php-cgi`'s optional value counts as present.
#[test]
fn concurrency_without_fcgi_is_refused() {
    for (backend, argv) in [
        (
            Backends::PhpCgi("php-cgi".to_string()),
            vec!["volucer", "serve", "--php-cgi", "--concurrency", "4"],
        ),
        (
            Backends::Worker("php worker.php".to_string()),
            vec![
                "volucer",
                "serve",
                "--worker",
                "php worker.php",
                "--concurrency",
                "4",
            ],
        ),
        (
            Backends::None,
            vec!["volucer", "serve", "--concurrency", "4"],
        ),
    ] {
        // Parsed, so the flag itself is accepted — the refusal is what the value *means*,
        // which only the backend choice can answer.
        let cli = Cli::try_parse_from(&argv).expect("--concurrency parses on its own");
        let Command::Serve {
            workers,
            concurrency,
            ..
        } = cli.command
        else {
            panic!("expected serve for {argv:?}")
        };
        let err = Sizing::from_flags(&backend, workers, concurrency)
            .expect_err("concurrency without --fcgi is refused");
        assert!(err.to_string().contains("--concurrency"), "{err}");
        assert!(err.to_string().contains("--fcgi"), "{err}");
    }

    // And with `--fcgi` it is accepted.
    assert!(Sizing::from_flags(
        &Backends::Fcgi("python fcgi_app.py --bind {address}".to_string()),
        None,
        Some(4)
    )
    .is_ok());
}

/// The three backend flags are one choice, and clap refuses two at once rather than letting
/// one silently win over another.
#[test]
fn two_backend_flags_are_a_usage_error() {
    for pair in [
        vec!["--php-cgi", "--worker", "php worker.php"],
        vec!["--php-cgi", "--fcgi", "flup-fcgi {address}"],
        vec![
            "--worker",
            "php worker.php",
            "--fcgi",
            "flup-fcgi {address}",
        ],
    ] {
        let mut argv = vec!["volucer", "serve", "--listen", "127.0.0.1:8080"];
        argv.extend(pair.iter().copied());
        let error =
            Cli::try_parse_from(&argv).expect_err("clap refuses two backends in one deployment");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{pair:?}"
        );
    }
}

/// `--workers` without any backend flag has nothing to size, and clap refuses it rather than
/// writing a pair for a backend nobody asked for.
#[test]
fn workers_without_a_backend_is_a_usage_error() {
    let error = Cli::try_parse_from([
        "volucer",
        "serve",
        "--listen",
        "127.0.0.1:8080",
        "--workers",
        "5",
    ])
    .expect_err("clap refuses a dependent flag on its own");
    assert_eq!(
        error.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
}

/// A bare `--php-cgi` means the name `php-cgi`, which the resolver then looks up; a value
/// means exactly that value. Both are the same flag, which is why `num_args = 0..=1` is
/// load-bearing.
#[test]
fn a_bare_php_cgi_flag_names_php_cgi_and_a_value_overrides_it() {
    for (argv, expected) in [
        (vec!["volucer", "serve", "--php-cgi"], "php-cgi"),
        (
            vec!["volucer", "serve", "--php-cgi=C:/php-8.3.31/php-cgi.exe"],
            "C:/php-8.3.31/php-cgi.exe",
        ),
    ] {
        let cli = Cli::try_parse_from(argv.clone()).expect("parses");
        match cli.command {
            Command::Serve { php_cgi, .. } => {
                assert_eq!(php_cgi.as_deref(), Some(expected), "{argv:?}")
            }
            other => panic!("expected serve, got {other:?}"),
        }
    }
}

#[test]
fn the_contention_line_carries_every_number_it_is_given() {
    let reported = Contention {
        backend: "app".to_string(),
        workers: 12,
        served: 40_000,
        mean_us: Some(812),
        p50_us: Some(1),
        p99_us: Some(16_384),
        busiest: Some(7),
        busiest_us: Some(41_233),
        dropped_metrics: 0,
    };
    let line = contention_line(&reported);
    // Whitespace-collapsed comparison: the format is what matters, not the width of
    // the separators, and a test that pins the spacing fails on a harmless edit.
    let flat: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        flat,
        "slots: 12 worker(s), 40000 request(s), wait mean 812 us, wait p50 1 us, \
         wait p99 16384 us, busiest slot 7 at 41233 us"
    );
}

/// The counterpart, and the one that matters more: a pool that is not measuring must not
/// print `0 us`. Zero is the reading that says "this pool was never contended", and it is
/// exactly the wrong conclusion to draw from a pool that was never instrumented.
#[test]
fn an_unmeasured_pool_reports_that_it_did_not_measure() {
    let reported = Contention {
        backend: "app".to_string(),
        workers: 12,
        served: 40_000,
        mean_us: None,
        p50_us: None,
        p99_us: None,
        busiest: None,
        busiest_us: None,
        dropped_metrics: 0,
    };
    let line = contention_line(&reported);
    let flat: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("wait not measured"),
        "the line must say it did not measure: {flat}"
    );
    assert!(
        !flat.contains("0 us"),
        "and must not report a zero wait, which reads as an idle pool: {flat}"
    );
    // The counts that *are* always available still have to be there.
    assert!(flat.contains("12 worker(s)"), "{flat}");
    assert!(flat.contains("40000 request(s)"), "{flat}");
}

#[test]
fn routing_uses_a_front_controller_by_default() {
    let site = volucer_core::ResolvedSite {
        name: "<default>".to_string(),
        document_root: PathBuf::from("/srv/app"),
        front_controller: Some("index.php".to_string()),
        script_extensions: volucer_core::ScriptExtensions::default(),
        error_pages: volucer_core::config::ErrorPages::default(),
        serve_only: volucer_core::config::ServeOnly::All,
        static_files: volucer_core::config::StaticConfig::default(),
        static_files_suppressed: false,
        reload: None,
        compression: volucer_core::config::CompressionSetting::default(),
        routes: Vec::new(),
        default_backend: None,
        binding: volucer_core::sites::SiteBinding::Any,
        protocols: volucer_core::sites::SiteProtocols::default(),
        redirect_to_https: false,
        hsts: None,
        rate_limit: None,
        basic_auth: None,
        forward_auth: None,
        path_access: None,
        headers: Default::default(),
        well_known: false,
        websockets: None,
    };
    let routing = routing_of(&site);
    assert_eq!(routing.front_controller.as_deref(), Some("index.php"));
    assert_eq!(routing.document_root, PathBuf::from("/srv/app"));
    assert_eq!(
        routing.script_extensions,
        volucer_core::ScriptExtensions::default()
    );
}

#[test]
fn resolve_document_root_prefers_the_flags_that_are_set() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/from/file"
"#;
    let config = Config::from_toml(text).expect("config parses");

    assert_eq!(
        resolve_document_root(Some(Path::new("/from/flag")), &config),
        PathBuf::from("/from/flag")
    );
    assert_eq!(
        resolve_document_root(None, &config),
        PathBuf::from("/from/file")
    );

    let bare = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("parses");
    assert_eq!(resolve_document_root(None, &bare), PathBuf::from("."));
}

#[test]
fn an_empty_front_controller_means_files_only() {
    let site = volucer_core::ResolvedSite {
        name: "<default>".to_string(),
        document_root: PathBuf::from("."),
        front_controller: None,
        error_pages: volucer_core::config::ErrorPages::default(),
        script_extensions: volucer_core::ScriptExtensions::default(),
        serve_only: volucer_core::config::ServeOnly::All,
        static_files: volucer_core::config::StaticConfig::default(),
        static_files_suppressed: false,
        reload: None,
        compression: volucer_core::config::CompressionSetting::default(),
        routes: Vec::new(),
        default_backend: None,
        binding: volucer_core::sites::SiteBinding::Any,
        protocols: volucer_core::sites::SiteProtocols::default(),
        redirect_to_https: false,
        hsts: None,
        rate_limit: None,
        basic_auth: None,
        forward_auth: None,
        path_access: None,
        headers: Default::default(),
        well_known: false,
        websockets: None,
    };
    assert_eq!(routing_of(&site).front_controller, None);
}

/// Days left are reported in the units the decision is made in, and each band says something
/// different.
///
/// The thresholds are not round numbers chosen for looks: a renewal is attempted a third of the
/// way through validity, so **under a third** means a renewal that should have happened has
/// not, and **under a week** means several have failed in a row. Both are what an operator
/// needs told, and the difference between them is the difference between "look at this" and
/// "this has been broken for a while".
///
/// Asserted per band rather than by containing a substring, because a single over-broad message
/// would satisfy "contains days" for all of them.
#[test]
fn a_certificates_days_left_are_reported_with_the_warning_they_deserve() {
    let report = |days_left: i64| {
        CertificateLifetime {
            days_left,
            expired: days_left < 0,
        }
        .report("cert")
    };

    // Healthy: a bare count, no alarm.
    let healthy = report(75);
    assert_eq!(healthy, "cert: 75 day(s) left", "{healthy}");
    assert!(!healthy.contains("failed"), "{healthy}");

    // Under a third of 90 days: a renewal should have happened by now.
    let late = report(20);
    assert!(late.contains("20 day(s) left"), "{late}");
    assert!(late.contains("should have happened"), "{late}");

    // Under a week: several in a row have failed, and the CA is already warning.
    let urgent = report(3);
    assert!(urgent.contains("3 day(s) left"), "{urgent}");
    assert!(urgent.contains("several renewals"), "{urgent}");
    assert!(urgent.contains("contact"), "{urgent}");

    // Expired is its own message, because the consequence is different in kind: clients are
    // already being shown warnings.
    let expired = report(-1);
    assert!(expired.contains("EXPIRED"), "{expired}");
    assert!(expired.contains("client"), "{expired}");
}

/// A certificate file that is not a certificate is reported as *nothing*, not as a failure.
///
/// `check` runs against a deployment that may not have its certificate yet — that is the state
/// an ACME-managed first start is in — so a missing or unreadable file must not make `check`
/// fail. The preflight warnings already report an unreadable certificate by name; this is the
/// extra information when there *is* one.
#[test]
fn a_certificate_that_cannot_be_read_reports_no_lifetime_rather_than_failing() {
    let missing = std::env::temp_dir().join("volucer-no-such-cert-1.crt");
    assert!(
        certificate_lifetime(&missing).is_none(),
        "a missing certificate must report nothing"
    );

    let not_a_cert =
        std::env::temp_dir().join(format!("volucer-not-a-cert-{}.crt", std::process::id()));
    std::fs::write(&not_a_cert, b"this is not a certificate").expect("write the fixture");
    assert!(
        certificate_lifetime(&not_a_cert).is_none(),
        "a file that is not a certificate must report nothing"
    );
    let _ = std::fs::remove_file(&not_a_cert);
}

/// A real certificate's expiry is actually read, so the report is not always absent.
///
/// The counterpart to the test above, and the one that would catch a parser wired up wrongly:
/// "reports nothing for a bad file" passes just as well against code that reports nothing for
/// every file. A certificate generated here has a real `not_after`, so a lifetime must come
/// back — and its sign is checked rather than its value, because the fixture's validity window
/// is not this test's business.
#[test]
fn a_real_certificates_expiry_is_read() {
    let generated = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate a certificate");
    let path = std::env::temp_dir().join(format!("volucer-real-cert-{}.crt", std::process::id()));
    std::fs::write(&path, generated.cert.pem()).expect("write the fixture");

    let lifetime =
        certificate_lifetime(&path).expect("a real certificate must have a readable lifetime");
    assert!(
        !lifetime.expired,
        "a freshly generated certificate must not read as expired"
    );
    assert!(
        lifetime.days_left > 0,
        "a freshly generated certificate must have days left: {}",
        lifetime.days_left
    );

    let _ = std::fs::remove_file(&path);
}

/// The restart-only list names the three classes that genuinely cannot be replaced, and
/// **not** the two that an earlier draft wrongly listed.
///
/// This is the text an operator reads on every reload, so it is the thing that tells them a
/// setting they edited is not in effect. It is asserted rather than trusted for two reasons.
/// First, the list is a claim about the implementation, and the implementation moved: a site's
/// `routes` and `[server.statics]` on/off were both listed as restart-only here and are both
/// read per request out of the swapped table, so both *are* reloadable — an operator told
/// otherwise would restart a server for nothing.
/// Second, this list is what the README's reloadable/restart-only split is copied from, so a
/// silent drift between the two is a documentation bug in a file no test reads.
///
/// The assertion is deliberately about class rather than wording: what matters is that a bound
/// socket, a running process and a built `rustls::ServerConfig` are named, and that nothing
/// the reload *does* apply appears.
#[test]
fn the_restart_only_list_names_what_cannot_be_replaced_and_nothing_else() {
    let lines = restart_only();
    let joined = lines.join("\n");

    for required in [
        "listener addresses",
        "does not deploy application code",
        "backends",
        "server.env",
        "min_version",
        "server.http3",
        "server.proxy",
        "max_connections_per_ip",
        "header_read_timeout",
        "body_read_timeout",
        "send_timeout",
        "proxy_protocol",
        "server.access_log",
        "server.cache.pools",
        "status] listen",
    ] {
        assert!(
            joined.contains(required),
            "the restart-only list must name {required:?}, or an operator who edited it gets \
             silence: {joined}"
        );
    }

    // The ones an earlier draft got wrong, in the code's favour. Each is now read per request
    // out of swapped state — `routes` and `static_files` from the site snapshot,
    // `server.rate_limit` from the shared `RateLimitCell`, the worker grant from the
    // `WorkerResetGate`, and a backend's `grpc_services` from `Reloaded::grpc_grants` — so
    // telling an operator they are restart-only is telling them to restart for nothing.
    for wrong in [
        "routes",
        "statics",
        "static_files",
        "server.rate_limit",
        "[status] allow",
        "grpc_services",
    ] {
        assert!(
            !joined.contains(wrong),
            "{wrong:?} is read per request out of swapped state and is therefore \
             reloadable; listing it as restart-only is the half-reload claim in reverse: \
             {joined}"
        );
    }

    // `[server.access]` is checked separately rather than in the list above, because its name is
    // a prefix of `[server.access_log]` — which *is* restart-only — so a plain `contains` would
    // fail on the correct text. The bracketed form is what a restart-only line would say.
    assert!(
        !joined.contains("[server.access]"),
        "[server.access] is replaced through the `AccessCell` on every reload, so listing it as \
         restart-only would tell an operator to restart for nothing: {joined}"
    );
}

/// A PEM blob of a chain plus a key splits at the key, not at the second block.
///
/// `rustls-acme` hands the issued certificate over as one blob, and the shape is a *chain*
/// followed by a key. The tempting implementation — "the first block is the certificate, the
/// second is the key" — is wrong the moment a chain has an intermediate, and it fails in a way
/// that reads as a key problem rather than a parsing one. So the split is by PEM label, and this
/// pins that: a three-block blob must give a two-certificate chain.
#[test]
fn a_pem_blob_splits_at_the_key_not_at_the_second_block() {
    let chain_then_key = "-----BEGIN CERTIFICATE-----\nleaf\n-----END CERTIFICATE-----\n\
                          -----BEGIN CERTIFICATE-----\nintermediate\n-----END CERTIFICATE-----\n\
                          -----BEGIN PRIVATE KEY-----\nkey\n-----END PRIVATE KEY-----\n";
    let (cert, key) = split_pem_pair(chain_then_key.as_bytes());

    let cert = String::from_utf8_lossy(&cert);
    let key = String::from_utf8_lossy(&key);
    assert!(
        cert.contains("leaf") && cert.contains("intermediate"),
        "the certificate half must be the whole chain, intermediates included: {cert}"
    );
    assert!(
        !cert.contains("BEGIN PRIVATE KEY"),
        "the chain must not carry the key: {cert}"
    );
    assert!(
        key.starts_with("-----BEGIN PRIVATE KEY-----"),
        "the key half must begin at the key's own marker: {key}"
    );
    assert!(
        !key.contains("intermediate"),
        "the key half must not carry a certificate: {key}"
    );

    // The single-certificate shape, which is the common one, and the shapes of key marker an
    // `openssl` invocation actually produces.
    for marker in [
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
    ] {
        let blob =
            format!("-----BEGIN CERTIFICATE-----\nonly\n-----END CERTIFICATE-----\n{marker}\nk\n");
        let (cert, key) = split_pem_pair(blob.as_bytes());
        assert_eq!(
            String::from_utf8_lossy(&cert).trim_end(),
            "-----BEGIN CERTIFICATE-----\nonly\n-----END CERTIFICATE-----",
            "one certificate must be the whole chain half ({marker})"
        );
        assert!(
            String::from_utf8_lossy(&key).starts_with(marker),
            "the key half must begin at {marker}"
        );
    }

    // No key at all: the whole blob is the chain and the key half is empty, so the loader
    // reports a missing key rather than the chain being silently truncated.
    let (cert, key) = split_pem_pair(b"-----BEGIN CERTIFICATE-----\nonly\n");
    assert_eq!(cert, b"-----BEGIN CERTIFICATE-----\nonly\n");
    assert!(
        key.is_empty(),
        "a blob with no key must give an empty key half, not a truncated chain"
    );

    // **Key first**, which is the order `rustls-acme` really stores: `AcmeState::order` concatenates
    // `key_pair.serialize_pem()` *then* the certificate chain. Splitting at the first key marker
    // returned an empty certificate half for every real cache file, which no existing test caught
    // because every fixture had the chain first.
    let key_then_chain = "-----BEGIN PRIVATE KEY-----\nkey\n-----END PRIVATE KEY-----\n\
                          -----BEGIN CERTIFICATE-----\nleaf\n-----END CERTIFICATE-----\n\
                          -----BEGIN CERTIFICATE-----\nintermediate\n-----END CERTIFICATE-----\n";
    let (cert, key) = split_pem_pair(key_then_chain.as_bytes());
    let cert = String::from_utf8_lossy(&cert);
    let key = String::from_utf8_lossy(&key);
    assert!(
        cert.contains("leaf") && cert.contains("intermediate"),
        "the chain must be the whole certificate half in key-first order: {cert}"
    );
    assert!(
        !cert.contains("PRIVATE KEY"),
        "the certificate half must not carry the key: {cert}"
    );
    assert!(
        key.starts_with("-----BEGIN PRIVATE KEY-----") && key.contains("key"),
        "the key half must be the private key block: {key}"
    );
    assert!(
        !key.contains("CERTIFICATE"),
        "the key half must not carry a certificate: {key}"
    );
}
/// **A completed sweep renders as replaced slots, not as "nothing replaced".**
///
/// `RespawnReport` serialises `unmanaged` as `null` when it is `None`, so a presence check on the
/// key matched every report and the CLI printed "nothing replaced — volucer does not manage this
/// backend's processes" for a sweep that had just replaced every worker. Found against a live
/// server; the route's own tests all passed, because they assert the body rather than this
/// rendering of it.
#[test]
fn a_completed_sweep_renders_as_replaced_rather_than_unmanaged() {
    let completed = serde_json::json!({
        "backend": "app",
        "replaced": [0, 1, 2],
        "skipped_busy": [],
        "failed": [],
        "unmanaged": serde_json::Value::Null,
    });
    assert_eq!(
        "app: 3 slot(s) replaced",
        describe_sweep(&completed),
        "a successful sweep must not read as an unmanaged backend"
    );

    let partial = serde_json::json!({
        "backend": "app",
        "replaced": [0],
        "skipped_busy": [1],
        "failed": [],
        "unmanaged": serde_json::Value::Null,
    });
    assert_eq!(
        "app: 1 slot(s) replaced; 1 busy and left for the next sweep",
        describe_sweep(&partial),
        "a partial sweep has to say what is left, which is the instruction to sweep again"
    );

    let failed = serde_json::json!({
        "backend": "app",
        "replaced": [],
        "skipped_busy": [],
        "failed": [0],
        "unmanaged": serde_json::Value::Null,
    });
    assert_eq!(
        "app: 0 slot(s) replaced; 1 FAILED to restart",
        describe_sweep(&failed)
    );

    let unmanaged = serde_json::json!({
        "backend": "fpm",
        "replaced": [],
        "skipped_busy": [],
        "failed": [],
        "unmanaged": { "slots": 4, "reason": "php-fpm owns this pool" },
    });
    assert_eq!(
        "fpm: nothing replaced — php-fpm owns this pool",
        describe_sweep(&unmanaged),
        "an unmanaged backend says who owns it, because that is the instruction"
    );
}

/// **An incomplete sweep reports its actual cause, not an assumed one.**
///
/// The message used to be a fixed sentence: "at least one slot was serving a request". That is
/// only one of the three ways a sweep answers `202`, and for the most serious of them — a
/// replacement that would not boot — it told the operator to sweep again, which cannot fix an
/// application that does not start. Found by making a worker exit non-zero on boot and reading
/// what the command actually said: `failed:[0]` was reported as a busy slot.
///
/// Every arm is asserted, because a fix that only special-cased failure would have left the
/// unmanaged case claiming a request was in flight.
#[test]
fn an_incomplete_sweep_names_the_cause_the_report_gives() {
    let busy = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [0, 1],
            "failed": [], "unmanaged": serde_json::Value::Null,
        }],
        "complete": false,
    });
    let reason = why_incomplete(&busy.to_string());
    assert!(
        reason.contains("serving a request"),
        "a busy slot is the one cause a second sweep fixes: {reason}"
    );

    let failed = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [],
            "failed": [0], "unmanaged": serde_json::Value::Null,
        }],
        "complete": false,
    });
    let reason = why_incomplete(&failed.to_string());
    assert!(
        reason.contains("could not be replaced"),
        "a failed replacement must not be described as busy: {reason}"
    );
    assert!(
        !reason.contains("serving a request"),
        "the wrong cause is worse than none, because it sends the operator to retry: {reason}"
    );

    // Both at once: failure wins, because it is the one a retry cannot clear.
    let both = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [2],
            "failed": [0], "unmanaged": serde_json::Value::Null,
        }],
        "complete": false,
    });
    let reason = why_incomplete(&both.to_string());
    assert!(
        reason.contains("could not be replaced"),
        "a mixed report leads with the cause a sweep cannot fix: {reason}"
    );

    let unmanaged = serde_json::json!({
        "backends": [{
            "backend": "fpm", "replaced": [], "skipped_busy": [], "failed": [],
            "unmanaged": { "slots": 4, "reason": "php-fpm owns this pool" },
        }],
        "complete": false,
    });
    let reason = why_incomplete(&unmanaged.to_string());
    assert!(
        reason.contains("not volucer's to roll"),
        "an unmanaged backend is not a busy one: {reason}"
    );

    // **A `stale` sweep is its own cause, and it is the one an `attach` deployment produces.** The
    // slots were re-dialled, so this is not "nothing happened"; the master did not change, so it is
    // not "the new code is live" either. The two answers an operator needs from it are that the
    // sweep ran and that the master is the thing still to restart — and it must not be reported as
    // unmanaged, because volucer *did* sweep it.
    let stale = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [], "failed": [],
            "stale": [0, 1, 2, 3],
            "reason": "the relay answered from the same master as before",
        }],
        "complete": false,
    });
    let reason = why_incomplete(&stale.to_string());
    assert!(
        reason.contains("restart the supervisor"),
        "a stale sweep names the operation that finishes the deploy: {reason}"
    );
    assert!(
        !reason.contains("not volucer's to roll"),
        "and is not confused with a backend volucer cannot touch: {reason}"
    );
    assert!(
        !reason.contains("serving a request"),
        "nor with a busy pool, which a second sweep would clear: {reason}"
    );
}

/// A report this does not understand is said to be unknown rather than guessed at.
#[test]
fn an_unreadable_sweep_report_does_not_invent_a_cause() {
    for body in ["", "not json", "{}", r#"{"backends":[]}"#] {
        let reason = why_incomplete(body);
        assert!(
            reason.contains("named no busy, failed, stale or unmanaged slot"),
            "{body:?} produced {reason:?}"
        );
    }
}

/// **A sweep that failed before touching a slot says so, and says what to fix.**
///
/// This is the report shape that used to pass for success. A hand-over whose successor master never
/// became ready never reaches a slot, so every list is empty and the only field carrying the news is
/// `reason` — and the previous four-arm match had no arm for it, so it fell through to "the report
/// named no busy, failed, stale or unmanaged slot". The CLI meanwhile exited `0`, because
/// `is_complete()` saw an empty report. Found by running a supervised `attach` pool on Windows where
/// the successor could not bind the relay: the deploy failed and every signal said it had worked.
#[test]
fn a_sweep_that_never_began_reports_its_own_reason() {
    let body = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [], "failed": [],
            "reason": "could not start a successor master (the command exited at once), so nothing \
                       was rolled; the deployment is exactly as it was",
        }],
        "complete": false,
    });
    let reason = why_incomplete(&body.to_string());

    assert!(
        reason.contains("could not start a successor master"),
        "the sweep's own account is the answer, because no slot was reached to describe: {reason}"
    );
    assert!(
        !reason.contains("named no"),
        "a report that explained itself must not be described as unreadable: {reason}"
    );

    // And the advice a caller gets must not be "try again", because no retry can make a master that
    // cannot boot into one that can. This is the pair of functions a deploy script reads: the exit
    // status, and this line.
    let advice = advice_for(&reason);
    assert!(
        !advice.contains("again to finish the roll"),
        "retrying cannot fix a master that will not start: {advice}"
    );
    assert!(
        advice.contains("Fix what the master needs"),
        "the advice names what to change instead: {advice}"
    );

    // A `reason` that is merely explaining a `stale` report must not displace the better instruction:
    // the stale arm already says to restart the supervisor, and that is the action that works.
    let stale = serde_json::json!({
        "backends": [{
            "backend": "app", "replaced": [], "skipped_busy": [], "failed": [],
            "stale": [0], "reason": "the relay answered from the same master as before",
        }],
        "complete": false,
    });
    assert!(
        why_incomplete(&stale.to_string()).contains("restart the supervisor"),
        "a stale sweep with an explanation still gets the instruction that finishes the deploy"
    );
}

#[cfg(test)]
mod list_tests {
    use crate::commands::workers::{dechunk, worker_table};

    /// The listener chunk-encodes, so the body is not JSON until it is undone — and undoing it has to
    /// leave an unchunked body alone.
    ///
    /// Asserted in both directions because the second half is the one that breaks silently: a
    /// `dechunk` that assumed chunked framing would mangle the day the listener declares a length
    /// instead, and a mangled worker list fails as "no workers" rather than as a framing bug.
    #[test]
    fn a_chunked_body_is_reassembled_and_a_plain_one_is_untouched() {
        // Two chunks, which is the shape a long pool actually arrives in: "ab" + "cde".
        assert_eq!(
            dechunk("2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n"),
            "abcde".to_string()
        );

        // **A CRLF inside the data is data**, and only the framing CRLF after each chunk is
        // framing. `trim_start_matches` here stripped both, which is a body silently shorter than
        // what the server sent — and on a JSON array that is a parse failure blamed on the wrong
        // thing.
        assert_eq!(
            dechunk("4\r\na\r\nb\r\n0\r\n\r\n"),
            "a\r\nb".to_string(),
            "the CRLF that terminates a chunk is framing; the one before it is not"
        );

        // One chunk.
        assert_eq!(
            dechunk("2\r\n[]\r\n0\r\n\r\n"),
            "[]".to_string(),
            "a single chunk"
        );

        let plain = r#"[{"backend":"app","slot":0}]"#;
        assert_eq!(
            dechunk(plain),
            plain,
            "a body that is not chunked has to survive: otherwise the day the route declares a \
             length is the day this command reports no workers"
        );

        // A chunk extension is legal and carries no bytes, so it must not shift the data.
        assert_eq!(dechunk("3;ext=1\r\nabc\r\n0\r\n\r\n"), "abc".to_string());
    }

    /// The table has to show the two numbers a person confuses, and only `--wide` shows both.
    ///
    /// `workers restart app.3` takes the *pool-local* slot; `workers.reset 3` takes the *global*
    /// index. With one backend they are the same number, which is exactly why the bug they cause is
    /// found on the deployment that has two.
    #[test]
    fn the_list_table_shows_the_slot_and_wide_shows_the_index() {
        let workers = vec![volucer_server::WorkerStatus {
            backend: "app".to_string(),
            index: 7,
            slot: 1,
            pid: 4242,
            idle: true,
            served: 11,
            memory_bytes: 2048,
            runtime: "php-cgi".to_string(),
            boot_id: 0,
        }];

        let narrow = worker_table(&workers, false);
        assert_eq!(narrow[0].split_whitespace().next(), Some("BACKEND"));
        assert!(
            !narrow[0].contains("INDEX"),
            "the narrow table omits the global index on purpose: {}",
            narrow[0]
        );
        assert!(
            narrow[1].contains("app") && narrow[1].contains("4242"),
            "the row names the backend and the pid: {}",
            narrow[1]
        );
        assert!(
            narrow[1].contains("no"),
            "an SDK that predates boot_id is reported as unknown, not as the oldest boot: {}",
            narrow[1]
        );

        // **The half that matters**, and the reason `--wide` exists at all: 7 and 1 are different
        // numbers here, so a table that printed only one of them would send a reset to the wrong
        // worker.
        let wide = worker_table(&workers, true);
        assert!(
            wide[0].contains("INDEX") && wide[0].contains("SLOT"),
            "{}",
            wide[0]
        );
        let wide_cells: Vec<&str> = wide[1].split_whitespace().collect();
        assert_eq!(
            &wide_cells[..3],
            ["app", "7", "1"],
            "the wide row is backend, global index, pool-local slot — in that order, so the two \
             numbers cannot be read for each other: {}",
            wide[1]
        );

        // A narrow row has no index at all, so its third cell is already the pid — which is the
        // misreading this table exists to prevent.
        let narrow_cells: Vec<&str> = narrow[1].split_whitespace().collect();
        assert_eq!(&narrow_cells[..3], ["app", "1", "4242"], "{}", narrow[1]);
    }
}

/// **The separator, which is the bug this function exists to prevent.**
///
/// `encode_targets` answers `""` for "everything" and `"?target=app"` for a targeted roll, so a naive
/// `query + "&purge="` produces `?target=app&purge=` for the one case and a leading `&` for the other. Neither
/// fails to parse — the route refuses an unknown parameter, and a `&` before the first `?` is simply dropped as
/// an empty pair — so the symptom would be a deploy that rolled its workers and silently left the cache warm.
#[test]
fn the_purge_parameter_is_appended_with_the_right_separator() {
    use crate::PurgeCache;

    // Everything, which is the common deploy: the selector contributes nothing at all.
    assert_eq!(
        restart_query(String::new(), Some(PurgeCache::Stale)),
        "?purge=stale",
        "a bare roll must lead with `?`, not `&`"
    );
    assert_eq!(
        restart_query(String::new(), Some(PurgeCache::Clear)),
        "?purge=clear"
    );
    // A targeted roll, which already has a `?`.
    assert_eq!(
        restart_query(String::from("?target=app"), Some(PurgeCache::Clear)),
        "?target=app&purge=clear",
        "the second parameter is joined with `&`"
    );
    // No flag: the selector's query is passed through untouched, so a roll that asked for nothing changes.
    assert_eq!(restart_query(String::new(), None), "");
    assert_eq!(
        restart_query(String::from("?target=app"), None),
        "?target=app"
    );
}

/// The `plugin` verbs parse, each with the arguments it needs and no others.
///
/// `install` is the one that takes two paths in one order — source then root — so a swap would be a
/// package written into a package directory, which the verifier would then refuse as an unlisted
/// file. The parse is asserted rather than only the help text because clap's positional order is the
/// whole contract here.
#[test]
fn the_plugin_verbs_parse_their_paths() {
    use crate::commands::plugin::PluginAction;

    let Cli {
        command: Command::Plugin { action },
        ..
    } = Cli::try_parse_from(["volucer", "plugin", "sums", "/tmp/php-8.5.13"]).expect("sums parses")
    else {
        panic!("`plugin sums` must parse as Command::Plugin");
    };
    assert!(
        matches!(action, PluginAction::Sums { package_dir } if package_dir == Path::new("/tmp/php-8.5.13"))
    );

    let Cli {
        command: Command::Plugin { action },
        ..
    } = Cli::try_parse_from(["volucer", "plugin", "verify", "/tmp/php-8.5.13"])
        .expect("verify parses")
    else {
        panic!("`plugin verify` must parse as Command::Plugin");
    };
    assert!(
        matches!(action, PluginAction::Verify { package_dir } if package_dir == Path::new("/tmp/php-8.5.13"))
    );

    let Cli {
        command: Command::Plugin { action },
        ..
    } = Cli::try_parse_from([
        "volucer",
        "plugin",
        "install",
        "/tmp/php-8.5.13",
        "/opt/volucer/plugins",
    ])
    .expect("install parses")
    else {
        panic!("`plugin install` must parse as Command::Plugin");
    };
    assert!(matches!(
        action,
        PluginAction::Install { package_dir, root_dir }
            if package_dir == Path::new("/tmp/php-8.5.13")
                && root_dir == Path::new("/opt/volucer/plugins")
    ));
}

/// A missing path is a usage error rather than a package lookup in the working directory.
#[test]
fn a_plugin_verb_without_its_path_is_a_usage_error() {
    for argv in [
        vec!["volucer", "plugin"],
        vec!["volucer", "plugin", "sums"],
        vec!["volucer", "plugin", "verify"],
        vec!["volucer", "plugin", "install", "/tmp/php-8.5.13"],
    ] {
        let error = Cli::try_parse_from(&argv).expect_err("a missing path must be refused");
        assert!(
            matches!(
                error.kind(),
                clap::error::ErrorKind::MissingSubcommand
                    | clap::error::ErrorKind::MissingRequiredArgument
                    | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ),
            "{argv:?}: {:?}",
            error.kind()
        );
        assert_eq!(error.exit_code(), 2, "{argv:?}");
    }
}

#[test]
fn the_probe_reaches_an_https_status_listener_with_a_password() {
    use crate::commands::workers::{health, status_base, ProbeAuth};

    let dir = std::env::temp_dir().join(format!("volucer-probe-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
        .expect("generate a self-signed certificate");
    let certificate = dir.join("status.crt");
    let key = dir.join("status.key");
    std::fs::write(&certificate, generated.cert.pem()).expect("write cert");
    std::fs::write(&key, generated.key_pair.serialize_pem()).expect("write key");

    let auth = std::sync::Arc::new(volucer_core::BasicAuth::new(
        "Status".to_string(),
        std::collections::BTreeMap::from([(
            "alice".to_string(),
            "$2y$04$XtwCfHXbprk6k8smDTpjfOw09urELyo9mREJ7u8lwzi9wEKqJFrSO".to_string(),
        )]),
        volucer_core::PathScope::new(&[], &[], "status.basic_auth").expect("scope"),
        volucer_core::RateLimitPolicy::new(
            volucer_core::KeyMode::Ip,
            None,
            10,
            Duration::from_secs(60),
            None,
            None,
        )
        .expect("policy"),
    ));
    let running = volucer_http::RunningStatus::start(
        "127.0.0.1:0",
        volucer_http::StatusServices {
            readiness: Some(std::sync::Arc::new(volucer_http::AlwaysReady)),
            auth: Some(auth),
            tls: Some(volucer_core::config::StatusTls {
                certificate: certificate.clone(),
                key,
            }),
            ..Default::default()
        },
    )
    .expect("start");
    let url = format!("https://{}/health", running.local_addr());

    // Without credentials the listener answers 401, and the error names the flags that fix it.
    let no_credentials = ProbeAuth {
        ca: Some(certificate.clone()),
        ..Default::default()
    };
    let err =
        health(Some(&url), None, false, 2000, &no_credentials).expect_err("401 without a password");
    let message = err.to_string();
    assert!(message.contains("401"), "{message}");
    assert!(message.contains("--user"), "{message}");

    // With credentials and the certificate as trust anchor the probe is healthy.
    let right = ProbeAuth {
        user: Some("alice".to_string()),
        password: Some("open sesame".to_string()),
        ca: Some(certificate.clone()),
    };
    health(Some(&url), None, false, 2000, &right).expect("healthy with credentials");

    // Without the trust anchor the public roots do not trust a self-signed certificate.
    let untrusted = ProbeAuth {
        ca: None,
        ..right.clone()
    };
    let err = health(Some(&url), None, false, 2000, &untrusted).expect_err("untrusted cert");
    assert!(matches!(err, HealthError::Tls { .. }), "{err}");

    // One flag without the other is refused before a request is sent.
    let half = ProbeAuth {
        user: Some("alice".to_string()),
        ..Default::default()
    };
    let err = health(Some(&url), None, false, 2000, &half).expect_err("half a credential");
    assert!(err.to_string().contains("--password"), "{err}");

    // `--config` derives `https://` and the trust anchor from `[status.tls]`.
    let config_path = dir.join("volucer.toml");
    std::fs::write(
        &config_path,
        "[server]\nhttp = \"127.0.0.1:0\"\n\n[status]\nlisten = \"127.0.0.1:2111\"\n\n\
         [status.tls]\ncertificate = \"status.crt\"\nkey = \"status.key\"\n",
    )
    .expect("write config");
    let endpoint = status_base(None, Some(&config_path)).expect("status base");
    assert_eq!(endpoint.base, "https://127.0.0.1:2111");
    assert_eq!(endpoint.ca.as_deref(), Some(certificate.as_path()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_status_client_flags_parse_on_every_command_that_probes() {
    for argv in [
        vec![
            "volucer",
            "health",
            "--user",
            "alice",
            "--password",
            "pw",
            "--ca",
            "ca.pem",
        ],
        vec![
            "volucer",
            "workers",
            "restart",
            "--user",
            "alice",
            "--password",
            "pw",
        ],
        vec![
            "volucer",
            "workers",
            "list",
            "--user",
            "alice",
            "--password",
            "pw",
        ],
        vec![
            "volucer",
            "upstream",
            "list",
            "--user",
            "alice",
            "--password",
            "pw",
        ],
        vec![
            "volucer",
            "external",
            "list",
            "--user",
            "alice",
            "--password",
            "pw",
        ],
        vec![
            "volucer",
            "cache",
            "show",
            "--user",
            "alice",
            "--password",
            "pw",
        ],
    ] {
        Cli::try_parse_from(&argv).unwrap_or_else(|err| panic!("{argv:?}: {err}"));
    }
}

/// `volucer check` and `serve` must accept and refuse the same custom access-log templates.
///
/// The grammar exists in both `volucer-core` (validation at configuration load) and
/// `volucer-observe` (compilation at startup) because the core crate is a leaf. This table is the
/// parity check: a variable added to one list without the other fails here instead of making
/// `check` pass and `serve` refuse at startup, or the reverse.
#[test]
fn the_check_time_and_runtime_access_log_template_grammars_agree() {
    let templates = [
        "$remote_addr $status",
        r#"$remote_addr - $remote_user [$time_local] "$request" $status $body_bytes_sent "$http_referer" "$http_user_agent" $request_time $origin_response_time $trace_id $request_id"#,
        "cost $$5 $status",
        "literal only",
        "$$",
        "$request_method|$request_uri|$host|$http_referer|$http_user_agent",
        "",
        "$",
        "$ status",
        "$nope",
        "$status $nope",
    ];
    for template in templates {
        let log = volucer_core::config::AccessLogConfig {
            path: PathBuf::from("access.log"),
            format: volucer_core::config::AccessLogFormat::Custom,
            template: Some(template.to_string()),
            request_id_header: "X-Request-Id".to_string(),
            queue_capacity: None,
        };
        let checked = log.validate("server.access_log").is_ok();
        let compiled =
            volucer_observe::access_log::Format::parse_with_template("custom", Some(template))
                .is_ok();
        assert_eq!(
            checked, compiled,
            "{template:?}: check accepted {checked}, runtime accepted {compiled}"
        );
    }
}
