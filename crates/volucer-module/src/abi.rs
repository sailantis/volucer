//! The module ABI, mirrored from the C header.
//!
//! Every type here is `#[repr(C)]` and every constant is the same number the header uses. This module
//! exists so the host's idea of the layout is written down once and checked by the compiler, rather
//! than being re-derived at each call site.
//!
//! # What is *not* here
//!
//! No language, no interpreter, no PHP. A `volucer-module` caller loads a shared object, checks its
//! ABI, and exchanges requests. Which language that is shows up only in [`ModuleIdentity`]'s strings,
//! which are data rather than types.

use std::ffi::{c_char, c_int, c_long, c_void};

/// The ABI this build speaks.
///
/// A module that reports anything else is refused before its other entry points are called. The
/// number is a *major* version: additions ride a new symbol name or a new field the header marks as
/// `reserved`, never a reinterpretation of an existing one.
///
/// That is why worker mode did not move it. `vm_capabilities` and `vm_worker_run` are **optional
/// symbols**, resolved if present and absent if not, and a module built before they existed keeps
/// loading and keeps serving per-request work.
///
/// The WebSocket fields appended to [`AbiWorkerRequest`] follow the same rule through
/// [`capabilities::WEBSOCKET_EVENT`]: a host writes the longer struct only to a module that
/// advertises the capability (its `vm_worker_request` can receive it), and writes the
/// [`AbiWorkerRequestV1`] prefix otherwise. A new module under an older host receives the shorter
/// prefix into its zero-initialised struct, which leaves `ws_kind` as [`websocket::NONE`].
pub const ABI_VERSION: c_int = 1;

/// The `VM_CAP_*` bits, shared with the header.
///
/// A capability says an optional entry point exists, not that the engine can be talked into using
/// it. `vm_capabilities` is the module's own statement about what it exports.
pub mod capabilities {
    /// `vm_worker_run` is exported and the engine can keep one PHP request alive across many.
    pub const WORKER: u32 = 1;
    /// `vm_execute_deferred` and `vm_request_finish` are exported: a per-request answer can be
    /// delivered before the interpreter tears its request down.
    pub const DEFERRED_FINISH: u32 = 2;
    /// The module's `vm_worker_request` has the trailing WebSocket fields of [`super::AbiWorkerRequest`]
    /// and its envelope exposes them; the host may write the longer struct to `take_request`.
    pub const WEBSOCKET_EVENT: u32 = 4;
    /// `vm_execute_streaming` is exported and `vm_worker_request` has the trailing `body_streamed`
    /// field; request bodies can be pulled in chunks instead of buffered.
    pub const STREAM_REQUEST_BODY: u32 = 8;
    /// The module supports streamed responses over [`AbiWorkerOps`].
    pub const STREAM_RESPONSE: u32 = 16;
}

/// Values for the WebSocket fields of [`AbiWorkerRequest`]. `NONE` is zero so a zeroed request is
/// an ordinary one.
pub mod websocket {
    use std::ffi::c_int;

    /// Not a WebSocket event.
    pub const NONE: c_int = 0;
    /// The connection opened.
    pub const OPEN: c_int = 1;
    /// A message arrived; the body is its payload.
    pub const MESSAGE: c_int = 2;
    /// The connection closed.
    pub const CLOSE: c_int = 3;
}

// The return codes, shared with the header. `OK` is zero and every failure is negative, so a caller
// can test `rc < 0` without knowing which function it just called.
pub const OK: c_int = 0;
/// No engine is running: `start` was not called, or `stop` already ended it.
pub const ERR_NOT_STARTED: c_int = -1;
/// `start` was called twice. One engine per process.
pub const ERR_ALREADY_STARTED: c_int = -2;
/// The engine refused to start; the module's error text says why.
pub const ERR_START_FAILED: c_int = -3;
/// This thread never registered with the engine.
pub const ERR_NOT_ATTACHED: c_int = -4;
/// The interpreter could not start a request. No response is valid.
pub const ERR_REQUEST_STARTUP: c_int = -5;
/// A pointer was NULL, a length was impossible, or a string was not valid UTF-8.
pub const ERR_BAD_ARGUMENT: c_int = -6;
/// The module caught a panic rather than unwinding into the host. A bug in the plugin.
pub const ERR_PANIC: c_int = -7;
/// This module was built without an interpreter.
pub const ERR_NO_ENGINE: c_int = -8;

/// The request completed. The response is complete.
pub const OUTCOME_OK: c_int = 0;
/// The script ended with an exit. The response is complete and keeps its status.
pub const OUTCOME_EXIT: c_int = -2;
/// The script unwound. The body is truncated and the status is 500.
pub const OUTCOME_BAILOUT: c_int = -3;
/// A deadline fired. The status is 500, but the body is a complete error page.
pub const OUTCOME_TIMEOUT: c_int = -4;
/// The streamed request body failed before the script could use it (status 413/408/502).
pub const OUTCOME_BODY_ERROR: c_int = -5;

/// A borrowed name/value pair, as the header defines it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AbiPair {
    /// Not NUL-terminated; `name_len` is authoritative.
    pub name: *const c_char,
    /// The name's byte length.
    pub name_len: usize,
    /// Not NUL-terminated; `value_len` is authoritative.
    pub value: *const c_char,
    /// The value's byte length.
    pub value_len: usize,
}

