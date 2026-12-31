//! `[sites.*.websockets]`: the refusals, each naming what to change.
//!
//! # Why this is a module of its own
//!
//! Every one of these rules exists because the alternative is a socket that is accepted and then fails
//! quietly: an endpoint whose backend has no worker channel takes the handshake and has nothing to ask;
//! a `max_connections` of `0` is a budget with no ceiling whose absence only appears under load; a
//! `path` with no leading slash never matches and produces a `404` on a URL the configuration appears to
//! name. None of them is discovered by reading the documentation and all of them are discovered in
//! production, so each is a startup error with the fix in the message.
//!
//! The backend check is the interesting one, and it is the reason this could not be folded into
//! [`SiteConfig`](super::SiteConfig)'s own validation: it has to ask what *kind* of backend the name
//! resolves to, which is a question about the whole `[backends.*]` table rather than about this site.

use super::*;

impl Config {
    /// Check every site's `[sites.*.websockets]` table.
    pub(super) fn validate_websockets(&self) -> Result<()> {
        for (name, site) in &self.sites {
            let Some(websocket) = &site.websockets else {
                continue;
            };
            let at = format!("sites.{name}.websockets");

            // **`path` is matched exactly**, so it must be a path. A bare `ws` would be a route no
            // request can produce, and the symptom is a `404` on a URL the file appears to name.
            if !websocket.path.starts_with('/') {
                return Err(Error::Config(format!(
                    "{at}.path is {:?}, and a path must begin with \"/\" — it is matched against the \
                     request's path exactly, so a value without the leading slash never matches",
                    websocket.path
                )));
            }
            // A query or fragment in a path is a comparison that can never be true: the path a
            // request is matched on has neither.
            if websocket.path.contains('?') || websocket.path.contains('#') {
                return Err(Error::Config(format!(
                    "{at}.path is {:?}, which contains a query or fragment; the value is compared \
                     against the request *path*, which has neither — a client's `/ws?token=x` matches \
                     the path `/ws` and this server hands the query to the application as part of the \
                     handshake's URI",
                    websocket.path
                )));
            }

            // The endpoint has to be reached by something. A site with `serve_only = "static"` answers
            // files and never consults a backend, so a WebSocket path on it could never complete a
            // handshake — refused rather than left to answer `404` on an upgrade.
            if !site.serve_only.unwrap_or_default().serves_backend() {
                return Err(Error::Config(format!(
                    "{at} names a backend, but sites.{name}.serve_only is \"static\", which never \
                     consults one; a WebSocket endpoint needs a backend to ask, so either drop the \
                     table or widen serve_only"
                )));
            }

            // The backend must exist, and it must be a kind with a channel to send a request down.
            match self.backends.get(&websocket.backend) {
                None => {
                    return Err(Error::Config(format!(
                        "{at}.backend is {:?}, which is not a configured backend{}",
                        websocket.backend,
                        if self.backends.is_empty() {
                            "; no [backends.*] table is configured at all".to_string()
                        } else {
                            format!(
                                "; this deployment has {}",
                                self.backends
                                    .keys()
                                    .map(|name| format!("{name:?}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        }
                    )))
                }
                Some(backend) => {
                    // Which kinds have a worker channel. `worker` and `attach` reach
                    // `WorkerPool::request`; `spawn_cgi`, `external` and `upstream` do not, and each is
                    // refused with its own sentence because each has a different fix.
                    match websocket_backend_refusal(backend) {
                        None => {}
                        Some(reason) => {
                            return Err(Error::Config(format!(
                                "{at}.backend is {:?}, {reason}",
                                websocket.backend
                            )))
                        }
                    }
                }
            }

            // A cap of zero. Every other `0` in this file either means something specific or is
            // refused; an uncapped socket count is a file-descriptor budget with no ceiling.
            if websocket.max_connections == 0 {
                return Err(Error::Config(format!(
                    "{at}.max_connections is 0; an empty cap is not \"unlimited\" here — it would be \
                     a socket count with no ceiling, and the moment it matters is the moment clients \
                     arrive faster than they leave. Set the number of connections this endpoint may \
                     hold"
                )));
            }
            if websocket.max_frame.is_zero() {
                return Err(Error::Config(format!(
                    "{at}.max_frame is {}, which would refuse every frame including a close; \
                     set the largest message this endpoint accepts",
                    websocket.max_frame
                )));
            }
            if websocket.max_message < websocket.max_frame {
                // Legal but almost certainly a mistake: a message limit below the frame limit means a
                // single frame at the frame limit is refused, so the frame limit can never be reached
                // and the operator has written two numbers that say one thing.
                return Err(Error::Config(format!(
                    "{at}.max_message is {} and max_frame is {}; a message limit below \
                     the frame limit means a single frame at the frame limit is always refused, so the \
                     frame limit can never be used. Raise the message limit to at least the frame limit",
                    websocket.max_message, websocket.max_frame
                )));
            }
            if websocket.outbound_queue == 0 {
                return Err(Error::Config(format!(
                    "{at}.outbound_queue is 0, which would close every connection on the first frame \
                     a client has not yet read; give it at least one"
                )));
            }

            // An origin entry is compared against the browser's `Origin` header, so it must be a
            // bare `scheme://host[:port]`. A path or wildcard could never match and would silently
            // refuse handshakes.
            for origin in &websocket.origins {
                let scheme_ok = origin.starts_with("http://") || origin.starts_with("https://");
                let authority = origin.split_once("://").map(|(_, authority)| authority);
                let bad = !scheme_ok
                    || authority.is_none_or(|authority| {
                        authority.is_empty() || authority.contains(['/', '?', '#', ' ', '\t'])
                    });
                if bad {
                    return Err(Error::Config(format!(
                        "{at}.origins contains {origin:?}, which is not a bare origin like \
                         \"https://app.example.com\"; entries must be scheme://host[:port] with no \
                         path or wildcard"
                    )));
                }
            }

            // A subprotocol has to be a token: RFC 7230's `token` production, which is what a header
            // value may legally carry. A value with a space or a comma would produce a response header a
            // client rejects, and the handshake would fail with no server-side symptom.
            for protocol in &websocket.subprotocols {
                if let Err(reason) = validate_subprotocol(protocol) {
                    return Err(Error::Config(format!(
                        "{at}.subprotocols contains {protocol:?}, which {reason}"
                    )));
                }
            }

            // Duplicates would make the negotiated protocol depend on which copy was compared first,
            // which is the same answer twice — but a reader should not have to work that out.
            let mut seen = std::collections::BTreeSet::new();
            for protocol in &websocket.subprotocols {
                if !seen.insert(protocol) {
                    return Err(Error::Config(format!(
                        "{at}.subprotocols lists {protocol:?} twice; the first copy is the only one \
                         that could ever be chosen"
                    )));
                }
            }

            // The Windows warning rather than a refusal, and the distinction is deliberate: `attach`
            // on Windows is impossible for the *supervisor* (`pcntl`), but a hand-written master can
            // still connect over a `host:port` relay — so refusing here would forbid a deployment
            // that works. A warning names the consequence.
            if cfg!(windows)
                && matches!(
                    backend_kind(&self.backends[&websocket.backend]),
                    Kind::Attach
                )
            {
                tracing::warn!(
                    site = %name,
                    backend = %websocket.backend,
                    "a WebSocket endpoint names an `attach` backend on Windows, where the built-in \
                     supervisor cannot fork (`pcntl`); this works only if a master is started by hand \
                     and reaches this server over a host:port relay"
                );
            }
        }

        Ok(())
    }
}

/// The three backend kinds, for the checks that care which one a name resolves to.
enum Kind {
    Worker,
    Attach,
    Other,
}

fn backend_kind(backend: &BackendConfig) -> Kind {
    match backend {
        BackendConfig::Worker(_) => Kind::Worker,
        BackendConfig::Attach(_) => Kind::Attach,
        _ => Kind::Other,
    }
}

/// Why a backend cannot serve a WebSocket endpoint, or `None` when it can.
///
/// One sentence per kind, because each has a different fix: `spawn_cgi` is per-request by construction,
/// `external` belongs to a FastCGI manager that is not this process's, and `upstream` has no application
/// to ask at all.
fn websocket_backend_refusal(backend: &BackendConfig) -> Option<&'static str> {
    match backend {
        BackendConfig::Worker(_) | BackendConfig::Attach(_) => None,
        BackendConfig::SpawnCgi(_) => Some(
            "which is a `spawn_cgi` backend — a process per request, so there is nothing to hold a \
             connection's state between messages; use a `worker` backend, whose process outlives a \
             request",
        ),
        BackendConfig::External(_) => Some(
            "which is an `external` backend — its processes belong to php-fpm (or another manager) and \
             this server has no channel to send an event down; use a `worker` backend",
        ),
        BackendConfig::Upstream(_) => Some(
            "which is an `upstream` backend — an HTTP origin with no worker protocol, so it cannot be \
             asked to serve a connection's events; use a `worker` backend, or point the route at an \
             origin that speaks WebSocket itself and let that origin own the socket",
        ),
        // An embedded interpreter serves WebSocket events only in `mode = "worker"`, where its
        // entrypoint loops and keeps the application alive between events (like a `worker` backend).
        // In `per_request` mode a lane runs one request lifecycle and returns to the pool, so there
        // is no application to hold a connection's state between frames.
        BackendConfig::EmbeddedLanguage(embedded) if embedded.mode.is_application_scoped() => None,
        BackendConfig::EmbeddedPrefork(embedded) if embedded.is_application_scoped() => None,
        BackendConfig::EmbeddedLanguage(_) | BackendConfig::EmbeddedPrefork(_) => Some(
            "which is an embedded interpreter backend in `per_request` mode — it executes one \
             request per call and keeps no application alive between them, so there is nothing to \
             hold a connection's state; set `mode = \"worker\"` with an `entrypoint`, or use a \
             `worker` backend",
        ),
    }
}

/// Whether a subprotocol is a legal header value.
///
/// RFC 7230's `token`: no separators, no whitespace, no control characters. Checked at startup so that a
/// value a client rejects is refused by the configuration rather than by every browser's handshake.
fn validate_subprotocol(protocol: &str) -> std::result::Result<(), &'static str> {
    if protocol.is_empty() {
        return Err("is empty, and an empty subprotocol cannot be named");
    }
    const SEPARATORS: &[char] = &[
        '(', ')', '<', '>', '@', ',', ';', ':', '\\', '"', '/', '[', ']', '?', '=', '{', '}', ' ',
        '\t',
    ];
    for character in protocol.chars() {
        if character.is_control() {
            return Err("contains a control character, which no header value may carry");
        }
        if SEPARATORS.contains(&character) {
            return Err(
                "contains a character RFC 7230 does not allow in a token, so the response header \
                 would be rejected by a client",
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deployment with one site and one backend, then whatever the test adds.
    fn config_with(site_extra: &str, backend: &str) -> Config {
        let text = format!(
            r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "worker"
command = "php worker.php"
{backend}

[sites.example]
hosts = ["example.com"]
document_root = "/srv/app"
{site_extra}
"#
        );
        Config::from_toml(&text).expect("the fixture is a valid deployment")
    }

    /// The refusal message a configuration produces, from parse **or** validation.
    ///
    /// Both, because the two are one rule set to an operator: a path with no leading slash is refused by
    /// validation and a misspelled key by parsing, and a test that only looked at one would accept a
    /// configuration the other rejects.
    fn refusal(text: &str) -> String {
        let config = match Config::from_toml(text) {
            Ok(config) => config,
            Err(Error::Config(message)) => return message,
            Err(other) => panic!("expected a configuration refusal, got {other:?}"),
        };
        match config.validate() {
            Ok(()) => panic!("the configuration was accepted; it should have been refused"),
            Err(Error::Config(message)) => message,
            Err(other) => panic!("expected a configuration refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_minimal_endpoint_is_accepted_on_a_worker_backend() {
        let config = config_with(
            r#"
[sites.example.websockets]
path = "/ws"
backend = "app"
"#,
            "",
        );
        let websocket = config.sites["example"]
            .websockets
            .as_ref()
            .expect("the table is kept");
        assert_eq!(websocket.path, "/ws");
        assert_eq!(websocket.backend, "app");
    }

    #[test]
    fn a_bare_origin_allowlist_entry_is_accepted_and_a_path_is_refused() {
        let accepted = config_with(
            r#"
[sites.example.websockets]
path = "/ws"
backend = "app"
origins = ["https://app.example.com", "http://localhost:3000"]
"#,
            "",
        );
        accepted
            .validate()
            .expect("bare scheme://host[:port] origins are valid");

        for bad in [
            "https://app.example.com/",
            "https://app.example.com/path",
            "app.example.com",
            "http://",
            "https://app.example.com?x=1",
        ] {
            let text = format!(
                r#"
[sites.example.websockets]
path = "/ws"
backend = "app"
origins = ["{bad}"]
"#
            );
            let config = config_with(&text, "");
            let message = config
                .validate()
                .expect_err("a non-bare origin must be refused")
                .to_string();
            assert!(message.contains("origins"), "{bad}: {message}");
        }
    }

    #[test]
    fn each_backend_kind_that_cannot_hold_a_connection_is_refused_by_name() {
        // Three kinds, three sentences, because the fix differs: one is a per-request process, one
        // belongs to another manager, and one has no worker protocol at all.
        for (kind, expected) in [
            ("spawn_cgi", "process per request"),
            ("external", "belong to php-fpm"),
            ("upstream", "HTTP origin"),
        ] {
            let extra = match kind {
                "spawn_cgi" => "binary = \"/usr/bin/php-cgi\"",
                "external" => "socket = \"127.0.0.1:9000\"",
                _ => "origin = \"http://127.0.0.1:3000\"",
            };
            let text = format!(
                r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "{kind}"
{extra}


[sites.example]
hosts = ["example.com"]
document_root = "/srv/app"

[sites.example.websockets]
path = "/ws"
backend = "app"
"#
            );
            let message = refusal(&text);
            assert!(
                message.contains(expected),
                "{kind} must be refused with a sentence naming what to change: {message}"
            );
        }
    }

    #[test]
    fn an_endpoint_naming_an_attach_backend_is_accepted() {
        // `attach` is the other kind with a worker channel, and it is cheaper per process rather than
        // different to talk to — so it has to be accepted exactly as `worker` is. A refusal here would
        // be the one the plan's own scope section says must not exist.
        let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "attach"
relay = "unix:/run/app.sock"
workers = 2

[sites.example]
hosts = ["example.com"]
document_root = "/srv/app"

[sites.example.websockets]
path = "/ws"
backend = "app"
"#;
        let config = Config::from_toml(text).expect("attach holds connections just as well");
        assert_eq!(
            config.sites["example"].websockets.as_ref().unwrap().backend,
            "app"
        );
    }

    #[test]
    fn a_path_without_a_leading_slash_is_refused_because_it_could_never_match() {
        let message = refusal(&config_text(
            r#"path = "ws"
backend = "app""#,
        ));
        assert!(message.contains("must begin with"), "{message}");
    }

    #[test]
    fn a_path_carrying_a_query_is_refused_and_the_message_explains_where_the_query_goes() {
        // The value that prompted the rule: an operator writing `/ws?token=x` expecting the endpoint to
        // be reachable only with a token. It is not a path, and the message says what to do instead.
        let message = refusal(&config_text(
            r#"path = "/ws?token=x"
backend = "app""#,
        ));
        assert!(message.contains("query or fragment"), "{message}");
        assert!(message.contains("handshake's URI"), "{message}");
    }

    #[test]
    fn a_zero_connection_cap_is_refused_rather_than_read_as_unlimited() {
        let message = refusal(&config_text(
            r#"path = "/ws"
backend = "app"
max_connections = 0"#,
        ));
        assert!(message.contains("no ceiling"), "{message}");
    }

    #[test]
    fn a_message_limit_below_the_frame_limit_is_refused_as_two_numbers_saying_one_thing() {
        let message = refusal(&config_text(
            r#"path = "/ws"
backend = "app"
max_frame = 4096
max_message = 1024"#,
        ));
        assert!(message.contains("always refused"), "{message}");
    }

    #[test]
    fn a_subprotocol_that_is_not_a_token_is_refused_at_startup() {
        // A space or a comma in a subprotocol produces a response header every client rejects, and
        // the handshake then fails with nothing in this server's log.
        for protocol in ["with space", "with,comma", "with/slash"] {
            let message = refusal(&config_text(&format!(
                r#"path = "/ws"
backend = "app"
subprotocols = ["{protocol}"]"#
            )));
            assert!(message.contains("RFC 7230"), "{protocol}: {message}");
        }
        let message = refusal(&config_text(
            r#"path = "/ws"
backend = "app"
subprotocols = ["chat.v1", "chat.v1"]"#,
        ));
        assert!(message.contains("twice"), "{message}");
    }

    #[test]
    fn an_endpoint_on_a_static_only_site_is_refused() {
        // The site answers files and never consults a backend, so the handshake could never complete.
        let text = config_text(
            r#"path = "/ws"
backend = "app""#,
        )
        .replace(
            "document_root = \"/srv/app\"\n\n[sites.example.websockets]",
            "document_root = \"/srv/app\"\nserve_only = \"static\"\n\n[sites.example.websockets]",
        );
        let message = refusal(&text);
        assert!(message.contains("static"), "{message}");
    }

    #[test]
    fn a_backend_name_that_does_not_exist_lists_the_ones_that_do() {
        let message = refusal(&config_text(
            r#"path = "/ws"
backend = "missing""#,
        ));
        assert!(message.contains("missing"), "{message}");
        assert!(message.contains("\"app\""), "{message}");
    }

    /// A deployment with one worker backend, with `extra` as the WebSocket table's body.
    fn config_text(extra: &str) -> String {
        format!(
            r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "worker"
command = "php worker.php"

[sites.example]
hosts = ["example.com"]
document_root = "/srv/app"

[sites.example.websockets]
{extra}
"#
        )
    }
}

#[cfg(test)]
mod embedded_websocket_tests {
    use super::*;

    fn refusal(text: &str) -> String {
        let config = Config::from_toml(text).expect("parses");
        match config.validate() {
            Ok(()) => panic!("the configuration was accepted; it should have been refused"),
            Err(Error::Config(message)) => message,
            Err(other) => panic!("expected a configuration refusal, got {other:?}"),
        }
    }

    #[test]
    fn an_embedded_worker_keeps_its_application_alive_and_can_serve_websockets() {
        let accepted = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[backends.app]
kind = "embedded_language"
module = "volucer_php.so"
request_timeout = "30s"
mode = "worker"
entrypoint = "worker.php"

[sites.example]
hosts = ["example.com"]
document_root = "/srv/app"

[sites.example.websockets]
path = "/ws"
backend = "app"
"#;
        Config::from_toml(accepted)
            .expect("parses")
            .validate()
            .expect("an embedded worker loop can hold a WebSocket connection");

        let per_request = accepted.replace(
            "mode = \"worker\"\nentrypoint = \"worker.php\"",
            "mode = \"per_request\"",
        );
        let message = refusal(&per_request);
        assert!(
            message.contains("per_request") && message.contains("mode = \"worker\""),
            "{message}"
        );
    }
}
