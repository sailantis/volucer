//! Worker lanes: a resident application per lane instead of a request lifecycle per request.
//!
//! # What this changes, and what it does not
//!
//! Both modes are in-process, and neither pays a socket, a frame or a serialization. The difference is
//! *where the application's bootstrap runs*:
//!
//! - `per_request` runs `php_request_startup()`, the script, and `php_request_shutdown()` for every HTTP
//!   request. Every request pays autoload, container construction, route compilation and whatever else an
//!   application does at boot.
//! - `worker` runs the entrypoint **once per lane**, inside one resident PHP request. The script then
//!   loops, calling back into this process for each request. Boot happens once per lane.
//!
//! For a real PHP application the bootstrap is most of the request's cost, which is why a resident worker
//! is the shape that competes with the dedicated servers on their own terms. It is also the shape that has
//! to be honest about its semantics: state survives between requests, so the module is the only thing that
//! can clear the state that should not survive.
//!
//! # Why the queue is the same one
//!
//! A worker lane does not receive work — it *asks* for it, from inside PHP, by blocking in this host's
//! `take_request` callback. That inverts the per-request flow, and the tempting response is to build a
//! second queue with the polarity reversed.
//!
//! That would be a mistake. Admission, closing, the in-flight counter and the [`Completion`] handshake are
//! properties of *the pool*, not of who pulls. A lane blocking in `take_request` is doing exactly what a
//! per-request lane does when it pops the queue — waiting for a job — except that PHP is suspended above it
//! rather than below it. So the worker arm is the per-request arm with the pop moved into a callback, and
//! everything else is the code that was already there.
//!
//! # What is genuinely new, and only this
//!
//! 1. A request's borrowed pointers must stay valid across **two** callbacks with PHP running in between,
//!    not across one call. So the backing storage lives in the lane, not on a stack frame.
//! 2. The module can end its loop, and ending it means the thread is gone. The pool promised `lanes` of
//!    concurrency, so a lane that ends has to be accounted for rather than silently lowering it.
//! 3. A module reports how the loop ended, and a bailout means the thread cannot be reused at all.

use std::ffi::{c_int, c_void, CString};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use volucer_fcgi::Response;
use volucer_module::abi::{
    websocket, AbiHeader, AbiWorkerOps, AbiWorkerPair, AbiWorkerRequest, AbiWorkerRequestV1,
    AbiWorkerRequestWs, AbiWorkerResponse,
};
use volucer_module::LoadedModule;

use crate::error::ServerError;

use super::{lock, params, response, Answer, BodySource, Completion, Job, Shared};

/// What a lane lends the module between its two callbacks.
///
/// # Why this has to exist
///
/// A per-request call hands the module a `RequestView` and waits for it to return, so the borrowed buffers
/// only have to outlive one call. A worker hands the module a request through one callback and receives the
/// answer through another, with the script running in between — so the pointers it was given must stay
/// valid across both.
///
/// **Every string this request lends lives in one arena** — a single `Vec<u8>` of NUL-terminated parts —
/// and the pair arrays point into it. One allocation for the whole request, where a `CString` per scalar
/// field plus two arenas plus two span lists was seven allocations. Dropping this struct is what ends the
/// request's visibility to PHP, which is why it is released at the start of the next iteration rather
/// than when the answer is sent: a shutdown function running after `send_response` may still read the body.
struct Handoff {
    /// Every NUL-terminated string the request lends the module, in the order the scalars were pushed and
    /// then each pair as `name\0value\0`. Its base address is fixed once `build` returns: nothing resizes
    /// it afterwards.
    arena: Vec<u8>,
    /// `(offset, len)` of each scalar field inside [`Handoff::arena`]. `None` is an absent field, which
    /// the ABI spells as a NULL pointer.
    method: (usize, usize),
    uri: (usize, usize),
    path: (usize, usize),
    query: (usize, usize),
    content_type: Option<(usize, usize)>,
    cookie: Option<(usize, usize)>,
    body: Vec<u8>,
    /// The streamed request body, when the job came with one.
    body_source: Option<BodySource>,
    /// The chunk most recently handed to `read_body`, and how much of it PHP has taken.
    body_chunk: Vec<u8>,
    body_chunk_offset: usize,
    /// The relay policy for an answer this request may stream.
    relay: volucer_fcgi::Relay,
    /// When the request was published, for the streamed response's time-to-first-byte.
    started: Instant,
    server: Vec<AbiWorkerPair>,
    headers: Vec<AbiWorkerPair>,
    /// The WebSocket event the request reports, if any. `None` on every ordinary request.
    websocket: Option<volucer_fcgi::WebSocketEvent>,
    /// Where the answer goes. Taken by `send_response` (or `open_response` for a streamed
    /// response), which is what makes a second answer impossible rather than merely unlikely: a
    /// module that answered twice would otherwise send two answers for one request, and the second
    /// would be delivered to whatever was waiting next.
    reply: Mutex<Option<Completion>>,
    /// The open streamed response, if `stream_begin()` was called for this request.
    stream: Mutex<Option<StreamState>>,
}