/// One request, borrowed by the module for the duration of the call.
///
/// This mirrors the C `vm_request` field for field. Build one with [`RequestView::builder`] rather
/// than by hand: the builder is what keeps the pointers valid for the call, which the raw struct
/// cannot express.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AbiRequest {
    /// `"GET"`, `"POST"`, …
    pub method: *const c_char,
    /// The method's byte length.
    pub method_len: usize,
    /// The path, without a query string.
    pub uri: *const c_char,
    /// The URI's byte length.
    pub uri_len: usize,
    /// The query string, without the leading `?`.
    pub query: *const c_char,
    /// The query's byte length.
    pub query_len: usize,
    /// `Content-Type`, or NULL when the request has no body to parse.
    pub content_type: *const c_char,
    /// The content type's byte length.
    pub content_type_len: usize,
    /// The raw `Cookie` header value, or NULL.
    pub cookie: *const c_char,
    /// The cookie's byte length.
    pub cookie_len: usize,
    /// The whole request body.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
    /// The absolute path of the script or entry point. Required.
    pub script: *const c_char,
    /// The script path's byte length.
    pub script_len: usize,
    /// `$_SERVER`-style entries.
    pub server: *const AbiPair,
    /// How many entries `server` holds.
    pub server_count: usize,
    /// Wall-clock budget. `<= 0` means no limit.
    pub timeout_seconds: c_long,
    /// Trailing fields, written only to a module advertising `STREAM_REQUEST_BODY`. When
    /// `body_streamed` is non-zero the body is pulled through the `vm_body_source` passed to
    /// `vm_execute_streaming`; `body` is NULL and `body_len` is 0.
    pub body_streamed: c_int,
    /// The client-declared body length, or `-1` when it declared none (chunked).
    pub content_length: std::os::raw::c_longlong,
}

/// Pulls a per-request body in chunks, mirroring `vm_body_source`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AbiBodySource {
    /// Fills up to `count` bytes: > 0 bytes read, 0 end, -2 too large, -3 timed out, -1 error.
    pub read_body: unsafe extern "C" fn(*mut c_char, usize, *mut std::ffi::c_void) -> c_long,
    /// Passed back to `read_body` unchanged.
    pub context: *mut std::ffi::c_void,
}

/// One response header, as the header defines it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AbiHeader {
    /// Not NUL-terminated.
    pub name: *const c_char,
    /// The name's byte length.
    pub name_len: usize,
    /// Not NUL-terminated.
    pub value: *const c_char,
    /// The value's byte length.
    pub value_len: usize,
}

/// One response, as the header defines it.
///
/// The host allocates this (usually on the stack) and the module fills it in. Every pointer inside
/// belongs to the module until the host calls the module's `response_free`.
#[repr(C)]
pub struct AbiResponse {
    /// How the request ended; one of the `OUTCOME_*` values.
    pub outcome: c_int,
    /// The HTTP status.
    pub status: c_int,
    /// The body, or NULL when empty.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
    /// The header array, or NULL when there are none.
    pub headers: *mut AbiHeader,
    /// How many headers `headers` holds.
    pub header_count: usize,
    /// The interpreter's own log lines, newline-joined.
    pub log: *const c_char,
    /// The log's byte length.
    pub log_len: usize,
    /// Non-zero when the interpreter recorded a fatal error.
    pub had_fatal: c_int,
    /// Module-private bookkeeping. The host must treat it as opaque.
    pub owner: *mut std::ffi::c_void,
}

impl Default for AbiResponse {
    fn default() -> Self {
        // A zeroed response is the documented "nothing here yet" value, and the module's
        // `response_free` is required to accept it, so `Default` is the correct shape rather than a
        // convenience.
        AbiResponse {
            outcome: OUTCOME_OK,
            status: 0,
            body: std::ptr::null(),
            body_len: 0,
            headers: std::ptr::null_mut(),
            header_count: 0,
            log: std::ptr::null(),
            log_len: 0,
            had_fatal: 0,
            owner: std::ptr::null_mut(),
        }
    }
}

/// What the module is, filled by the module's `identity` entry point.
#[repr(C)]
#[derive(Default, Debug)]
pub struct ModuleIdentity {
    /// The ABI the module implements.
    pub abi_version: c_int,
    /// Non-zero when an interpreter is actually linked in.
    pub linked: c_int,
    /// Non-zero when the interpreter can serve concurrent requests.
    pub thread_safe: c_int,
    /// The interpreter's own module API number, which extensions must match.
    pub module_api: c_int,
    /// The language, e.g. `php`. Not NUL-terminated.
    pub language: *const c_char,
    /// The language's byte length.
    pub language_len: usize,
    /// The version, e.g. `8.5.13`. Not NUL-terminated.
    pub version: *const c_char,
    /// The version's byte length.
    pub version_len: usize,
}

/// What a host passes to start an engine. A NULL pointer means "all defaults".
#[repr(C)]
pub struct AbiConfig {
    /// Module-specific configuration text, passed through unchanged.
    ///
    /// The host treats this as opaque; the module decides its syntax. The PHP module reads it as
    /// `"key=value\n…"` lines.
    pub config: *const c_char,
    /// The configuration's byte length.
    pub config_len: usize,
    /// Receives the interpreter's log lines. Must not call back in and must not unwind.
    pub log: Option<extern "C" fn(*const c_char, usize)>,
}

/// One name/value pair in a worker request, mirroring `vm_pair`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AbiWorkerPair {
    /// Not NUL-terminated; `name_len` is authoritative.
    pub name: *const c_char,
    /// The name's byte length.
    pub name_len: usize,
    /// Not NUL-terminated; `value_len` is authoritative.
    pub value: *const c_char,
    /// The value's byte length.
    pub value_len: usize,
}

