//! A minimal FastCGI *server*, for talking to nginx.
//!
//! The codec in `volucer-fcgi` is symmetric, so this reuses the same records
//! and helpers the client uses. What is new here is the request lifecycle from
//! the server's side: reading `PARAMS` and `STDIN` until their terminators,
//! ignoring `ABORT_REQUEST`, and writing `STDOUT`, `STDERR` and `END_REQUEST`.
//!
//! Two properties are deliberate:
//!
//! - **Nothing is parsed that can be relayed.** A request becomes a
//!   `volucer_fcgi::Request` (already-decoded name-value pairs plus a body)
//!   and a response goes back as `STDOUT` bytes, so the front controller's
//!   headers are never re-serialised.
//! - **`STDERR` is forwarded rather than logged away.** nginx shows it in the
//!   error log, which is where a developer looks first when PHP complains.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use volucer_fcgi::{
    message::{BeginRequest, EndRequest},
    nvpair,
    protocol::{ProtocolStatus, RecordType},
    record, Request, Response,
};

use crate::error::{Result, ServerError};
use volucer_core::ResponseHeaders;

/// Cap on the decoded `PARAMS` of one FastCGI request, independent of `max_body_bytes`.
const MAX_PARAMS_BYTES: usize = 1024 * 1024;

/// What the front-end learned about a request.
#[derive(Debug, Clone)]
pub struct IncomingRequest {
    /// The request id the client used; every reply must carry the same one.
    pub request_id: u16,
    /// The CGI environment, verbatim from `PARAMS`.
    pub params: Vec<(Vec<u8>, Vec<u8>)>,
    /// The request body, verbatim from `STDIN`.
    pub body: Vec<u8>,
    /// Whether the client asked for keep-alive.
    pub keep_conn: bool,
    /// Whether the client aborted the request in flight.
    pub aborted: bool,
    /// Always `None`: a FastCGI exchange has no upgraded socket behind it.
    ///
    /// The field exists so that [`IncomingRequest::into_backend_request`] can carry it rather than
    /// hard-code the absence. A WebSocket endpoint names a `worker` or `attach` backend — the
    /// configuration refuses the others by name — so this is a statement of that rule in the type
    /// rather than a value any caller sets.
    pub websocket: Option<volucer_fcgi::WebSocketEvent>,
}

impl IncomingRequest {
    /// Look up a `PARAMS` value by name.
    ///
    /// Names are compared exactly, because that is how they arrive on the wire.
    pub fn param(&self, name: &str) -> Option<&[u8]> {
        self.params
            .iter()
            .find(|(key, _)| key.as_slice() == name.as_bytes())
            .map(|(_, value)| value.as_slice())
    }

    /// A `PARAMS` value as a lossy UTF-8 string.
    pub fn param_str(&self, name: &str) -> Option<String> {
        self.param(name)
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }

    /// Convert into what a backend client expects.
    ///
    /// The event is carried over rather than dropped: although a FastCGI connection has no socket
    /// behind it to report an event about, a translation that silently discarded the field is the
    /// same class of bug this field was added to fix — one place that forgets, and no test that says
    /// so.
    pub fn into_backend_request(self) -> Request {
        Request {
            params: self.params,
            body: self.body,
            keep_conn: self.keep_conn,
            websocket: self.websocket,
        }
    }
}

/// How a connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionOutcome {
    /// The peer closed cleanly between requests.
    Closed,
    /// The peer asked to keep the connection open and may send another request.
    KeepAlive,
    /// The peer aborted the request in flight.
    Aborted,
}

/// What arrived on a connection.
#[derive(Debug, Clone)]
pub enum NextRequest {
    /// A real request to serve.
    Request(IncomingRequest),
    /// A `GET_VALUES` probe. nginx uses it to decide whether this server is
    /// usable, so answering it keeps volucer in rotation instead of marked
    /// down.
    GetValues(Vec<(Vec<u8>, Vec<u8>)>),
}

/// Read one request, or a management probe, from a connection.
///
/// Returns `Ok(None)` for a clean end of stream, which is how nginx closes an
/// idle keep-alive connection.
///
/// **`max_body_bytes` is a parameter rather than a constant because it is configuration**, and
/// because there is no second place to apply it: the body arrives as a sequence of `STDIN`
/// records that are only complete once their terminator is, so anything buffering the request has
/// to bound it as the records arrive. That is the same rule the HTTP front-end follows in
/// `read_body`, and the two must agree — a limit that only one protocol enforced would be a key
/// that reads as a setting and is not one.
///
/// An oversized body is [`ServerError::BodyTooLarge`], not a protocol error: the request was
/// well-formed and refused, and the caller has to tell that apart to answer `413` rather than
/// `502`.
pub fn read_next<R: Read>(reader: &mut R, max_body: usize) -> Result<Option<NextRequest>> {
    let begin = loop {
        let Some(record) = record::read_record(reader)? else {
            return Ok(None);
        };
        match record.record_type() {
            RecordType::BeginRequest => break record,
            RecordType::GetValues => {
                let names = nvpair::decode_pairs(&record.content).map_err(|source| {
                    ServerError::BadProtocol {
                        reason: format!("malformed GET_VALUES: {source}"),
                    }
                })?;
                return Ok(Some(NextRequest::GetValues(names)));
            }
            // Anything else before a BEGIN_REQUEST is unexpected, but skipping is
            // kinder than tearing the connection down.
            other => {
                tracing::debug!(record = ?other, "ignoring a record before BEGIN_REQUEST");
                continue;
            }
        }
    };

    let begin_request =
        BeginRequest::decode(&begin.content).map_err(|source| ServerError::BadProtocol {
            reason: format!("malformed BEGIN_REQUEST: {source}"),
        })?;
    let request_id = begin.header.request_id;

    let mut params = Vec::new();
    let mut params_bytes = 0usize;
    let mut body = Vec::new();

    loop {
        let Some(record) = record::read_record(reader)? else {
            return Err(ServerError::BadProtocol {
                reason: "the connection closed mid-request".to_string(),
            });
        };

        if record.header.request_id != request_id {
            return Err(ServerError::BadProtocol {
                reason: format!(
                    "record for request {} arrived during request {request_id}; multiplexing is \
                     not supported",
                    record.header.request_id
                ),
            });
        }
        match record.record_type() {
            RecordType::Params => {
                if record.content.is_empty() {
                    continue;
                }
                let total = params_bytes.saturating_add(record.content.len());
                if total > MAX_PARAMS_BYTES {
                    return Err(ServerError::BadProtocol {
                        reason: format!(
                            "PARAMS exceeded the {MAX_PARAMS_BYTES} byte limit for one request"
                        ),
                    });
                }
                params_bytes = total;
                params.extend(nvpair::decode_pairs(&record.content).map_err(|source| {
                    ServerError::BadProtocol {
                        reason: format!("malformed PARAMS: {source}"),
                    }
                })?);
            }
            RecordType::Stdin => {
                if record.content.is_empty() {
                    // The zero-length record terminates the body, which with the
                    // params terminator already seen ends the request.
                    break;
                }
                // **Checked before the extend, not after.** Checking afterwards would let one
                // record over the limit be buffered and then refused, so the memory a client can
                // make this process hold is `max_body_bytes` plus one record (64 KiB) rather than
                // `max_body_bytes`. The same ordering rule applies to the counter-refusal in
                // `volucer-metrics`: a limit enforced after the work it exists to prevent is not a
                // limit.
                let total = body.len().saturating_add(record.content.len());
                if total > max_body {
                    return Err(ServerError::BodyTooLarge { limit: max_body });
                }
                body.extend_from_slice(&record.content);
            }
            RecordType::AbortRequest => {
                // There is no partial response to abandon, so an abort is simply
                // a request that will not be served.
                return Ok(Some(NextRequest::Request(IncomingRequest {
                    request_id,
                    params,
                    body,
                    keep_conn: false,
                    aborted: true,
                    websocket: None,
                })));
            }
            other => {
                tracing::debug!(record = ?other, "ignoring an unexpected record");
                continue;
            }
        }
    }

    let _ = begin_request.role;
    Ok(Some(NextRequest::Request(IncomingRequest {
        request_id,
        params,
        body,
        keep_conn: begin_request.keep_conn,
        aborted: false,
        websocket: None,
    })))
}

