//! The relay address, and the one backend that is uncapped by default.

use super::*;

/// A table is the same configuration a file is, and strictness survives the trip.
///
/// The three claims are the ones the command line depends on: typing comes from TOML (so
/// `workers = 8` is a number without this code knowing what a worker is), a table deserializes
/// to the same `Config` the parser produces, and an unknown key is still refused by name. The
/// last is what makes `-o` safe to offer: a typo on a command line is the failure mode with the
/// least visible evidence, and this is the assertion that it is caught.
#[test]
fn a_table_deserializes_like_the_file_it_came_from() {
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n\n[backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\nworkers = 3\n";
    let from_text = Config::from_toml(text).expect("the text parses");
    let table: toml::Table = toml::from_str(text).expect("the text is a table");
    let from_table = Config::from_table(table).expect("the table deserializes");

    assert_eq!(
        from_table.server.http.as_deref(),
        from_text.server.http.as_deref()
    );
    assert_eq!(from_table.backends.len(), from_text.backends.len());
    match from_table.backends.get("app").expect("the backend") {
        BackendConfig::Worker(worker) => {
            assert_eq!(worker.workers, 3);
            assert_eq!(worker.command, "php worker.php");
        }
        other => panic!("`kind = \"worker\"` must build a worker: {other:?}"),
    }

    // The strictness that makes a `-o` pair safe to offer.
    let mut table: toml::Table =
        toml::from_str("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("the text is a table");
    table
        .entry("server".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("a table")
        .insert("htpp".to_string(), toml::Value::String("x".into()));
    let err = Config::from_table(table).expect_err("an unknown key is refused");
    assert!(err.to_string().contains("htpp"), "{err}");
}

/// `max_connections` is off by default, and `0` is refused rather than read as "off".
///
/// The two halves are one test because the mistake they prevent is the same one: a number
/// that means something other than what it looks like. `None` is how "no cap" is spelled, so
/// a `0` would be a backend that can never serve anything — and the failure would surface on
/// the first request rather than at startup.
/// A relay named in the file wins over the one in the environment.
///
/// The precedence is the whole of the safety argument for the variable: a file that names an
/// address keeps meaning exactly that, so a stale variable in an operator's shell — or one
/// inherited from a parent unit — cannot silently move a deployment to a different socket.
#[test]
fn a_configured_relay_wins_over_the_environment() {
    let _serial = relay_env_lock();
    let previous = std::env::var(RELAY_SOCKET_ENV).ok();
    std::env::set_var(RELAY_SOCKET_ENV, "unix:/from/the/environment.sock");

    let attach = attach_with_relay(Some("unix:/from/the/file.sock"));
    assert_eq!("unix:/from/the/file.sock", attach.relay().unwrap());

    match previous {
        Some(value) => std::env::set_var(RELAY_SOCKET_ENV, value),
        None => std::env::remove_var(RELAY_SOCKET_ENV),
    }
}

/// An omitted relay is read from the environment, and that value is validated like any other.
#[test]
fn an_omitted_relay_comes_from_the_environment() {
    let _serial = relay_env_lock();
    let previous = std::env::var(RELAY_SOCKET_ENV).ok();
    std::env::set_var(RELAY_SOCKET_ENV, " unix:/from/the/environment.sock ");

    let attach = attach_with_relay(None);
    assert_eq!("unix:/from/the/environment.sock", attach.relay().unwrap());
    attach
        .validate("app")
        .expect("the environment's relay is valid");

    match previous {
        Some(value) => std::env::set_var(RELAY_SOCKET_ENV, value),
        None => std::env::remove_var(RELAY_SOCKET_ENV),
    }
}

/// Neither place set is a startup error that names both places.
///
/// The message is asserted rather than only the failure, because the reader of it is the
/// operator who has just discovered that "the supervisor is down" was never the question.
#[test]
fn a_relay_missing_from_both_places_is_refused_by_name() {
    let _serial = relay_env_lock();
    let previous = std::env::var(RELAY_SOCKET_ENV).ok();
    std::env::remove_var(RELAY_SOCKET_ENV);

    let err = attach_with_relay(None)
        .validate("app")
        .expect_err("nothing names a relay");
    assert!(err.contains("relay"), "{err}");
    assert!(err.contains(RELAY_SOCKET_ENV), "{err}");

    match previous {
        Some(value) => std::env::set_var(RELAY_SOCKET_ENV, value),
        None => std::env::remove_var(RELAY_SOCKET_ENV),
    }
}

/// An empty value means "unset", not "connect to nothing".
///
/// A unit file's `Environment=VOLUCER_RELAY_SOCKET=` produces exactly this, and so does a
/// shell's `export VOLUCER_RELAY_SOCKET=`. Reporting it as an empty *relay* would send the
/// operator looking for a typo in a file that does not mention the key.
#[test]
fn an_empty_environment_value_is_unset() {
    let _serial = relay_env_lock();
    let previous = std::env::var(RELAY_SOCKET_ENV).ok();
    std::env::set_var(RELAY_SOCKET_ENV, "   ");

    let attach = attach_with_relay(None);
    assert!(
        attach.relay().is_err(),
        "whitespace is not an address: {:?}",
        attach.relay()
    );

    match previous {
        Some(value) => std::env::set_var(RELAY_SOCKET_ENV, value),
        None => std::env::remove_var(RELAY_SOCKET_ENV),
    }
}

/// The environment is process-global, so the tests that write it cannot run concurrently.
///
/// Without this they pass alone and fail under `cargo test`'s default parallelism: one test
/// removes the variable while another expects its value, and the assertion that fires is the
/// one about precedence rather than about the environment. The same `OnceLock<Mutex<_>>` the
/// server's process-spawning tests use, for the same reason.
fn relay_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The two halves of the fallback must not be able to disagree about trimming.
///
/// One helper for both tests above rather than three literals, because a `relay` that trimmed
/// differently from the variable would pass every test that only ever used one of them.
fn attach_with_relay(relay: Option<&str>) -> AttachConfig {
    AttachConfig {
        relay: relay.map(str::to_string),
        workers: 1,
        max_requests: None,
        checksum: Default::default(),
        measure_wait: false,
        idle_ping_ms: None,
        services: Vec::new(),
        grpc_services: Vec::new(),
        grpc_serve_any: false,
        grpc_proto: Vec::new(),
        grpc_proto_services: Vec::new(),
        request_timeout_ms: None,
        command: None,
        working_dir: None,
        env: Default::default(),
        ready_timeout_ms: None,
        restart_limit: None,
        restart_backoff_ms: None,
        strip_headers: Vec::new(),
    }
}

#[test]
fn an_external_backend_is_uncapped_by_default_and_refuses_a_zero() {
    let uncapped = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"

[backends.app]
kind = "external"
socket = "127.0.0.1:9000"
"#;
    let config = Config::from_toml(uncapped).expect("the fixture parses");
    config.validate().expect("no cap is valid");
    let external = config
        .backends
        .get("app")
        .and_then(|backend| match backend {
            BackendConfig::External(external) => Some(external),
            _ => None,
        })
        .expect("the backend is external");
    assert_eq!(
        None, external.max_connections,
        "the key being absent must mean no cap, not some default"
    );

    let zero = uncapped.replace(
        r#"socket = "127.0.0.1:9000""#,
        "socket = \"127.0.0.1:9000\"\nmax_connections = 0",
    );
    let err = Config::from_toml(&zero)
        .expect("the file parses; the value is what is wrong")
        .validate()
        .expect_err("a cap of zero must not validate");
    let message = err.to_string();
    assert!(
        message.contains("backends.app.max_connections"),
        "the message names the key: {message}"
    );
    assert!(
        message.contains("remove the key"),
        "and points at the spelling of \"no cap\": {message}"
    );
}

/// An `external` backend has a request deadline, thirty seconds by default, and refuses a zero.
///
/// **The key that was missing**, and the reason it matters more here than on the two pools that had
/// it: `worker` and `spawn_cgi` own their processes and can kill one that stops answering, while an
/// `external` child belongs to `php-fpm` and volucer can only abandon the request. Without a default
/// there is no deadline at all, which is what this asserts against.
#[test]
fn an_external_backend_has_a_request_deadline_by_default_and_refuses_a_zero() {
    let plain = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"

[backends.app]
kind = "external"
socket = "127.0.0.1:9000"
"#;
    let external = |text: &str| {
        let config = Config::from_toml(text).expect("the fixture parses");
        config.validate().expect("the fixture validates");
        config
            .backends
            .get("app")
            .and_then(|backend| match backend {
                BackendConfig::External(external) => Some(external.clone()),
                _ => None,
            })
            .expect("the backend is external")
    };

    let default = external(plain);
    assert_eq!(
        None, default.request_timeout_ms,
        "absent must read as absent, so the constant is what applies"
    );
    assert_eq!(
        std::time::Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        default.request_timeout("app").expect("a default resolves"),
        "thirty seconds, the same default the other two kinds have"
    );

    let stated = external(&plain.replace(
        r#"socket = "127.0.0.1:9000""#,
        "socket = \"127.0.0.1:9000\"\nrequest_timeout_ms = 2500",
    ));
    assert_eq!(
        std::time::Duration::from_millis(2500),
        stated
            .request_timeout("app")
            .expect("a stated value resolves")
    );

    let zero = plain.replace(
        r#"socket = "127.0.0.1:9000""#,
        "socket = \"127.0.0.1:9000\"\nrequest_timeout_ms = 0",
    );
    let err = Config::from_toml(&zero)
        .expect("the file parses; the value is what is wrong")
        .validate()
        .expect_err("a deadline of zero must not validate");
    let message = err.to_string();
    assert!(
        message.contains("backends.app") && message.contains("request_timeout_ms = 0"),
        "the message names the key and its value: {message}"
    );
    // The noun is the connection, not the slot: this backend has no slot of its own to hold, and a
    // message that said "slot" would send an operator looking for a `workers` key that does not exist.
    assert!(
        message.contains("hold a connection for ever"),
        "and names what is actually held: {message}"
    );
}

// ---------------------------------------------------- the attach master's lifecycle

/// The `attach` supervision keys are refused without a `command`, by name.
///
/// Each of them describes a process volucer starts. Without `command` volucer starts nothing, so a
/// table carrying one is a statement about a process that does not exist — and the failure mode if
/// it were only ignored is an operator who believes the deployment is supervised when the master
/// is still systemd's. Refused rather than ignored, which is the rule `upstream` follows for the
/// same keys.
///
/// Asserted through the file rather than through a hand-built struct, because the interesting half
/// is that the *key parses at all*: `deny_unknown_fields` means the refusals are unreachable if the
/// field names are wrong, and a test on the struct would pass against a key nothing can write.
#[test]
fn an_attach_supervision_key_without_a_command_is_refused_by_name() {
    let base = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"

[backends.app]
kind = "attach"
relay = "unix:/run/app/workers.sock"
workers = 4
"#;

    for (key, value) in [
        ("working_dir", "\"/srv/app\""),
        ("ready_timeout_ms", "15000"),
        ("restart_limit", "3"),
        ("restart_backoff_ms", "500"),
        ("env", "{ APP_ENV = \"production\" }"),
    ] {
        let text = format!("{base}\n{key} = {value}\n");
        let err = Config::from_toml(&text)
            .expect("the file parses; the combination is what is wrong")
            .validate()
            .expect_err(&format!("{key} without a command must not validate"));
        let message = err.to_string();
        assert!(
            message.contains(key),
            "the refusal names the key that cannot mean anything: {message}"
        );
        assert!(
            message.contains("command"),
            "and names the key that would give it meaning: {message}"
        );
    }

    // And with a command the same keys are accepted, which is what makes the refusals above a rule
    // about the combination rather than about the keys.
    let supervised = format!(
        "{base}\ncommand = \"php /srv/app/supervisor.php\"\nworking_dir = \"/srv/app\"\n\
         ready_timeout_ms = 15000\nrestart_limit = 3\n"
    );
    let config = Config::from_toml(&supervised).expect("a supervised master parses");
    config
        .validate()
        .expect("a supervised master with supervision keys validates");

    let attach = match config.backends.get("app") {
        Some(BackendConfig::Attach(attach)) => attach,
        other => panic!("the backend is attach, got {other:?}"),
    };
    assert!(
        attach.supervises_master(),
        "a command means the master is ours"
    );
    assert_eq!(
        std::time::Duration::from_millis(15000),
        attach.ready_timeout(),
        "and the gate is the configured one"
    );
}

/// `attach` resolves its request deadline from the table, and refuses a zero.
///
/// The key was missing entirely until now: the pool builder hard-coded the shared constant while
/// its comment claimed the value was configurable on the backend — but an `attach` backend *is* its
/// own table, so there was no key to write. A deployment whose attached application legitimately
/// took longer than thirty seconds had no knob, and `deny_unknown_fields` turned the attempt into a
/// load error rather than a surprise at runtime.
#[test]
fn an_attach_backend_resolves_its_own_request_deadline() {
    let base = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"

[backends.app]
kind = "attach"
relay = "unix:/run/app/workers.sock"
workers = 2
"#;

    let absent = Config::from_toml(base).expect("the fixture parses");
    absent.validate().expect("the default is valid");
    let attach = match absent.backends.get("app") {
        Some(BackendConfig::Attach(attach)) => attach,
        other => panic!("the backend is attach, got {other:?}"),
    };
    assert_eq!(
        Some(&None),
        Some(&attach.request_timeout_ms),
        "absent must stay absent, so a later default change is not silently overridden"
    );
    assert_eq!(
        std::time::Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        attach.request_timeout("app").expect("the default resolves"),
        "and it resolves to the shared thirty seconds"
    );

    let written = format!("{base}\nrequest_timeout_ms = 120000\n");
    let config = Config::from_toml(&written).expect("a long deadline parses");
    config.validate().expect("a long deadline is legal");
    let attach = match config.backends.get("app") {
        Some(BackendConfig::Attach(attach)) => attach,
        other => panic!("the backend is attach, got {other:?}"),
    };
    assert_eq!(
        std::time::Duration::from_millis(120_000),
        attach
            .request_timeout("app")
            .expect("the written value resolves"),
        "a slow attached endpoint gets the deadline it asked for"
    );

    let zero = format!("{base}\nrequest_timeout_ms = 0\n");
    let err = Config::from_toml(&zero)
        .expect("the file parses; the value is what is wrong")
        .validate()
        .expect_err("no deadline must not validate");
    let message = err.to_string();
    assert!(
        message.contains("request_timeout_ms"),
        "the refusal names the key: {message}"
    );
    assert!(
        message.contains("hold a slot for ever"),
        "and says what a missing deadline costs on this backend: {message}"
    );
}

/// An empty `command` is refused rather than read as "no command".
///
/// The two are different statements: one says the master is somebody else's, the other was meant to
/// start something and names nothing. Reading `command = ""` as absent would leave a deployment
/// believing volucer supervises a master it never started.
#[test]
fn an_empty_attach_command_is_refused_rather_than_treated_as_absent() {
    let text = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"

[backends.app]
kind = "attach"
relay = "unix:/run/app/workers.sock"
workers = 2
command = "   "
"#;
    let err = Config::from_toml(text)
        .expect("the file parses; the value is what is wrong")
        .validate()
        .expect_err("an empty command must not validate");
    let message = err.to_string();
    assert!(
        message.contains("command is empty"),
        "the refusal says what is wrong: {message}"
    );
    assert!(
        message.contains("somebody else's process"),
        "and names the alternative it was confused with: {message}"
    );
}