/// One streamed response in progress.
struct StreamState {
    verdict: crate::relay::Verdict,
    /// `Some` when the answer is relayed chunk by chunk; `None` when the host buffers it (the
    /// relay policy refused).
    sender: Option<crate::relay::Sender>,
    /// The rendered head (`Status:` + headers), for the buffered fallback.
    head: Vec<u8>,
    /// The body collected in the buffered fallback.
    body: Vec<u8>,
}

impl std::fmt::Debug for Handoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Summarised: an unbounded `Debug` over a 30 MiB upload is how a log line becomes an outage, and
        // the pointers are opaque anyway.
        f.debug_struct("Handoff")
            .field("arena_len", &self.arena.len())
            .field("body_len", &self.body.len())
            .field("server", &self.server.len())
            .field("headers", &self.headers.len())
            .finish_non_exhaustive()
    }
}

/// A resolved pair that still holds offsets into the arena, so the pointers can be fixed up after the
/// arena is in its final place.
struct PairSpan {
    name: (usize, usize),
    value: (usize, usize),
}

impl Handoff {
    /// Build the handoff for one request, taking ownership of its answer route.
    fn build(name: &str, job: Job) -> Result<Self, ServerError> {
        let Job {
            mut request,
            body: body_source,
            relay,
            reply,
        } = job;
        // The body is taken out of the request rather than copied: the job is consumed here, and a
        // `clone` would be a second copy of an upload on every request that carries one.
        let body = if body_source.is_some() {
            Vec::new()
        } else {
            std::mem::take(&mut request.body)
        };
        let websocket = request.websocket;
        let request = &request;
        let (uri, query) = params::uri_and_query(request);
        let path = uri.split('?').next().unwrap_or(uri);

        let bad = |field: &str| ServerError::Misconfigured {
            backend: name.to_string(),
            reason: format!(
                "the request's {field} contains a NUL and cannot cross into the interpreter"
            ),
        };
        fn field<'a>(
            bad: &dyn Fn(&str) -> ServerError,
            name: &str,
            value: &'a str,
        ) -> Result<&'a str, ServerError> {
            if value.contains('\0') {
                Err(bad(name))
            } else {
                Ok(value)
            }
        }
        let method = field(
            &bad,
            "method",
            params::value(request, "REQUEST_METHOD").unwrap_or("GET"),
        )?;
        let uri = field(&bad, "uri", uri)?;
        let path = field(&bad, "path", path)?;
        let query = field(&bad, "query", query)?;
        let content_type = params::content_type(request)
            .map(|value| field(&bad, "content_type", value))
            .transpose()?;
        let cookie = params::cookie(request)
            .map(|value| field(&bad, "cookie", value))
            .transpose()?;

        // One pass over the environment: the scalars go into the arena first, then the pair lists. The
        // entries are validated the way `params::pairs` validates them — a name or value that is not
        // UTF-8, a name that is empty, or either containing a NUL is counted as dropped — so the loss
        // is reported once per request rather than silently.
        let mut arena = Vec::with_capacity(
            method.len()
                + uri.len()
                + path.len()
                + query.len()
                + content_type.map_or(0, |v| v.len() + 1)
                + cookie.map_or(0, |v| v.len() + 1)
                + 6
                + request
                    .params
                    .iter()
                    .map(|(name, value)| name.len() + value.len() + 2)
                    .sum::<usize>(),
        );
        let push = |arena: &mut Vec<u8>, part: &str| {
            let at = arena.len();
            arena.extend_from_slice(part.as_bytes());
            arena.push(0);
            (at, part.len())
        };
        let method = push(&mut arena, method);
        let uri = push(&mut arena, uri);
        let path = push(&mut arena, path);
        let query = push(&mut arena, query);
        let content_type = content_type.map(|value| push(&mut arena, value));
        let cookie = cookie.map(|value| push(&mut arena, value));

        let mut dropped = params::Dropped::default();
        let mut server: Vec<PairSpan> = Vec::with_capacity(request.params.len());
        let mut headers: Vec<PairSpan> = Vec::with_capacity(request.params.len());
        for (name, value) in &request.params {
            let (Ok(name), Ok(value)) = (std::str::from_utf8(name), std::str::from_utf8(value))
            else {
                dropped.unusable += 1;
                continue;
            };
            if name.is_empty() {
                dropped.unusable += 1;
                continue;
            }
            if name.contains('\0') || value.contains('\0') {
                dropped.nul += 1;
                continue;
            }
            // The `HTTP_` entries are the worker's headers: the only form this backend has of them. The
            // prefix is stripped because a worker adapter wants headers rather than `$_SERVER` names.
            let (list, name) = match name.strip_prefix("HTTP_") {
                Some(rest) => (&mut headers, rest),
                None => (&mut server, name),
            };
            list.push(PairSpan {
                name: push(&mut arena, name),
                value: push(&mut arena, value),
            });
        }
        if !dropped.is_empty() {
            tracing::debug!(
                backend = %name,
                lost = dropped.total(),
                "some CGI entries could not cross into the interpreter"
            );
        }

        // The arena is now at its final length and is never resized again, so its base address is fixed
        // and the pair pointers can be resolved against it.
        let base = arena.as_ptr();
        let resolve = |pairs: &[PairSpan]| -> Vec<AbiWorkerPair> {
            pairs
                .iter()
                .map(|pair| {
                    // SAFETY: each offset was recorded while filling `arena`; the arena is owned by the
                    // struct this is building and does not reallocate afterwards.
                    AbiWorkerPair {
                        name: unsafe { base.add(pair.name.0) }.cast(),
                        name_len: pair.name.1,
                        value: unsafe { base.add(pair.value.0) }.cast(),
                        value_len: pair.value.1,
                    }
                })
                .collect()
        };
        let server = resolve(&server);
        let headers = resolve(&headers);

        Ok(Self {
            arena,
            method,
            uri,
            path,
            query,
            content_type,
            cookie,
            body,
            body_source,
            body_chunk: Vec::new(),
            body_chunk_offset: 0,
            relay,
            started: Instant::now(),
            server,
            headers,
            websocket,
            reply: Mutex::new(Some(reply)),
            stream: Mutex::new(None),
        })
    }

    /// The borrowed view the module reads.
    fn view(&self) -> AbiWorkerRequest {
        let base = self.arena.as_ptr();
        // SAFETY: every recorded span lies inside `arena`, which is never resized after `build`.
        let at = |(offset, _len): (usize, usize)| unsafe { base.add(offset) };
        let (ws_kind, ws_connection, ws_binary) = match self.websocket {
            Some(event) => (
                match event.kind {
                    volucer_fcgi::WebSocketEvent::OPEN => websocket::OPEN,
                    volucer_fcgi::WebSocketEvent::MESSAGE => websocket::MESSAGE,
                    volucer_fcgi::WebSocketEvent::CLOSE => websocket::CLOSE,
                    _ => websocket::NONE,
                },
                event.connection,
                i32::from(event.binary),
            ),
            None => (websocket::NONE, 0, 0),
        };
        AbiWorkerRequest {
            method: at(self.method).cast(),
            method_len: self.method.1,
            uri: at(self.uri).cast(),
            uri_len: self.uri.1,
            path: at(self.path).cast(),
            path_len: self.path.1,
            query: at(self.query).cast(),
            query_len: self.query.1,
            content_type: self
                .content_type
                .map_or(std::ptr::null(), |span| at(span).cast::<std::ffi::c_char>()),
            content_type_len: self.content_type.map_or(0, |span| span.1),
            cookie: self
                .cookie
                .map_or(std::ptr::null(), |span| at(span).cast::<std::ffi::c_char>()),
            cookie_len: self.cookie.map_or(0, |span| span.1),
            body: if self.body_source.is_some() || self.body.is_empty() {
                std::ptr::null()
            } else {
                self.body.as_ptr().cast()
            },
            body_len: if self.body_source.is_some() {
                0
            } else {
                self.body.len()
            },
            server: self.server.as_ptr(),
            server_count: self.server.len(),
            headers: self.headers.as_ptr(),
            header_count: self.headers.len(),
            ws_connection,
            ws_kind,
            ws_binary,
            body_streamed: i32::from(self.body_source.is_some()),
        }
    }

    /// Take the answer's destination. `None` on a second call, which is how a duplicated answer is
    /// dropped rather than misrouted.
    fn take_reply(&self) -> Option<Completion> {
        lock(&self.reply).take()
    }
}

