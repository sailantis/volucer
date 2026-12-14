//! The unit-value migration: every old spelling is refused by name, with the new one.
//!
//! Phase 0 of the cache work moved every size and duration out of the key and into the value, so
//! `max_body_bytes = 33554432` became `max_body = "32MiB"` and `request_timeout_ms = 30000` became
//! `request_timeout = "30s"`. The change is only safe if an operator who did not follow it gets a
//! sentence naming the new key and the value that reproduces what they wrote ? `deny_unknown_fields`
//! alone would report `unknown field 'max_body_bytes'`, which is true and leaves them to guess.
//!
//! Two properties are pinned here, and they are the whole contract of the shim:
//!
//! - **Refused, never read.** A file with the old key does not start, so there can never be two
//!   live spellings of one setting that disagree.
//! - **The suggestion is exact.** Where the old number converts unambiguously ? every `_ms` key and
//!   every `_bytes` key ? the message carries the spelling that produces the same number, so the
//!   fix is a copy rather than arithmetic. The `_mb` and `_s` keys matter most: reading `300` as
//!   milliseconds when the key said seconds is a silent factor of a thousand.

use super::*;

/// Parse a whole file, returning the refusal.
///
/// The refusal happens at *parse* time rather than in `validate`, because the scan sees the raw
/// table before any type is built ? which is what lets one table cover every struct, including one
/// added later, and the `-o key=value` command line. So this reads the message off `from_toml`.
fn refuse(text: &str) -> String {
    Config::from_toml(text)
        .expect_err("a migrated key is refused, never read")
        .to_string()
}

/// The refusal names the new key and the value that reproduces the old number.
fn assert_suggestion(message: &str, new_key: &str, expected_value: &str) {
    assert!(
        message.contains(new_key),
        "the refusal has to name {new_key}, got: {message}"
    );
    assert!(
        message.contains(expected_value),
        "the refusal has to show {expected_value}, got: {message}"
    );
    assert!(
        message.contains("no longer read"),
        "and say the old spelling is gone, got: {message}"
    );
}

/// A minimal deployment, so a test states only the key it is about.
fn deployment(extra: &str) -> String {
    format!(
        "[server]\nhttp = \"127.0.0.1:8080\"\ndefault_backend = \"app\"\n{extra}\n\n\
         [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n"
    )
}

#[test]
fn a_server_byte_bound_names_the_same_number_in_mebibytes() {
    let message = refuse(&deployment("max_body_bytes = 33554432"));
    assert_suggestion(&message, "server.max_body", "\"32MiB\"");

    let message = refuse(&deployment("stream_threshold_bytes = 1048576"));
    assert_suggestion(&message, "server.stream_threshold", "\"1MiB\"");
}

#[test]
fn a_server_duration_names_the_same_number_in_a_span() {
    // `30_000` milliseconds is exactly `"30s"`, which is the spelling the documentation uses. A
    // suggestion of `"30000ms"` would also be correct but reads as a different kind of number.
    let message = refuse(&deployment("shutdown_timeout_ms = 30000"));
    assert_suggestion(&message, "server.shutdown_timeout", "\"30s\"");
}

#[test]
fn a_megabyte_key_is_read_as_mebibytes_rather_than_as_its_digits() {
    // The one reading that would otherwise be silent: `memory_limit_mb = 256` was 268,435,456
    // bytes, not 256. The suggestion has to say so, because a value that kept the digits would be
    // a factor of 1024 smaller than what the file meant.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\ndefault_backend = \"app\"\n\n\
                [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n\
                memory_limit_mb = 256\n";
    let message = refuse(text);
    assert_suggestion(&message, "backends.app.memory_limit", "\"256MiB\"");
}

#[test]
fn a_seconds_key_is_read_as_seconds_rather_than_as_milliseconds() {
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n\
                [jobs.pool]\ncommand = \"php consumer.php\"\njob_lease_seconds = 300\n";
    let message = refuse(text);
    assert_suggestion(&message, "jobs.pool.job_lease", "\"5m\"");
}

#[test]
fn a_backend_key_is_refused_by_its_own_spelling() {
    // The path in the message is the table path an operator can go and edit ? `backends.app` ? not
    // the shape of the Rust type. A message naming `WorkerConfig` would send them looking for a
    // word their file does not contain.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\ndefault_backend = \"app\"\n\n\
                [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n\
                request_timeout_ms = 2500\n";
    let message = refuse(text);
    assert_suggestion(&message, "backends.app.request_timeout", "\"2500ms\"");
}

#[test]
fn a_rate_limit_interval_is_refused_by_name() {
    let message = refuse(&deployment(
        "[server.rate_limit]\nrate = 60\ninterval_ms = 60000",
    ));
    assert_suggestion(&message, "server.rate_limit.interval", "\"1m\"");
}

#[test]
fn an_hsts_lifetime_is_refused_by_name() {
    let text = "[server]\nhttp = \"127.0.0.1:443\"\ndefault_backend = \"app\"\n\
                [server.tls]\ncertificate = \"c.crt\"\nkey = \"c.key\"\n\
                [server.hsts]\nmax_age_s = 31536000\n\n\
                [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n";
    let message = refuse(text);
    assert_suggestion(&message, "server.hsts.max_age", "\"365d\"");
}

#[test]
fn the_new_spelling_is_what_is_accepted() {
    // The other half of the migration: the keys the refusals point at are the keys that work, and
    // the numbers they produce are the ones the old spellings meant.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\ndefault_backend = \"app\"\n\
                max_body = \"32MiB\"\nstream_threshold = 1048576\nshutdown_timeout = \"30s\"\n\n\
                [backends.app]\nkind = \"worker\"\ncommand = \"php worker.php\"\n\
                memory_limit = \"256MiB\"\nrequest_timeout = \"30s\"\n";
    let config = Config::from_toml(text).expect("the new spellings parse");
    config.validate().expect("the new spellings are valid");

    assert_eq!(config.server.max_body_bytes(), 32 * 1024 * 1024);
    assert_eq!(config.server.stream_threshold_bytes(), 1_048_576);
    assert_eq!(config.server.shutdown_timeout().as_secs(), 30);
    let Some(BackendConfig::Worker(worker)) = config.backends.get("app") else {
        panic!("the backend is a worker");
    };
    assert_eq!(
        worker.memory_limit.map(ByteSize::as_u64),
        Some(256 * 1024 * 1024)
    );
    assert_eq!(worker.request_timeout.map(TimeSpan::as_secs), Some(30));
}

#[test]
fn a_bare_integer_byte_size_keeps_working_and_means_bytes() {
    // The upgrade promise for every key that was already unit-free: a file that wrote
    // `max_body = 33554432` before this release still means 32 MiB, because a byte has one base
    // unit and no other reading is plausible.
    let config = Config::from_toml(&deployment("max_body = 33554432")).expect("parses");
    config.validate().expect("valid");
    assert_eq!(config.server.max_body_bytes(), 32 * 1024 * 1024);
}

#[test]
fn a_bare_integer_duration_never_reaches_validation() {
    // A duration has more than one plausible base unit, so this is refused by the *parser*: there
    // is no key for which the answer is unambiguous, so the migration cannot be made safe by a
    // per-key rule and the number itself is not accepted at all.
    let err = Config::from_toml(&deployment("shutdown_timeout = 30000"))
        .expect_err("a bare integer is not a span");
    let message = err.to_string();
    assert!(
        message.contains("\"30000ms\"") && message.contains("\"30000s\""),
        "both readings are offered, because the parser cannot know which was meant: {message}"
    );
}
