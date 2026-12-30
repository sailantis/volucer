use super::*;
#[test]
fn a_route_selects_the_backend_and_the_default_applies_otherwise() {
    let mut config = config_with(
        &[
            ("app", unreachable_backend()),
            ("legacy", unreachable_backend()),
        ],
        "app",
    );
    config.server.routes = vec![RouteConfig {
        policy: RoutePolicy::All,
        path_prefix: Some("/api".to_string()),
        path_suffix: None,
        host: None,
        backend: Some("legacy".to_string()),
        redirect: None,
        root: None,
        directory_listing: None,
        rate_limit: None,
        strip_prefix: false,
    }];
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    assert_eq!(
        dispatcher.backend_for(&request_for("example.test", "/api/users")),
        "legacy"
    );
    assert_eq!(
        dispatcher.backend_for(&request_for("example.test", "/other")),
        "app"
    );
    // A query string is not part of the path, so it cannot change the route.
    assert_eq!(
        dispatcher.backend_for(&request_for("example.test", "/api?x=1")),
        "legacy"
    );
}

#[test]
fn a_route_narrows_an_existing_one_rather_than_widening_it() {
    // Two routes match `/api/x`; the more specific one decides. This is the
    // property that makes the table predictable rather than order-dependent.
    let mut config = config_with(
        &[
            ("app", unreachable_backend()),
            ("api", unreachable_backend()),
            ("admin_api", unreachable_backend()),
        ],
        "app",
    );
    config.server.routes = vec![
        RouteConfig {
            policy: RoutePolicy::All,
            path_prefix: Some("/api".to_string()),
            path_suffix: None,
            host: None,
            backend: Some("api".to_string()),
            redirect: None,
            root: None,
            directory_listing: None,
            rate_limit: None,
            strip_prefix: false,
        },
        RouteConfig {
            policy: RoutePolicy::All,
            path_prefix: Some("/".to_string()),
            path_suffix: None,
            host: Some("admin.test".to_string()),
            backend: Some("admin_api".to_string()),
            redirect: None,
            root: None,
            directory_listing: None,
            rate_limit: None,
            strip_prefix: false,
        },
    ];
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    assert_eq!(
        dispatcher.backend_for(&request_for("admin.test", "/api/x")),
        "admin_api"
    );
    assert_eq!(
        dispatcher.backend_for(&request_for("public.test", "/api/x")),
        "api"
    );
}

/// The two routing sources must give the same answer, including about a query string.
///
/// This is the assertion that makes `backend_for_target` a *reuse* of the route rule rather
/// than a second copy of it. `/api?x=1` is the case that matters: a path with its query left on
/// matches a `path_prefix` differently from one without, so a front-end that forgot to strip it
/// would route the same request differently depending on the protocol.
#[test]
fn the_cgi_and_parts_routing_agree_including_about_a_query() {
    let config = config_with(
        &[
            ("api", unreachable_backend()),
            ("app", unreachable_backend()),
            ("fallback", unreachable_backend()),
        ],
        "app",
    );
    let mut config = config;
    // Two routes, and the *default* is a third. That matters: several of the assertions below
    // compare against the default, so a test whose default was one of the routes would pass
    // even if a query-bearing path failed to match a route at all.
    config.server.default_backend = Some("fallback".to_string());
    config.server.routes = vec![
        RouteConfig {
            policy: RoutePolicy::All,
            host: None,
            path_prefix: Some("/api".to_string()),
            path_suffix: None,
            backend: Some("api".to_string()),
            redirect: None,
            root: None,
            directory_listing: None,
            rate_limit: None,
            strip_prefix: false,
        },
        // A *suffix* route, deliberately, because it is the one that makes the stripping
        // load-bearing: `/api` as a prefix still matches `/api?x=1` with the query left on,
        // whereas `/index.php?x=1` does not end with `.php`.
        RouteConfig {
            policy: RoutePolicy::All,
            host: None,
            path_prefix: None,
            path_suffix: Some(".php".to_string()),
            backend: Some("app".to_string()),
            redirect: None,
            root: None,
            directory_listing: None,
            rate_limit: None,
            strip_prefix: false,
        },
    ];
    let dispatcher = Dispatcher::from_config(&config, cgi::Routing::default()).unwrap();

    let fallback = config
        .server
        .default_backend
        .clone()
        .expect("the fixture states one");
    for (host, uri, expected) in [
        ("public.test", "/api", Some("api")),
        ("public.test", "/api/x", Some("api")),
        ("public.test", "/api?x=1&y=2", Some("api")),
        ("public.test", "/api/x?trace=1", Some("api")),
        ("public.test", "/api#frag", Some("api")),
        ("public.test", "/index.php", Some("app")),
        // The case a front-end that forwarded the query would get wrong: without stripping,
        // `.php` does not match and this falls through to the default.
        ("public.test", "/index.php?x=1", Some("app")),
        ("public.test", "/index.php?x=1#top", Some("app")),
        ("public.test", "/index.php#top", Some("app")),
        ("public.test", "/other", None),
        ("public.test", "/nothing/here", None),
    ] {
        let from_cgi = dispatcher.backend_for(&request_for(host, uri));
        // `parts.uri.path()` never carries a query, and a caller that passes a whole URI needs
        // the rule — so the front-end hands over a path and the helper strips one if a caller
        // forgot. Both sources therefore agree without the front-end knowing the rule.
        let path = uri.split(['?', '#']).next().unwrap_or(uri);
        let from_parts = dispatcher.backend_for_target(Some(host), path);

        let expected = expected.unwrap_or(fallback.as_str());
        assert_eq!(from_cgi, expected, "{uri} from a CGI client");
        assert_eq!(from_parts, expected, "{uri} from an HTTP client");
    }
}

#[test]
fn has_kind_answers_for_the_deployment_rather_than_a_route() {
    // The capability check `serve` makes. A deployment with no upstream must not be refused,
    // which is why this is not "does any route name one".
    use volucer_core::config::PairKind;

    // **`unreachable_backend()` is itself an `external`**, so this fixture has one — which is the
    // distinction the two methods exist for: `has_kind` answers "does a route for this kind
    // exist", `has_pair` answers "can it be switched".
    let plain = config_with(&[("app", unreachable_backend())], "app");
    let dispatcher = Dispatcher::from_config(&plain, cgi::Routing::default()).unwrap();
    assert!(dispatcher.has_kind(PairKind::External));
    assert!(
        !dispatcher.has_kind(PairKind::Upstream),
        "an external is not an upstream"
    );
    assert!(
        !dispatcher.has_pair(PairKind::External),
        "one `socket` is not a pair, so a switch has nothing to move"
    );

    let with_upstream = config_with(
        &[
            ("app", unreachable_backend()),
            ("node", unreachable_upstream()),
        ],
        "app",
    );
    let dispatcher = Dispatcher::from_config(&with_upstream, cgi::Routing::default()).unwrap();
    assert!(dispatcher.has_kind(PairKind::Upstream));
    assert!(
        dispatcher.has_kind(PairKind::External),
        "the fixture still has its external, and a route's existence does not turn on the \
             other kind"
    );
    assert!(
        !dispatcher.has_pair(PairKind::Upstream),
        "a single-origin upstream is a valid deployment a switch cannot touch"
    );
}
