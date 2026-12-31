use super::*;

/// An HTTP status as the number a cache rule names.
///
/// A free function because it is used at four call sites and a `StatusCode` conversion written four times is four
/// chances to write `as_str().parse()` and pay for it.
pub(super) fn status_u16(response: &Response<ResponseBody>) -> u16 {
    response.status().as_u16()
}

/// The tail both dispatch paths share: diagnostics, gRPC, `X-Sendfile`, then the response.
///
/// A function rather than a block so the async and the streaming paths cannot drift: every rule
/// below — which failures are a `413` rather than a `502`, that a gRPC outcome travels in trailers,
/// that a named file is resolved and the produced body discarded — is one that used to be written
/// once and would now be written twice.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_response(
    response: volucer_fcgi::Response,
    is_grpc: bool,
    sendfile_front_end: &FrontEnd,
    statics: &static_files::StaticFiles,
    request_headers: &hyper::HeaderMap,
    static_method: &hyper::Method,
    static_path: &str,
    static_host: Option<&str>,
    site_compression: &volucer_core::config::CompressionSetting,
) -> Result<Response<ResponseBody>> {
    if !response.stderr.is_empty() {
        // Where a developer looks first when PHP complains, exactly as in the
        // FastCGI front-end.
        tracing::debug!(
            stderr = %String::from_utf8_lossy(&response.stderr).trim_end(),
            "backend wrote to STDERR"
        );
    }

    if is_grpc {
        return grpc_answer(response);
    }

    // **A backend that named a file instead of producing one**, checked before the body is turned
    // into a response: the header is stripped either way, and when it is honoured the body the
    // backend produced is discarded rather than sent. See `volucer_core::sendfile` for why the
    // allow-list is separate from the document root.
    //
    // One `stat` and no dispatch: the file layer answers from here, which is the whole of the
    // feature — a 1 GB download costs 64 KiB of memory rather than the whole file twice.
    if let Some((header, named)) = sendfile_header(&response.stdout) {
        let policy = sendfile_front_end.state().sendfile().cloned();
        match policy.as_ref().map(|policy| policy.resolve(&named)) {
            Some(Ok(resolved)) => {
                // The static layer is consulted even when the *site* turned it off: that setting
                // governs whether a request path is answered from disk, and this is an answer the
                // application already decided to give.
                let files = statics.clone();
                return static_files::sendfile(
                    static_files::Request {
                        method: static_method,
                        path: static_path,
                        headers: request_headers,
                        host: static_host,
                    },
                    &files,
                    resolved,
                )
                .await;
            }
            Some(Err(refusal)) => {
                // **The reason goes to the log and not to the client.** Whether a path exists, is a
                // directory, or is simply not in an allow-list are the same answer to whoever asked,
                // and the difference is only useful to somebody probing for shape.
                tracing::warn!(
                    header,
                    named = %named,
                    %refusal,
                    "a backend asked for a file that server.sendfile does not allow"
                );
                return Err(HttpError::Forbidden(
                    "the application asked for a file this server does not serve".to_string(),
                ));
            }
            None => {
                // The feature is off, so the header is refused rather than published: a filesystem
                // path in a client's address bar is a disclosure, and an application that believed
                // nginx in front would honour it would otherwise leak the path it meant to keep
                // internal.
                tracing::warn!(
                    header,
                    named = %named,
                    "a backend asked to send a file, but server.sendfile is not configured"
                );
                return Err(HttpError::Forbidden(
                    "the application asked for a file this server does not serve".to_string(),
                ));
            }
        }
    }

    from_cgi(response, site_compression, request_headers)
}