/// One lane's mutable state: the handoff it is currently lending.
///
/// Behind a `Box` and published to the module as its callback `context`. A lane owns exactly one, so two
/// lanes cannot reach each other's work — which they must not, because a worker answers the request *it*
/// was given and has no other way to name it.
pub(super) struct Lane {
    shared: Arc<Shared>,
    current: Mutex<Option<Handoff>>,
    /// The module advertises the extended `vm_worker_request` with the WebSocket fields; writing it
    /// to an older module's shorter request would overrun the module's storage.
    websocket_event: bool,
    /// The module advertises the trailing `body_streamed` field of `vm_worker_request`.
    stream_request_body: bool,
}

impl Lane {
    pub(super) fn new(
        shared: Arc<Shared>,
        websocket_event: bool,
        stream_request_body: bool,
    ) -> Self {
        Self {
            shared,
            current: Mutex::new(None),
            websocket_event,
            stream_request_body,
        }
    }

    /// Release the previous request's storage.
    ///
    /// Called at the top of `take_request`, *before* blocking, so an idle lane holds nothing belonging to
    /// a finished response. It is safe there because the previous iteration's `send_response` has already
    /// returned, which is the ABI's own boundary: after that, PHP's shutdown functions may still run, and
    /// they may read the body — which is precisely why this waits until the next iteration rather than
    /// clearing at `send_response` time.
    pub(super) fn release_previous(&self) {
        let previous = lock(&self.current).take();
        if let Some(previous) = previous {
            // A streamed response the lane stopped producing mid-way (a bailout, an exit, or a
            // script that looped): close its channel as truncated rather than leaving the client
            // waiting on a body that will never end.
            if let Some(state) = lock(&previous.stream).take() {
                if state.sender.is_some() {
                    state.verdict.publish(&[], false);
                }
            }
            // A request that was published but never answered. The lane is about to ask for the next one,
            // so the caller waiting on this one must be told it will not get an answer rather than wait
            // for the deadline.
            if let Some(reply) = previous.take_reply() {
                reply.send(Err(ServerError::Embedded {
                    backend: self.shared.name.clone(),
                    reason: "the worker loop advanced past this request without answering it"
                        .to_string(),
                }));
            }
        }
    }