/// One HTTP request a host hands to a resident worker lane, mirroring `vm_worker_request`.
///
/// Absent `script`: a worker's entrypoint is fixed at [`LanguageWorker::run`] time, which is the
/// whole point of the mode.
///
/// Every pointer here is borrowed from the host, and the host must keep it valid until that
/// request's `send_response` callback has returned — a PHP accessor reads it while the script runs.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AbiWorkerRequest {
    /// `"GET"`, `"POST"`, …
    pub method: *const c_char,
    /// The method's byte length.
    pub method_len: usize,
    /// The whole request target, path and query.
    pub uri: *const c_char,
    /// The URI's byte length.
    pub uri_len: usize,
    /// The path, without a query string.
    pub path: *const c_char,
    /// The path's byte length.
    pub path_len: usize,
    /// The query string, without the leading `?`.
    pub query: *const c_char,
    /// The query's byte length.
    pub query_len: usize,
    /// `Content-Type`, or NULL when the request has no body.
    pub content_type: *const c_char,
    /// The content type's byte length.
    pub content_type_len: usize,
    /// The raw `Cookie` header value, or NULL.
    pub cookie: *const c_char,
    /// The cookie's byte length.
    pub cookie_len: usize,
    /// The whole request body.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
    /// `$_SERVER`-style entries.
    pub server: *const AbiWorkerPair,
    /// How many entries `server` holds.
    pub server_count: usize,
    /// The request headers, separately from `server`.
    pub headers: *const AbiWorkerPair,
    /// How many entries `headers` holds.
    pub header_count: usize,
    /// The WebSocket connection's registry id; zero when `ws_kind` is [`websocket::NONE`].
    ///
    /// Only written to a module advertising [`capabilities::WEBSOCKET_EVENT`]; see [`ABI_VERSION`].
    pub ws_connection: u64,
    /// One of [`websocket::NONE`], [`websocket::OPEN`], [`websocket::MESSAGE`] or [`websocket::CLOSE`].
    pub ws_kind: c_int,
    /// Whether a `message` arrived as a binary frame.
    pub ws_binary: c_int,
    /// Trailing field, written only to a module advertising `STREAM_REQUEST_BODY`. Non-zero
    /// means the body is pulled through [`AbiWorkerOps::read_body`]; `body` is NULL and
    /// `body_len` is 0.
    pub body_streamed: c_int,
}

/// The shape of [`AbiWorkerRequest`] before the WebSocket fields.
///
/// The host writes this layout to a worker module that does not advertise
/// [`capabilities::WEBSOCKET_EVENT`]: the older module's `vm_worker_request` is this size, so writing
/// the longer struct to it would overrun the module's storage. The prefix is identical, so the
/// module reads every field it knows.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AbiWorkerRequestV1 {
    /// `"GET"`, `"POST"`, …
    pub method: *const c_char,
    /// The method's byte length.
    pub method_len: usize,
    /// The whole request target, path and query.
    pub uri: *const c_char,
    /// The URI's byte length.
    pub uri_len: usize,
    /// The path, without a query string.
    pub path: *const c_char,
    /// The path's byte length.
    pub path_len: usize,
    /// The query string, without the leading `?`.
    pub query: *const c_char,
    /// The query's byte length.
    pub query_len: usize,
    /// `Content-Type`, or NULL when the request has no body.
    pub content_type: *const c_char,
    /// The content type's byte length.
    pub content_type_len: usize,
    /// The raw `Cookie` header value, or NULL.
    pub cookie: *const c_char,
    /// The cookie's byte length.
    pub cookie_len: usize,
    /// The whole request body.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
    /// `$_SERVER`-style entries.
    pub server: *const AbiWorkerPair,
    /// How many entries `server` holds.
    pub server_count: usize,
    /// The request headers, separately from `server`.
    pub headers: *const AbiWorkerPair,
    /// How many entries `headers` holds.
    pub header_count: usize,
}

impl From<&AbiWorkerRequest> for AbiWorkerRequestV1 {
    fn from(request: &AbiWorkerRequest) -> Self {
        Self {
            method: request.method,
            method_len: request.method_len,
            uri: request.uri,
            uri_len: request.uri_len,
            path: request.path,
            path_len: request.path_len,
            query: request.query,
            query_len: request.query_len,
            content_type: request.content_type,
            content_type_len: request.content_type_len,
            cookie: request.cookie,
            cookie_len: request.cookie_len,
            body: request.body,
            body_len: request.body_len,
            server: request.server,
            server_count: request.server_count,
            headers: request.headers,
            header_count: request.header_count,
        }
    }
}

/// The shape of [`AbiWorkerRequest`] with the WebSocket fields but before
/// `body_streamed`: written to a module advertising only [`capabilities::WEBSOCKET_EVENT`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AbiWorkerRequestWs {
    pub method: *const c_char,
    pub method_len: usize,
    pub uri: *const c_char,
    pub uri_len: usize,
    pub path: *const c_char,
    pub path_len: usize,
    pub query: *const c_char,
    pub query_len: usize,
    pub content_type: *const c_char,
    pub content_type_len: usize,
    pub cookie: *const c_char,
    pub cookie_len: usize,
    pub body: *const c_char,
    pub body_len: usize,
    pub server: *const AbiWorkerPair,
    pub server_count: usize,
    pub headers: *const AbiWorkerPair,
    pub header_count: usize,
    pub ws_connection: u64,
    pub ws_kind: c_int,
    pub ws_binary: c_int,
}

impl From<&AbiWorkerRequest> for AbiWorkerRequestWs {
    fn from(request: &AbiWorkerRequest) -> Self {
        Self {
            method: request.method,
            method_len: request.method_len,
            uri: request.uri,
            uri_len: request.uri_len,
            path: request.path,
            path_len: request.path_len,
            query: request.query,
            query_len: request.query_len,
            content_type: request.content_type,
            content_type_len: request.content_type_len,
            cookie: request.cookie,
            cookie_len: request.cookie_len,
            body: request.body,
            body_len: request.body_len,
            server: request.server,
            server_count: request.server_count,
            headers: request.headers,
            header_count: request.header_count,
            ws_connection: request.ws_connection,
            ws_kind: request.ws_kind,
            ws_binary: request.ws_binary,
        }
    }
}

/// One response a resident worker lane produced, mirroring `vm_worker_response`.
///
/// The host fills this and the module reads it during the callback, so every pointer only has to
/// live for that call.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AbiWorkerResponse {
    /// The HTTP status. Zero or negative means the script set none and the host chooses.
    pub status: c_int,
    /// The header pairs, in the order the script produced them.
    pub headers: *const AbiWorkerPair,
    /// How many headers `headers` holds.
    pub header_count: usize,
    /// The body.
    pub body: *const c_char,
    /// The body's byte length.
    pub body_len: usize,
}

