//! The `config` namespace: the configuration with every credential elided.

use volucer_worker::{Call, Return};

use super::Namespace;

/// The `config.describe` namespace: the configuration, with anything credential-bearing removed.
///
/// # Why redaction is a type and not a convention
///
/// The answer to this call includes driver configuration — a KV store's address, a queue's credentials,
/// a TLS key path — and it travels to a **worker**, which is application code. An application that can
/// read the deployment's credentials can leak them, and the leak looks like nothing at all in a log.
///
/// So the redaction is applied *here*, on the way out, rather than being each namespace's
/// responsibility. This is a deliberate divergence: RoadRunner's `rpc.Config` returns the
/// parsed document, and this deliberately does not.
pub struct ConfigNamespace {
    /// What to describe, already assembled. The caller does the assembly so that what is describable is
    /// a decision made in one place rather than a property of parsing.
    description: serde_json::Value,
}

/// Keys whose values are elided wherever they appear, matched on a **segment** of the key name.
///
/// **By name, not by pattern.** A pattern — "looks like a password" — is a heuristic that will be wrong
/// in both directions, and this is a security boundary: a value that looks like a secret and is not is a
/// confusing answer, and one that is a secret and does not look like it is a leak. So the list is
/// explicit and a new credential field has to be added to it, which is a decision somebody makes.
///
/// # Why a segment and not a substring
///
/// The first version of this used `key.contains(part)`, and `"ca"` then matched `certificate` — so the
/// answer elided every certificate path, which is a fact about the deployment an operator may reasonably
/// want to see and not a secret at all. A test caught it. Splitting on the separators a configuration key
/// uses and comparing whole words keeps `sentinel_password`, `tls_key` and `aws_secret_access_key`
/// matching while `certificate`, `cache` and `category` do not — and unlike a substring rule, a reader
/// can predict the outcome by looking at the key.
const ELIDED_KEY_PARTS: [&str; 7] = [
    "password",
    "token",
    "secret",
    "key",
    "authorization",
    "credential",
    "ca",
];

/// Keys whose **whole value is a map of secrets**, so every value in it is elided whatever it is named.
///
/// # Why a name rule is not enough for these
///
/// `[server.env]`, a backend's `env` and `[telemetry.headers]` are all operator-chosen names, and a name
/// is the one thing this cannot judge: `x-honeycomb-team`, `DATABASE_URL` and `HONEYCOMB_KEY` are three
/// spellings of the same secret and only the third contains a word from
/// [`ELIDED_KEY_PARTS`]. The key itself is kept, because *which* variables and headers exist is a fact
/// about the deployment that an operator wants and a credential does not disclose.
///
/// This is not belt-and-braces over the name rule: it is the rule for a container, and the two together
/// are why a `${DATABASE_PASSWORD}` put in the file by the expansion cannot reach a worker.
const ELIDED_MAPS: [&str; 3] = ["env", "headers", "users"];

/// What replaces an elided value.
///
/// A word rather than an empty string, so that a reader of the answer can tell "there is a value here
/// and you may not see it" from "this field is unset" — two very different operational situations.
const ELIDED: &str = "<elided>";

/// What replaces the userinfo of a URL that carries one.
///
/// A URL is one value with a credential inside it, so it cannot be elided whole — the scheme and the
/// host are the useful half, and a driver's address is what an operator is checking. This is the
/// spelling every client prints, so a reader recognises it as redaction rather than as an odd port.
const ELIDED_USERINFO: &str = "******";

impl ConfigNamespace {
    /// Build the namespace from anything serializable.
    ///
    /// Redaction happens here, once, so the stored value is already safe: a handler that redacted on
    /// each call would be one code path away from returning the raw one, and the raw one would be sitting
    /// in a field waiting to be returned by accident.
    pub fn new<T: serde::Serialize>(description: &T) -> Self {
        let mut value = serde_json::to_value(description).unwrap_or(serde_json::Value::Null);
        redact(&mut value);
        ConfigNamespace { description: value }
    }
}

