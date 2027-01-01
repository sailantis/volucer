use super::*;

use crate::error::ServerError;
#[test]
fn builds_every_backend_and_dispatch_reaches_the_default() {
    let config = config_with(
        &[
            ("app", unreachable_backend()),
            ("other", unreachable_backend()),
        ],
        "app",
    );
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    assert_eq!(dispatcher.default_backend(), "app");
    let mut names = dispatcher.backend_names();
    names.sort();
    assert_eq!(names, vec!["app", "other"]);

    // The backend cannot connect, but the routing is what is under test: the
    // failure names the backend we reached, which is the default one.
    let err = dispatcher.dispatch(Request::default()).unwrap_err();
    assert!(err.to_string().contains("app"), "{err}");
}

/// **The two questions about a backend must not be the same question.**
///
/// `is_upstream` decides which path streams a body to an origin. `answers_asynchronously`
/// decides whether the front-end may await the backend on a runtime thread — and `external` and
/// `spawn_cgi` may not, because their client is a blocking socket. When the second question was
/// not asked, both of those performed a socket read inline on a runtime thread, which stalls
/// unrelated connections and timers instead of failing, so nothing else caught it.
///
/// Asserted on the predicates themselves rather than through a dispatcher, because building one
/// starts a real pool: the answer is a property of the backend's *kind*, and a test that had to
/// launch a worker to ask it would be measuring the launcher.
///
/// The two lists are written out rather than derived from one another, because that is the point:
/// `is_upstream` is exactly one variant, and `answers_asynchronously` is a different set. A single
/// predicate returning one answer for both is the defect.
///
/// `external` joined the awaited set when `volucer_fcgi::AsyncClient` was written, and `spawn_cgi`
/// joined it when `CgiPool` stopped waiting for a place on a `Condvar`. Both were the same
/// statement: a blocking exchange parks a thread, and on the HTTP front-end that thread is a
/// runtime thread.
///
/// `spawn_cgi` is asserted at the *kind* level here and at the *pool* level elsewhere, because the
/// two are different questions — a kind can be capable of being awaited while one slot address
/// cannot be (a Windows named pipe), which is why `Backend::request_async` asks the pool.
#[test]
fn the_async_gate_names_only_the_kinds_that_can_take_it() {
    // What `Backend::` can be, as far as either question is concerned.
    const KINDS: [&str; 4] = ["external", "spawn_cgi", "worker", "upstream"];

    // `upstream` is the only kind whose body is streamed to an origin instead of a CGI process.
    assert_eq!(
        KINDS
            .iter()
            .filter(|kind| is_upstream_kind(kind))
            .copied()
            .collect::<Vec<_>>(),
        vec!["upstream"]
    );

    // `worker` and `external` can be awaited — `attach` is a worker reached differently, so it
    // answers the same question the same way. `spawn_cgi` can too; unlike the other two, whether
    // *this* pool can depends on its slot address, which is `answers_asynchronously`'s question
    // rather than this one's.
    assert_eq!(
        KINDS
            .iter()
            .filter(|kind| answers_asynchronously_kind(kind))
            .copied()
            .collect::<Vec<_>>(),
        vec!["external", "spawn_cgi", "worker"]
    );
    assert!(answers_asynchronously_kind("attach"));

    // A name that selects nothing keeps the blocking behaviour, for both questions.
    assert!(!answers_asynchronously_kind("no-such-backend"));
    assert!(!is_upstream_kind("no-such-backend"));
}

#[test]
fn dispatch_to_an_unknown_backend_reports_it_by_name() {
    let config = config_with(&[("app", unreachable_backend())], "app");
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    let err = dispatcher
        .dispatch_to("nope", Request::default())
        .unwrap_err();
    assert!(matches!(err, ServerError::NoWorker { .. }), "{err}");
    assert!(err.to_string().contains("nope"), "{err}");
    // A name that does not resolve in a deployment that *has* backends is a transient pool
    // condition — the named backend exists and its slots are momentarily taken — so it stays
    // a 503. Only a deployment with no backends at all is the 500.
    assert!(err.is_busy(), "{err}");
}

/// The static-only deployment is `NoBackend`, not `NoWorker`: it is the difference between a
/// 500 and a 503, and the two must not be reached by the same lookup.
#[test]
fn a_dispatcher_with_no_backends_reports_no_backend_and_not_a_busy_pool() {
    let config = config_with(&[], "");
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    let err = dispatcher
        .dispatch_to_default(Request::default())
        .unwrap_err();
    assert!(matches!(err, ServerError::NoBackend), "{err}");
    assert!(
        !err.is_busy(),
        "a deployment with no backends must not claim to be at capacity: {err}"
    );
    assert!(
        err.to_string().contains("no backend is configured"),
        "{err}"
    );
}

#[test]
fn rejects_a_default_backend_that_does_not_exist() {
    let config = config_with(&[("app", unreachable_backend())], "missing");
    let err = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap_err();
    assert!(err.to_string().contains("default_backend"), "{err}");
}

#[test]
fn startup_fails_on_a_misconfigured_backend_rather_than_on_first_request() {
    #[cfg(not(unix))]
    let socket = "unix:/run/php.sock";
    #[cfg(unix)]
    let socket = "unix:";

    let config = config_with(
        &[(
            "fpm",
            BackendConfig::External(volucer_core::config::ExternalConfig {
                active: None,
                blue: None,
                green: None,
                socket: socket.to_string(),
                max_connections: None,
                request_timeout: None,
                services: Vec::new(),
                reload: None,
                reload_timeout: None,
                strip_headers: Vec::new(),
            }),
        )],
        "fpm",
    );
    assert!(Dispatcher::from_config(&config, cgi::Routing::default()).is_err());
}

/// Request statistics are recorded only after `enable_request_metrics`, and are published as
/// `volucer_backend_*` for every backend kind. An `external` backend is not a worker pool, so it
/// contributes nothing to the pool-scoped `rr_http_request_*` aggregate.
#[test]
fn request_metrics_publish_per_backend_after_enable() {
    let config = config_with(
        &[
            ("app", unreachable_backend()),
            ("other", unreachable_backend()),
        ],
        "app",
    );
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();
    let registry = volucer_metrics::Registry::new();
    volucer_metrics::http::describe(&registry);
    volucer_metrics::backend::describe(&registry);

    dispatcher.record_request("app", 200, 0.01);
    dispatcher.publish_metrics(&registry);
    assert!(
        !registry.render().contains("volucer_backend_"),
        "nothing is recorded before the metrics consumer enables it"
    );

    dispatcher.enable_request_metrics();
    assert!(dispatcher.request_metrics_enabled());
    dispatcher.record_request("app", 200, 0.01);
    dispatcher.record_request("app", 500, 2.0);
    dispatcher.record_request("other", 404, 0.001);
    dispatcher.record_request("nope", 200, 0.001);
    dispatcher.publish_metrics(&registry);
    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_backend_request_total{backend=\"app\",status=\"200\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_backend_request_total{backend=\"app\",status=\"500\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_backend_request_total{backend=\"other\",status=\"404\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains(
            "volucer_backend_request_duration_seconds_count{backend=\"app\",status=\"200\"} 1\n"
        ),
        "{rendered}"
    );
    assert!(
        !rendered.contains("rr_http_request_total"),
        "external backends are not worker pools: {rendered}"
    );
}
