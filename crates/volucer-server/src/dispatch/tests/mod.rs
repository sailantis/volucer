//! Unit tests for the dispatcher, grouped by the concern they pin.

use super::*;
use volucer_core::config::RoutePolicy;
use volucer_core::config::{BackendConfig, Config, ExternalConfig, MemoryKvConfig, ServerConfig};
use volucer_fcgi::Request;
/// A `[kv.*]` file store for a test, with the given relative path.
///
/// A helper rather than a literal at the one call site because a `FileKvConfig` is about to grow
/// its third field and every test that states the other two should not have to.
pub(super) fn file_kv(path: &str) -> volucer_core::config::FileKvConfig {
    volucer_core::config::FileKvConfig {
        path: std::path::PathBuf::from(path),
        max_bytes: 1 << 20,
    }
}

/// A call with parameters, for the registry tests.
pub(super) fn call_with(name: &str, params: serde_json::Value) -> volucer_worker::Call {
    volucer_worker::Call {
        name: name.to_string(),
        params,
        traceparent: None,
        token: None,
    }
}

/// A backend that can be *built* without starting anything, but cannot serve:
/// an `external` backend pointing at a loopback port nothing listens on.
///
/// Deliberately not a `worker` backend: the worker pool starts real processes
/// in `from_config`, and these tests are about routing, not supervision.
///
/// The bind is retried, because binding `:0` is not guaranteed to succeed on a loaded
/// machine: this suite runs beside the `spawn_cgi` tests, which start real `php-cgi`
/// processes and hold ports, and Windows and macOS both fail an ephemeral bind under
/// momentary exhaustion of the dynamic range. A single attempt made this file flaky in
/// exactly that way -- `bind a probe port` -- while passing in isolation. Nothing is
/// being asserted about the port, only that *some* port was free a moment ago, so
/// asking again is the truthful thing to do.
pub(super) fn unreachable_backend() -> BackendConfig {
    let mut listener = None;
    for _ in 0..20 {
        match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(bound) => {
                listener = Some(bound);
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    }
    let listener = listener.expect("bind a probe port after 20 attempts");
    let socket = listener.local_addr().expect("address").to_string();
    drop(listener);
    BackendConfig::External(ExternalConfig {
        active: None,
        blue: None,
        green: None,
        socket,
        max_connections: None,
        request_timeout: None,
        services: Vec::new(),
        reload: None,
        reload_timeout: None,
        strip_headers: Vec::new(),
    })
}

pub(super) fn config_with(backends: &[(&str, BackendConfig)], default: &str) -> Config {
    Config {
        server: ServerConfig {
            http: Some("127.0.0.1:8080".to_string()),
            default_backend: Some(default.to_string()),
            routes: Vec::new(),
            ..Default::default()
        },
        backends: backends
            .iter()
            .map(|(name, config)| (name.to_string(), config.clone()))
            .collect(),
        sites: BTreeMap::new(),
        // Named rather than `..Default::default()` would be shorter, but listing every field
        // is what made adding one a compile error in four test files. A test that asserts on
        // routing has nothing to say about metrics, so it takes the rest as it comes.
        ..Config::default()
    }
}

/// A request as a front-end would build it: the CGI parameters the route
/// table reads, and nothing else.
pub(super) fn request_for(host: &str, uri: &str) -> Request {
    let pair = |name: &str, value: &str| (name.as_bytes().to_vec(), value.as_bytes().to_vec());
    Request {
        params: vec![pair("HTTP_HOST", host), pair("REQUEST_URI", uri)],
        ..Request::default()
    }
}

/// A `Call` naming one method, with no params — enough for anything that only routes.
pub(super) fn named(name: &str) -> volucer_worker::Call {
    volucer_worker::Call {
        name: name.to_string(),
        params: serde_json::Value::Null,
        traceparent: None,
        token: None,
    }
}

/// An upstream config, with the origin pointed at a port nothing listens on.
///
/// Deliberately unreachable: every test here is about *which* backend is chosen and whether the
/// client exists, not about what an origin answers — that needs the listener, and lives with
/// the front-end tests.
pub(super) fn unreachable_upstream() -> BackendConfig {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe port");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    BackendConfig::Upstream(Box::new(volucer_core::config::UpstreamConfig::new(
        format!("http://127.0.0.1:{port}"),
    )))
}

mod backend;
mod jobs;
mod registry;
mod routing;
mod upstream;