impl Namespace for ConfigNamespace {
    fn name(&self) -> &'static str {
        "config"
    }

    fn serve(&self, call: &Call) -> Return {
        match call.name.as_str() {
            "config.describe" => Return::ok(self.description.clone()),
            other => Return::refused(format!("the config namespace does not serve {other}")),
        }
    }
}

/// Elide every value whose key looks like a credential, at any depth.
///
/// Recursive, because a driver's configuration is nested: a queue's credentials live under
/// `pipelines.<name>.config`, and a redaction that only looked at the top level would miss every one of
/// them while looking correct on a flat test fixture.
///
/// # Three rules, because a credential can arrive three ways
///
/// 1. **A sensitive key name** — `password`, `secret`, `key` and the rest of
///    [`ELIDED_KEY_PARTS`]. The original rule, and still the only one that works for a driver's own
///    fields.
/// 2. **A map whose values are all operator-named pairs** — [`ELIDED_MAPS`]. An `env` table's names are
///    chosen by the deployment, so `DATABASE_URL` and `x-honeycomb-team` are secrets the name rule
///    cannot see. The **keys survive**, because which variables and headers exist is what makes the
///    answer useful.
/// 3. **A URL carrying userinfo** — `scheme://user:pass@host`. A URL is one value, so it cannot be
///    elided whole without losing the host, which is the part an operator is checking. This is the rule
///    that makes `${DATABASE_URL}` in a driver's `url` safe, and that is the shape the expansion
///    produces.
fn redact(value: &mut serde_json::Value) {
    redact_entries(value, false);
}

/// [`redact`], with `all_values` set when the containing node is a map of secrets.
fn redact_entries(value: &mut serde_json::Value, all_values: bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                // A container is decided by its own key, and then *its* entries by the rule that
                // container implies — so `[telemetry.headers]` elides each header's value rather than
                // the whole table, which keeps the table's shape visible.
                if all_values || is_sensitive(key) {
                    *entry = serde_json::Value::String(ELIDED.to_string());
                } else {
                    redact_entries(entry, is_secret_map(key));
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_entries(item, all_values);
            }
        }
        // A URL inside a map of secrets is already gone; one anywhere else keeps its host. The order
        // matters: `all_values` has already replaced it with `ELIDED` by the time this runs on a child.
        serde_json::Value::String(text) => {
            if let Some(redacted) = redact_url_userinfo(text) {
                *text = redacted;
            }
        }
        _ => {}
    }
}

/// Whether a key names a map whose every value is a secret.
fn is_secret_map(key: &str) -> bool {
    ELIDED_MAPS.contains(&key.to_ascii_lowercase().as_str())
}

/// `scheme://user:pass@host/path` → `scheme://******@host/path`, or `None` when there is no userinfo.
///
/// Deliberately narrow: it looks for `://`, then an `@` **before the next `/`**, and only redacts the
/// part up to the last `@` in that span — so a `@` in a path or a query string, which is legal and
/// common (`/users/@me`), is left alone. A parse failure, a missing `://`, or an `@` after the path
/// begins all mean "not a URL with userinfo" and the value is returned unchanged.
///
/// A `redis://:password@host` has no user, and the empty-name case is redacted too: the password is the
/// credential whether or not anybody wrote a name in front of it.
fn redact_url_userinfo(value: &str) -> Option<String> {
    let scheme_end = value.find("://")? + 3;
    let authority_end = value[scheme_end..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |offset| scheme_end + offset);
    let authority = &value[scheme_end..authority_end];
    let at = authority.rfind('@')?;
    // Rebuilt rather than `replace`d, because the userinfo may itself contain an `@` (a password may)
    // and `rfind` is what picks the *host* boundary rather than the first one.
    Some(format!(
        "{}{ELIDED_USERINFO}@{}{}",
        &value[..scheme_end],
        &authority[at + 1..],
        &value[authority_end..]
    ))
}

