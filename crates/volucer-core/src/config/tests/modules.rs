//! `[modules.<name>]`: one engine shared by several embedded backends.

use super::*;

fn config(text: &str) -> Config {
    Config::from_toml(text).expect("parses")
}

fn refuse(text: &str) -> String {
    config(text)
        .validate()
        .expect_err("the configuration must be refused")
        .to_string()
}

const SHARED: &str = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "api"

[modules.php85]
path = "plugins/php-8.5/volucer_php.so"
config = "opcache.enable=1"
expect_version = "8.5.13"
expect_module_api = 20250925

[backends.app]
kind = "embedded_language"
module = "php85"
mode = "worker"
entrypoint = "public/worker.php"
lanes = 4
request_timeout = "30s"

[backends.api]
kind = "embedded_language"
module = "php85"
lanes = 8
request_timeout = "30s"
"#;

#[test]
fn two_embedded_language_backends_may_share_one_named_module() {
    let config = config(SHARED);
    config
        .validate()
        .expect("one engine shared by two lane pools validates");
    let app = match &config.backends["app"] {
        BackendConfig::EmbeddedLanguage(embedded) => embedded,
        other => panic!("expected embedded_language, got {other:?}"),
    };
    let settings = config
        .engine_settings_for_language("app", app)
        .expect("resolves the named module");
    assert_eq!(settings.reference, Some("php85"));
    assert_eq!(settings.path, "plugins/php-8.5/volucer_php.so");
    assert_eq!(settings.config, Some("opcache.enable=1"));
    assert_eq!(settings.expect_version, Some("8.5.13"));
    assert_eq!(settings.expect_module_api, Some(20250925));
}

#[test]
fn a_referencing_backend_may_not_repeat_engine_level_keys() {
    let text = SHARED.replace(
        "module = \"php85\"\nlanes = 8",
        "module = \"php85\"\nconfig = \"memory_limit=256M\"\nlanes = 8",
    );
    let error = refuse(&text);
    assert!(
        error.contains("references [modules.php85]") && error.contains("config"),
        "the refusal names the module and the misplaced key: {error}"
    );
}

#[test]
fn a_named_module_must_be_referenced() {
    let text = SHARED.replace(
        "[modules.php85]",
        "[modules.unused]\npath = \"unused.so\"\n\n[modules.php85]",
    );
    let error = refuse(&text);
    assert!(
        error.contains("modules.unused") && error.contains("no backend references it"),
        "an unused module is refused by name: {error}"
    );
}

#[test]
fn two_distinct_embedded_engines_are_still_refused() {
    let inline = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "a"

[backends.a]
kind = "embedded_language"
module = "a.so"
request_timeout = "30s"

[backends.b]
kind = "embedded_language"
module = "b.so"
request_timeout = "30s"
"#;
    let error = refuse(inline);
    assert!(
        error.contains("[modules.<name>]") && error.contains("backends.a"),
        "two inline engines are refused and pointed at named modules: {error}"
    );

    let distinct = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "a"

[modules.one]
path = "a.so"
[modules.two]
path = "b.so"

[backends.a]
kind = "embedded_language"
module = "one"
request_timeout = "30s"

[backends.b]
kind = "embedded_language"
module = "two"
request_timeout = "30s"
"#;
    let error = refuse(distinct);
    assert!(
        error.contains("more than one embedded interpreter engine"),
        "two distinct named engines are refused: {error}"
    );
}

#[test]
fn a_module_cannot_be_shared_between_the_two_embedded_kinds() {
    if cfg!(not(unix)) {
        return;
    }
    let text = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[modules.php]
path = "volucer_php.so"

[backends.app]
kind = "embedded_language"
module = "php"
request_timeout = "30s"

[backends.fork]
kind = "embedded_prefork"
module = "php"
processes = 2
request_timeout = "30s"
"#;
    let error = refuse(text);
    assert!(
        error.contains("modules.php") || error.contains("embedded_prefork"),
        "sharing one module across ZTS and NTS is refused: {error}"
    );
}

#[test]
fn prefork_may_reference_a_named_module_but_stays_single() {
    if cfg!(not(unix)) {
        return;
    }
    let single = r#"
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[modules.nts]
path = "plugins/php-8.5/nts/volucer_php.so"
config = "opcache.enable=1"

[backends.app]
kind = "embedded_prefork"
module = "nts"
processes = 2
request_timeout = "30s"
"#;
    config(single)
        .validate()
        .expect("prefork may resolve its module through [modules]");

    let second = single.replace(
        "[backends.app]",
        "[backends.second]\nkind = \"embedded_prefork\"\nmodule = \"nts\"\nprocesses = 1\nrequest_timeout = \"30s\"\n\n[backends.app]",
    );
    let error = refuse(&second);
    assert!(
        error.contains("embedded_prefork") && error.contains("forks one worker group"),
        "a second prefork backend is refused: {error}"
    );

    let combined = single.replace(
        "[backends.app]",
        "[backends.api]\nkind = \"embedded_language\"\nmodule = \"nts\"\nrequest_timeout = \"30s\"\n\n[backends.app]",
    );
    let error = refuse(&combined);
    assert!(
        error.contains("embedded_prefork") || error.contains("modules.nts"),
        "prefork cannot combine with another backend: {error}"
    );
}