/// The callbacks a host publishes for one lane, mirroring `vm_worker_ops`.
///
/// Both are required: a host with either NULL is refused by the module rather than serving requests
/// whose answers go nowhere.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AbiWorkerOps {
    /// Block for the next request. `1` and a filled `out`, `0` to end the lane, `< 0` on failure.
    pub take_request: unsafe extern "C" fn(*mut AbiWorkerRequest, *mut c_void) -> c_int,
    /// Deliver one response.
    pub send_response: unsafe extern "C" fn(*const AbiWorkerResponse, *mut c_void),
    /// Passed back to all callbacks unchanged.
    pub context: *mut c_void,
    /// Pull the next request body chunk: 1 chunk, 0 end, -2 too large, -3 timed out, -1 error.
    pub read_body:
        Option<unsafe extern "C" fn(*mut *const c_char, *mut usize, usize, *mut c_void) -> c_int>,
    /// Open a streamed response: 1 accepted, 0 host buffers the body, negative on error.
    pub open_response:
        Option<unsafe extern "C" fn(c_int, *const AbiHeader, usize, *mut c_void) -> c_int>,
    /// Write one response chunk: 1 written, 0 receiver gone, negative on error.
    pub write_response_chunk:
        Option<unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> c_int>,
    /// Finish the streamed response; `complete = 0` truncates.
    pub end_response: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// The function table a module exports.
///
/// Resolved once, completely, at load. A missing entry point is a load error rather than a failure
/// discovered with a request's state already live.
///
/// # Safety of the stored pointers
///
/// Each field is a function that lives in the module's shared object. Calling one after the library
/// is unloaded is undefined behaviour, which is why [`crate::LoadedModule`] owns the library and the
/// table together and never exposes the table without it.
#[derive(Clone, Copy)]
pub struct LanguageModule {
    pub abi_version: unsafe extern "C" fn() -> c_int,
    pub identity: unsafe extern "C" fn(*mut ModuleIdentity) -> c_int,
    pub start: unsafe extern "C" fn(*const AbiConfig) -> c_int,
    pub stop: unsafe extern "C" fn() -> c_int,
    pub thread_attach: unsafe extern "C" fn() -> c_int,
    pub thread_detach: unsafe extern "C" fn(),
    pub execute: unsafe extern "C" fn(*const AbiRequest, *mut AbiResponse) -> c_int,
    pub response_free: unsafe extern "C" fn(*mut AbiResponse),
    pub last_error: unsafe extern "C" fn() -> *const c_char,
    /// The optional worker entry points. `None` on a module that predates them, which is why they
    /// are a separate struct rather than fields that would have to be defaulted to a stub.
    pub worker: Option<LanguageWorker>,
    /// The optional split request lifecycle: run a request and hand back its answer while the
    /// interpreter's request is still open, then tear it down once the answer has been delivered.
    /// `None` on a module that predates it, which keeps the eager lifecycle.
    pub deferred: Option<LanguageDeferred>,
    /// The optional fork-adoption entry point, for a module whose engine was started in a parent and
    /// inherited by a forked child. `None` on a module that predates prefork mode.
    pub adopt_after_fork: Option<unsafe extern "C" fn() -> c_int>,
    /// The optional streamed per-request entry point. `None` on a module that predates it.
    pub streaming: Option<LanguageStreaming>,
}

/// The optional entry point for streamed per-request bodies.
///
/// # Safety of the stored pointers
///
/// As [`LanguageModule`].
#[derive(Clone, Copy)]
pub struct LanguageStreaming {
    /// Run one request with its body pulled through a [`AbiBodySource`].
    pub execute:
        unsafe extern "C" fn(*const AbiRequest, *const AbiBodySource, *mut AbiResponse) -> c_int,
}

impl std::fmt::Debug for LanguageStreaming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanguageStreaming { execute }")
    }
}

/// The optional entry points pair that lets a host deliver an answer before teardown.
///
/// On a module that exports them, [`LanguageDeferred::execute`] runs a request and fills the
/// response exactly as [`LanguageModule::execute`] does, but **leaves the interpreter's request
/// active**. The host renders and sends the response, and then calls [`LanguageDeferred::finish`]
/// on the same thread — destructors, shutdown functions, `RSHUTDOWN` and the INI restore run at that
/// point, concurrent with the front-end writing the answer. That is the shape php-fpm's
/// `fastcgi_finish_request()` gives, and it takes teardown off the client's critical path.
///
/// [`LanguageDeferred::finish`] is idempotent: it returns `1` when a request was finished and `0`
/// when none was active. The host calls it exactly once for each successful `execute`, and before
/// the thread attaches another request either way.
///
/// # Safety of the stored pointers
///
/// As [`LanguageModule`].
#[derive(Clone, Copy)]
pub struct LanguageDeferred {
    /// Run one request, leaving it open; see the ABI header's `vm_execute_deferred`.
    pub execute: unsafe extern "C" fn(*const AbiRequest, *mut AbiResponse) -> c_int,
    /// Tear down the open request on this thread; see the ABI header's `vm_request_finish`.
    pub finish: unsafe extern "C" fn() -> c_int,
}

impl std::fmt::Debug for LanguageDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanguageDeferred { execute, finish }")
    }
}

/// The optional entry points a worker-capable module exports.
///
/// # Why a capability and not a version check
///
/// A host that asked "is this ABI ≥ 2?" would refuse every module built before worker mode existed,
/// and would have to keep answering that question as more optional surfaces arrive. A capability
/// answers the question that actually matters — *can this module run this backend* — and a module
/// that cannot keeps working for everything else.
///
/// # Safety of the stored pointers
///
/// As [`LanguageModule`].
#[derive(Clone, Copy)]
pub struct LanguageWorker {
    pub run: unsafe extern "C" fn(*const c_char, *const AbiWorkerOps) -> c_int,
    /// The module advertises [`capabilities::WEBSOCKET_EVENT`]: its `vm_worker_request` can receive
    /// the WebSocket fields appended to [`AbiWorkerRequest`].
    pub websocket_event: bool,
    /// The module advertises [`capabilities::STREAM_REQUEST_BODY`]: its `vm_worker_request`
    /// accepts the trailing `body_streamed` field and `vm_worker_ops` the streaming callbacks.
    pub stream_request_body: bool,
    /// The module advertises [`capabilities::STREAM_RESPONSE`].
    pub stream_response: bool,
}

