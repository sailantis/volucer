use super::*;

#[test]
fn a_backend_timeout_is_a_504_and_an_unreachable_backend_a_502() {
    let timeout = ServerError::WorkerProtocol {
        backend: "app".to_string(),
        source: volucer_worker::WorkerError::Timeout(Duration::from_secs(30)),
    };
    assert_eq!(map_server_error(timeout).status(), 504);

    let unreachable = ServerError::Misconfigured {
        backend: "fpm".to_string(),
        reason: "cannot connect".to_string(),
    };
    assert_eq!(map_server_error(unreachable).status(), 502);

    let busy = ServerError::NoWorker {
        backend: "app".to_string(),
    };
    assert_eq!(map_server_error(busy).status(), 503);
}

/// A deployment with no backends is not "busy": it has nothing to be busy with, and saying
/// 503 would take a healthy node out of a load balancer's rotation because of a
/// configuration that will not change until somebody edits it.
#[test]
fn a_static_only_deployment_is_a_500_and_not_the_503_a_full_pool_gets() {
    let static_only = map_server_error(ServerError::NoBackend);
    assert_eq!(static_only.status(), 500);
    assert_eq!(static_only.reason(), "Internal Server Error");
    // The page must name the real cause rather than borrowing "too many connections" from
    // the capacity variant, which is what made this unreadable.
    assert!(
        static_only.to_string().contains("no backend is configured"),
        "{static_only}"
    );
    assert!(
        !static_only.to_string().contains("too many connections"),
        "{static_only}"
    );
}

#[test]
fn an_error_page_names_its_own_status() {
    // `None` for the front-end, which is the case a deployment with no `[server.error_pages]`
    // has — so this is the assertion that the plain page is unchanged by the feature.
    let response = error_response(&HttpError::BadGateway("worker died".to_string()), None);
    assert_eq!(response.status(), 502);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8"
    );
}