/// Read one request, treating a management probe as an error.
///
/// Kept for callers that only serve requests; the listener uses [`read_next`] so
/// it can answer probes.
///
/// Carries the limit through for the same reason [`read_next`] takes it: a caller reading a
/// request has to have an answer for how large one may be, and defaulting here would put a
/// second, invisible limit in the codebase.
pub fn read_request<R: Read>(reader: &mut R, max_body: usize) -> Result<Option<IncomingRequest>> {
    match read_next(reader, max_body)? {
        None => Ok(None),
        Some(NextRequest::Request(request)) => Ok(Some(request)),
        Some(NextRequest::GetValues(_)) => Err(ServerError::UnsupportedManagementRecord),
    }
}

/// Write a backend response back to the FastCGI client.
///
/// `stdout` is relayed verbatim: it is already `Status:`-header + headers +
/// body, which is exactly what the client expects.
pub fn write_response<W: Write>(
    writer: &mut W,
    request_id: u16,
    stdout: &[u8],
    stderr: &[u8],
    keep_conn: bool,
) -> Result<()> {
    // Built into this thread's scratch buffer and written once, rather than record field by
    // record field. The listener's socket is deliberately unbuffered for writes (`get_mut()`
    // past the read buffer), so without this a response with no `STDERR` costs five `write(2)`s
    // — STDOUT's header, its payload, END_REQUEST's header, its payload, and the flush.
    //
    // The bytes are identical either way: `append_records` is the tested twin of
    // `write_records` (`append_and_write_produce_the_same_bytes`), and the END_REQUEST pair
    // below is the same header-then-payload with the same 8-byte content and so the same zero
    // padding.
    let end = EndRequest::complete();

    write_assembled(writer, |out| {
        record::append_records(out, RecordType::Stdout, request_id, stdout, true);
        if !stderr.is_empty() {
            record::append_records(out, RecordType::Stderr, request_id, stderr, true);
        }
        // The application status is 0 because the backend already reported any
        // application-level outcome inside its response; the client sees that as the
        // `Status:` line.
        out.extend_from_slice(&record::Header::new(RecordType::EndRequest, request_id, 8).encode());
        out.extend_from_slice(&end.encode());
    })?;

    let _ = keep_conn;
    Ok(())
}

/// Write a relayed backend response back to the FastCGI client, as it arrives.
///
/// # Why this can relay when the HTTP path has to re-frame
///
/// FastCGI and FastCGI are the same protocol, so there is nothing to translate: the header block is
/// one `STDOUT` record group, and every body chunk is one more. The response is *already* a stream of
/// records on the wire between the backend and here, and this is the same stream on the wire between
/// here and nginx. That is why the front-end behind a reverse proxy gets streaming for free with a
/// threshold, while the HTTP listener has to choose a framing.
///
/// # The truncation is not hidden
///
/// If the backend stopped before `END_REQUEST`, the client is left with a response whose last record
/// is not followed by one — and then the connection closes without an `END_REQUEST`, which is exactly
/// how FastCGI says "this response is incomplete". Inventing a clean end would be the one thing that
/// makes a truncated download indistinguishable from a complete one.
///
/// Returns the status the application sent and the number of body bytes relayed.
pub fn write_relayed<W: Write>(
    writer: &mut W,
    request_id: u16,
    relayed: &mut crate::relay::Relayed,
) -> Result<(u16, u64)> {
    let (status, _) = relayed.parse();

    // **The head goes out immediately.** That is the whole point of relaying: a client sees the
    // status line and the headers before the application has finished producing the body, which is
    // what makes progress visible for a long download.
    record::write_records(writer, RecordType::Stdout, request_id, &relayed.head, false)?;
    writer.flush()?;

    let mut body_bytes = 0u64;
    // One record at a time, flushed as it goes. `write_records` splits at the 64 KiB boundary, which
    // a chunk never exceeds; the flush is what stops a chunk sitting in a buffer until the next one,
    // and for a streamed response that delay is the whole latency of the next chunk.
    while let Some(chunk) = relayed.body.blocking_recv() {
        body_bytes += chunk.len() as u64;
        record::write_records(writer, RecordType::Stdout, request_id, &chunk, false)?;
        writer.flush()?;
    }

    let stderr = relayed.stderr();
    if !stderr.is_empty() {
        record::write_records(writer, RecordType::Stderr, request_id, &stderr, true)?;
    }

    if relayed.finished() {
        // The terminator and `END_REQUEST`, written in one go so the client sees a complete response
        // exactly as it would from a buffered one.
        let end = volucer_fcgi::EndRequest::complete();
        write_assembled(writer, |out| {
            record::append_records(out, RecordType::Stdout, request_id, &[], true);
            out.extend_from_slice(
                &record::Header::new(RecordType::EndRequest, request_id, 8).encode(),
            );
            out.extend_from_slice(&end.encode());
        })?;
    } else {
        // **Deliberately no terminator and no `END_REQUEST`.** The response is incomplete, and
        // FastCGI's own way of saying so is to stop mid-stream; a client that sees a zero-length
        // `STDOUT` followed by an `END_REQUEST` would believe it had received the whole thing.
        writer.flush()?;
    }

    Ok((status, body_bytes))
}