impl std::fmt::Debug for LanguageWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageWorker")
            .field("run", &self.run)
            .field("websocket_event", &self.websocket_event)
            .field("stream_request_body", &self.stream_request_body)
            .field("stream_response", &self.stream_response)
            .finish()
    }
}

impl std::fmt::Debug for LanguageModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanguageModule { … the entry points above … }")
    }
}

/// The module's own explanation for its last failure.
///
/// # Safety
///
/// `module` must be live, and this must be called on the thread that made the failing call: the ABI
/// documents `last_error` as thread-local.
pub unsafe fn last_error(module: &LanguageModule) -> String {
    // SAFETY: the ABI documents this as never NULL and valid until the next failing call.
    let ptr = unsafe { (module.last_error)() };
    if ptr.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

/// Ask a module what it is.
///
/// # Safety
///
/// `module` must be live.
pub unsafe fn identity(module: &LanguageModule) -> Result<Identified, String> {
    let mut raw = ModuleIdentity::default();
    // SAFETY: `raw` is a valid, writable struct.
    let rc = unsafe { (module.identity)(&mut raw) };
    if rc != OK {
        return Err(unsafe { last_error(module) });
    }

    // SAFETY: the module owns these buffers for the process's life, and `raw` describes them.
    let language = unsafe { text(raw.language, raw.language_len) }.to_owned();
    // SAFETY: as above.
    let version = unsafe { text(raw.version, raw.version_len) }.to_owned();

    Ok(Identified {
        abi_version: raw.abi_version,
        linked: raw.linked != 0,
        thread_safe: raw.thread_safe != 0,
        module_api: raw.module_api,
        language,
        version,
    })
}

/// A module's identity, as owned Rust values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    /// The ABI the module implements.
    pub abi_version: c_int,
    /// Whether an interpreter is actually linked in.
    pub linked: bool,
    /// Whether the interpreter can serve concurrent requests.
    pub thread_safe: bool,
    /// The interpreter's module API number.
    pub module_api: c_int,
    /// The language name, e.g. `php`.
    pub language: String,
    /// The language version, e.g. `8.5.13`.
    pub version: String,
}

/// Read a `(ptr, len)` string the module owns.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
pub unsafe fn text<'a>(ptr: *const c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    // SAFETY: the caller promised the range.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).unwrap_or("<not utf-8>")
}

// ---------------------------------------------------------------------------
// Borrowed, checked views of a request and a response
// ---------------------------------------------------------------------------

/// One request, with every buffer owned by the caller for the duration of the call.
///
/// This is the safe way to build an [`AbiRequest`]: it holds the `CString`/`Vec` allocations the raw
/// pointers refer to, so the pointers cannot outlive their data and the request cannot be sent with
/// a dangling field.
pub struct RequestView {
    method: std::ffi::CString,
    uri: std::ffi::CString,
    query: std::ffi::CString,
    content_type: Option<std::ffi::CString>,
    cookie: Option<std::ffi::CString>,
    body: Vec<u8>,
    script: std::ffi::CString,
    /// Every server entry, as `name\0value\0` repeated, so the pair pointers below address one buffer.
    ///
    /// The ABI carries lengths and does not require a terminator, but the interpreter does: the shim
    /// hands a name and a value to `php_register_variable_safe`, which reads both as C strings. One
    /// buffer with a NUL after each part is therefore two allocations for a twenty-entry request where
    /// a `CString` per name and per value was forty — measured at 3.4 µs per request, which is most of
    /// what this backend spent outside the interpreter.
    server_arena: Vec<u8>,
    pairs: Vec<AbiPair>,
    raw: AbiRequest,
}

impl std::fmt::Debug for RequestView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestView")
            .field("method", &self.method)
            .field("uri", &self.uri)
            // The body is deliberately summarised: a debug print of a 30 MiB upload is not useful,
            // and an unbounded `Debug` impl is how a log line becomes an outage.
            .field("body_len", &self.body.len())
            .field("server", &self.pairs.len())
            .finish()
    }
}

impl RequestView {
    /// Start building a request. `method`, `uri` and `script` are set by their builder methods; the
    /// rest default to absent, which is what the ABI means by them.
    #[must_use]
    pub fn builder() -> RequestBuilder {
        RequestBuilder::default()
    }
}

/// Build a [`RequestView`] field by field.
///
/// A builder rather than a nine-argument constructor: the fields are independently optional and two of
/// them are easy to transpose (a URI and a query string are both `&str`), so a positional call site is
/// one silent argument swap away from serving the wrong path. Named methods make that a compile error.
///
/// # Why the server entries are offsets rather than `String`s
///
/// This used to hold `Vec<(String, String)>`, so `server_pairs` copied every name and every value into
/// an owned `String` and [`RequestBuilder::build`] then packed them into one buffer — two copies of the
/// whole environment, and forty of the fifty-one allocations a request's hand-in cost. Packing as the
/// entries arrive leaves one copy, and the pair offsets are `usize` positions in this builder's own
/// arena, so the arena may be moved (into the view, or when the vector grows) and the offsets still
/// address the same bytes. Only `build` turns them into pointers.
#[derive(Default)]
pub struct RequestBuilder {
    method: String,
    uri: String,
    query: String,
    content_type: Option<String>,
    cookie: Option<String>,
    body: Vec<u8>,
    script: String,
    /// Every server entry as `name\0value\0`, packed as it arrives.
    server_arena: Vec<u8>,
    /// `(name offset, name length, value offset, value length)` for each entry in `server_arena`.
    server_spans: Vec<(usize, usize, usize, usize)>,
    /// The name of the first field that arrived with an interior NUL.
    ///
    /// Deferred to [`RequestBuilder::build`] because every builder method returns `Self` rather than a
    /// `Result`, and changing that would be a breaking change to the public API for the sake of a case
    /// that is a client defect rather than an ordinary outcome.
    bad_field: Option<&'static str>,
    timeout_seconds: u64,
    body_streamed: bool,
    content_length: i64,
}