/// Turn a relayed backend response into an HTTP response whose body arrives as it is produced.
///
/// # Nothing here can be a sendfile or a gRPC reply, and that is enforced upstream
///
/// `Relay::admits` refuses a response that states a `Content-Length` (which a `X-Sendfile` answer
/// must, and does) or names a file at all, and refuses anything that is not 2xx (which a gRPC
/// failure never is). So by the time a response reaches this function it is a plain body to forward,
/// and this function does not have to re-ask.
///
/// # Why compression is not offered
///
/// Compression needs the whole body: `Content-Encoding` has to be chosen before the first byte, and
/// `Content-Length` is then whatever the compressed body measures. A relayed response exists
/// precisely because the whole body is not available, so the honest answer is the application's own
/// bytes with no `Content-Encoding` of ours. The trade is stated where the threshold is defined — see
/// [`volucer_core::config::ServerConfig::stream_threshold_bytes`].
pub(super) fn relayed_response(
    relayed: volucer_server::Relayed,
    compression: &volucer_core::config::CompressionSetting,
) -> Result<Response<ResponseBody>> {
    let (status, headers) = relayed.parse();
    let settings = crate::compress::Settings::from(compression);

    // The application's headers, as a builder sequence because repeats are meaningful: two
    // `Set-Cookie` headers are two cookies. `Content-Length` is kept when the application declared
    // one, so a measured response is relayed with the length it stated; `hyper` frames a body with
    // no declared length as chunked.
    let mut builder = Response::builder().status(status);
    let pairs: Vec<(HeaderName, HeaderValue)> = headers
        .iter()
        .filter_map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
            if is_hop_by_hop(name.as_str()) {
                return None;
            }
            let value = HeaderValue::from_bytes(value.as_bytes()).ok()?;
            Some((name, value))
        })
        .collect();
    for (name, value) in &pairs {
        builder = builder.header(name, value);
    }

    // **`Vary` is still owed to a cache** even though this response is not compressed: a later request
    // that did not send `Accept-Encoding` must not be answered from it. It is written only when the
    // deployment compresses at all, because a `Vary: Accept-Encoding` on a server that never varies
    // by it is a header that splits a cache for nothing.
    if settings.enabled {
        if let Some(vary) = crate::compress::vary_value(&pairs) {
            builder = builder.header(VARY, vary);
        }
    }

    let finished = relayed.finished_flag();
    builder
        .body(crate::relay_body::RelayBody::new(relayed.body, finished).boxed())
        .map_err(|err| HttpError::BadGateway(format!("the backend sent an unusable header: {err}")))
}

/// The `X-Sendfile`/`X-Accel-Redirect` a backend's response carries, if any.
///
/// Read from the raw `STDOUT` rather than from the parsed header list, because that list drops
/// hop-by-hop headers and `Content-Length` and is not available before `from_cgi` builds it. The
/// parse here is the same one `parse_response` does, so there is no second implementation of where
/// the header block ends.
///
/// Returns the header's own name so a log line can say which spelling was used — an application
/// migrating between servers needs to know which one it is relying on.
fn sendfile_header(stdout: &[u8]) -> Option<(&'static str, String)> {
    for line in stdout.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            continue;
        };
        let name = line[..colon].trim_ascii();
        let value = line[colon + 1..].trim_ascii();
        if !name.is_ascii() || !value.is_ascii() {
            continue;
        }
        for candidate in volucer_core::SENDFILE_HEADERS {
            if name.eq_ignore_ascii_case(candidate.as_bytes()) {
                return Some((candidate, String::from_utf8_lossy(value).trim().to_string()));
            }
        }
    }
    None
}