    /// Publish one job for the module to read.
    fn publish(&self, job: Job) -> Result<AbiWorkerRequest, ServerError> {
        let handoff = Handoff::build(&self.shared.name, job)?;
        let view = handoff.view();
        *lock(&self.current) = Some(handoff);
        Ok(view)
    }
}

/// The host's `take_request` callback: pop the queue, publish the request, return.
///
/// # Why this blocks, and what it drives
///
/// The module calls this from inside PHP on the lane's own thread. In an `embedded_language` pool, and
/// in a threaded prefork worker, that thread has nothing else to do, so parking on the pool's condvar is
/// both correct and free while idle. In an inline prefork worker there is **no other thread**: this is
/// the only one, and it must run the HTTP runtime while PHP waits — see [`super::pop_inline`]. Either
/// way, `0` ends PHP's loop when the pool closes or the worker is asked to stop.
///
/// # Safety
///
/// `out` must be writable, and `context` must be the [`Lane`] this thread published.
pub(super) unsafe extern "C" fn take_request(
    out: *mut AbiWorkerRequest,
    context: *mut c_void,
) -> c_int {
    if out.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: the pointer is this lane's own, published by `run_lane` and alive for the whole call.
    let lane = unsafe { &*context.cast::<Lane>() };

    lane.release_previous();

    let job = match lane.shared.inline() {
        // A forked prefork worker has no second thread to wait on: PHP is the main thread, and the
        // runtime that accepts, parses and answers is driven here while PHP waits for work.
        Some(reactor) => super::pop_inline(&lane.shared, reactor),
        None => super::pop(&lane.shared),
    };
    let Some(job) = job else {
        // The pool closed. `0` is the documented "end your loop", which is a clean drain.
        return 0;
    };

    match lane.publish(job) {
        Ok(view) => {
            // SAFETY: `out` is writable, per the check above. A module without the capability has
            // the shorter storage, so only the prefix it knows is written.
            if lane.stream_request_body {
                unsafe { out.write(view) };
            } else if lane.websocket_event {
                let legacy = AbiWorkerRequestWs::from(&view);
                unsafe { out.cast::<AbiWorkerRequestWs>().write(legacy) };
            } else {
                let legacy = AbiWorkerRequestV1::from(&view);
                unsafe { out.cast::<AbiWorkerRequestV1>().write(legacy) };
            }
            1
        }
        Err(error) => {
            // A request that cannot cross is answered here rather than dropped: the caller is waiting,
            // and a lane that answers nothing is a request that times out with no explanation.
            //
            // It goes to the pool's in-flight accounting through `publish`'s error path, so the counter
            // still matches. Returning `-1` ends the loop, which is right: this request's shape is a fact
            // about the client, but a lane whose handoff cannot be built at all is not a lane this pool
            // can vouch for.
            tracing::warn!(backend = %lane.shared.name, "a request could not be handed to a worker lane: {error}");
            -1
        }
    }
}

