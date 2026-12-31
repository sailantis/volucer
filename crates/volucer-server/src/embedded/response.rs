//! Turning a module's answer into the `Response` every other backend here returns.
//!
//! # Why this reuses the FastCGI parser instead of writing its own
//!
//! A module returns a status, a header list and a body. The CGI-shaped backends return *bytes* that
//! this server parses: `Status: …`, headers, blank line, body. Those are different shapes, and the
//! obvious move is to translate the module's answer into a `Response` directly.
//!
//! That would be a second answer to a question that already has one. The parser in [`volucer_fcgi`] is
//! where the CGI rules live, and two of them are not obvious: a response that states no status is `200`,
//! **unless it carries a `Location`, in which case it is a `302`**. A framework that sets a redirect and
//! lets the server choose the status depends on that rule. A module path that skipped it would deliver a
//! `200` with a `Location` header, which no client follows.
//!
//! So the module's answer is rendered into the CGI shape — and the buffer is handed to the front-end as
//! it stands, for the same parser every other backend's answer goes through. The rules apply once, in
//! the one place they live.
//!
//! # What is *not* round-tripped
//!
//! Only rendering happened here, never parsing. The `Status:` line is written from the module's own
//! `status` field, which is what makes the front-end's parse read it back: a module that reported `418`
//! and emitted no `Status:` would otherwise be silently answered `200` by the rule above, because the
//! parse cannot tell "the interpreter said 418" from "the interpreter said nothing". Splitting the
//! rendered buffer into a head and a body here only to reassemble it was a copy per response and a
//! second scan of its header block; see [`finish`].

use volucer_fcgi::{EndRequest, Response};
use volucer_module::abi::{self, AbiHeader, AbiResponse, AbiWorkerPair, ResponseView};
use volucer_module::LanguageModule;

/// Render one module response straight from the ABI buffers, then free them.
///
/// This is [`render`] without the intermediate [`ResponseView`]: that view copies the body into a
/// fresh `Vec`, copies every header name and value into its own `String`, and copies the log
/// string, which the caller never reads — and the body is then copied again into the rendered
/// buffer. None of that is needed to produce the `Status:`-prefixed bytes the front-end parses,
/// because the ABI's own header array already holds borrowed names and values.
///
/// The returned outcome and fatal flag are for the caller's log; the response is what every other
/// backend answers with.
pub struct Rendered {
    /// The response, in the same `Status:`-block-plus-body shape [`render`] produces.
    pub response: Response,
    /// The module's `OUTCOME_*` value, for a warning line.
    pub outcome: i32,
    /// Whether the interpreter recorded a fatal error.
    pub had_fatal: bool,
}

/// Render `raw` and free it, without an owned copy in between.
///
/// # Safety
///
/// `raw` must have been filled by `module`'s `execute` and not yet freed. The returned `Response`
/// borrows nothing from it: the buffer is built before `response_free` runs.
#[must_use]
pub unsafe fn take(module: &LanguageModule, raw: &mut AbiResponse) -> Rendered {
    let outcome = raw.outcome;
    // SAFETY: the caller's contract — the pointers and lengths are valid until `response_free`.
    let body = unsafe { super::bytes(raw.body, raw.body_len) };
    let headers: &[AbiHeader] = if raw.headers.is_null() || raw.header_count == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract — `header_count` valid entries at `headers`.
        unsafe { std::slice::from_raw_parts(raw.headers, raw.header_count) }
    };
    let had_fatal = raw.had_fatal != 0;

    let mut stdout = Vec::with_capacity(body.len() + 64 * (headers.len() + 1));
    stdout.extend_from_slice(b"Status: ");
    write_status(&mut stdout, raw.status);
    stdout.extend_from_slice(b"\r\n");
    for header in headers {
        // SAFETY: the caller's contract — each pair is valid for its stated length.
        let (name, value) = unsafe {
            (
                abi::text(header.name, header.name_len),
                abi::text(header.value, header.value_len),
            )
        };
        write_header(&mut stdout, name, value);
    }
    stdout.extend_from_slice(b"\r\n");
    if outcome != abi::OUTCOME_BAILOUT {
        stdout.extend_from_slice(body);
    }

    // SAFETY: filled by `execute` and not freed before now; everything read from it has been copied
    // into `stdout`.
    unsafe { (module.response_free)(raw) };

    Rendered {
        response: finish(stdout, outcome),
        outcome,
        had_fatal,
    }
}