/// Turn a backend response into an HTTP response.
///
/// `Content-Length` is always set from the body that is actually sent, and an
/// application-supplied one is dropped. The two cannot both be right, and only
/// one of them can break framing: declaring more than is sent desynchronises the
/// connection, while declaring less is merely conservative. `HEAD` is handled by
/// `hyper`, which suppresses the body and keeps the length — which is exactly
/// what `HEAD` is for.
///
/// # One copy, not two
///
/// `Response::stdout` is an owned `Vec<u8>` that already holds a `Status:` block, the headers and
/// the body. This used to copy the body out of it — `let body = body.to_vec()` — which meant a 30 MiB
/// worker response existed twice at the moment it became an HTTP response. Instead the whole
/// `stdout` is moved into `Bytes` once, and the body is a **slice** of it: `Bytes::slice` is a
/// refcounted view, so the copy is gone and the response costs exactly what the backend allocated.
///
/// The header block stays alive inside that `Bytes` for as long as the body does, which is a few
/// hundred bytes — the trade is one `Vec` allocation's worth of retention against a full duplicate of
/// every response this server has ever answered.
pub fn from_cgi(
    response: volucer_fcgi::Response,
    compression: &volucer_core::config::CompressionSetting,
    request_headers: &hyper::header::HeaderMap,
) -> Result<Response<ResponseBody>> {
    let settings = crate::compress::Settings::from(compression);
    // **A `Bytes` view of the whole payload, moved rather than copied.** `Bytes::from(Vec)` takes
    // ownership and the body is then a refcounted slice of it, so a 30 MiB worker response is one
    // allocation rather than two. The header block stays alive inside that `Bytes` for as long as
    // the body does, which is a few hundred bytes of retention against a full duplicate.
    let stdout = Bytes::from(response.stdout);
    // One parse, not three: the header block is located once and the body is the tail after it.
    let (status, headers, body_slice) = volucer_fcgi::parse_response(&stdout);
    let body_offset = stdout.len() - body_slice.len();
    let body = stdout.slice(body_offset..);

    // The application's headers, kept as an **ordered list of pairs** because repeats are
    // meaningful: two `Set-Cookie` headers are two cookies, and folding them into one corrupts
    // both. A `HeaderMap` is used only for the *decision* below, where collapsing is what the
    // question needs; the response is built from this list.
    let mut outgoing: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            // An unusable header from the application used to panic, because
            // `Builder::header` panics on a name or value `hyper` rejects: the connection was
            // dropped with no response at all. Skipping is what a gateway should do ? the rest
            // of the response is still sendable.
            continue;
        };
        if is_hop_by_hop(name.as_str()) || name == CONTENT_LENGTH {
            continue;
        }
        let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        outgoing.push((name, value));
    }

    // Compression is decided from what the application sent, before `Body` is built: the
    // encoding, the length and `Vary` are header facts, and a body handed to `hyper` cannot be
    // replaced afterwards.
    //
    // **The view map is built only when compression can actually happen.** `compress` returns
    // `Unchanged` immediately when the feature is off or the body is under the threshold, but the
    // map was assembled before the call: a `HeaderMap::new()` plus a clone of every header, per
    // request, to be discarded. `static_files` and every `attach`/`worker` site with
    // `[server.compression] enabled = false` (the default) paid it for nothing.
    let original = body;
    let decision = if settings.enabled && original.len() >= settings.min_length {
        let view = {
            let mut map = hyper::header::HeaderMap::new();
            for (name, value) in &outgoing {
                map.append(name.clone(), value.clone());
            }
            map
        };
        let content_type = view
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        crate::compress::compress(
            &settings,
            request_headers,
            &view,
            content_type.as_deref(),
            original.clone(),
        )
    } else {
        crate::compress::Outcome::Unchanged
    };

    let body = match decision {
        crate::compress::Outcome::Compressed(compressed, encoding) => {
            // Read the application's `Vary` before touching the list: the combined value has to
            // include what it sent, or a cache keys on the encoding alone.
            let vary = crate::compress::vary_value(&outgoing);
            outgoing.retain(|(name, _)| *name != CONTENT_ENCODING);
            outgoing.push((
                CONTENT_ENCODING,
                HeaderValue::from_static(encoding.as_str()),
            ));
            if let Some(vary) = vary {
                outgoing.retain(|(name, _)| *name != VARY);
                outgoing.push((VARY, vary));
            }
            compressed
        }
        // The clone is only live on the path that keeps the original, so a pass-through costs
        // one `Bytes` refcount and no copy.
        crate::compress::Outcome::Unchanged => original,
    };

    // The length of the body that is actually sent. An application-supplied `Content-Length`
    // was dropped above: the two cannot both be right, and declaring more than is sent
    // desynchronises the connection while declaring less is merely conservative.
    outgoing.push((CONTENT_LENGTH, HeaderValue::from(body.len())));

    let mut builder = Response::builder().status(status);
    for (name, value) in outgoing {
        builder = builder.header(name, value);
    }

    builder
        .body(body_of(body))
        .map_err(|err| HttpError::BadGateway(format!("the backend sent an unusable header: {err}")))
}