/// The host's `send_response` callback: hand one answer to the waiting dispatcher.
///
/// # Safety
///
/// `response` must be valid for the call, and `context` must be the [`Lane`] this thread published.
pub(super) unsafe extern "C" fn send_response(
    response: *const AbiWorkerResponse,
    context: *mut c_void,
) {
    if response.is_null() || context.is_null() {
        return;
    }
    // SAFETY: as above.
    let lane = unsafe { &*context.cast::<Lane>() };
    // SAFETY: the module promises a valid response for the duration of the call.
    let response = unsafe { &*response };

    // The request this answers, taken from the lane's own slot: a worker answers the request it was given,
    // and the lane gave exactly one.
    let Some(reply) = lock(&lane.current).as_ref().and_then(Handoff::take_reply) else {
        // An answer with no request — a module bug. Logged rather than ignored, because the request it
        // belonged to is now waiting for a deadline that will report nothing about the cause.
        tracing::error!(
            backend = %lane.shared.name,
            "a worker lane delivered a response but no request was in flight"
        );
        return;
    };

    // SAFETY: the module promises every pointer is valid for this call.
    let headers: &[AbiWorkerPair] = unsafe {
        if response.headers.is_null() || response.header_count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(response.headers, response.header_count)
        }
    };
    // SAFETY: as above.
    let body = unsafe { super::bytes(response.body, response.body_len) };

    // A status of zero or less means the script set none. `200` matches what every other backend here does
    // with an answer that states no status — `response::render_abi` still applies the CGI rule for a
    // `Location` header, which is why the status is passed through rather than reinterpreted.
    let status = if response.status > 0 {
        u16::try_from(response.status).unwrap_or(200)
    } else {
        200
    };

    reply.send(Ok(Answer::Buffered(response::render_abi(
        status, headers, body,
    ))));
    // In an inline prefork worker the waiter's task was scheduled on the thread that is about to
    // return to PHP. The next `take_request` gives the runtime one scheduling pass so the response is
    // written before PHP begins the next request; without this a burst of queued jobs would delay
    // every response until the queue drained. A lane pool with its own runtime thread has nothing to
    // flush here.
    if lane.shared.inline().is_some() {
        lane.shared.needs_flush.store(true, Ordering::Release);
    }
}