/// **A configured page replaces the body of its own status and nothing else.**
///
/// The property an operator is buying: their `502` page is what a client sees, with the status
/// preserved — a page that answered 200 would be an outage dressed as success — and a status they
/// wrote no page for still gets the plain text.
#[test]
fn a_configured_error_page_replaces_the_body_and_keeps_the_status() {
    let dir = std::env::temp_dir().join(format!(
        "volucer-error-page-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the fixture directory");
    let page = dir.join("502.html");
    std::fs::write(&page, "<h1>the application is down</h1>").expect("write the page");

    let response = error_response(
        &HttpError::BadGateway("worker died".to_string()),
        Some(&page),
    );
    assert_eq!(response.status(), 502, "the status must not change");
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/html; charset=utf-8",
        "an operator's page is HTML, and saying text/plain would make a browser show the markup"
    );
    assert_eq!(
        response.headers().get(hyper::header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store")),
        "a configured page is still an error a cache must not keep"
    );

    // **The renderer serves the page it is given, whatever the status.** Choosing *which* page
    // belongs to a status is `Reloaded::error_page`'s job — one lookup in one generation — and
    // duplicating it here would be a second place that could disagree. This asserts the split
    // rather than the lookup.
    let response = error_response(&HttpError::NotFound("/x".to_string()), Some(&page));
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/html; charset=utf-8",
        "the renderer does not second-guess the page it was handed"
    );

    // And with no page at all — the ordinary case — the plain text body is what is sent.
    let response = error_response(&HttpError::NotFound("/x".to_string()), None);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// **A page that cannot be read must not turn a 502 into a 500.**
///
/// The status is the answer and the body is decoration: a page deleted after `check` passed, or
/// one an operator pointed at a directory, has to fall back to the plain page rather than become
/// a second failure on the path that reports the first.
#[test]
fn an_unreadable_error_page_falls_back_to_the_plain_page() {
    let missing = std::env::temp_dir().join("volucer-no-such-error-page.html");
    let _ = std::fs::remove_file(&missing);
    let response = error_response(&HttpError::Overloaded, Some(&missing));
    assert_eq!(
        response.status(),
        503,
        "an unreadable page must not change the status the error means"
    );
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8",
    );

    // A directory is the second shape: it exists, so `metadata` succeeds, but reading it is not
    // a page. Refused by name rather than read.
    let dir = std::env::temp_dir().join(format!("volucer-error-dir-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let response = error_response(&HttpError::Overloaded, Some(&dir));
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8",
        "a directory is not a page"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// **The fallback keeps every header the status earned, not just the status.**
///
/// A `429` whose configured page is missing still owes the client a `Retry-After`: that header is
/// the *status's* meaning, not the body's. Rebuilding the answer from nothing — which is what the
/// fallback used to do — told the client to retry immediately against a bucket that was still
/// empty, and dropped the `no-store` that stops a cache serving the refusal to everybody else.
#[test]
fn a_missing_page_keeps_the_headers_the_status_carries() {
    let missing = std::env::temp_dir().join("volucer-no-such-429-page.html");
    let _ = std::fs::remove_file(&missing);
    let limited = HttpError::RateLimited {
        key: volucer_core::KeyMode::Ip,
        retry_after: std::time::Duration::from_secs(42),
    };

    let response = error_response(&limited, Some(&missing));
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.headers().get(hyper::header::RETRY_AFTER),
        Some(&HeaderValue::from_static("42")),
        "a 429 without `Retry-After` is a client that retries immediately, for ever"
    );
    assert_eq!(
        response.headers().get(hyper::header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store")),
        "a cacheable refusal would be served to every other client"
    );
    assert_eq!(
        response.headers().get(CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8",
        "the body still falls back to the plain page"
    );
}

#[test]
fn the_protocol_name_matches_the_cgi_spelling() {
    assert_eq!(protocol_name(hyper::Version::HTTP_10), "HTTP/1.0");
    assert_eq!(protocol_name(hyper::Version::HTTP_11), "HTTP/1.1");
    assert_eq!(protocol_name(hyper::Version::HTTP_2), "HTTP/2.0");
}

/// **A gRPC call that overran the body cap is `RESOURCE_EXHAUSTED`, not `INTERNAL`.**
///
/// The body-cap branch sits above the gRPC mapping in `map_backend_failure`, and it has to: a client
/// that sent too much is the only party who can act on it, and the gRPC spelling of "come back with
/// less" is `RESOURCE_EXHAUSTED` — the specification's *retryable* code, and the same one the rate
/// limiter already answers with.
///
/// Reading the cap through `grpc_failure` instead would produce `INTERNAL`, which tells a gRPC
/// client that the server failed and that retrying unchanged is futile. That is the wrong
/// instruction twice over: the fault is the client's and the remedy is a smaller body.
///
/// Asserted on the status, not on the presence of a `grpc-status` trailer, because both paths write
/// trailers — the difference is entirely the code inside.
#[test]
fn an_oversized_grpc_body_is_resource_exhausted_rather_than_internal() {
    let body_too_large = || ServerError::WorkerProtocol {
        backend: "app".to_string(),
        source: volucer_worker::WorkerError::BodyTooLarge { limit: 1024 },
    };

    let mapped = map_backend_failure(body_too_large(), true);
    match &mapped {
        HttpError::Grpc { status, .. } => assert_eq!(
            *status,
            volucer_upstream::GrpcStatus::ResourceExhausted,
            "a gRPC body over the cap must be RESOURCE_EXHAUSTED (retryable), not INTERNAL: \
                 {mapped}"
        ),
        other => {
            panic!("a gRPC failure must travel in trailers, not as an HTTP status: {other}")
        }
    }
    assert_eq!(
        mapped.status(),
        200,
        "gRPC failures are HTTP 200 with a status in the trailers: {mapped}"
    );

    // The HTTP half on the same failure: still a `413`, which is what a plain client can read.
    let http = map_backend_failure(body_too_large(), false);
    assert_eq!(http.status(), 413, "{http}");
}