/// A worker's answer to a gRPC call, put on the wire the way gRPC requires.
///
/// This is tier B's construction side, and it is the same job [`error_response`] does for a
/// *failure* this server produces: take what the application said and move the outcome into the
/// trailer section, where a gRPC client reads it. The difference is that this one carries the
/// application's bytes too — a successful call has a message.
///
/// The application expresses its outcome as two ordinary response headers, because the worker
/// protocol's `RESPONSE` head has nowhere else to put them; `volucer_upstream::grpc_reply` moves
/// them. Everything that can go wrong with that is explained there; what matters here is that the
/// application is never asked to know gRPC's wire format, only to name a status and a message.
///
/// **A refusal to even try.** The body has to be a `Vec` rather than the borrowed slice `from_cgi`
/// relays, because an HTTP/1.1 body with a trailer section is chunked and hyper needs it as frames;
/// and a gRPC message is small enough that the copy is not the interesting cost. A *streamed* gRPC
/// reply — a server-streaming method — does not come through here: it is relayed and handled by
/// [`grpc_stream_answer`], which shares the same header builder and appends the trailers.
fn grpc_answer(response: volucer_fcgi::Response) -> Result<Response<ResponseBody>> {
    let (status, headers, body) = response.parse();

    if status != 200 {
        // The application answered a gRPC call with a non-200 HTTP status. `grpc_reply` below forces
        // 200 and would therefore *hide* the application's own status line — so the one case where
        // the application said something this server cannot represent is reported rather than
        // silently rewritten. It is almost always a PHP error page, which is a bug in the
        // application, and a 200 with an `INTERNAL` status is the honest translation of it.
        tracing::warn!(
            status,
            "an application answered a gRPC call with an HTTP status other than 200; \
                      reporting it as INTERNAL in the trailers, because a gRPC client reads the \
                      outcome there and has no HTTP status to branch on"
        );
        return Err(grpc_refusal(
            volucer_upstream::GrpcStatus::Internal,
            format!(
                "the application answered a gRPC call with HTTP {status} rather than a gRPC status \
                 in the trailers"
            ),
        ));
    }

    let owned: Vec<(String, String)> = headers
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let (status, headers, body) = volucer_upstream::grpc_reply(owned, body.to_vec());

    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    builder.body(ResponseBody::new(body)).map_err(|err| {
        HttpError::BadGateway(format!("the application sent an unusable header: {err}"))
    })
}

/// A worker's streamed answer to a gRPC call: frames passed through, then the outcome trailers.
///
/// The application streams raw gRPC length-delimited messages as body chunks (the worker protocol's
/// `STREAMED` response) and states its status with the same `grpc-status`/`grpc-message` response
/// headers a unary reply uses. This path shares [`volucer_upstream::grpc_headers`] with
/// [`grpc_answer`], so both build the same head and trailer section; the body is a
/// [`GrpcStreamBody`](crate::relay_body::GrpcStreamBody) that appends the trailers after the last
/// chunk.
pub(super) fn grpc_stream_answer(
    relayed: volucer_server::Relayed,
) -> Result<Response<ResponseBody>> {
    let (status, owned) = {
        let (status, headers) = relayed.parse();
        let owned: Vec<(String, String)> = headers
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        (status, owned)
    };
    if status != 200 {
        tracing::warn!(
            status,
            "an application answered a streamed gRPC call with an HTTP status other than 200; \
             reporting it as INTERNAL in the trailers"
        );
        return Err(grpc_refusal(
            volucer_upstream::GrpcStatus::Internal,
            format!(
                "the application answered a gRPC call with HTTP {status} rather than a gRPC status \
                 in the trailers"
            ),
        ));
    }
    let (headers, trailers) = volucer_upstream::grpc_headers(owned);
    let finished = relayed.finished_flag();
    let body = crate::relay_body::GrpcStreamBody::new(relayed.body, finished, trailers);
    let mut builder = Response::builder().status(hyper::StatusCode::OK);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    builder.body(body.boxed()).map_err(|err| {
        HttpError::BadGateway(format!("the application sent an unusable header: {err}"))
    })
}