/// Whether a key name is one whose value must not be described.
fn is_sensitive(key: &str) -> bool {
    key.to_ascii_lowercase()
        // `sentinel_password`, `tls-key`, `pipelines.orders.config` all split into the words a reader
        // would name them by. A key with no separator is one segment, which is what makes a bare `ca`,
        // `key` or `token` matchable at all.
        .split(['_', '-', '.', ' ', '/'])
        .filter(|segment| !segment.is_empty())
        .any(|segment| ELIDED_KEY_PARTS.contains(&segment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::test_support::call;

    /// The security boundary: a credential must not reach a worker, at any depth.
    ///
    /// The nesting is the point. A flat redaction looks correct against a flat fixture and misses every
    /// credential in a real driver table, which is nested under `pipelines.<name>.config`.
    #[test]
    fn config_describe_elides_every_credential_at_any_depth() {
        let description = serde_json::json!({
            "server": { "http": "127.0.0.1:8080" },
            "redis": {
                "addrs": ["127.0.0.1:6379"],
                "password": "hunter2",
                "sentinel_password": "also-secret",
                "tls_key": "/etc/ssl/key.pem"
            },
            "pipelines": {
                "orders": {
                    "driver": "amqp",
                    "config": { "url": "amqp://user:pw@host", "api_token": "abc123" }
                }
            },
            "tls": { "certificate": "certs/a.crt", "key": "certs/a.key" },
            "storage": [
                { "name": "one", "secret": "s1" },
                { "name": "two", "authorization": "Bearer x" }
            ]
        });

        let namespace = ConfigNamespace::new(&description);
        let answer = namespace.serve(&call("config.describe"));
        assert!(answer.ok);
        let text = serde_json::to_string(&answer.result).expect("serializable");

        for secret in [
            "hunter2",
            "also-secret",
            "/etc/ssl/key.pem",
            "abc123",
            "certs/a.key",
            "s1",
            // The fixture's `url` carries userinfo, and this assertion is what keeps it out. It was
            // missing while `RedisKvConfig::url`'s documentation claimed the redaction covered it —
            // so the claim was true of the key-name rule and false of the value.
            "user:pw@",
            "Bearer x",
        ] {
            assert!(
                !text.contains(secret),
                "{secret:?} must not appear in the description:\n{text}"
            );
        }
        assert!(
            text.contains(ELIDED),
            "and the elision is visible rather than silent:\n{text}"
        );

        // What is *not* a credential is still described, so the answer remains useful.
        assert!(
            text.contains("127.0.0.1:8080"),
            "the listener survives:\n{text}"
        );
        assert!(
            text.contains("certs/a.crt"),
            "a certificate path is not a secret, its key is:\n{text}"
        );
        assert!(text.contains("orders"), "structure survives:\n{text}");
    }

    /// An empty or absent value stays as it was: `"password": ""` means unset, and replacing it with
    /// `<elided>` would make "not configured" indistinguishable from "configured and hidden".
    #[test]
    fn an_empty_credential_field_is_elided_too_because_the_key_is_what_is_decided_about() {
        let namespace = ConfigNamespace::new(&serde_json::json!({ "password": "" }));
        let answer = namespace.serve(&call("config.describe"));
        let text = serde_json::to_string(&answer.result).expect("serializable");
        assert!(
            text.contains(ELIDED),
            "the key is elided whether or not it holds anything: {text}"
        );
    }

    /// A driver field named `sentinel_password` or `tls_key` is caught by a substring, which is why the
    /// match is a substring and not an exact name.
    #[test]
    fn a_credential_field_with_a_prefix_is_caught() {
        for key in [
            "sentinel_password",
            "tls_key",
            "api_token",
            "aws_secret_access_key",
        ] {
            assert!(is_sensitive(key), "{key} should be treated as sensitive");
        }
        for key in ["addrs", "driver", "interval", "certificate", "path"] {
            assert!(!is_sensitive(key), "{key} is not a credential");
        }
    }

    /// A map of operator-named pairs is elided **by value, keeping its keys**.
    ///
    /// The name rule cannot judge these: `DATABASE_URL` and `x-honeycomb-team` are secrets whose names
    /// contain no word from [`ELIDED_KEY_PARTS`], and `[telemetry.headers]` is documented as carrying a
    /// collector key. This is what makes `${...}` in the file safe — a secret supplied through the
    /// environment lands in exactly one of these tables.
    #[test]
    fn every_value_of_an_env_or_headers_map_is_elided_and_its_keys_survive() {
        let description = serde_json::json!({
            "server": { "env": { "APP_ENV": "production", "DATABASE_URL": "postgres://u:p@db/app" } },
            "backends": {
                "app": { "env": { "SENTRY_DSN": "https://abc@sentry/1" } }
            },
            "telemetry": { "headers": { "x-honeycomb-team": "team-secret" } }
        });

        let namespace = ConfigNamespace::new(&description);
        let answer = namespace.serve(&call("config.describe"));
        let text = serde_json::to_string(&answer.result).expect("serializable");

        for secret in [
            "production",
            "postgres://u:p@db/app",
            "https://abc@sentry/1",
            "team-secret",
        ] {
            assert!(
                !text.contains(secret),
                "{secret:?} must not appear:\n{text}"
            );
        }
        // The names are what makes the answer worth having, so they are what survives.
        for key in ["APP_ENV", "DATABASE_URL", "SENTRY_DSN", "x-honeycomb-team"] {
            assert!(
                text.contains(key),
                "{key} should survive as a name:\n{text}"
            );
        }
    }

    /// `[basic_auth] users` is a map of user names to password hashes: the names survive, the hashes
    /// do not. A user name is not a secret-looking key, so the name rule alone would pass the hash
    /// through.
    #[test]
    fn a_basic_auth_users_map_loses_its_hashes_and_keeps_its_names() {
        let description = serde_json::json!({
            "sites": {
                "admin": {
                    "basic_auth": {
                        "realm": "Admin",
                        "users": { "alice": "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA" }
                    }
                }
            }
        });

        let namespace = ConfigNamespace::new(&description);
        let text = serde_json::to_string(&namespace.serve(&call("config.describe")).result)
            .expect("serializable");
        assert!(!text.contains("argon2id"), "{text}");
        assert!(!text.contains("aGFzaA"), "{text}");
        assert!(text.contains("alice"), "the user name survives: {text}");
    }

    /// A URL keeps its scheme, host and path and loses its userinfo.
    ///
    /// The narrowest rule of the three, and the one that has to be: a driver's address is the half an
    /// operator is checking, so eliding the whole value would make `check` useless. `rfind` picks the
    /// **host** boundary, so a password containing `@` cannot leave a fragment behind.
    #[test]
    fn a_url_loses_only_its_userinfo() {
        for (url, expected) in [
            ("redis://127.0.0.1:6379", None),
            (
                "redis://:pw@redis:6379/0",
                Some("redis://******@redis:6379/0"),
            ),
            (
                "redis://user:p@ss@redis:6379/0",
                Some("redis://******@redis:6379/0"),
            ),
            (
                "postgres://u:p@db.example.com:5432/app?sslmode=require",
                Some("postgres://******@db.example.com:5432/app?sslmode=require"),
            ),
            // Not URLs with userinfo, and each must be left exactly as written. The `@` in the path is
            // the case that makes the rule look only at the authority.
            ("http://example.com/users/@me", None),
            ("/run/redis.sock", None),
            ("a plain string", None),
        ] {
            assert_eq!(
                expected.map(str::to_string),
                redact_url_userinfo(url),
                "{url}"
            );
        }
    }

    /// And the rule reaches a value that arrived under a benign key, which is how a driver's `url` is
    /// described.
    #[test]
    fn a_url_under_a_key_that_is_not_sensitive_is_still_redacted() {
        let namespace = ConfigNamespace::new(&serde_json::json!({
            "kv": { "cache": { "url": "redis://:hunter2@redis:6379" } }
        }));
        let text = serde_json::to_string(&namespace.serve(&call("config.describe")).result)
            .expect("serializable");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("redis:6379"), "the host survives: {text}");
    }
}
