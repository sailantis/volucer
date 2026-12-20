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
use std::time::Duration;

use volucer_module::abi::{AbiWorkerOps, AbiWorkerPair, AbiWorkerRequest, AbiWorkerResponse};
use volucer_module::LoadedModule;

use crate::error::ServerError;

use super::{lock, params, response, Completion, Job, Shared};

/// What a lane lends the module between its two callbacks.
///
/// # Why this has to exist
///
/// A per-request call hands the module a `RequestView` and waits for it to return, so the borrowed buffers
/// only have to outlive one call. A worker hands the module a request through one callback and receives the
/// answer through another, with the script running in between — so the pointers it was given must stay
/// valid across both.
///
/// Every `CString` here is kept because the ABI's pointers point into them, and the pair arrays are kept
/// because the request's `server`/`headers` pointers point into *those*. Dropping this struct is what ends
/// the request's visibility to PHP, which is why it is released at the start of the next iteration rather
/// than when the answer is sent: a shutdown function running after `send_response` may still read the body.
struct Handoff {
    method: CString,
    uri: CString,
    path: CString,
    query: CString,
    content_type: Option<CString>,
    cookie: Option<CString>,
    body: Vec<u8>,
    /// Every server entry as `name\0value\0`, and every header the same way.
    ///
    /// One buffer per list rather than a `CString` per name and per value: the module reads each part by
    /// its explicit length, but it also passes the name and value to an interpreter that reads them as C
    /// strings, so the terminators have to be there. Interleaving them costs one allocation per list
    /// instead of two per entry.
    server_arena: Vec<u8>,
    header_arena: Vec<u8>,
    server: Vec<AbiWorkerPair>,
    headers: Vec<AbiWorkerPair>,
    /// Where the answer goes. Taken by `send_response`, which is what makes a second answer impossible
    /// rather than merely unlikely: a module that answered twice would otherwise send two answers for one
    /// request, and the second would be delivered to whatever was waiting next.
    reply: Mutex<Option<Completion>>,
}

impl std::fmt::Debug for Handoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Summarised: an unbounded `Debug` over a 30 MiB upload is how a log line becomes an outage, and
        // the pointers are opaque anyway.
        f.debug_struct("Handoff")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("body_len", &self.body.len())
            .field("server", &self.server.len())
            .field("headers", &self.headers.len())
            .finish_non_exhaustive()
    }
}