/// Map a body pull failure to the ABI's negative codes.
fn body_error_code(error: &volucer_worker::WorkerError) -> c_int {
    match error {
        volucer_worker::WorkerError::BodyTooLarge { .. } => -2,
        volucer_worker::WorkerError::Closed(reason) if reason.contains("no data for") => -3,
        _ => -1,
    }
}

/// The host's `read_body` callback for a streamed request body.
///
/// # Safety
///
/// `data`/`len` must be writable and `context` the [`Lane`] this thread published.
pub(super) unsafe extern "C" fn read_body(
    data: *mut *const std::ffi::c_char,
    len: *mut usize,
    max: usize,
    context: *mut c_void,
) -> c_int {
    if data.is_null() || len.is_null() || context.is_null() {
        return -1;
    }
    // SAFETY: as in `take_request`.
    let lane = unsafe { &*context.cast::<Lane>() };
    let mut guard = lock(&lane.current);
    let Some(handoff) = guard.as_mut() else {
        return -1;
    };
    if handoff.body_chunk_offset >= handoff.body_chunk.len() {
        loop {
            handoff.body_chunk.clear();
            handoff.body_chunk_offset = 0;
            let Some(source) = handoff.body_source.as_mut() else {
                return 0;
            };
            match source() {
                Ok(Some(chunk)) if chunk.is_empty() => continue,
                Ok(Some(chunk)) => {
                    handoff.body_chunk = chunk;
                    break;
                }
                Ok(None) => return 0,
                Err(error) => return body_error_code(&error),
            }
        }
    }
    let remaining = &handoff.body_chunk[handoff.body_chunk_offset..];
    let take = remaining.len().min(max);
    if take == 0 {
        return 0;
    }
    // SAFETY: the pointers are writable and the chunk lives in the handoff until the next read.
    unsafe {
        *data = remaining.as_ptr().cast();
        *len = take;
    }
    handoff.body_chunk_offset += take;
    1
}

/// The host's `open_response` callback: start a streamed response, or decide to buffer it.
///
/// # Safety
///
/// `headers` must hold `header_count` valid pairs and `context` the [`Lane`].
pub(super) unsafe extern "C" fn open_response(
    status: c_int,
    headers: *const AbiHeader,
    header_count: usize,
    context: *mut c_void,
) -> c_int {
    if context.is_null() {
        return -1;
    }
    // SAFETY: as in `take_request`.
    let lane = unsafe { &*context.cast::<Lane>() };
    let mut guard = lock(&lane.current);
    let Some(handoff) = guard.as_mut() else {
        return -1;
    };
    if lock(&handoff.stream).is_some() {
        return -1;
    }
    // SAFETY: the module promises `header_count` valid pairs for the call. `AbiHeader` and
    // `AbiWorkerPair` have the same `#[repr(C)]` layout.
    let pairs: &[AbiWorkerPair] = unsafe {
        if headers.is_null() || header_count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(headers.cast::<AbiWorkerPair>(), header_count)
        }
    };
    let status = if status > 0 {
        u16::try_from(status).unwrap_or(200)
    } else {
        200
    };
    let rendered = response::render_abi(status, pairs, &[]);
    let (parsed_status, parsed) = volucer_fcgi::parse_response_headers(&rendered.stdout);
    let head_duration = handoff.started.elapsed();
    let verdict = crate::relay::Verdict::new();
    let accepted = handoff.relay.admits(parsed_status, &parsed);

    let mut state = StreamState {
        verdict: verdict.clone(),
        sender: None,
        head: rendered.stdout.clone(),
        body: Vec::new(),
    };
    if accepted {
        let (sender, chunks) = crate::relay::channel();
        let Some(reply) = handoff.take_reply() else {
            return -1;
        };
        reply.send(Ok(Answer::Streamed {
            head: rendered,
            head_duration,
            chunks,
            verdict,
        }));
        state.sender = Some(sender);
    }
    *lock(&handoff.stream) = Some(state);
    if accepted {
        1
    } else {
        0
    }
}