impl RequestBuilder {
    /// The HTTP method.
    #[must_use]
    pub fn method(mut self, method: &str) -> Self {
        self.method = method.to_string();
        self
    }

    /// The path, without a query string.
    #[must_use]
    pub fn uri(mut self, uri: &str) -> Self {
        self.uri = uri.to_string();
        self
    }

    /// The raw query string, without the leading `?`.
    #[must_use]
    pub fn query(mut self, query: &str) -> Self {
        self.query = query.to_string();
        self
    }

    /// `Content-Type`, or absent when the request has no body to parse.
    #[must_use]
    pub fn content_type(mut self, content_type: &str) -> Self {
        self.content_type = Some(content_type.to_string());
        self
    }

    /// The raw `Cookie` header value.
    #[must_use]
    pub fn cookie(mut self, cookie: &str) -> Self {
        self.cookie = Some(cookie.to_string());
        self
    }

    /// The whole request body.
    #[must_use]
    pub fn body(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }

    /// The absolute path of the script or entry point.
    #[must_use]
    pub fn script(mut self, script: &str) -> Self {
        self.script = script.to_string();
        self
    }

    /// One `$_SERVER`-style entry.
    #[must_use]
    pub fn server(mut self, name: &str, value: &str) -> Self {
        self.push_server(name, value);
        self
    }

    /// Every `$_SERVER`-style entry at once.
    #[must_use]
    pub fn server_pairs(mut self, server: &[(&str, &str)]) -> Self {
        for (name, value) in server {
            self.push_server(name, value);
        }
        self
    }

    /// Pack one entry into the arena and record where its two parts landed.
    ///
    /// Records a bad field rather than failing: the builder's methods return `Self`, and a NUL is a
    /// client defect that `build` reports in the same place every other field's is reported.
    fn push_server(&mut self, name: &str, value: &str) {
        if self.bad_field.is_some() {
            return;
        }
        if name.contains('\0') || value.contains('\0') {
            self.bad_field = Some("server");
            return;
        }
        let name_at = self.server_arena.len();
        self.server_arena.extend_from_slice(name.as_bytes());
        self.server_arena.push(0);
        let value_at = self.server_arena.len();
        self.server_arena.extend_from_slice(value.as_bytes());
        self.server_arena.push(0);
        self.server_spans
            .push((name_at, name.len(), value_at, value.len()));
    }

    /// The wall-clock budget in seconds. Zero, the default, means no limit.
    #[must_use]
    pub fn timeout_seconds(mut self, seconds: u64) -> Self {
        self.timeout_seconds = seconds;
        self
    }

    /// Mark the body as streamed through `vm_execute_streaming`; `content_length` is the
    /// client-declared length, `None` when it declared none.
    #[must_use]
    pub fn streamed_body(mut self, content_length: Option<u64>) -> Self {
        self.body_streamed = true;
        self.content_length = content_length
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
            .unwrap_or(-1);
        self
    }

    /// Build the view, borrowing every buffer for as long as it lives.
    ///
    /// # Errors
    ///
    /// The field name, when it contains an interior NUL and therefore cannot cross the ABI.
    pub fn build(self) -> Result<RequestView, &'static str> {
        let method = std::ffi::CString::new(self.method).map_err(|_| "method")?;
        let uri = std::ffi::CString::new(self.uri).map_err(|_| "uri")?;
        let query = std::ffi::CString::new(self.query).map_err(|_| "query")?;
        let content_type = self
            .content_type
            .map(std::ffi::CString::new)
            .transpose()
            .map_err(|_| "content_type")?;
        let cookie = self
            .cookie
            .map(std::ffi::CString::new)
            .transpose()
            .map_err(|_| "cookie")?;
        let script = std::ffi::CString::new(self.script).map_err(|_| "script")?;

        // Reported here rather than by the builder methods, which return `Self`: a NUL is a client
        // defect, and the same answer arrives at the same place as every other field's.
        if let Some(field) = self.bad_field {
            return Err(field);
        }

        let mut view = RequestView {
            method,
            uri,
            query,
            content_type,
            cookie,
            // Moved, not copied: the builder is consumed, so this is the one copy of the body that
            // exists on this path.
            body: self.body,
            script,
            // Filled below, once the arena has a stable address; a pair's pointers must not be
            // computed from a buffer that is still free to move when the struct is constructed.
            pairs: Vec::with_capacity(self.server_spans.len()),
            server_arena: self.server_arena,
            raw: AbiRequest {
                method: std::ptr::null(),
                method_len: 0,
                uri: std::ptr::null(),
                uri_len: 0,
                query: std::ptr::null(),
                query_len: 0,
                content_type: std::ptr::null(),
                content_type_len: 0,
                cookie: std::ptr::null(),
                cookie_len: 0,
                body: std::ptr::null(),
                body_len: 0,
                script: std::ptr::null(),
                script_len: 0,
                server: std::ptr::null(),
                server_count: 0,
                timeout_seconds: 0,
                body_streamed: 0,
                content_length: -1,
            },
        };
        // Now that the arena has a stable address, point the pairs into it. The arena is already
        // packed — it was filled as the entries arrived — so this turn offsets into pointers and
        // copies nothing. Nothing may resize it afterwards, which is why it is only read from here on.
        let base = view.server_arena.as_ptr();
        for (name_at, name_len, value_at, value_len) in self.server_spans {
            view.pairs.push(AbiPair {
                // SAFETY: every offset was recorded while filling the arena and points at a byte this
                // view owns, so the arithmetic cannot leave the allocation.
                name: unsafe { base.add(name_at) }.cast(),
                name_len,
                value: unsafe { base.add(value_at) }.cast(),
                value_len,
            });
        }
        view.refresh();
        // Zero is the interpreter's own "no limit", so it is stored as zero rather than converted to
        // a deadline that would fire immediately.
        view.raw.timeout_seconds = c_long::try_from(self.timeout_seconds).unwrap_or(c_long::MAX);
        if self.body_streamed {
            view.raw.body_streamed = 1;
            view.raw.content_length = self.content_length;
        }
        Ok(view)
    }
}