/// Render one module response into the bytes the FastCGI path produces.
///
/// The returned `Response` is the same type every other backend returns, which is what lets the
/// dispatcher, the relay policy and both front-ends treat this backend as an ordinary one, and its
/// `stdout` is what the front-end's parser reads.
#[must_use]
pub fn render(view: &ResponseView) -> Response {
    let mut stdout = Vec::with_capacity(view.body.len() + 64 * (view.headers.len() + 1));

    // The status line first. `outcome` decides whether there is one at all: a bailout has already had
    // its status forced to 500 by the module, and a timeout's body is a complete error page whose status
    // the module also set — so the field is the authority and this only renders it.
    stdout.extend_from_slice(b"Status: ");
    write_status(&mut stdout, view.status);
    stdout.extend_from_slice(b"\r\n");

    for header in &view.headers {
        write_header(&mut stdout, &header.name, &header.value);
    }
    stdout.extend_from_slice(b"\r\n");

    // A bailout's body is truncated and has already been reduced to nothing useful by the module, which
    // is what `body_is_trustworthy` reports. Sending it would deliver a page that stops mid-sentence
    // with a 200 shape, so the body is dropped and the response says the request failed.
    if view.body_is_trustworthy() {
        stdout.extend_from_slice(&view.body);
    }

    finish(stdout, view.outcome)
}

/// The same for an answer that arrived as separate parts rather than as a `ResponseView`.
///
/// # Why this is not a second implementation
///
/// A worker lane's response comes from the host's `send_response` callback — a status, a header list
/// and a body — rather than from [`ResponseView`], which also carries an outcome, a log and a fatal
/// flag that a worker's answer has none of. Building a `ResponseView` just to pass it here would mean
/// inventing an outcome for an answer that is by definition `OUTCOME_OK` (the script called
/// `send_response`; the loop continues), and inventing data to satisfy a struct is how two paths
/// start disagreeing.
///
/// So the CGI rendering is shared and the *classification* is not: a worker's response has no bailout
/// to declare, because the module reports that through its return value instead.
#[must_use]
pub fn render_parts(status: u16, headers: &[(String, String)], body: &[u8]) -> Response {
    render_borrowed(
        status,
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        body,
    )
}

/// [`render_parts`] over borrowed names and values, which is what the worker callback has.
///
/// A worker's headers arrive as one `(ptr, len)` pair each; turning them into `(String, String)` first
/// was two allocations and two copies per header, for strings that are rendered into the response buffer
/// and then dropped. The pair array outlives the callback, so rendering reads it directly.
#[must_use]
pub fn render_borrowed<'a>(
    status: u16,
    headers: impl IntoIterator<Item = (impl AsRef<str> + 'a, impl AsRef<str> + 'a)>,
    body: &[u8],
) -> Response {
    let headers = headers.into_iter();
    let mut stdout = Vec::with_capacity(body.len() + 64 * (headers.size_hint().0 + 1));
    stdout.extend_from_slice(b"Status: ");
    write_status(&mut stdout, i32::from(status));
    stdout.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        write_header(&mut stdout, name.as_ref(), value.as_ref());
    }
    stdout.extend_from_slice(b"\r\n");
    stdout.extend_from_slice(body);
    finish(stdout, abi::OUTCOME_OK)
}