impl Handoff {
    /// Build the handoff for one request, taking ownership of its answer route.
    fn build(name: &str, job: Job) -> Result<Self, ServerError> {
        let Job { mut request, reply } = job;
        // The body is taken out of the request rather than copied: the job is consumed here, and a
        // `clone` would be a second copy of an upload on every request that carries one.
        let body = std::mem::take(&mut request.body);
        let request = &request;
        let (uri, query) = params::uri_and_query(request);
        let path = uri.split('?').next().unwrap_or(uri);
        let (server, dropped) = params::pairs(&request.params);
        if !dropped.is_empty() {
            // Counted once per request rather than logged per entry: a deployment that sends one non-UTF-8
            // header sends it on every request, and a line per entry is how a log becomes useless.
            tracing::debug!(
                backend = %name,
                lost = dropped.total(),
                "some CGI entries could not cross into the interpreter"
            );
        }

        // The headers, taken from the `HTTP_` entries the front-end translated. That is the only form this
        // backend has — it never sees a raw header block — and a worker adapter wants them as headers
        // rather than reconstructing them from `$_SERVER`, which loses the original spelling.
        let headers: Vec<(&str, &str)> = request
            .params
            .iter()
            .filter_map(|(name, value)| {
                let rest = name.strip_prefix(b"HTTP_")?;
                Some((
                    std::str::from_utf8(rest).ok()?,
                    std::str::from_utf8(value).ok()?,
                ))
            })
            .collect();

        let bad = |field: &str| ServerError::Misconfigured {
            backend: name.to_string(),
            reason: format!(
                "the request's {field} contains a NUL and cannot cross into the interpreter"
            ),
        };
        let to_c = |field: &str, value: &str| CString::new(value).map_err(|_| bad(field));

        let method = to_c(
            "method",
            params::value(request, "REQUEST_METHOD").unwrap_or("GET"),
        )?;
        let uri_c = to_c("uri", uri)?;
        let path_c = to_c("path", path)?;
        let query_c = to_c("query", query)?;
        let content_type = match params::content_type(request) {
            Some(value) => Some(to_c("content_type", value)?),
            None => None,
        };
        let cookie = match params::cookie(request) {
            Some(value) => Some(to_c("cookie", value)?),
            None => None,
        };

        // Both lists go into one arena each, with a NUL after every part. The pair offsets are resolved
        // after the arenas are in the struct, because a `Vec` that is still being constructed is free to
        // move.
        let mut server_arena = Vec::with_capacity(arena_bytes(&server));
        let mut server_spans = Vec::with_capacity(server.len());
        for (entry_name, entry_value) in &server {
            if entry_name.contains('\0') || entry_value.contains('\0') {
                return Err(bad("server"));
            }
            server_spans.push(push_part(&mut server_arena, entry_name));
            server_spans.push(push_part(&mut server_arena, entry_value));
        }
        let mut header_arena = Vec::with_capacity(arena_bytes(&headers));
        let mut header_spans = Vec::with_capacity(headers.len());
        for (header_name, header_value) in &headers {
            if header_name.contains('\0') || header_value.contains('\0') {
                return Err(bad("header"));
            }
            header_spans.push(push_part(&mut header_arena, header_name));
            header_spans.push(push_part(&mut header_arena, header_value));
        }

        let mut handoff = Self {
            method,
            uri: uri_c,
            path: path_c,
            query: query_c,
            content_type,
            cookie,
            body,
            server: Vec::with_capacity(server.len()),
            headers: Vec::with_capacity(headers.len()),
            server_arena,
            header_arena,
            reply: Mutex::new(Some(reply)),
        };
        // Now that both arenas have stable addresses, point the pairs into them. Nothing may resize them
        // afterwards, and nothing does: they are only ever read from here on.
        //
        // SAFETY: both span lists were produced by `push_part` against the arena in `handoff`, which is
        // now in its final place and is never resized.
        unsafe {
            handoff.server = resolve_pairs(handoff.server_arena.as_ptr(), &server_spans);
            handoff.headers = resolve_pairs(handoff.header_arena.as_ptr(), &header_spans);
        }
        Ok(handoff)
    }

    /// The borrowed view the module reads.
    fn view(&self) -> AbiWorkerRequest {
        AbiWorkerRequest {
            method: self.method.as_ptr(),
            method_len: self.method.as_bytes().len(),
            uri: self.uri.as_ptr(),
            uri_len: self.uri.as_bytes().len(),
            path: self.path.as_ptr(),
            path_len: self.path.as_bytes().len(),
            query: self.query.as_ptr(),
            query_len: self.query.as_bytes().len(),
            content_type: self
                .content_type
                .as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr()),
            content_type_len: self.content_type.as_ref().map_or(0, |v| v.as_bytes().len()),
            cookie: self
                .cookie
                .as_ref()
                .map_or(std::ptr::null(), |v| v.as_ptr()),
            cookie_len: self.cookie.as_ref().map_or(0, |v| v.as_bytes().len()),
            body: if self.body.is_empty() {
                std::ptr::null()
            } else {
                self.body.as_ptr().cast()
            },
            body_len: self.body.len(),
            server: self.server.as_ptr(),
            server_count: self.server.len(),
            headers: self.headers.as_ptr(),
            header_count: self.headers.len(),
        }
    }

    /// Take the answer's destination. `None` on a second call, which is how a duplicated answer is
    /// dropped rather than misrouted.
    fn take_reply(&self) -> Option<Completion> {
        lock(&self.reply).take()
    }
}