/// Build a whole response in a reused per-thread buffer and write it once.
///
/// Every response writer goes through this, because the listener's socket is deliberately
/// unbuffered for writes: it is a `BufReader` whose writes go through `get_mut()`, so each
/// individual `write_all` on it is its own `write(2)`, and on a socket with `TCP_NODELAY`
/// set each is its own segment too. Writing a response record field by record field cost
/// five syscalls; assembling it costs one.
///
/// **The buffer is per thread, not shared.** It never outlives the closure — nothing is
/// returned from it — so no concurrent writer can observe another's bytes, and there is no
/// lock anywhere on the response path. A `BufWriter` around the socket would have been the
/// other option and is the one `volucer-fcgi`'s client takes; here the response has a known
/// end, so assembling it whole is simpler than reasoning about where a flush must happen.
///
/// It is reused rather than allocated per response because a response is body-sized: a 12 KB
/// page would otherwise be a 12 KB allocation on every request, which is the cost this is
/// meant to avoid.
fn write_assembled<W, F>(writer: &mut W, build: F) -> Result<()>
where
    W: Write,
    F: FnOnce(&mut Vec<u8>),
{
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }

    BUFFER.with(|buffer| {
        let mut out = buffer.borrow_mut();
        out.clear();
        build(&mut out);
        writer.write_all(&out)?;
        // One flush: a `BufWriter` puts its buffer on the wire, an unwrapped socket has
        // nothing to flush. `write_frame`/`write_records` flush for the same reason.
        writer.flush()?;
        Ok::<(), ServerError>(())
    })?;
    Ok(())
}

/// Write an error that happened before the backend produced a response.
///
/// nginx surfaces this as a 502, which is the correct outcome: the gateway is
/// what failed. **Except for a body that was too large**, which is a 413 — the reason decides the
/// status line, because the `Status:` line is how this front-end says anything to the client and
/// blaming the gateway for a limit the client exceeded would send an operator to look at PHP.
///
/// A **rate-limited** refusal also carries a `Retry-After`, which no other kind can: only this one
/// has a number to give the client. It goes through [`write_rate_limited`] so that the header and
/// the status line cannot be written by two callers that disagree.
pub fn write_error<W: Write>(
    writer: &mut W,
    request_id: u16,
    message: &str,
    reason: ServerErrorKind,
) -> Result<()> {
    write_error_with(
        writer,
        request_id,
        message,
        reason,
        None,
        None,
        None,
        &ResponseHeaders::default(),
    )
}

/// [`write_error`] with the deployment's page for the status this failure means.
///
/// The page replaces the body and nothing else: the `Status:` line still comes from `reason`, so an
/// operator's `502` page is answered as a `502`. That split is the same one the HTTP path makes, and
/// it is why the page is a parameter rather than something the caller assembles — the status and the
/// body would otherwise be two decisions that could disagree.
pub fn write_error_page<W: Write>(
    writer: &mut W,
    request_id: u16,
    message: &str,
    reason: ServerErrorKind,
    retry_after_secs: Option<u64>,
    page: Option<Page<'_>>,
    headers: &ResponseHeaders,
) -> Result<()> {
    write_error_with(
        writer,
        request_id,
        message,
        reason,
        retry_after_secs,
        None,
        page,
        headers,
    )
}

/// A page a deployment wrote for an error status, already read and typed.
///
/// Borrowed rather than owned because the writer only ever copies it into a record, and the caller
/// has already had to hold the bytes to know their length. `content_type` comes from
/// [`volucer_core::config::error_page_content_type`], so both front ends type one page alike.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub body: &'a [u8],
    pub content_type: &'a str,
}

/// A refusal that tells the client when to come back.
///
/// Separate from [`write_error`] rather than an argument on it, because only one kind of refusal has
/// an answer to "when": passing `None` from the five callers that do not would be a parameter every
/// future caller has to think about for a case only this one reaches.
pub fn write_rate_limited<W: Write>(
    writer: &mut W,
    request_id: u16,
    message: &str,
    retry_after_secs: u64,
    headers: &ResponseHeaders,
) -> Result<()> {
    write_error_with(
        writer,
        request_id,
        message,
        ServerErrorKind::RateLimited,
        Some(retry_after_secs.max(1)),
        None,
        None,
        headers,
    )
}

/// A refusal by `[server.access]`.
///
/// Its own function rather than a `write_error(…, ServerErrorKind::AddressDenied)` call, so the
/// reason cannot be passed with the wrong kind: the status line and the `no-store` both follow from
/// this one argument, and a caller that picked `Backend` by mistake would answer a 502 for a
/// deliberate refusal.
pub fn write_forbidden<W: Write>(writer: &mut W, request_id: u16, message: &str) -> Result<()> {
    write_error_with(
        writer,
        request_id,
        message,
        ServerErrorKind::AddressDenied,
        None,
        None,
        None,
        &ResponseHeaders::default(),
    )
}

/// [`write_forbidden`] with the deployment's page for `403`.
///
/// The refusal is `[server.access]`'s, so there is no body to preserve and the page is the whole
/// answer — but it still travels with the reason rather than beside it, so the status and the body
/// cannot be chosen by two callers that disagree.
pub fn write_forbidden_page<W: Write>(
    writer: &mut W,
    request_id: u16,
    message: &str,
    page: Option<Page<'_>>,
    headers: &ResponseHeaders,
) -> Result<()> {
    write_error_with(
        writer,
        request_id,
        message,
        ServerErrorKind::AddressDenied,
        None,
        None,
        page,
        headers,
    )
}

/// A `401` from `[basic_auth]`, with the `WWW-Authenticate` that makes a browser ask for a password.
///
/// Nothing goes to `STDERR`: it is the first half of every browser's login, and `nginx` would write
/// it to its error log each time.
pub fn write_unauthorized<W: Write>(
    writer: &mut W,
    request_id: u16,
    challenge: &str,
    page: Option<Page<'_>>,
    headers: &ResponseHeaders,
) -> Result<()> {
    // An empty challenge is no challenge: a `401` from `[forward_auth]` whose auth service sent no
    // `WWW-Authenticate` must not carry an empty header, and a bare `401` is a valid answer.
    let challenge = (!challenge.is_empty()).then_some(challenge);
    write_error_with(
        writer,
        request_id,
        "authentication required",
        ServerErrorKind::Unauthorized,
        None,
        challenge,
        page,
        headers,
    )
}

/// The reason phrase for a status this server produces from configuration.
///
/// Only the statuses a redirect can carry are named, plus the ones `ServerErrorKind` already writes,
/// because a lookup table for every code would be a table nobody checks and a wrong phrase is
/// invisible. Anything unknown falls back to RFC 9110's wording for the class, which is what a client
/// reads when it does not recognise the code anyway.
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        _ => "Redirect",
    }
}