impl RequestView {
    /// Point the raw struct at the owned buffers.
    ///
    /// Called by [`RequestBuilder::build`] and by nothing else: every field is derived from a buffer
    /// that is already in place, so this is the one place the mapping lives.
    fn refresh(&mut self) {
        self.raw.method = self.method.as_ptr();
        self.raw.method_len = self.method.as_bytes().len();
        self.raw.uri = self.uri.as_ptr();
        self.raw.uri_len = self.uri.as_bytes().len();
        self.raw.query = self.query.as_ptr();
        self.raw.query_len = self.query.as_bytes().len();
        // NULL stays NULL: the ABI distinguishes "no body to parse" from an empty content type.
        self.raw.content_type = self
            .content_type
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr());
        self.raw.content_type_len = self
            .content_type
            .as_ref()
            .map_or(0, |value| value.as_bytes().len());
        self.raw.cookie = self
            .cookie
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr());
        self.raw.cookie_len = self
            .cookie
            .as_ref()
            .map_or(0, |value| value.as_bytes().len());
        self.raw.body = if self.body.is_empty() {
            std::ptr::null()
        } else {
            self.body.as_ptr().cast()
        };
        self.raw.body_len = self.body.len();
        self.raw.script = self.script.as_ptr();
        self.raw.script_len = self.script.as_bytes().len();
        self.raw.server = if self.pairs.is_empty() {
            std::ptr::null()
        } else {
            self.pairs.as_ptr()
        };
        self.raw.server_count = self.pairs.len();
    }

    /// Set the wall-clock budget, in seconds. Zero means no limit.
    pub fn with_timeout_seconds(mut self, seconds: u64) -> Self {
        self.raw.timeout_seconds = c_long::try_from(seconds).unwrap_or(c_long::MAX);
        self
    }

    /// The raw struct the module reads. Valid only while `self` is alive.
    #[must_use]
    pub fn as_raw(&self) -> &AbiRequest {
        &self.raw
    }
}

/// A response the module filled in, copied out and then freed.
///
/// Copying is not wasteful here: the module's buffers are reused by the next request on the same
/// lane, so handing out a slice into them would produce a response that changes under its reader.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResponseView {
    /// How the request ended; one of the `OUTCOME_*` values.
    pub outcome: c_int,
    /// The HTTP status.
    pub status: c_int,
    /// The response body.
    pub body: Vec<u8>,
    /// Headers in the order the interpreter produced them, repeats preserved.
    pub headers: Vec<ResponseHeader>,
    /// The interpreter's own log lines.
    pub log: String,
    /// Whether the interpreter recorded a fatal error.
    pub had_fatal: bool,
}

impl ResponseView {
    /// Whether the body can be delivered as-is.
    ///
    /// False for a bailout, whose body is truncated: delivering it would hand a client a page that
    /// stops mid-sentence with a 200-shaped shape.
    #[must_use]
    pub fn body_is_trustworthy(&self) -> bool {
        self.outcome != OUTCOME_BAILOUT
    }

    /// The first value of `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value.as_str())
    }

    /// Copy a response out of a module's buffers and free them.
    ///
    /// # Safety
    ///
    /// `response` must have been filled by the module's `execute`, and `module` must be the live
    /// module that filled it. This consumes the response: the module's `response_free` runs before it
    /// returns, so a caller must not free it again.
    pub unsafe fn take(module: &LanguageModule, response: &mut AbiResponse) -> Self {
        // SAFETY: the caller's contract, restated above.
        let view = unsafe {
            ResponseView {
                outcome: response.outcome,
                status: response.status,
                body: slice_of(response.body, response.body_len).to_vec(),
                headers: (0..response.header_count)
                    .map(|index| {
                        let header = &*response.headers.add(index);
                        ResponseHeader {
                            name: text(header.name, header.name_len).to_owned(),
                            value: text(header.value, header.value_len).to_owned(),
                        }
                    })
                    .collect(),
                log: text(response.log, response.log_len).to_owned(),
                had_fatal: response.had_fatal != 0,
            }
        };
        // SAFETY: filled by `execute` and not yet freed.
        unsafe { (module.response_free)(response) };
        view
    }
}

/// One response header, as owned Rust values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHeader {
    /// The header name, as the interpreter produced it.
    pub name: String,
    /// The header value. Repeats are separate entries rather than a joined string.
    pub value: String,
}

/// The status of a running module, for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleStatus {
    /// Who the module is.
    pub identity: Identified,
    /// Whether `start` has been called and has not been stopped.
    pub running: bool,
}