/// The host's `write_response_chunk` callback.
///
/// # Safety
///
/// `data` must hold `len` valid bytes and `context` the [`Lane`].
pub(super) unsafe extern "C" fn write_response_chunk(
    data: *const std::ffi::c_char,
    len: usize,
    context: *mut c_void,
) -> c_int {
    if context.is_null() {
        return -1;
    }
    // SAFETY: as in `take_request`.
    let lane = unsafe { &*context.cast::<Lane>() };
    let guard = lock(&lane.current);
    let Some(handoff) = guard.as_ref() else {
        return -1;
    };
    // SAFETY: the module promises `len` valid bytes for the call.
    let chunk: &[u8] = if data.is_null() || len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }
    };
    let mut stream_guard = lock(&handoff.stream);
    let Some(state) = stream_guard.as_mut() else {
        return -1;
    };
    if let Some(sender) = state.sender.as_ref() {
        // Bounded channel: parking the lane is the backpressure. `futures::executor::block_on`
        // works inside a tokio runtime too, where `Sender::blocking_send` would panic.
        match futures::executor::block_on(sender.reserve()) {
            Ok(permit) => {
                permit.send(bytes::Bytes::copy_from_slice(chunk));
                1
            }
            // Receiver gone: the client disconnected. Zero lets the script stop producing.
            Err(_) => 0,
        }
    } else {
        state.body.extend_from_slice(chunk);
        1
    }
}

/// The host's `end_response` callback.
///
/// # Safety
///
/// `context` must be the [`Lane`].
pub(super) unsafe extern "C" fn end_response(complete: c_int, context: *mut c_void) {
    if context.is_null() {
        return;
    }
    // SAFETY: as in `take_request`.
    let lane = unsafe { &*context.cast::<Lane>() };
    let guard = lock(&lane.current);
    let Some(handoff) = guard.as_ref() else {
        return;
    };
    let Some(state) = lock(&handoff.stream).take() else {
        return;
    };
    if let Some(sender) = state.sender {
        state.verdict.publish(&[], complete != 0);
        drop(sender);
        return;
    }
    if complete == 0 {
        if let Some(reply) = handoff.take_reply() {
            reply.send(Err(ServerError::Embedded {
                backend: lane.shared.name.clone(),
                reason: "the script truncated a streamed response".to_string(),
            }));
        }
        return;
    }
    let mut stdout = state.head;
    stdout.extend_from_slice(&state.body);
    let response = Response {
        stdout,
        end: Some(volucer_fcgi::EndRequest::complete()),
        ..Response::default()
    };
    if let Some(reply) = handoff.take_reply() {
        reply.send(Ok(Answer::Buffered(response)));
    }
}

