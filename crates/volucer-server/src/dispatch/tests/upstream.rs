// -----------------------------------------------------------------------
// The upstream arm: reachable from Rust, and the two routing sources must agree.
// -----------------------------------------------------------------------

use super::*;

use crate::error::ServerError;
#[test]
fn an_upstream_backend_builds_a_client_and_is_not_reached_over_cgi() {
    let config = config_with(
        &[
            ("node", unreachable_upstream()),
            ("cgi", unreachable_backend()),
        ],
        "node",
    );
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    assert!(dispatcher.is_upstream("node"));
    assert!(!dispatcher.is_upstream("cgi"));
    assert!(dispatcher.upstream("node").is_some());
    assert!(dispatcher.upstream("cgi").is_none());
    // And the FastCGI path refuses it by *name* rather than trying a connection, so the error
    // says "wrong protocol" instead of "unreachable origin" — two different operator actions.
    let err = dispatcher
        .dispatch_to("node", Request::default())
        .unwrap_err();
    assert!(matches!(err, ServerError::WrongProtocol { .. }), "{err}");
    assert!(err.to_string().contains("FastCGI"), "{err}");
}

#[test]
fn an_upstream_whose_origin_cannot_be_built_is_a_misconfiguration() {
    // `Backend::from_config` is reachable without `Config::validate`, so the origin is parsed
    // here too: a backend built from an unvalidated config must fail at startup with the key
    // named, not 502 on every request.
    let config = config_with(
        &[(
            "node",
            BackendConfig::Upstream(Box::new(volucer_core::config::UpstreamConfig::new(
                "not-an-origin",
            ))),
        )],
        "node",
    );
    let err = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap_err();
    assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
    assert!(err.to_string().contains("node"), "{err}");
    assert!(err.to_string().contains("no scheme"), "{err}");
}

#[test]
fn a_ca_that_cannot_be_read_fails_at_startup_not_on_the_first_request() {
    // The rule the other backends already follow: a mistyped path is a startup failure. Without
    // it, a deployment serves happily and 502s every request for one backend.
    let config = config_with(
        &[(
            "node",
            BackendConfig::Upstream(Box::new({
                let mut upstream =
                    volucer_core::config::UpstreamConfig::new("https://node.internal:8443");
                upstream.tls = Some(volucer_core::config::UpstreamTlsConfig {
                    ca: Some(std::path::PathBuf::from(
                        "/definitely/not/a/ca-certificate.pem",
                    )),
                    sni: None,
                    http2: true,
                    certificate: None,
                    key: None,
                });
                upstream
            })),
        )],
        "node",
    );
    let err = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap_err();
    assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
    assert!(err.to_string().contains("ca-certificate"), "{err}");
}

#[test]
fn an_unknown_backend_is_not_an_upstream_and_keeps_the_cgi_behaviour() {
    // A name that selects nothing must not be treated as an upstream: it cannot vouch for
    // anything, so it keeps the CGI path's answer rather than sending a request to an origin
    // that was never configured.
    let config = config_with(&[("app", unreachable_backend())], "app");
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();
    assert!(!dispatcher.is_upstream("nope"));
    assert!(dispatcher.upstream("nope").is_none());
    let err = dispatcher
        .dispatch_to("nope", Request::default())
        .unwrap_err();
    assert!(matches!(err, ServerError::NoWorker { .. }), "{err}");
}
