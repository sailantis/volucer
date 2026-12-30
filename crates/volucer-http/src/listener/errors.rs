use super::*;

/// A plain-text error page for a failure that never reached the application.
///
/// **Except for a gRPC call, whose failure must not be an error page at all.** A gRPC client reads the
/// outcome from the trailer section, so an HTML or plain-text body under a `502` is unreadable to it
/// — it reports "unexpected HTTP status" and the failure this server is trying to report is lost. So
/// the one case where the status is in the trailers produces a `200` with a trailer-carrying body,
/// and everything else produces the page it always did — unless the deployment wrote one for that
/// status.
///
/// **`front_end` is passed for the configured page**, and the reason it is not a parameter of its own
/// is that the page has to come from the *same* generation the request is being answered under. A
/// page read from a snapshot taken elsewhere would let a reload land between "which status" and
/// "which page", which is the two-answers-to-one-question shape the whole `Reloaded` design exists to
/// prevent.
pub(crate) fn error_response(
    err: &HttpError,
    page: Option<&std::path::Path>,
) -> Response<ResponseBody> {
    if let HttpError::Grpc { status, .. } = err {
        let (code, headers, body) = volucer_upstream::grpc_error(*status);
        let mut builder = Response::builder().status(code);
        for (name, value) in headers.iter() {
            builder = builder.header(name, value);
        }
        // The body yields no data frames and then the trailers — which is why it has to be boxed as
        // an `UnsyncBoxBody` like every other response body here rather than assembled from bytes.
        return builder
            .body(ResponseBody::new(body))
            .expect("a trailer-carrying gRPC failure is a valid response");
    }

    let status = err.status();
    // A page the deployment wrote for this status, when there is one and it can be read. **Read
    // through the same function the static layer's substitution uses**, so a page is typed, capped
    // and reported identically whichever layer decided to send it.
    if let Some(page) = page {
        return replace_body(plain_error_page(status, Some(err)), page);
    }

    plain_error_page(status, Some(err))
}

/// The body this server has always sent for a failure, with no page configured.
///
/// `no-store`, for the same reason RoadRunner sets it: a 429 is the one response a cache must never
/// keep, and a shared proxy that stored it would serve the refusal to every other client of the same
/// URL — one caller's limit turned into an outage. A 404 earns it for the mirror-image reason: a
/// heuristically cacheable miss keeps missing after the file is deployed.
///
/// `err` is `None` when the answer was an error *page* that could not be read, which is the one case
/// the reason is not available: the status is still the answer, and inventing a sentence for it
/// would be reporting a failure that did not happen.
fn plain_error_page(status: u16, err: Option<&HttpError>) -> Response<ResponseBody> {
    let body = match err {
        Some(err) => format!("{err}\n"),
        None => format!("{} {}\n", status, crate::error::reason_phrase(status)),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header(CONTENT_LENGTH, body.len());
    // `Retry-After` in whole seconds, which is the only form RFC 9110 §10.2.3 defines for a delay.
    // Carried from the limiter's own arithmetic so the number the client is told is the number the
    // bucket will honour.
    if let Some(HttpError::RateLimited { retry_after, .. }) = err {
        builder = builder.header(hyper::header::RETRY_AFTER, retry_after.as_secs().max(1));
    }
    if let Some(HttpError::Unauthorized { challenge }) = err {
        // An empty challenge is a bare 401 — a `[forward_auth]` service that sent no
        // `WWW-Authenticate` — and an empty header would be worse than none.
        if !challenge.is_empty() {
            builder = builder.header(hyper::header::WWW_AUTHENTICATE, challenge);
        }
    }
    builder
        .body(body_of(Bytes::from(body)))
        .expect("a plain-text error page is a valid response")
}

/// The response header a page's own extension implies.
///
/// A configured page is chosen by status, not by media type, so the extension is the only signal
/// there is — and it is a better one than a second configuration key would be, because the file an
/// operator wrote already says what it is. An extension with no entry keeps the HTML default, which
/// is what every page written before this was typed by extension got.
fn page_content_type(page: &std::path::Path) -> &'static str {
    volucer_core::config::error_page_content_type(page)
}

/// A page the deployment wrote for an error status, read from disk.
///
/// **Read per response rather than cached**, which is the honest trade for a page that is served when
/// something is already wrong: an operator fixes a broken 502 page and the next request uses it. The
/// cost is one `open`+`read` per error response, and an error response is by definition not the
/// common path. Caching it would need invalidation on `SIGHUP` *and* on a file edit, and getting that
/// wrong means the page an operator is looking at is not the one being served.
///
/// A cap on the size, because this body is read into memory and an operator could point the key at a
/// 2 GiB file by mistake. The limit is the same one the request body uses, so a page is bounded by
/// something a deployment already knows.
fn read_error_page(page: &std::path::Path) -> std::io::Result<Bytes> {
    let meta = std::fs::metadata(page)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > volucer_core::config::DEFAULT_MAX_BODY_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} bytes is larger than the {} byte limit an error page may have",
                meta.len(),
                volucer_core::config::DEFAULT_MAX_BODY_BYTES
            ),
        ));
    }
    std::fs::read(page).map(Bytes::from)
}