/// Render the borrowed ABI pair array directly, without a per-header `String`.
#[must_use]
pub fn render_abi(status: u16, headers: &[AbiWorkerPair], body: &[u8]) -> Response {
    render_borrowed(
        status,
        headers.iter().map(|pair| {
            // SAFETY: the module promises each pair is valid for the duration of the callback that
            // owns `headers`, which is the caller's whole scope.
            unsafe {
                (
                    super::text(pair.name, pair.name_len),
                    super::text(pair.value, pair.value_len),
                )
            }
        }),
        body,
    )
}

/// Append one header, dropping the ones that cannot be rendered.
///
/// A header name or value containing CR or LF cannot be a header, and rendering it would let an
/// interpreter inject a header of its choosing into the block this server then parses. The module is
/// supposed to have refused these; dropping one here is the second line of that defence and it must not
/// be silent.
fn write_header(stdout: &mut Vec<u8>, name: &str, value: &str) {
    if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
        tracing::warn!(
            name = ?name,
            "a language module returned a response header containing a line break; it was dropped \
             rather than rendered into the header block"
        );
        return;
    }
    stdout.extend_from_slice(name.as_bytes());
    stdout.extend_from_slice(b": ");
    stdout.extend_from_slice(value.as_bytes());
    stdout.extend_from_slice(b"\r\n");
}

/// Finish the rendered block as the `Response` every other backend returns.
///
/// The buffer is **moved**, not parsed and copied: [`Response::stdout`] is a `Status:` header block, a
/// blank line and a body, which is exactly what was just rendered. Splitting it here only to reassemble
/// it — the shape this function used to have — cost a full copy of every response and a second scan of
/// its header block, to produce the same bytes.
fn finish(stdout: Vec<u8>, outcome: i32) -> Response {
    let mut end = EndRequest::complete();
    end.app_status = match outcome {
        abi::OUTCOME_OK => 0,
        abi::OUTCOME_EXIT => 1,
        abi::OUTCOME_BAILOUT => 2,
        abi::OUTCOME_TIMEOUT => 3,
        other => u32::try_from(other).unwrap_or(0),
    };
    Response {
        stdout,
        end: Some(end),
        ..Response::default()
    }
}