/// How many bytes an arena needs for a list of pairs, including a terminator after every part.
fn arena_bytes(pairs: &[(&str, &str)]) -> usize {
    pairs
        .iter()
        .map(|(name, value)| name.len() + value.len() + 2)
        .sum()
}

/// Append one part and its terminator, returning where it starts and how long it is.
fn push_part(arena: &mut Vec<u8>, part: &str) -> (usize, usize) {
    let at = arena.len();
    arena.extend_from_slice(part.as_bytes());
    arena.push(0);
    (at, part.len())
}

/// Resolve a list of spans into the ABI's pairs, given the base address of the arena that holds them.
///
/// # Safety
///
/// Every span must have been produced by [`push_part`] against the same arena whose base is `base`, and
/// that arena must not move again.
unsafe fn resolve_pairs(base: *const u8, spans: &[(usize, usize)]) -> Vec<AbiWorkerPair> {
    spans
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[name, value]| {
            let (name_at, name_len) = *name;
            let (value_at, value_len) = *value;
            // SAFETY: each offset was recorded while filling this arena, so adding it stays inside the
            // allocation that the caller promised is still in place.
            AbiWorkerPair {
                name: unsafe { base.add(name_at) }.cast(),
                name_len,
                value: unsafe { base.add(value_at) }.cast(),
                value_len,
            }
        })
        .collect()
}

/// One lane's mutable state: the handoff it is currently lending.
///
/// Behind a `Box` and published to the module as its callback `context`. A lane owns exactly one, so two
/// lanes cannot reach each other's work — which they must not, because a worker answers the request *it*
/// was given and has no other way to name it.
pub(super) struct Lane {
    shared: Arc<Shared>,
    current: Mutex<Option<Handoff>>,
}

impl Lane {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            current: Mutex::new(None),
        }
    }

    /// Release the previous request's storage.
    ///
    /// Called at the top of `take_request`, *before* blocking, so an idle lane holds nothing belonging to
    /// a finished response. It is safe there because the previous iteration's `send_response` has already
    /// returned, which is the ABI's own boundary: after that, PHP's shutdown functions may still run, and
    /// they may read the body — which is precisely why this waits until the next iteration rather than
    /// clearing at `send_response` time.
    fn release_previous(&self) {
        let previous = lock(&self.current).take();
        if let Some(previous) = previous {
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
/// # Why this blocks
///
/// The module calls this from inside PHP on the lane's own thread. There is no runtime to yield to and
/// nothing else for the thread to do, so parking on the pool's condvar is both correct and free while idle
/// — the same wait a per-request lane does, seen from the other side.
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

    let Some(job) = super::pop(&lane.shared) else {
        // The pool closed. `0` is the documented "end your loop", which is a clean drain.
        return 0;
    };

    match lane.publish(job) {
        Ok(view) => {
            // SAFETY: `out` is writable, per the check above.
            unsafe { out.write(view) };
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
    let headers: Vec<(String, String)> = unsafe {
        if response.headers.is_null() || response.header_count == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(response.headers, response.header_count)
                .iter()
                .map(|pair| {
                    (
                        super::text(pair.name, pair.name_len).to_string(),
                        super::text(pair.value, pair.value_len).to_string(),
                    )
                })
                .collect()
        }
    };
    // SAFETY: as above.
    let body = unsafe { super::bytes(response.body, response.body_len) };

    // A status of zero or less means the script set none. `200` matches what every other backend here does
    // with an answer that states no status — `response::render_parts` still applies the CGI rule for a
    // `Location` header, which is why the status is passed through rather than reinterpreted.
    let status = if response.status > 0 {
        u16::try_from(response.status).unwrap_or(200)
    } else {
        200
    };

    reply.send(Ok(response::render_parts(status, &headers, body)));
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

    let lane = Box::new(Lane::new(Arc::clone(&shared)));
    let ops = AbiWorkerOps {
        take_request,
        send_response,
        // The address of the boxed lane, valid until `Box` is dropped at the end of this function.
        context: (&*lane as *const Lane).cast_mut().cast::<c_void>(),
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
