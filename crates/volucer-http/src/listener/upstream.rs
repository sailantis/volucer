use super::*;

/// Send a request to an HTTP origin and turn its answer into this front-end's response.
///
/// **Nothing here blocks, and nothing is buffered that arrived unbuffered.** The body is a
/// [`Payload`] and is handed to the origin in whatever shape it arrived in: a `hyper` request's
/// `Incoming` is passed straight through, which is what makes a large upload, a streamed download
/// and an SSE feed work without a byte of either being held. The HTTP/3 front-end has already read
/// its body into memory (it must, to have a request at all), so its `Buffered` arm re-boxes bytes
/// it already owns. The CGI path buffers unconditionally by necessity, so the two must not share a
/// body type and do not.
///
/// The body cap is deliberately *not* applied here. An upstream is strictly more capable than worker
/// mode, and a reverse proxy silently imposing a limit its own client never set is a bug report
/// waiting; the limit to configure is the origin's. That is a real change in this server's exposure
/// and it is stated in the README beside the limit rather than only here — with one exception that
/// is stated where it happens: the HTTP/3 transport has no choice but to buffer, so its own
/// `max_body_bytes` does apply there, and `http3.rs` says so.
///
/// `strip_prefix` carries a route's rewritten target, or `None` when the client's path is forwarded
/// as asked. It is a parameter rather than resolved here because the route table is the caller's:
/// this function sees one backend and no routes, which is the same reason `backend` arrives by name.
#[allow(clippy::too_many_arguments)]
pub(super) async fn upstream(
    front_end: &Arc<FrontEnd>,
    backend: &str,
    parts: hyper::http::request::Parts,
    body: Payload,
    // The peer's address as an `IpAddr`, not the formatted string the CGI path wants: formatting
    // it and parsing it back was an allocation plus a parse per request for a value that is only
    // ever formatted into `X-Forwarded-For`.
    peer: Option<std::net::IpAddr>,
    cleartext: bool,
    is_grpc: bool,
    // The client's path and query, already parsed; `None` only when the request's URI had none, in
    // which case the origin-form target is `/`.
    original_path: Option<hyper::http::uri::PathAndQuery>,
    outbound_traceparent: Option<String>,
    strip_prefix: Option<String>,
    compression: &volucer_core::config::CompressionSetting,
    // The client's half of a protocol switch. `None` for every ordinary request, and the whole
    // function is written so that `None` is the uninteresting case.
    upgrade: Option<OnUpgrade>,
) -> Result<Response<ResponseBody>> {
    // The path the origin is asked for. A route with `strip_prefix` has already removed its own
    // prefix — see `prepare` — so this is the client's path or the rewritten one, never both. The
    // parse is of the *rewritten* string, because an origin receiving a malformed target is a
    // backend failure rather than a client's fault once we have edited it.
    let uri = match strip_prefix.as_deref() {
        // **A rewritten target is parsed**, because this server edited it: a malformed rewrite is a
        // backend failure rather than a client's fault.
        Some(target) => target.parse::<hyper::Uri>().map_err(|err| {
            HttpError::BadRequest(format!("the request path is not a URI: {err}"))
        })?,
        // **The client's own path is not re-parsed.** It is already a validated `PathAndQuery`, and
        // `Uri::from` moves it into an origin-form URI without the string scan `parse()` did on
        // every request. `/` when the request carried no path at all.
        None => hyper::Uri::from(
            original_path.unwrap_or_else(|| hyper::http::uri::PathAndQuery::from_static("/")),
        ),
    };

    // The listener carries the peer's *address* — an IP with no port, and the port of an incoming
    // connection is not part of what this header carries anyway. `None` on a unix socket, where
    // there is no client address to forward: an origin told `X-Forwarded-For: ` with an empty value
    // would resolve the client as the empty string, which is worse than being told nothing.
    // **Taken before the header map moves into the request**, because the answer may be compressed
    // and the choice of encoding is the client's. A `HeaderValue` clone rather than a `&str`,
    // because the map it borrows from is handed to the origin below: `HeaderValue` is refcounted, so
    // this is a pointer bump rather than the copy re-assembling a map around a string would be.
    let accept_encoding = parts.headers.get(hyper::header::ACCEPT_ENCODING).cloned();
    // How the client asked to switch, captured before `parts` moves: the response leg needs it to
    // decide whether the answer is a `101` (HTTP/1.1 upgrade) or a `200` (RFC 8441 extended CONNECT).
    let inbound_protocol = parts
        .extensions
        .get::<hyper::ext::Protocol>()
        .map(|protocol| protocol.as_str().to_string());
    let inbound_upgrade = volucer_upstream::requested_upgrade(&parts.headers).map(str::to_string);
    let inbound_h2_connect = inbound_protocol.is_some() && parts.method == hyper::Method::CONNECT;
    // **The header is set before `prepare_request` filters the map**, so the injection goes through
    // the same never-forwarded rule as everything else rather than around it: `traceparent` is not
    // on that list, and a value this server assembled cannot be one a client chose. Replacing rather
    // than appending is the same rule the CGI path follows — two `traceparent` entries would make an
    // origin's parent depend on which one it reads first.
    let mut request_headers = parts.headers;
    // **HTTP/2 and HTTP/3 carry the request's name in `:authority`, not as a `Host` header.**
    // `prepare_request` reads `Host` to build the origin's `Host` and `X-Forwarded-Host` (and
    // `preserve_host`), so without this an h2/h3 request reaches the origin with no name at all.
    // The CGI path synthesizes the same header; this is the other half of that rule.
    if !request_headers.contains_key(hyper::header::HOST) {
        if let Some(authority) = parts.uri.authority() {
            if let Ok(value) = hyper::header::HeaderValue::from_str(authority.as_str()) {
                request_headers.insert(hyper::header::HOST, value);
            }
        }
    }
    if let Some(traceparent) = &outbound_traceparent {
        if let Ok(value) = hyper::header::HeaderValue::from_str(traceparent) {
            request_headers.insert(volucer_observe::TRACEPARENT_HEADER, value);
        }
    }
    // The call plane's address and token, as **headers** rather than as CGI params — the same grant,
    // the same rule, reached by an origin that already speaks HTTP. One origin's application reading
    // `X-Volucer-Rpc` and a FastCGI application reading `VOLUCER_RPC` are then the same deployment
    // decision, and neither can be handed either one without the backend having granted something.
    //
    // **Both names are removed from what the client sent first**, unconditionally, and this is the
    // difference from the CGI path rather than a symmetry: a CGI variable is `VOLUCER_RPC` and a
    // client's header becomes `HTTP_VOLUCER_RPC`, so the namespaces cannot collide there. Here they
    // can — `prepare_request` forwards a client's `X-Volucer-Rpc-Token` verbatim — so an origin that
    // trusted the header would trust whatever a public caller sent. Stripped before the injection,
    // so what arrives is either this server's value or nothing at all.
    const RPC_ENDPOINT_HEADER: hyper::header::HeaderName =
        hyper::header::HeaderName::from_static("x-volucer-rpc");
    const RPC_TOKEN_HEADER: hyper::header::HeaderName =
        hyper::header::HeaderName::from_static("x-volucer-rpc-token");
    request_headers.remove(&RPC_ENDPOINT_HEADER);
    request_headers.remove(&RPC_TOKEN_HEADER);
    // Set before `prepare_request` filters the map, for the reason the traceparent above is.
    if let Some(params) = front_end.dispatcher.rpc_params_ref(backend) {
        for (value, name) in [
            (params.endpoint, &RPC_ENDPOINT_HEADER),
            (params.token, &RPC_TOKEN_HEADER),
        ] {
            if let Ok(value) = hyper::header::HeaderValue::from_str(value) {
                request_headers.insert(name, value);
            }
        }
    }
    let request = volucer_upstream::prepare_request(
        request_headers,
        parts.method,
        uri,
        // **Not `parts.version`, because `HTTP_3` is not a version this client can send.** The
        // request reached us over QUIC, but the hop to the origin is a different connection with
        // its own negotiated protocol, and `hyper-util`'s pooled client accepts only HTTP/1.0, 1.1
        // and 2 on it — an `HTTP_3` request is refused with `UserUnsupportedVersion` *before* a
        // connection is even dialled, which surfaced as a 502 "could not reach its origin" for
        // every HTTP/3 request to an `upstream` backend. See `upstream_version` for why the value
        // is not a protocol *preference*: that is `protocol = "h2c"` and ALPN, already applied.
        upstream_version(parts.version),
        // The *upstream* crate's body type, not `http_body_util::BodyExt::boxed`, which would give
        // `BoxBody<Bytes, hyper::Error>` — a different type from the one the dispatcher's client
        // accepts, and one that could not be `Sync` anyway. `Payload::into_upstream` is where the
        // two shapes meet, so this call site does not branch on the transport.
        body.into_upstream(front_end.limits.body_read_timeout),
        peer,
        cleartext,
        front_end.dispatcher.forwarded_for(),
        front_end.dispatcher.stripped_headers(backend),
    );
    // **The `Protocol` extension, when the request carries one.** It is how `hyper` marks an
    // extended `CONNECT` (RFC 8441): the client's pseudo-header says which protocol the tunnel
    // carries, and the origin has to see the same marker or it receives an ordinary `CONNECT` it
    // never asked for. `prepare_request` leaves the map empty because a request extension cannot be
    // derived from headers; this is the one place that can supply it.
    let mut request = request;
    if let Some(protocol) = parts.extensions.get::<hyper::ext::Protocol>() {
        request.extensions.insert(protocol.clone());
    }

    // A gRPC call, so a failure has to be reported the way gRPC reports one: HTTP 200 with a status
    // in the trailers, never an HTTP error status. See `grpc_failure`.
    //
    // **The one `is_grpc` on this path, and its answer is reused for the response leg.** It is a
    // `content-type` scan, and it was previously performed twice on this path — once in `prepare`
    // and once here — for the same request, which had not changed. `prepare_request` does not
    // alter `content-type`, so the answer `prepare` took still holds here; it is passed in rather
    // than recomputed.

    let answer = match front_end
        .dispatcher
        .dispatch_upstream(backend, request)
        .await
    {
        Ok(answer) => answer,
        Err(err) => {
            return Err(if is_grpc {
                grpc_failure(err)
            } else {
                map_server_error(err)
            })
        }
    };

    let answer = volucer_upstream::translate_response(answer);

    // **An origin's answer is buffered only when it declared its own length and that length fits the
    // deployment's budget.** Every other answer — a chunked export, an SSE feed, a 1 GB download —
    // is passed through untouched, because compressing it would mean holding it, which is the one
    // thing the streaming path exists to avoid.
    let mut answer = match crate::compress::compress_upstream(
        &crate::compress::Settings::from(compression),
        accept_encoding
            .as_ref()
            .and_then(|value| value.to_str().ok()),
        answer,
        front_end.limits.max_stream_bytes,
    )
    .await
    {
        Ok(answer) => answer,
        // The connection failed while a body whose length the origin had declared was being read.
        // `translate_response` has already decided 502 is the answer for an unusable origin, and
        // this is one: what it promised to send never arrived, so the client would otherwise be
        // handed a response whose `Content-Length` it cannot trust.
        Err(err) => return Err(HttpError::BadGateway(err.to_string())),
    };

    // **A granted protocol switch ends the request here.** The switch response has no body, so
    // building one would be a lie, and the two halves of the connection belong in the response
    // extensions rather than in a response type that cannot express them. `handle` takes the
    // `Tunnel` back out, spawns the splice and returns this same head.
    //
    // Two grants reach here: an HTTP/1.1 origin's `101` with `Upgrade`, and an HTTP/2 origin's
    // `200` to an extended `CONNECT` (which hyper exposes with an `OnUpgrade` like a `101`). The
    // response the *client* gets follows what the client asked for: `101` for an HTTP/1.1 upgrade,
    // `200` for an RFC 8441 extended `CONNECT`, whichever form the origin used.
    let granted_h2 = answer.status == hyper::StatusCode::OK
        && answer.extensions.get::<OnUpgrade>().is_some()
        && (inbound_h2_connect || inbound_upgrade.is_some());
    if answer.status == hyper::StatusCode::SWITCHING_PROTOCOLS || granted_h2 {
        let Some(origin) = answer.extensions.get::<OnUpgrade>().cloned() else {
            return Err(HttpError::BadGateway(
                "the origin answered 101 without completing an upgrade".to_string(),
            ));
        };
        let Some(client) = upgrade else {
            // A switch for a request that never asked to switch. The origin is confused, and the
            // client has no tunnel to receive.
            return Err(HttpError::BadGateway(
                "the origin granted a protocol switch the client did not request".to_string(),
            ));
        };
        let protocol = inbound_protocol
            .clone()
            .or_else(|| inbound_upgrade.clone())
            .or_else(|| {
                answer
                    .headers
                    .get(hyper::header::UPGRADE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_string());
        let host = answer
            .headers
            .get(hyper::header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        // `200` for an extended `CONNECT` inbound; `101` for an HTTP/1.1 upgrade. An HTTP/2
        // origin's answer carries neither `Connection` nor `Upgrade`, so the `101` form writes
        // them from the token; the `200` form strips them.
        let status = if inbound_h2_connect {
            answer.headers.remove(hyper::header::CONNECTION);
            answer.headers.remove(hyper::header::UPGRADE);
            hyper::StatusCode::OK
        } else {
            if let Ok(value) = hyper::header::HeaderValue::from_str(&protocol) {
                answer.headers.insert(hyper::header::UPGRADE, value);
            }
            answer.headers.insert(
                hyper::header::CONNECTION,
                hyper::header::HeaderValue::from_static("upgrade"),
            );
            hyper::StatusCode::SWITCHING_PROTOCOLS
        };
        let mut outgoing = Response::builder().status(status);
        if let Some(headers) = outgoing.headers_mut() {
            *headers = answer.headers;
        }
        // An empty body: the switch has no payload, and anything put here would be bytes the client
        // reads as the new protocol's first frames.
        let mut response = outgoing
            .body(body_of(Bytes::new()))
            .map_err(|err| HttpError::BadGateway(err.to_string()))?;
        response
            .extensions_mut()
            .insert(Tunnel::proxied(client, origin, host, protocol));
        return Ok(response);
    }

    let mut outgoing = Response::builder().status(answer.status);
    if let Some(headers) = outgoing.headers_mut() {
        *headers = answer.headers;
    }
    // `UnsyncBoxBody` is the reason this needs no conversion: an origin's body is exactly what the
    // response type is now.
    outgoing
        .body(answer.body)
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}

/// Which HTTP version to state when forwarding a request to an origin.
///
/// **The inbound version is not the outbound one.** Each hop negotiates its own protocol, and this
/// hop's client — `hyper-util`'s pooled `Client` — accepts only HTTP/1.0, HTTP/1.1 and HTTP/2. An
/// HTTP/3 request forwarded with its own version was refused with `UserUnsupportedVersion` *before*
/// a connection was dialled, which reached the client as a 502 naming a dead origin: every HTTP/3
/// request to an `upstream` backend failed, and the message blamed the origin rather than the proxy.
///
/// The rule is that only a version this client can *send* is carried through, and everything else
/// becomes HTTP/1.1:
///
/// - **HTTP/1.0 and HTTP/1.1 pass through unchanged.** Rewriting them would change what the
///   request means rather than how it is framed — `HTTP/1.0` in particular asks an origin for
///   connection-close semantics.
/// - **HTTP/2 and HTTP/3 become HTTP/1.1**, and this is deliberately *not* the place to express a
///   preference. How an origin is spoken to is `[backends.<n>].protocol = "h2c"` or the ALPN result
///   for an `https:` origin, and both are already decided by the connector before this value is
///   read: on an h2c or ALPN-`h2` connection `hyper-util` sends an HTTP/1.1-versioned request as
///   HTTP/2 anyway (measured — `an_h2c_origins_trailers_reach_an_http_3_client` asserts the origin
///   answers `HTTP/2.0` to a request stated as HTTP/1.1). Letting the inbound version choose would
///   make an origin's protocol depend on which transport a caller happened to use, which is the
///   coupling `OriginSpec::protocol` exists to avoid.
///
/// gRPC needs no special case here, and that is worth stating because it looks like it should.
/// gRPC's transport *is* HTTP/2, but it gets there through `protocol = "h2c"` or ALPN like any
/// other preference — a gRPC call to an origin that speaks only HTTP/1.1 is misconfigured, and
/// quietly upgrading the request version would hide the misconfiguration instead of surfacing it.
///
/// # The version is not what decides the hop's protocol, but it does decide the state machine
///
/// `client-legacy` reads `Connected::negotiated_h2()` to dispatch, so a connection that negotiated
/// `h2` speaks HTTP/2 whatever this value says. It also *rejects* the mismatch in one direction: an
/// `HTTP/2`-versioned request on an HTTP/1.1 connection is `UserUnsupportedVersion` rather than a
/// silent downgrade. That is why a protocol switch — which must reach the HTTP/1.1 state machine —
/// is always sent as `HTTP/1.1`, and why `UpstreamClient` gives it a client whose connections cannot
/// report `h2` at all. See `volucer_upstream::client::UpstreamClient`.
pub(super) fn upstream_version(inbound: hyper::Version) -> hyper::Version {
    match inbound {
        hyper::Version::HTTP_10 | hyper::Version::HTTP_11 => inbound,
        _ => hyper::Version::HTTP_11,
    }
}