/// Serve one lane until its loop ends.
///
/// `ready` reports a failure that must fail the *backend* rather than a request: a module without a worker
/// entry point, or an engine that cannot attach this thread, is a deployment problem that cannot fix itself
/// while the process runs.
pub(super) fn run_lane(
    index: usize,
    module: Arc<LoadedModule>,
    shared: Arc<Shared>,
    entrypoint: &std::path::Path,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    timeout: Duration,
    adopt: bool,
) {
    if adopt {
        let Some(adopt) = module.functions().adopt_after_fork else {
            let _ = ready.send(Err(
                "the module does not export vm_adopt_after_fork, which embedded_prefork requires"
                    .to_string(),
            ));
            return;
        };
        // SAFETY: this is a forked child, and this is the first thing the lane does before
        // attaching or serving.
        let rc = unsafe { adopt() };
        if rc != super::abi::OK {
            let _ = ready.send(Err(format!(
                "interpreter lane {index} could not adopt the inherited engine: {}",
                module.last_error()
            )));
            return;
        }
    }
    // SAFETY: registering before the first request on this thread, as the ABI requires.
    let rc = unsafe { (module.functions().thread_attach)() };
    if rc != super::abi::OK {
        let _ = ready.send(Err(format!(
            "interpreter lane {index} could not register with the engine: {}",
            module.last_error()
        )));
        return;
    }

    let Some(worker) = module.worker().copied() else {
        // The configuration asked for worker mode and the module cannot run it. Reported as a backend
        // failure with the reason, because falling back to per-request would serve the application one
        // request at a time while the operator believes it is booting once.
        let _ = ready.send(Err(format!(
            "{} was asked for mode = \"worker\" but does not export vm_worker_run; build it with worker \
             support, or set mode = \"per_request\"",
            module.path().display()
        )));
        // SAFETY: this thread attached above and detaches exactly once.
        unsafe { (module.functions().thread_detach)() };
        return;
    };

    // The path must survive the whole call: the module keeps it for the resident request's
    // `SG(request_info).path_translated`.
    let entrypoint_path = entrypoint.to_path_buf();
    let entrypoint = match CString::new(entrypoint.to_string_lossy().as_bytes()) {
        Ok(path) => path,
        Err(_) => {
            let _ = ready.send(Err(format!(
                "the worker entrypoint {} contains a NUL byte",
                entrypoint.display()
            )));
            // SAFETY: as above.
            unsafe { (module.functions().thread_detach)() };
            return;
        }
    };

    let lane = Box::new(Lane::new(
        Arc::clone(&shared),
        worker.websocket_event,
        worker.stream_request_body,
    ));
    let ops = AbiWorkerOps {
        take_request,
        send_response,
        // The address of the boxed lane, valid until `Box` is dropped at the end of this function.
        context: (&*lane as *const Lane).cast_mut().cast::<c_void>(),
        read_body: Some(read_body),
        open_response: Some(open_response),
        write_response_chunk: Some(write_response_chunk),
        end_response: Some(end_response),
    };

    // Everything that can fail at startup has been checked, so the pool may begin admitting requests.
    let _ = ready.send(Ok(()));

    // SAFETY: `entrypoint` outlives the call and `ops.context` points at `lane`, which does too — which is
    // exactly what the ABI requires of a host.
    let code = unsafe { (worker.run)(entrypoint.as_ptr(), &ops) };

    match code {
        super::abi::OK => tracing::debug!(
            backend = %shared.name,
            lane = index,
            "worker lane ended its loop"
        ),
        super::abi::OUTCOME_EXIT => tracing::warn!(
            backend = %shared.name,
            lane = index,
            "the worker entrypoint called exit() while a request was in flight; that request was \
             answered 500 and the lane is ending"
        ),
        super::abi::OUTCOME_BAILOUT | super::abi::OUTCOME_TIMEOUT => tracing::error!(
            backend = %shared.name,
            lane = index,
            "the worker entrypoint bailed out; the resident request cannot be repaired, so the lane \
             is ending"
        ),
        other => tracing::error!(
            backend = %shared.name,
            lane = index,
            code = other,
            "the worker entrypoint could not run: {}",
            module.last_error()
        ),
    }

    // Any request still published was never answered. Its caller must learn that rather than wait for a
    // deadline that would report the wrong cause — the lane died, and that is what it should say.
    lane.release_previous();

    // The lane is gone, so the pool has one fewer. Recorded rather than merely logged: the concurrency the
    // configuration promised is now a fiction, and `check`/status has to be able to say so.
    shared.lanes_lost.fetch_add(1, Ordering::Relaxed);
    shared.live.fetch_sub(1, Ordering::AcqRel);

    // SAFETY: this thread attached above, and detaches exactly once, here.
    unsafe { (module.functions().thread_detach)() };

    // Hand the slot to a fresh lane. Detaching first is deliberate: the replacement gets its own thread
    // and its own registration, and this one must not leave an interpreter attachment behind for it to
    // inherit. `replace_lane` refuses once the pool is closing, so a drain never gains a lane.
    let entrypoint = Arc::new(entrypoint_path);
    super::replace_lane(
        index,
        &module,
        &shared,
        volucer_core::config::EmbeddedMode::Worker,
        &Some(entrypoint),
        timeout,
    );
}