/// A route's redirect.
///
/// A `Status:` line and a `Location`, with no body and no `END_REQUEST` failure: the request was
/// served, and its answer is where to look instead. **The status is passed rather than chosen here**
/// because `301` and `302` mean different things to a client and to a cache — see
/// [`volucer_core::config::RedirectConfig::status`] — and a helper that picked one would be a second
/// place the choice is made.
///
/// `Cache-Control` follows the status, not the caller: `301`/`308` are meant to be cached, and a
/// `302`/`303`/`307` that a cache kept would outlive the condition it described. The same rule the
/// HTTP path applies, written once on each side rather than shared, because a shared helper would
/// have to live in a crate neither front-end owns.
pub fn write_redirect<W: Write>(
    writer: &mut W,
    request_id: u16,
    status: u16,
    location: &str,
    keep_conn: bool,
    // Whether the path is not open to everybody, so no shared cache may keep even its redirect.
    restricted: bool,
    headers: &ResponseHeaders,
) -> Result<()> {
    let cache = match status {
        301 | 308 if restricted => "private",
        301 | 308 => "public",
        _ => "no-store",
    };
    let body = format!(
        "Status: {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Location: {location}\r\nCache-Control: {cache}\r\n\r\n",
        crate::frontend::fastcgi::reason_phrase(status)
    );
    let body = with_rules(body.into_bytes(), headers);
    write_assembled(writer, |out| {
        record::append_records(out, RecordType::Stdout, request_id, &body, true);
        out.extend_from_slice(&record::Header::new(RecordType::EndRequest, request_id, 8).encode());
        out.extend_from_slice(
            &EndRequest {
                app_status: 0,
                // `RequestComplete`: the request was served. Anything else would tell nginx the
                // gateway failed, and it would then answer a 502 over the redirect.
                protocol_status: ProtocolStatus::RequestComplete,
            }
            .encode(),
        );
    })?;
    let _ = keep_conn;
    Ok(())
}

/// An answer of this server's own with the site's `[headers]` applied.
fn with_rules(response: Vec<u8>, headers: &ResponseHeaders) -> Vec<u8> {
    if headers.is_empty() {
        return response;
    }
    volucer_fcgi::edit_response_headers(&response, |list| headers.apply_to_cgi(list))
}

#[allow(clippy::too_many_arguments)]
fn write_error_with<W: Write>(
    writer: &mut W,
    request_id: u16,
    message: &str,
    reason: ServerErrorKind,
    retry_after_secs: Option<u64>,
    challenge: Option<&str>,
    page: Option<Page<'_>>,
    headers: &ResponseHeaders,
) -> Result<()> {
    // `no-store` on **every** generated error, which is the rule the HTTP path already applies in
    // `plain_error_page`: a 502 or a 403 is as cacheable-looking as a 429, and a shared cache that
    // kept one would serve this deployment's failure to every other client of the same URL. It is
    // unconditional rather than per-kind because the reason a 4xx was excluded before was that
    // nothing had looked at it — the two front-ends now say the same thing about the same status.
    //
    // `Retry-After` still belongs to the rate limit alone: only that kind has a number to give.
    let mut extra = String::from("Cache-Control: no-store\r\n");
    if let (ServerErrorKind::RateLimited, Some(seconds)) = (&reason, retry_after_secs) {
        extra.push_str(&format!("Retry-After: {seconds}\r\n"));
    }
    if let Some(challenge) = challenge {
        extra.push_str(&format!("WWW-Authenticate: {challenge}\r\n"));
    }
    // **A configured page replaces the body and nothing else.** The `Status:` line still comes from
    // `reason`, so a page written for a `502` is answered as a `502` — the same split the HTTP path
    // makes, and the reason the two are not assembled by the caller.
    let header_block = format!(
        "Status: {}\r\nContent-Type: {}\r\n{extra}\r\n",
        reason.status_line(),
        page.map_or("text/plain; charset=utf-8", |page| page.content_type),
    );
    // **The body is appended as bytes, never formatted into the header `String`.** A page is a file
    // an operator wrote and is not obliged to be UTF-8 — an XML page declaring a single-byte encoding
    // is a legitimate one — and a `String::from_utf8_lossy` round trip would replace every byte it
    // did not recognise, sending a document that is neither the page nor valid XML. The HTTP path
    // writes the same bytes unchanged, and the two must agree.
    let mut body = header_block.into_bytes();
    match page {
        Some(page) => body.extend_from_slice(page.body),
        None => body.extend_from_slice(format!("volucer: {message}\r\n").as_bytes()),
    }
    let body = with_rules(body, headers);

    // A failed request also gets one assembled write, and its END_REQUEST carries the
    // *reason's* protocol status rather than `RequestComplete` — that is what tells nginx
    // this was a gateway failure. The application status stays 0 for the same reason as
    // above: the failure is expressed in the `Status:` line of the body.
    let end = EndRequest {
        app_status: 0,
        protocol_status: reason.protocol_status(),
    };
    write_assembled(writer, |out| {
        // One `STDOUT` record holding the header block and the body: the shape nginx has always been
        // given here, so a page written for a status cannot arrive as anything else.
        record::append_records(out, RecordType::Stdout, request_id, &body, true);
        if !matches!(reason, ServerErrorKind::Unauthorized) {
            record::append_records(
                out,
                RecordType::Stderr,
                request_id,
                message.as_bytes(),
                true,
            );
        }
        out.extend_from_slice(&record::Header::new(RecordType::EndRequest, request_id, 8).encode());
        out.extend_from_slice(&end.encode());
    })?;
    Ok(())
}

/// Why a request could not be served, for the `END_REQUEST` status.
#[derive(Debug, Clone, Copy)]
pub enum ServerErrorKind {
    /// The backend failed; a 502 is the right answer.
    Backend,
    /// Too many concurrent requests for this server.
    Overloaded,
    /// Multiplexed connections are not supported.
    NoMultiplexing,
    /// The body was over `server.max_body_bytes`.
    BodyTooLarge,
    /// The caller has spent its rate-limit allowance.
    ///
    /// Its own kind rather than a reuse of [`ServerErrorKind::Overloaded`], because the two must not
    /// share a status line: `Overloaded` is a 503 — "this server has no capacity" — while a rate
    /// limit is a 429, which is a statement about the caller. nginx relays whichever `Status:` line
    /// arrives, so the difference reaches the client.
    ///
    /// The protocol status stays `RequestComplete` for the same reason [`ServerErrorKind::BodyTooLarge`]'s
    /// does: the request was read in full and refused by policy, so nothing about the *connection*
    /// went wrong. `Overloaded` would tell nginx to retry elsewhere, and a rate-limited caller is
    /// rate-limited at every worker.
    RateLimited,
    /// The caller's address is refused by `[server.access]`.
    ///
    /// A 403 and its own kind for the same reason [`ServerErrorKind::RateLimited`] is its own: nginx
    /// relays the `Status:` line, so a refusal by policy has to reach the client as the status the
    /// policy means. Reporting it as the backend failure beside it would send an operator to look at
    /// PHP for a decision this server made.
    AddressDenied,
    /// The path asks for a password and the request brought none that is right: a `401`.
    Unauthorized,
}