/// Replace a bodiless error answer with the page the deployment configured for its status.
///
/// The static layer answers a missing file with a status and no body, which is right for the layer
/// and wrong for the deployment: an operator who wrote `"404" = "pages/404.html"` expects it on the
/// request that actually 404s, and that is a file that is not there.
///
/// **Only for `404` and `403`**, which are the two the static layer produces, and only when it
/// produced no body. A rule that rewrote any error response would also rewrite a range refusal's
/// `416` or a byte-range answer's headers, and those carry meaning the page would erase.
///
/// The table is the *requesting site's*, already merged and expanded by the generation being served,
/// so two brands sharing one server send two different pages — see [`Reloaded::error_page`].
pub(super) fn with_error_page(
    response: Response<ResponseBody>,
    pages: &BTreeMap<u16, std::path::PathBuf>,
) -> Response<ResponseBody> {
    let status = response.status().as_u16();
    if !matches!(status, 403 | 404) {
        return response;
    }
    let Some(page) = pages.get(&status) else {
        return response;
    };
    replace_body(response, page)
}

/// Swap a bodiless error answer for the page's bytes, keeping the status.
///
/// Shared by the two substitution sites — the static layer's answer above, and the renderer for the
/// errors this server raises — so a page is read, typed and logged by one implementation. A page
/// that cannot be read is **reported and then ignored**: the status is the answer and the body is
/// decoration, so an operator who deleted a page must not turn a 404 into a 500.
fn replace_body(
    response: Response<ResponseBody>,
    page: &std::path::Path,
) -> Response<ResponseBody> {
    match read_error_page(page) {
        Ok(body) => {
            let (mut parts, _) = response.into_parts();
            parts.headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static(page_content_type(page)),
            );
            parts.headers.insert(
                hyper::header::CONTENT_LENGTH,
                HeaderValue::from_str(&body.len().to_string())
                    .expect("a length is a valid header value"),
            );
            Response::from_parts(parts, body_of(body))
        }
        Err(err) => {
            // **The answer keeps everything the replacement was going to erase.** `no-store`, and a
            // `Retry-After` for the 429 whose page this was, are already on the response and belong
            // to the *status*, not to the body — rebuilding a plain page from nothing would drop
            // them and turn a rate limit into a response a client retries immediately.
            let (mut parts, _) = response.into_parts();
            tracing::warn!(
                status = parts.status.as_u16(),
                page = %page.display(),
                %err,
                "an error page could not be read; the plain-text page is sent instead"
            );
            let body = format!(
                "{} {}\n",
                parts.status.as_u16(),
                crate::error::reason_phrase(parts.status.as_u16())
            );
            parts.headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            parts.headers.insert(
                hyper::header::CONTENT_LENGTH,
                HeaderValue::from_str(&body.len().to_string())
                    .expect("a length is a valid header value"),
            );
            Response::from_parts(parts, body_of(Bytes::from(body)))
        }
    }
}

/// Which HTTP status a dispatch failure deserves.
///
/// The distinction a gateway exists to make: a backend that is unreachable is a
/// 502, one that is reachable but silent is a 504, and one that has no capacity
/// is a 503. Collapsing them into one status throws away the only information
/// the operator gets.
///
/// A deployment with no backends at all is the exception, and it is checked first: it has no
/// capacity *to be* exhausted, and answering 503 would tell a load balancer to take a healthy
/// node out of rotation. It maps to a 500 through [`HttpError::NoBackend`].
/// Map a backend failure to the status the client is owed.
///
/// Protocol first, then component, and the order is the point: for a gRPC call the failure is a
/// status in the trailers rather than a `502`, so the protocol decides before the component does.
/// The one exception is a client that overran `max_body_bytes`, which is checked first and mapped
/// per protocol — see the note in the body.
pub(super) fn map_backend_failure(err: ServerError, is_grpc: bool) -> HttpError {
    // **A client that sent too much is told so, on either protocol, and before the protocol's own
    // mapping.** It is not the origin's failure and not a gateway's: the client exceeded
    // `max_body_bytes` and is the only party who can act on it. For gRPC that makes
    // `RESOURCE_EXHAUSTED` the right code — the specification's *retryable* "come back with less",
    // which is the same instruction the HTTP side's `413` carries, and the same code the rate
    // limiter already answers with. Mapping it through `grpc_failure` would produce `INTERNAL`,
    // which tells a gRPC client its own oversized upload was the server's fault and that retrying
    // unchanged is futile.
    if let ServerError::WorkerProtocol {
        source: volucer_worker::WorkerError::BodyTooLarge { limit },
        ..
    } = &err
    {
        let limit = *limit;
        if is_grpc {
            return HttpError::Grpc {
                status: volucer_upstream::GrpcStatus::ResourceExhausted,
                reason: format!("the request body exceeded max_body_bytes ({limit})"),
            };
        }
        return HttpError::BodyTooLarge { limit };
    }
    if is_grpc {
        return grpc_failure(err);
    }
    map_server_error(err)
}