/// Write a status code and its reason phrase.
///
/// The phrase is written for the codes an application actually sets; anything else is written as the
/// number alone, which CGI allows and which the parse reads correctly. Guessing a reason phrase for an
/// arbitrary code would be this server inventing text a client reads.
fn write_status(out: &mut Vec<u8>, status: i32) {
    let code = u16::try_from(status).unwrap_or(500);
    let phrase = match code {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        418 => "I'm a teapot",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    };
    out.extend_from_slice(code.to_string().as_bytes());
    if !phrase.is_empty() {
        out.push(b' ');
        out.extend_from_slice(phrase.as_bytes());
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use volucer_fcgi::parse_response;

    fn view(status: i32, headers: &[(&str, &str)], body: &[u8]) -> ResponseView {
        ResponseView {
            outcome: abi::OUTCOME_OK,
            status,
            body: body.to_vec(),
            headers: headers
                .iter()
                .map(|(name, value)| abi::ResponseHeader {
                    name: (*name).to_string(),
                    value: (*value).to_string(),
                })
                .collect(),
            log: String::new(),
            had_fatal: false,
        }
    }

    #[test]
    fn a_status_and_headers_and_a_body_survive_the_round_trip() {
        let response = render(&view(
            202,
            &[("Content-Type", "text/plain"), ("X-A", "1")],
            b"hello",
        ));
        let (status, headers, body) = parse_response(&response.stdout);
        assert_eq!(status, 202);
        assert_eq!(body, b"hello");
        assert!(headers.contains(&("Content-Type", "text/plain")));
        assert!(headers.contains(&("X-A", "1")));
    }

    #[test]
    fn repeated_headers_stay_separate() {
        // The CGI shape carries repeats as separate lines, which is the only way a second `Set-Cookie`
        // survives a parse.
        let response = render(&view(
            200,
            &[("Set-Cookie", "a=1"), ("Set-Cookie", "b=2")],
            b"",
        ));
        let (_, headers, _) = parse_response(&response.stdout);
        let cookies: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| *name == "Set-Cookie")
            .map(|(_, value)| *value)
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }

    #[test]
    fn a_redirect_keeps_its_status_through_the_shared_rule() {
        // The rule that makes reusing the FastCGI parser worth it: a bare `Location` means 302. Here the
        // module already said 301, so the `Status:` line this function writes has to win — otherwise the
        // parser's own default would turn a permanent redirect into a temporary one.
        let response = render(&view(301, &[("Location", "/new")], b""));
        let (status, _, _) = parse_response(&response.stdout);
        assert_eq!(status, 301);
    }

    #[test]
    fn a_bailout_sends_no_body() {
        // A truncated body delivered as a complete one is a page that stops mid-sentence. The module
        // marks it, and this drops it.
        let mut bailout = view(500, &[("Content-Type", "text/html")], b"half a pa");
        bailout.outcome = abi::OUTCOME_BAILOUT;
        assert!(!bailout.body_is_trustworthy());
        let response = render(&bailout);
        let (status, _, body) = parse_response(&response.stdout);
        assert_eq!(status, 500);
        assert!(body.is_empty(), "got {body:?}");
    }

    #[test]
    fn a_timeout_keeps_the_error_page_the_module_composed() {
        // The opposite case, and the reason the two outcomes are distinct: a timeout's body is a
        // *complete* page, so it is delivered.
        let mut timeout = view(500, &[("Content-Type", "text/html")], b"<h1>Timeout</h1>");
        timeout.outcome = abi::OUTCOME_TIMEOUT;
        assert!(timeout.body_is_trustworthy());
        let response = render(&timeout);
        let (status, _, body) = parse_response(&response.stdout);
        assert_eq!(status, 500);
        assert_eq!(body, b"<h1>Timeout</h1>");
    }

    #[test]
    fn a_header_carrying_a_line_break_is_dropped_rather_than_rendered() {
        // Rendering it would put a header of the interpreter's choosing into the block this server then
        // parses, which is response splitting.
        let response = render(&view(
            200,
            &[("X-Bad", "value\r\nX-Injected: yes"), ("X-Good", "kept")],
            b"",
        ));
        let (_, headers, _) = parse_response(&response.stdout);
        assert!(
            !headers.iter().any(|(name, _)| *name == "X-Injected"),
            "the injected header must not appear: {headers:?}"
        );
        assert!(headers.contains(&("X-Good", "kept")));
    }

    #[test]
    fn an_empty_body_and_a_204_are_both_renderable() {
        let response = render(&view(204, &[], b""));
        let (status, _, body) = parse_response(&response.stdout);
        assert_eq!(status, 204);
        assert!(body.is_empty());
    }

    #[test]
    fn the_end_request_records_how_the_script_ended() {
        for (outcome, expected) in [
            (abi::OUTCOME_OK, 0),
            (abi::OUTCOME_EXIT, 1),
            (abi::OUTCOME_BAILOUT, 2),
            (abi::OUTCOME_TIMEOUT, 3),
        ] {
            let mut view = view(200, &[], b"");
            view.outcome = outcome;
            let response = render(&view);
            assert_eq!(
                response.app_status(),
                Some(expected),
                "outcome {outcome} must be distinguishable in the log"
            );
        }
    }

    #[test]
    fn a_status_with_no_reason_phrase_is_still_renderable() {
        // 599 is not a code with a phrase here, and guessing one would be inventing text a client reads.
        let response = render(&view(599, &[], b"x"));
        let (status, _, body) = parse_response(&response.stdout);
        assert_eq!(status, 599);
        assert_eq!(body, b"x");
    }
}