impl ServerErrorKind {
    fn protocol_status(self) -> ProtocolStatus {
        match self {
            ServerErrorKind::Backend => ProtocolStatus::RequestComplete,
            ServerErrorKind::Overloaded => ProtocolStatus::Overloaded,
            ServerErrorKind::NoMultiplexing => ProtocolStatus::CantMpxConn,
            // **`RequestComplete`, deliberately.** The request was read to its terminator and
            // refused by policy, so nothing about the *connection* went wrong — the same reason a
            // 404 is `RequestComplete`. `Overloaded` would tell nginx to try elsewhere, and an
            // oversized body is oversized at every worker.
            ServerErrorKind::BodyTooLarge => ProtocolStatus::RequestComplete,
            ServerErrorKind::RateLimited => ProtocolStatus::RequestComplete,
            ServerErrorKind::AddressDenied => ProtocolStatus::RequestComplete,
            ServerErrorKind::Unauthorized => ProtocolStatus::RequestComplete,
        }
    }

    /// The `Status:` line this failure answers with.
    ///
    /// A `&'static str` rather than the code, because the whole string is written verbatim into
    /// the CGI response and a caller assembling it from parts would be a second place a status
    /// line could be wrong.
    fn status_line(self) -> &'static str {
        match self {
            // **413, not 502.** The gateway did not fail; the client sent a body over the limit,
            // and `413 Content Too Large` is the answer nginx itself gives for the same reason.
            ServerErrorKind::BodyTooLarge => "413 Content Too Large",
            ServerErrorKind::RateLimited => "429 Too Many Requests",
            ServerErrorKind::AddressDenied => "403 Forbidden",
            ServerErrorKind::Unauthorized => "401 Unauthorized",
            _ => "502 Bad Gateway",
        }
    }
}

/// Answer a `GET_VALUES` probe.
///
/// nginx uses this to decide whether a server is usable, so answering it keeps
/// volucer in rotation instead of being marked down.
pub fn write_get_values<W: Write>(writer: &mut W, values: &[(&str, &str)]) -> Result<()> {
    let payload = nvpair::encode_pairs(
        values
            .iter()
            .map(|(name, value)| (name.as_bytes(), value.as_bytes())),
    );
    record::write_records(
        writer,
        RecordType::GetValuesResult,
        volucer_fcgi::MANAGEMENT_REQUEST_ID,
        &payload,
        false,
    )?;
    writer.flush()?;
    Ok(())
}

/// The names a `GET_VALUES` probe asked about.
pub type ValueNames = Vec<(Vec<u8>, Vec<u8>)>;

/// Read a management record if one is pending, without consuming a request.
///
/// Kept separate from [`read_request`] because a probe is not a request and must
/// not be answered with an `END_REQUEST`.
pub fn read_management_request<R: Read>(reader: &mut R) -> Result<Option<ValueNames>> {
    let Some(record) = record::read_record(reader)? else {
        return Ok(None);
    };
    if record.record_type() != RecordType::GetValues {
        return Err(ServerError::BadProtocol {
            reason: format!(
                "expected a GET_VALUES record, received {:?}",
                record.record_type()
            ),
        });
    }
    Ok(Some(nvpair::decode_pairs(&record.content).map_err(
        |source| ServerError::BadProtocol {
            reason: format!("malformed GET_VALUES: {source}"),
        },
    )?))
}

/// How long a request took, for logging.
#[derive(Debug)]
pub struct Timing {
    pub started: Instant,
}