pub(super) fn map_server_error(err: ServerError) -> HttpError {
    if matches!(err, ServerError::NoBackend) {
        HttpError::NoBackend(err.to_string())
    } else if err.is_timeout() {
        HttpError::GatewayTimeout(err.to_string())
    } else if err.is_busy() {
        HttpError::Overloaded
    } else {
        HttpError::BadGateway(err.to_string())
    }
}

/// A failed gRPC call, mapped to the status a gRPC client can actually read.
///
/// The mapping is a *refusal* rather than a translation, and that is the whole point: a gRPC client
/// reads the outcome from the trailer section, so every one of `map_server_error`'s statuses —
/// 502, 503, 504 — is unreadable to it. It would report "unexpected HTTP status 502" and the
/// operator would have no way to tell a dead origin from a slow one. So the status travels where the
/// client looks for it, and the HTTP status is a plain 200.
///
/// **A proxy can only determine a few of the sixteen codes**, which is why [`GrpcStatus`] has the
/// variants it has and no more:
///
/// - An origin that could not be **reached**, and one that was reached but did not answer in time,
///   are both [`GrpcStatus::Unavailable`]. That is the code the specification defines as *transient*
///   and the one a client is permitted to retry, and it is the honest answer: the call did not fail,
///   the transport did. `DEADLINE_EXCEEDED` would be wrong — that code is reserved for a deadline the
///   *caller* set, and this server imposes none on an upstream of its own.
/// - A full pool is also `UNAVAILABLE`, for the same reason: transient, and a retry is the correct
///   response. `RESOURCE_EXHAUSTED` is the other candidate and is wrong, because that code is about
///   the *caller's* quota.
/// - A route that reaches no HTTP origin at all — a gRPC client sent to a `worker` or CGI backend —
///   is [`GrpcStatus::Unimplemented`], which is what a gRPC client expects from a server that does
///   not serve the method it asked for. Not transient, so a client does not retry it.
/// - Anything else is [`GrpcStatus::Internal`]: the origin answered and the answer was the problem,
///   so a retry would get the same thing.
///
/// The distinction is deliberately *not* the 502/504 one. That split exists to tell an operator which
/// component to look at; this one exists to tell a client whether retrying can help.
pub(super) fn grpc_failure(err: ServerError) -> HttpError {
    let status = match &err {
        // A route with no HTTP path at all — a gRPC client hitting a `worker` or CGI backend. That is
        // literally what gRPC's `UNIMPLEMENTED` means: this server does not implement the service
        // asked for. It is the code a client expects from a server that does not serve a method, and
        // it is *not* transient, so a client does not retry it.
        ServerError::WrongProtocol { .. } => volucer_upstream::GrpcStatus::Unimplemented,
        // Transient failures, and the three the specification gives a client permission to retry.
        _ if err.is_timeout() || err.is_busy() || err.is_unreachable_upstream() => {
            volucer_upstream::GrpcStatus::Unavailable
        }
        // The origin answered, and the answer was the problem.
        _ => volucer_upstream::GrpcStatus::Internal,
    };
    grpc_refusal(status, map_server_error(err).to_string())
}

/// A gRPC call this server refused, as the client has to be told about it.
///
/// One constructor for both refusals, so the log line cannot disagree with the wire: the status is
/// what the client reads and the reason is what the operator reads, and they are written together
/// here or not at all.
///
/// `reason` names what happened in the deployment's vocabulary. It deliberately does **not** reach
/// the wire — `grpc-message` carries [`GrpcStatus::message`], which is a fixed sentence a client
/// could act on. The reason's home is the log, which is the one place a full explanation survives.
pub(super) fn grpc_refusal(status: volucer_upstream::GrpcStatus, reason: String) -> HttpError {
    tracing::warn!(status = status.name(), %reason, "a gRPC call was refused");
    HttpError::Grpc { status, reason }
}

/// A CGI-environment failure, in HTTP terms.
pub(super) fn map_cgi_error(err: volucer_fcgi::FcgiError) -> HttpError {
    match err {
        volucer_fcgi::FcgiError::BadRequest(reason) => HttpError::BadRequest(reason),
        other => HttpError::BadGateway(other.to_string()),
    }
}