/// Copy a `(ptr, len)` byte range.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or NULL with a zero length.
unsafe fn slice_of<'a>(ptr: *const c_char, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout assertions. They are the Rust half of the contract: the C half is a
    /// `_Static_assert` in the header, compiled by the module's build.
    #[test]
    fn the_abi_structs_have_the_layout_the_header_declares() {
        use std::mem::{offset_of, size_of};

        // `AbiRequest`: sixteen fields, and the offsets a C compiler would choose on a 64-bit target.
        assert_eq!(offset_of!(AbiRequest, method), 0);
        assert_eq!(offset_of!(AbiRequest, method_len), 8);
        assert_eq!(offset_of!(AbiRequest, uri), 16);
        assert_eq!(offset_of!(AbiRequest, uri_len), 24);
        assert_eq!(offset_of!(AbiRequest, query), 32);
        assert_eq!(offset_of!(AbiRequest, query_len), 40);
        assert_eq!(offset_of!(AbiRequest, content_type), 48);
        assert_eq!(offset_of!(AbiRequest, content_type_len), 56);
        assert_eq!(offset_of!(AbiRequest, cookie), 64);
        assert_eq!(offset_of!(AbiRequest, cookie_len), 72);
        assert_eq!(offset_of!(AbiRequest, body), 80);
        assert_eq!(offset_of!(AbiRequest, body_len), 88);
        assert_eq!(offset_of!(AbiRequest, script), 96);
        assert_eq!(offset_of!(AbiRequest, script_len), 104);
        assert_eq!(offset_of!(AbiRequest, server), 112);
        assert_eq!(offset_of!(AbiRequest, server_count), 120);
        assert_eq!(offset_of!(AbiRequest, timeout_seconds), 128);

        assert_eq!(offset_of!(AbiPair, value), 16);
        assert_eq!(size_of::<AbiPair>(), 32);
        assert_eq!(offset_of!(AbiHeader, value), 16);
        assert_eq!(size_of::<AbiHeader>(), 32);

        // `AbiResponse`: five words of scalars, then the header pointer and count, the log, and the
        // owner.
        assert_eq!(offset_of!(AbiResponse, outcome), 0);
        assert_eq!(offset_of!(AbiResponse, status), 4);
        assert_eq!(offset_of!(AbiResponse, body), 8);
        assert_eq!(offset_of!(AbiResponse, body_len), 16);
        assert_eq!(offset_of!(AbiResponse, headers), 24);
        assert_eq!(offset_of!(AbiResponse, header_count), 32);
        assert_eq!(offset_of!(AbiResponse, log), 40);
        assert_eq!(offset_of!(AbiResponse, log_len), 48);
        assert_eq!(offset_of!(AbiResponse, had_fatal), 56);
        assert_eq!(offset_of!(AbiResponse, owner), 64);
    }

    #[test]
    fn the_return_codes_match_the_header() {
        // A spot check rather than a full restatement: the numbers are the header's, and a drift in
        // any of them would be a silent misclassification rather than a crash.
        assert_eq!(OK, 0);
        assert_eq!(ERR_NOT_STARTED, -1);
        assert_eq!(ERR_NO_ENGINE, -8);
        assert_eq!(OUTCOME_OK, 0);
        assert_eq!(OUTCOME_EXIT, -2);
        assert_eq!(OUTCOME_TIMEOUT, -4);
    }

    #[test]
    fn a_request_view_borrows_everything_it_needs() {
        let view = RequestView::builder()
            .method("POST")
            .uri("/index.php")
            .query("a=1")
            .content_type("text/plain")
            .cookie("session=abc")
            .body(b"hello")
            .script("/srv/app/index.php")
            .server_pairs(&[("REQUEST_METHOD", "POST"), ("REMOTE_ADDR", "127.0.0.1")])
            .build()
            .unwrap();

        let raw = view.as_raw();
        // SAFETY: the view owns these buffers and is alive for the whole test.
        unsafe {
            assert_eq!(text(raw.method, raw.method_len), "POST");
            assert_eq!(text(raw.uri, raw.uri_len), "/index.php");
            assert_eq!(text(raw.query, raw.query_len), "a=1");
            assert_eq!(text(raw.content_type, raw.content_type_len), "text/plain");
            assert_eq!(text(raw.cookie, raw.cookie_len), "session=abc");
            assert_eq!(slice_of(raw.body, raw.body_len), b"hello");
            assert_eq!(text(raw.script, raw.script_len), "/srv/app/index.php");
            assert_eq!(raw.server_count, 2);
            let pairs = std::slice::from_raw_parts(raw.server, raw.server_count);
            assert_eq!(text(pairs[0].name, pairs[0].name_len), "REQUEST_METHOD");
            assert_eq!(text(pairs[0].value, pairs[0].value_len), "POST");
        }
    }

    #[test]
    fn an_absent_content_type_stays_null_rather_than_becoming_empty() {
        // The distinction the ABI keeps: NULL means "no body to parse", an empty string does not.
        let view = RequestView::builder()
            .method("GET")
            .uri("/")
            .script("/srv/app/index.php")
            .build()
            .unwrap();
        assert!(view.as_raw().content_type.is_null());
        assert!(view.as_raw().cookie.is_null());
        assert!(view.as_raw().body.is_null());
        assert!(view.as_raw().server.is_null());
        assert_eq!(view.as_raw().server_count, 0);
    }

    #[test]
    fn a_nul_in_a_field_is_refused_by_name() {
        let err = RequestView::builder()
            .method("GET")
            .uri("/a\0b")
            .script("/srv/index.php")
            .build()
            .unwrap_err();
        assert_eq!(err, "uri");
    }

    #[test]
    fn a_zero_timeout_means_no_limit() {
        let view = RequestView::builder()
            .method("GET")
            .uri("/")
            .script("/srv/index.php")
            .build()
            .unwrap();
        assert_eq!(
            view.as_raw().timeout_seconds,
            0,
            "zero must reach the interpreter as its own 'no limit', not as a deadline"
        );
    }

    #[test]
    fn a_timeout_is_carried_as_seconds() {
        let view = RequestView::builder()
            .method("GET")
            .uri("/")
            .script("/srv/index.php")
            .timeout_seconds(30)
            .build()
            .unwrap();
        assert_eq!(view.as_raw().timeout_seconds, 30);
    }

    #[test]
    fn a_truncated_body_is_not_trustworthy() {
        let bailout = ResponseView {
            outcome: OUTCOME_BAILOUT,
            body: b"partial".to_vec(),
            ..Default::default()
        };
        assert!(!bailout.body_is_trustworthy());

        let completed = ResponseView {
            outcome: OUTCOME_OK,
            body: b"whole".to_vec(),
            ..Default::default()
        };
        assert!(completed.body_is_trustworthy());
    }

    #[test]
    fn a_header_lookup_ignores_case_and_keeps_repeats() {
        let response = ResponseView {
            headers: vec![
                ResponseHeader {
                    name: "Set-Cookie".to_string(),
                    value: "a=1".to_string(),
                },
                ResponseHeader {
                    name: "SET-COOKIE".to_string(),
                    value: "b=2".to_string(),
                },
            ],
            ..Default::default()
        };
        // Two cookies must stay two headers; joining them is how one cookie disappears.
        assert_eq!(response.headers.len(), 2);
        assert_eq!(response.header("set-cookie"), Some("a=1"));
        assert_eq!(response.header("content-type"), None);
    }
}