impl Timing {
    pub fn start() -> Self {
        Timing {
            started: Instant::now(),
        }
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Turn a backend response into the parts the front-end needs.
pub fn split_response(response: &Response) -> (&[u8], &[u8], u16) {
    (&response.stdout, &response.stderr, volucer_fcgi::REQUEST_ID)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limit the request-reading tests pass.
    ///
    /// A named constant rather than a literal at each call site so the tests that assert a
    /// *successful* read are visibly separate from the ones that assert a refusal — a test that
    /// passes `LIMIT` and expects data is testing the default, and a test that expects an error
    /// has to say which limit it exceeded.
    const LIMIT: usize = volucer_core::config::DEFAULT_MAX_BODY_BYTES;

    fn framed(record_type: RecordType, request_id: u16, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let header = record::Header::new(record_type, request_id, content.len() as u16);
        header.write(&mut out).unwrap();
        out.extend_from_slice(content);
        out.extend(std::iter::repeat_n(0u8, header.padding_length as usize));
        out
    }

    fn begin(keep_conn: bool) -> Vec<u8> {
        let request = BeginRequest::responder(keep_conn);
        let mut out = Vec::new();
        let header = record::Header::new(RecordType::BeginRequest, 1, 8);
        header.write(&mut out).unwrap();
        out.extend_from_slice(&request.encode());
        out
    }

    fn params(pairs: &[(&str, &str)]) -> Vec<u8> {
        let payload = nvpair::encode_pairs(
            pairs
                .iter()
                .map(|(name, value)| (name.as_bytes(), value.as_bytes())),
        );
        let mut out = framed(RecordType::Params, 1, &payload);
        // The zero-length PARAMS record terminates the stream.
        out.extend(framed(RecordType::Params, 1, b""));
        out
    }

    fn stdin(body: &[u8]) -> Vec<u8> {
        let mut out = framed(RecordType::Stdin, 1, body);
        out.extend(framed(RecordType::Stdin, 1, b""));
        out
    }

    /// Read the next record, skipping the zero-length records that terminate a
    /// stream type. Real servers emit them, so the tests must tolerate them
    /// exactly as the client does.
    fn next_non_empty<R: Read>(reader: &mut R) -> Option<record::Record> {
        loop {
            let record = record::read_record(reader).ok()??;
            if record.content.is_empty() {
                continue;
            }
            return Some(record);
        }
    }

    /// Read the next record of any kind, terminators included.
    fn next_record<R: Read>(reader: &mut R) -> Option<record::Record> {
        record::read_record(reader).ok()?
    }

    #[test]
    fn reads_a_complete_request() {
        let mut wire = begin(true);
        wire.extend(params(&[
            ("REQUEST_METHOD", "POST"),
            ("SCRIPT_FILENAME", "/srv/index.php"),
        ]));
        wire.extend(stdin(b"a=1"));

        let request = read_request(&mut wire.as_slice(), LIMIT).unwrap().unwrap();
        assert_eq!(request.param_str("REQUEST_METHOD").as_deref(), Some("POST"));
        assert_eq!(
            request.param_str("SCRIPT_FILENAME").as_deref(),
            Some("/srv/index.php")
        );
        assert_eq!(request.body, b"a=1");
        assert!(request.keep_conn);
    }

    #[test]
    fn reads_a_request_split_across_several_params_records() {
        let mut wire = begin(false);
        // Two PARAMS records carrying one pair each, then the terminator.
        //
        // nginx does *not* do this: `ngx_http_fastcgi_create_request` sums every pair and emits
        // the whole environment as one record (verified in nginx 1.30.5). This shape is what the
        // front-end tolerates, not what it receives, and the split is at a *pair* boundary
        // because a pair straddling two records is not reassembled.
        let first = nvpair::encode_pairs([(&b"REQUEST_METHOD"[..], &b"GET"[..])]);
        let second = nvpair::encode_pairs([(&b"QUERY_STRING"[..], &b"x=1"[..])]);
        wire.extend(framed(RecordType::Params, 1, &first));
        wire.extend(framed(RecordType::Params, 1, &second));
        wire.extend(framed(RecordType::Params, 1, b""));
        wire.extend(stdin(b""));

        let request = read_request(&mut wire.as_slice(), LIMIT).unwrap().unwrap();
        assert_eq!(request.params.len(), 2);
        assert_eq!(request.param_str("QUERY_STRING").as_deref(), Some("x=1"));
        assert!(!request.keep_conn);
    }

    #[test]
    fn reads_a_body_split_across_several_stdin_records() {
        let mut wire = begin(true);
        wire.extend(params(&[("REQUEST_METHOD", "POST")]));
        wire.extend(framed(RecordType::Stdin, 1, b"part-one"));
        wire.extend(framed(RecordType::Stdin, 1, b"part-two"));
        wire.extend(framed(RecordType::Stdin, 1, b""));

        let request = read_request(&mut wire.as_slice(), LIMIT).unwrap().unwrap();
        assert_eq!(request.body, b"part-onepart-two");
    }

    #[test]
    fn a_clean_end_of_stream_is_not_an_error() {
        assert!(read_request(&mut [].as_slice(), LIMIT).unwrap().is_none());
    }

    #[test]
    fn a_connection_closing_mid_request_is_an_error() {
        let mut wire = begin(true);
        wire.extend(params(&[("REQUEST_METHOD", "GET")]));
        // No STDIN terminator: the connection died.
        assert!(read_request(&mut wire.as_slice(), LIMIT).is_err());
    }

    #[test]
    fn a_malformed_begin_request_is_reported() {
        let mut wire = Vec::new();
        let header = record::Header::new(RecordType::BeginRequest, 1, 2);
        header.write(&mut wire).unwrap();
        wire.extend_from_slice(&[0, 9]);
        wire.extend(std::iter::repeat_n(0u8, header.padding_length as usize));
        assert!(read_request(&mut wire.as_slice(), LIMIT).is_err());
    }

    #[test]
    fn writes_a_stdout_stderr_and_end_sequence() {
        let mut wire = Vec::new();
        write_response(
            &mut wire,
            7,
            b"Status: 200 OK\r\n\r\nhi",
            b"a warning",
            true,
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        assert_eq!(stdout.record_type(), RecordType::Stdout);
        assert_eq!(stdout.request_id(), 7);
        assert_eq!(stdout.content, b"Status: 200 OK\r\n\r\nhi");

        let stderr = next_non_empty(&mut cursor).unwrap();
        assert_eq!(stderr.record_type(), RecordType::Stderr);
        assert_eq!(stderr.content, b"a warning");

        let end = next_non_empty(&mut cursor).unwrap();
        assert_eq!(end.record_type(), RecordType::EndRequest);
        assert!(EndRequest::decode(&end.content)
            .unwrap()
            .protocol_status
            .is_complete());
    }

    #[test]
    fn omits_the_stderr_record_when_there_is_nothing_to_report() {
        let mut wire = Vec::new();
        write_response(&mut wire, 1, b"body", b"", true).unwrap();

        let mut cursor = wire.as_slice();
        assert_eq!(
            next_non_empty(&mut cursor).unwrap().record_type(),
            RecordType::Stdout
        );
        // Straight to END_REQUEST: no STDERR record is written at all, and the
        // END_REQUEST itself is a single non-stream record.
        assert_eq!(
            next_non_empty(&mut cursor).unwrap().record_type(),
            RecordType::EndRequest
        );
        assert!(next_record(&mut cursor).is_none(), "nothing follows");
    }

    #[test]
    fn an_error_response_is_a_502_with_a_reason() {
        let mut wire = Vec::new();
        write_error(
            &mut wire,
            3,
            "the backend is down",
            ServerErrorKind::Backend,
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.contains("502 Bad Gateway"), "{text}");
        assert!(text.contains("the backend is down"), "{text}");

        let stderr = next_non_empty(&mut cursor).unwrap();
        assert_eq!(stderr.content, b"the backend is down");
        assert_eq!(stderr.request_id(), 3);

        let end = next_non_empty(&mut cursor).unwrap();
        let end = EndRequest::decode(&end.content).unwrap();
        // The backend failed, but the request itself completed.
        assert!(end.protocol_status.is_complete());
    }

    #[test]
    fn an_overloaded_server_says_so_in_the_protocol_status() {
        let mut wire = Vec::new();
        write_error(&mut wire, 1, "busy", ServerErrorKind::Overloaded).unwrap();
        let mut cursor = wire.as_slice();
        let _ = next_non_empty(&mut cursor).unwrap();
        let _ = next_non_empty(&mut cursor).unwrap();
        let end = next_non_empty(&mut cursor).unwrap();
        assert_eq!(
            EndRequest::decode(&end.content).unwrap().protocol_status,
            ProtocolStatus::Overloaded
        );
    }

    #[test]
    fn a_multiplexed_connection_is_refused_rather_than_hung() {
        let mut wire = Vec::new();
        write_error(
            &mut wire,
            1,
            "no multiplexing",
            ServerErrorKind::NoMultiplexing,
        )
        .unwrap();
        let mut cursor = wire.as_slice();
        let _ = next_non_empty(&mut cursor).unwrap();
        let _ = next_non_empty(&mut cursor).unwrap();
        let end = next_non_empty(&mut cursor).unwrap();
        assert_eq!(
            EndRequest::decode(&end.content).unwrap().protocol_status,
            ProtocolStatus::CantMpxConn
        );
    }

    #[test]
    fn an_oversized_body_is_a_413_and_not_a_502() {
        // The `Status:` line was hardcoded to `502 Bad Gateway` for every kind, which would blame
        // the backend for a limit the *client* exceeded. Pinned as its own test because the string
        // is assembled in one place and nothing else reads it.
        let mut wire = Vec::new();
        write_error(
            &mut wire,
            1,
            "the request body exceeds the 15 byte limit",
            ServerErrorKind::BodyTooLarge,
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.starts_with("Status: 413 Content Too Large"), "{text}");
        assert!(!text.contains("502"), "{text}");

        let _ = next_non_empty(&mut cursor).unwrap();
        let end = next_non_empty(&mut cursor).unwrap();
        // The *connection* was fine, so nginx must not retry elsewhere: an oversized body is
        // oversized at every worker.
        assert!(EndRequest::decode(&end.content)
            .unwrap()
            .protocol_status
            .is_complete());
    }

    #[test]
    fn a_rate_limited_request_is_a_429_with_a_retry_after_and_a_completed_request() {
        // Three things have to agree, and each was a separate decision:
        //
        // 1. The `Status:` line is 429, not the 502 every other kind defaults to — the gateway did
        //    not fail, the caller has no allowance.
        // 2. `Retry-After` is present and exact, because its absence is what turns a limit into a
        //    request that is retried immediately, for ever.
        // 3. The protocol status is `RequestComplete`, so nginx does **not** try another worker: a
        //    rate-limited caller is rate-limited at every one of them, and `Overloaded` would put
        //    nginx into a retry loop the limit exists to prevent.
        let mut wire = Vec::new();
        write_rate_limited(
            &mut wire,
            1,
            "the ip rate limit refused this request",
            42,
            &ResponseHeaders::default(),
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.starts_with("Status: 429 Too Many Requests"), "{text}");
        assert!(text.contains("Retry-After: 42"), "{text}");
        assert!(text.contains("Cache-Control: no-store"), "{text}");
        assert!(
            !text.contains("502"),
            "a rate limit is not a gateway failure: {text}"
        );
        assert!(
            !text.contains("503"),
            "a 503 would tell a load balancer this node is unhealthy: {text}"
        );

        let _ = next_non_empty(&mut cursor).unwrap();
        let end = next_non_empty(&mut cursor).unwrap();
        assert!(
            EndRequest::decode(&end.content)
                .unwrap()
                .protocol_status
                .is_complete(),
            "the connection was fine, so nginx must not retry elsewhere"
        );
    }

    #[test]
    fn a_zero_second_retry_after_is_floored_at_one() {
        // `Retry-After: 0` invites an immediate retry against a bucket that is still empty, so the
        // floor lives in the writer rather than in each caller. The limiter already refuses to
        // report zero; this is the second half of the same promise.
        let mut wire = Vec::new();
        write_rate_limited(&mut wire, 1, "limited", 0, &ResponseHeaders::default()).unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.contains("Retry-After: 1"), "{text}");
    }

    #[test]
    fn an_oversized_body_still_says_no_store_and_still_has_no_retry_after() {
        // The shared writer is what the 413 now goes through, so the header that was added for the
        // 429 must not have leaked onto it: there is no meaningful "try again" for a body that is
        // too large, and a `Retry-After` there would be an invented number.
        let mut wire = Vec::new();
        write_error(&mut wire, 1, "too large", ServerErrorKind::BodyTooLarge).unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.contains("Cache-Control: no-store"), "{text}");
        assert!(!text.contains("Retry-After"), "{text}");
    }

    /// **Every** generated error says `no-store`, not only the two that were thought of first.
    ///
    /// A `502` or a `403` is as easy for a shared cache to keep as a `429`, and the HTTP path has
    /// always sent `no-store` for both — `plain_error_page` sets it unconditionally. Two front ends
    /// answering the same status with two caching directives is the drift this test pins against.
    #[test]
    fn every_generated_error_says_no_store() {
        for reason in [
            ServerErrorKind::Backend,
            ServerErrorKind::Overloaded,
            ServerErrorKind::NoMultiplexing,
            ServerErrorKind::BodyTooLarge,
            ServerErrorKind::RateLimited,
            ServerErrorKind::AddressDenied,
        ] {
            let mut wire = Vec::new();
            write_error(&mut wire, 1, "refused", reason).unwrap();
            let mut cursor = wire.as_slice();
            let stdout = next_non_empty(&mut cursor).unwrap();
            let text = String::from_utf8_lossy(&stdout.content);
            assert!(
                text.contains("Cache-Control: no-store"),
                "{reason:?} must not be cacheable: {text}"
            );
        }
    }

    /// **A configured page is written byte for byte**, whatever it is encoded in.
    ///
    /// A page is a file an operator wrote, and an XML one declaring a single-byte encoding is a
    /// legitimate page. Formatting it through a `String` would replace every byte that is not UTF-8
    /// with `U+FFFD` and send a document that is neither the page nor valid XML — while the HTTP path
    /// writes the same bytes unchanged.
    #[test]
    fn a_configured_page_is_written_as_bytes_rather_than_lossy_text() {
        // Not valid UTF-8 on purpose: `0xE9` is `é` in ISO-8859-1 and an invalid lead byte in UTF-8.
        let page: &[u8] = b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><error>caf\xE9</error>";
        let mut wire = Vec::new();
        write_error_page(
            &mut wire,
            1,
            "worker died",
            ServerErrorKind::Backend,
            None,
            Some(crate::frontend::fastcgi::Page {
                body: page,
                content_type: "application/xml",
            }),
            &ResponseHeaders::default(),
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let stdout = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&stdout.content);
        assert!(text.contains("Status: 502 Bad Gateway"), "{text}");
        assert!(text.contains("Content-Type: application/xml"), "{text}");
        assert!(text.contains("Cache-Control: no-store"), "{text}");
        // The body is in this same record, unaltered: the replacement character is exactly the
        // corruption this pins against.
        let body = stdout.content.split_at(stdout.content.len() - page.len()).1;
        assert_eq!(body, page, "the page must be written byte for byte");
    }

    /// An empty page is a legitimate file, and its answer must not lose the header block.
    #[test]
    fn an_empty_configured_page_still_answers_with_its_status() {
        let mut wire = Vec::new();
        write_error_page(
            &mut wire,
            1,
            "refused",
            ServerErrorKind::AddressDenied,
            None,
            Some(crate::frontend::fastcgi::Page {
                body: b"",
                content_type: "text/html; charset=utf-8",
            }),
            &ResponseHeaders::default(),
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let header = next_non_empty(&mut cursor).unwrap();
        let text = String::from_utf8_lossy(&header.content);
        assert!(text.contains("Status: 403 Forbidden"), "{text}");
        assert!(text.contains("Cache-Control: no-store"), "{text}");
    }

    #[test]
    fn a_bodiless_error_page_still_writes_a_stderr_record_for_the_reason() {
        // The reason still reaches nginx's error log even when the body is the operator's page: a
        // 502 an operator is reading about has to say *why*, and the page cannot.
        let mut wire = Vec::new();
        write_error_page(
            &mut wire,
            1,
            "worker died",
            ServerErrorKind::Backend,
            None,
            Some(crate::frontend::fastcgi::Page {
                body: b"",
                content_type: "text/html; charset=utf-8",
            }),
            &ResponseHeaders::default(),
        )
        .unwrap();

        let mut cursor = wire.as_slice();
        let _ = next_non_empty(&mut cursor).unwrap();
        let stderr = next_non_empty(&mut cursor).unwrap();
        assert_eq!(stderr.record_type(), RecordType::Stderr);
        assert_eq!(stderr.content, b"worker died");
    }

    #[test]
    fn answers_a_get_values_probe() {
        let mut wire = Vec::new();
        write_get_values(&mut wire, &[("max_connections", "10")]).unwrap();

        let mut cursor = wire.as_slice();
        let result = next_non_empty(&mut cursor).unwrap();
        assert_eq!(result.record_type(), RecordType::GetValuesResult);
        assert_eq!(result.request_id(), volucer_fcgi::MANAGEMENT_REQUEST_ID);
        let pairs = nvpair::decode_pairs(&result.content).unwrap();
        assert_eq!(pairs[0].0, b"max_connections");
        assert_eq!(pairs[0].1, b"10");
    }

    #[test]
    fn reads_a_management_request() {
        let payload = nvpair::encode_pairs([(&b"max_connections"[..], &b""[..])]);
        let wire = framed(RecordType::GetValues, 0, &payload);
        let names = read_management_request(&mut wire.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(names[0].0, b"max_connections");

        // A non-management record is a protocol error in this position.
        let wire = framed(RecordType::Stdin, 1, b"x");
        assert!(read_management_request(&mut wire.as_slice()).is_err());
    }

    #[test]
    fn converts_into_a_backend_request_without_losing_anything() {
        let mut wire = begin(true);
        wire.extend(params(&[("REQUEST_METHOD", "GET")]));
        wire.extend(stdin(b""));
        let incoming = read_request(&mut wire.as_slice(), LIMIT).unwrap().unwrap();

        let backend = incoming.into_backend_request();
        assert_eq!(backend.body, b"");
        assert!(backend.keep_conn);
        assert_eq!(backend.params[0].0, b"REQUEST_METHOD");
    }

    #[test]
    fn a_request_before_begin_is_skipped_rather_than_fatal() {
        // Some clients emit a management record first; skipping keeps the
        // connection usable.
        let mut wire = framed(RecordType::Data, 0, b"ignored");
        wire.extend(begin(false));
        wire.extend(params(&[("REQUEST_METHOD", "GET")]));
        wire.extend(stdin(b""));

        let request = read_request(&mut wire.as_slice(), LIMIT).unwrap().unwrap();
        assert_eq!(request.param_str("REQUEST_METHOD").as_deref(), Some("GET"));
    }

    #[test]
    fn a_body_over_the_limit_is_refused_while_it_is_still_arriving() {
        // The defect this closes: `read_next` extended a `Vec` for as long as `STDIN` records
        // arrived, so a request that reached this front-end had **no** bound and the only limit
        // was nginx's `client_max_body_size` on somebody else's configuration.
        //
        // `framed` rather than the `stdin` helper, deliberately: `stdin` appends its own
        // terminator, so two calls to it send `chunk, END, chunk, END` and the body ends at the
        // first chunk. The limit then looks like it works when it is never reached — which is how
        // this test first passed its own setup and failed the assertion it was written for.
        let mut wire = begin(false);
        wire.extend(params(&[("REQUEST_METHOD", "POST")]));
        wire.extend(framed(RecordType::Stdin, 1, b"0123456789"));
        wire.extend(framed(RecordType::Stdin, 1, b"0123456789"));
        wire.extend(framed(RecordType::Stdin, 1, b""));

        let err = read_request(&mut wire.as_slice(), 15).expect_err("must be refused");
        assert!(
            matches!(err, ServerError::BodyTooLarge { limit: 15 }),
            "{err:?}"
        );
    }

    #[test]
    fn a_body_exactly_at_the_limit_is_accepted() {
        // The boundary, because "at the limit" and "over the limit" differ by one byte and an
        // off-by-one here refuses a legitimate upload of exactly the configured size.
        let mut wire = begin(false);
        wire.extend(params(&[("REQUEST_METHOD", "POST")]));
        wire.extend(framed(RecordType::Stdin, 1, b"0123456789"));
        wire.extend(framed(RecordType::Stdin, 1, b"01234"));
        wire.extend(framed(RecordType::Stdin, 1, b""));

        let request = read_request(&mut wire.as_slice(), 15)
            .expect("accepted")
            .expect("a request");
        assert_eq!(request.body.len(), 15);
    }

    #[test]
    fn a_limit_of_zero_refuses_a_body_but_not_a_request_without_one() {
        // Zero cannot be reached through `Config::validate`, which refuses it, but the read path
        // still has to have an answer — and the answer that matters is that a bodyless `GET` is
        // unaffected, so `max_body_bytes = 0` could never be mistaken for "refuse everything".
        let mut wire = begin(false);
        wire.extend(params(&[("REQUEST_METHOD", "GET")]));
        wire.extend(framed(RecordType::Stdin, 1, b""));
        let request = read_request(&mut wire.as_slice(), 0)
            .expect("a bodyless request is under any limit")
            .expect("a request");
        assert!(request.body.is_empty());

        let mut wire = begin(false);
        wire.extend(params(&[("REQUEST_METHOD", "POST")]));
        wire.extend(framed(RecordType::Stdin, 1, b"x"));
        wire.extend(framed(RecordType::Stdin, 1, b""));
        assert!(read_request(&mut wire.as_slice(), 0).is_err());
    }

    #[test]
    fn split_response_reports_the_constant_request_id() {
        let response = Response {
            stdout: b"body".to_vec(),
            stderr: b"log".to_vec(),
            ..Response::default()
        };
        let (stdout, stderr, request_id) = split_response(&response);
        assert_eq!(stdout, b"body");
        assert_eq!(stderr, b"log");
        assert_eq!(request_id, volucer_fcgi::REQUEST_ID);
    }

    #[test]
    fn timing_measures_something_positive() {
        let timing = Timing::start();
        std::thread::sleep(Duration::from_millis(1));
        assert!(timing.elapsed() >= Duration::from_millis(1));
    }
}
