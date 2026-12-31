//! A language module with no language in it.
//!
//! This exists so that `volucer-module` — the host side of the module ABI — can be tested in this
//! workspace's own CI, on every platform, with nothing installed. The real implementer of the ABI is
//! `volucer_php`, which lives in another repository and needs a PHP SDK to build; a host whose tests
//! required it would have its half of the contract verified only on machines that also build the
//! other half, which in practice means verified by the side that has an interest in them agreeing.
//!
//! # It declares its own copies of the types
//!
//! Deliberately **not** `use volucer_module::abi`. A module is written against the C header, not
//! against the host's Rust mirror, so reproducing the structs here is what makes a layout drift a
//! test failure rather than a shared definition that agrees with itself. If these definitions and
//! the loader's ever disagree, the fixture's responses come back garbled — which is precisely the
//! failure mode a real out-of-tree plugin would have.
//!
//! # What it can be told to do
//!
//! A few environment variables at *load* and *start* time let the host's error paths be exercised
//! against a module that really refuses, rather than against a mock:
//!
//! - `VOLUCER_FIXTURE_ABI` — report a different ABI version.
//! - `VOLUCER_FIXTURE_UNLINKED=1` — report no interpreter.
//! - `VOLUCER_FIXTURE_UNSAFE=1` — report that the interpreter is not thread safe.
//! - `VOLUCER_FIXTURE_START_FAILS=1` — refuse `vm_start`, with an explanation.
//! - `VOLUCER_FIXTURE_WORKER_ENDS_AFTER=N` — end the worker loop after N requests on a lane.
//!
//! They are read through a process-global, so a test that changes one must run in its own process
//! (`cargo test --test module` does this per test binary, and the loader's own tests set them before
//! the first `load`). Reading them once at `vm_identity` and once at `vm_start` is what keeps a test
//! from having to unload and reload the library to change its mind.

use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::sync::Mutex;
use std::thread::ThreadId;

// ---------------------------------------------------------------------------
// The ABI, as the C header declares it
// ---------------------------------------------------------------------------

const VM_OK: c_int = 0;
const VM_ERR_NOT_STARTED: c_int = -1;
const VM_ERR_ALREADY_STARTED: c_int = -2;
const VM_ERR_START_FAILED: c_int = -3;
const VM_ERR_NOT_ATTACHED: c_int = -4;
const VM_ERR_BAD_ARGUMENT: c_int = -6;

const VM_OUTCOME_OK: c_int = 0;
const VM_OUTCOME_EXIT: c_int = -2;
const VM_OUTCOME_BAILOUT: c_int = -3;
const VM_OUTCOME_TIMEOUT: c_int = -4;

/// The ABI this fixture implements.
const ABI_VERSION: c_int = 1;

/// The module API a real interpreter would report. Any positive number works: the loader only
/// requires that it is reported at all, so that an extension can be checked against it.
const MODULE_API: c_int = 20_250_925;

#[repr(C)]
pub struct VmPair {
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
    value_len: usize,
}

#[repr(C)]
pub struct VmRequest {
    method: *const c_char,
    method_len: usize,
    uri: *const c_char,
    uri_len: usize,
    query: *const c_char,
    query_len: usize,
    content_type: *const c_char,
    content_type_len: usize,
    cookie: *const c_char,
    cookie_len: usize,
    body: *const c_char,
    body_len: usize,
    script: *const c_char,
    script_len: usize,
    server: *const VmPair,
    server_count: usize,
    timeout_seconds: c_long,
}

#[repr(C)]
pub struct VmHeader {
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
    value_len: usize,
}

#[repr(C)]
pub struct VmResponse {
    outcome: c_int,
    status: c_int,
    body: *const c_char,
    body_len: usize,
    headers: *mut VmHeader,
    header_count: usize,
    log: *const c_char,
    log_len: usize,
    had_fatal: c_int,
    owner: *mut c_void,
}

impl VmResponse {
    fn zeroed() -> Self {
        Self {
            outcome: VM_OUTCOME_OK,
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

#[repr(C)]
pub struct VmIdentity {
    abi_version: c_int,
    linked: c_int,
    thread_safe: c_int,
    module_api: c_int,
    language: *const c_char,
    language_len: usize,
    version: *const c_char,
    version_len: usize,
}

#[repr(C)]
pub struct VmConfig {
    config: *const c_char,
    config_len: usize,
    log: Option<extern "C" fn(*const c_char, usize)>,
}

// ---------------------------------------------------------------------------
// Engine state
// ---------------------------------------------------------------------------

/// Everything one "engine" owns. The fixture keeps no interpreter state — only the facts a host is
/// allowed to depend on: whether it started, which thread started it, and which threads registered.
struct Engine {
    /// The thread that called `vm_start`. `vm_stop` must be called on it, because a real
    /// interpreter's shutdown runs against the starting thread's globals.
    owner: ThreadId,
    /// Threads that called `vm_thread_attach` and have not detached.
    attached: HashSet<ThreadId>,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

/// The config text the last successful start was given, so a test can prove `AbiConfig` crossed intact.
static INI: Mutex<String> = Mutex::new(String::new());

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| value != "0" && !value.is_empty())
}

thread_local! {
    /// Each thread's own last failure, which is what `vm_last_error` is documented to return.
    static LAST_ERROR: std::cell::RefCell<std::ffi::CString> =
        std::cell::RefCell::new(std::ffi::CString::default());
}

fn set_last_error(message: impl AsRef<str>) {
    let text = message.as_ref().replace('\0', " ");
    LAST_ERROR.with(|cell| *cell.borrow_mut() = std::ffi::CString::new(text).unwrap_or_default());
}

/// Read a borrowed `(ptr, len)` pair as a string.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes, or null with a zero length.
unsafe fn text<'a>(ptr: *const c_char, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    // SAFETY: the caller promised the range, and the ABI says these are UTF-8 (or ASCII).
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).unwrap_or("")
}

/// The value of a `$_SERVER`-style entry, compared by name.
///
/// # Safety
///
/// The request's `server` array must be valid for `request.server_count` entries.
unsafe fn server_value<'a>(request: &VmRequest, name: &str) -> Option<&'a str> {
    if request.server.is_null() {
        return None;
    }
    // SAFETY: the caller promised the array.
    let pairs = unsafe { std::slice::from_raw_parts(request.server, request.server_count) };
    for pair in pairs {
        // SAFETY: each pointer is documented to be valid for its length.
        let pair_name = unsafe { text(pair.name, pair.name_len) };
        if pair_name == name {
            // SAFETY: as above.
            return Some(unsafe { text(pair.value, pair.value_len) });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The exported ABI
// ---------------------------------------------------------------------------

/// # Safety
///
/// Part of the C ABI; called by the loader with no arguments.
#[no_mangle]
pub extern "C" fn vm_abi_version() -> c_int {
    std::env::var("VOLUCER_FIXTURE_ABI")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(ABI_VERSION)
}

/// # Safety
///
/// `out` must be a writable `vm_identity`.
#[no_mangle]
pub unsafe extern "C" fn vm_identity(out: *mut VmIdentity) -> c_int {
    if out.is_null() {
        set_last_error("vm_identity: out is null");
        return VM_ERR_BAD_ARGUMENT;
    }
    // `'static` byte strings, so the pointers outlive every caller — which is what the header
    // promises for the identity's own strings.
    const LANGUAGE: &str = "fixture";
    const VERSION: &str = "1.0.0";
    // Leaked on purpose, and only when a test asked for another version: the ABI promises these
    // pointers outlive every caller, so the storage has to be `'static`. A switch is set once per
    // process, so this is one allocation rather than a growing one.
    let version: &'static str = match std::env::var("VOLUCER_FIXTURE_VERSION") {
        Ok(other) => Box::leak(other.into_boxed_str()),
        Err(_) => VERSION,
    };
    let identity = VmIdentity {
        abi_version: vm_abi_version(),
        linked: i32::from(!env_flag("VOLUCER_FIXTURE_UNLINKED")),
        thread_safe: i32::from(!env_flag("VOLUCER_FIXTURE_UNSAFE")),
        // Overridable for the same reason the version is: an expectation check is only proven by a
        // module that really reports something else.
        module_api: std::env::var("VOLUCER_FIXTURE_MODULE_API")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(MODULE_API),
        language: LANGUAGE.as_ptr().cast(),
        language_len: LANGUAGE.len(),
        version: version.as_ptr().cast(),
        version_len: version.len(),
    };
    // SAFETY: the caller promised `out` is writable.
    unsafe { out.write(identity) };
    VM_OK
}

/// # Safety
///
/// `config` must be null or point at a valid `vm_config` whose `config` is valid for `config_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn vm_start(config: *const VmConfig) -> c_int {
    let mut guard = match ENGINE.lock() {
        Ok(guard) => guard,
        Err(_) => {
            set_last_error("vm_start: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    if guard.is_some() {
        set_last_error("one engine per process: vm_start was already called");
        return VM_ERR_ALREADY_STARTED;
    }

    let mut config_text = String::new();
    let mut sink = None;
    if !config.is_null() {
        // SAFETY: the caller promised a valid `vm_config`.
        let config = unsafe { &*config };
        // SAFETY: the header says `config` is valid for `config_len` bytes.
        config_text = unsafe { text(config.config, config.config_len) }.to_string();
        sink = config.log;
    }

    // The sink is installed before anything else happens, exactly as a real module does, so a
    // startup error reaches the host's log rather than only `vm_last_error`.
    if let Some(sink) = sink {
        for line in ["fixture module starting", "fixture module ready"] {
            sink(line.as_ptr().cast(), line.len());
        }
    }

    let refusal = if env_flag("VOLUCER_FIXTURE_START_FAILS")
        || config_text.contains("fixture.start_fails=1")
    {
        Some("the fixture was told to refuse this start".to_string())
    } else {
        None
    };
    if let Some(refusal) = refusal {
        // The engine is left unstarted, so a host that retries gets the same answer rather than a
        // second engine.
        set_last_error(&refusal);
        return VM_ERR_START_FAILED;
    }

    if let Ok(mut stored) = INI.lock() {
        *stored = config_text;
    }
    *guard = Some(Engine {
        owner: std::thread::current().id(),
        attached: HashSet::new(),
    });
    VM_OK
}

/// # Safety
///
/// Part of the C ABI; called by the loader with no arguments.
#[no_mangle]
pub extern "C" fn vm_stop() -> c_int {
    let mut guard = match ENGINE.lock() {
        Ok(guard) => guard,
        Err(_) => {
            set_last_error("vm_stop: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    let Some(engine) = guard.as_ref() else {
        // Documented as a no-op: stopping what was never started is not a failure.
        return VM_OK;
    };
    if engine.owner != std::thread::current().id() {
        // The measured failure this models: shutdown runs against the starting thread's globals, so
        // a stop from anywhere else is the caller's mistake, and it must be visible.
        set_last_error("vm_stop must be called on the thread that called vm_start");
        return VM_ERR_NOT_STARTED;
    }
    *guard = None;
    VM_OK
}

/// # Safety
///
/// Part of the C ABI; called by the loader with no arguments.
#[no_mangle]
pub extern "C" fn vm_thread_attach() -> c_int {
    let mut guard = match ENGINE.lock() {
        Ok(guard) => guard,
        Err(_) => {
            set_last_error("vm_thread_attach: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    let Some(engine) = guard.as_mut() else {
        set_last_error("vm_thread_attach: no engine is running");
        return VM_ERR_NOT_STARTED;
    };
    // Idempotent, which is what makes a lane able to re-register after a detach.
    engine.attached.insert(std::thread::current().id());
    VM_OK
}

/// # Safety
///
/// Part of the C ABI; called by the loader with no arguments.
#[no_mangle]
pub extern "C" fn vm_thread_detach() {
    if let Ok(mut guard) = ENGINE.lock() {
        if let Some(engine) = guard.as_mut() {
            engine.attached.remove(&std::thread::current().id());
        }
    }
}

// ---------------------------------------------------------------------------
// The optional worker surface
// ---------------------------------------------------------------------------
//
// A real module boots a PHP script inside one request and loops, calling the host's `take_request`
// and `send_response` from inside the interpreter. This fixture has no interpreter, so it reproduces
// the *host-facing contract* instead: the loop shape, the drain, the callback discipline, and the
// outcome classification. That is enough to prove the half Volucer owns on every platform, and it is
// what `volucer-server --test embedded` drives.
//
// What it deliberately does not reproduce is anything PHP-specific — the per-iteration SAPI reset,
// the envelope class, the bailout classification. Those are the module's, and
// `volucer-php-plugin`'s conformance suite proves them against a real engine.

/// `VM_CAP_WORKER`. Mirrors the header.
const VM_CAP_WORKER: std::ffi::c_uint = 1;
/// `VM_CAP_DEFERRED_FINISH`. Mirrors the header.
const VM_CAP_DEFERRED_FINISH: std::ffi::c_uint = 2;
/// `VM_CAP_WEBSOCKET_EVENT`. Mirrors the header.
const VM_CAP_WEBSOCKET_EVENT: std::ffi::c_uint = 4;
/// `VM_CAP_STREAM_REQUEST_BODY`. Mirrors the header.
const VM_CAP_STREAM_REQUEST_BODY: std::ffi::c_uint = 8;
/// `VM_CAP_STREAM_RESPONSE`. Mirrors the header.
const VM_CAP_STREAM_RESPONSE: std::ffi::c_uint = 16;

/// The `VM_WS_*` values for `VmWorkerRequest::ws_kind`. Mirrors the header.
const VM_WS_NONE: c_int = 0;
const VM_WS_OPEN: c_int = 1;
const VM_WS_MESSAGE: c_int = 2;
const VM_WS_CLOSE: c_int = 3;

/// What this fixture can do. `VOLUCER_FIXTURE_NO_WORKER=1` reports none, which is how a test proves
/// that a host asked for worker mode refuses a module that cannot run it.
/// `VOLUCER_FIXTURE_NO_DEFERRED=1` withholds the split lifecycle, which is how a test proves the
/// host falls back to the eager `vm_execute` for a module that predates it.
/// `VOLUCER_FIXTURE_NO_WORKER_WEBSOCKET=1` withholds the extended request, which is how a test
/// proves the host writes only the legacy prefix to an older module.
#[no_mangle]
pub extern "C" fn vm_capabilities() -> std::ffi::c_uint {
    let mut bits = if env_flag("VOLUCER_FIXTURE_NO_DEFERRED") {
        0
    } else {
        VM_CAP_DEFERRED_FINISH
    };
    if !env_flag("VOLUCER_FIXTURE_NO_WORKER") {
        bits |= VM_CAP_WORKER;
    }
    let websocket = !env_flag("VOLUCER_FIXTURE_NO_WORKER_WEBSOCKET");
    if websocket {
        bits |= VM_CAP_WEBSOCKET_EVENT;
    }
    // A module advertising STREAM_REQUEST_BODY was built from the header that also carries
    // the WebSocket fields, so withholding the WebSocket capability withholds streaming too.
    if websocket && !env_flag("VOLUCER_FIXTURE_NO_STREAM") {
        bits |= VM_CAP_STREAM_REQUEST_BODY | VM_CAP_STREAM_RESPONSE;
    }
    bits
}

/// Adopt an engine inherited through `fork()`.
///
/// The fixture has no interpreter, so adoption is only the bookkeeping a real module has to do:
/// record that this process is now the engine's owner. `VOLUCER_FIXTURE_NO_ADOPT=1` reports no
/// engine, which is how a test proves the host needs the symbol and reports its failure.
///
/// # Safety
///
/// Part of the C ABI; called by the loader with no arguments.
#[no_mangle]
pub extern "C" fn vm_adopt_after_fork() -> c_int {
    if env_flag("VOLUCER_FIXTURE_NO_ADOPT") {
        set_last_error("vm_adopt_after_fork: no engine to adopt");
        return VM_ERR_NOT_STARTED;
    }
    if let Ok(mut guard) = ENGINE.lock() {
        if let Some(engine) = guard.as_mut() {
            engine.owner = std::thread::current().id();
            engine.attached.clear();
            return VM_OK;
        }
        set_last_error("vm_adopt_after_fork: no engine is running");
        return VM_ERR_NOT_STARTED;
    }
    set_last_error("vm_adopt_after_fork: the engine lock is poisoned");
    VM_ERR_START_FAILED
}

/// A name/value pair, identical to `vm_pair`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmWorkerPair {
    name: *const c_char,
    name_len: usize,
    value: *const c_char,
    value_len: usize,
}

/// A request supplied by the host's `take_request`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmWorkerRequest {
    method: *const c_char,
    method_len: usize,
    uri: *const c_char,
    uri_len: usize,
    path: *const c_char,
    path_len: usize,
    query: *const c_char,
    query_len: usize,
    content_type: *const c_char,
    content_type_len: usize,
    cookie: *const c_char,
    cookie_len: usize,
    body: *const c_char,
    body_len: usize,
    server: *const VmWorkerPair,
    server_count: usize,
    headers: *const VmWorkerPair,
    header_count: usize,
    ws_connection: u64,
    ws_kind: c_int,
    ws_binary: c_int,
    body_streamed: c_int,
}

/// A request body pulled in chunks, identical to `vm_body_source`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmBodySource {
    read_body: Option<unsafe extern "C" fn(*mut c_char, usize, *mut c_void) -> std::ffi::c_long>,
    context: *mut c_void,
}

/// A response the fixture asks the host to deliver.
#[repr(C)]
pub struct VmWorkerResponse {
    status: c_int,
    headers: *const VmWorkerPair,
    header_count: usize,
    body: *const c_char,
    body_len: usize,
}

/// The host's two callbacks.
#[repr(C)]
pub struct VmWorkerOps {
    take_request: Option<unsafe extern "C" fn(*mut VmWorkerRequest, *mut c_void) -> c_int>,
    send_response: Option<unsafe extern "C" fn(*const VmWorkerResponse, *mut c_void)>,
    context: *mut c_void,
    read_body:
        Option<unsafe extern "C" fn(*mut *const c_char, *mut usize, usize, *mut c_void) -> c_int>,
    open_response:
        Option<unsafe extern "C" fn(c_int, *const VmHeader, usize, *mut c_void) -> c_int>,
    write_response_chunk: Option<unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> c_int>,
    end_response: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// Run the worker loop the host asked for, exactly as a real module would.
///
/// # Safety
///
/// `entrypoint` must be a NUL-terminated path and `ops` must point at a table whose callbacks obey
/// the header's rules.
#[no_mangle]
pub unsafe extern "C" fn vm_worker_run(
    entrypoint: *const c_char,
    ops: *const VmWorkerOps,
) -> c_int {
    if entrypoint.is_null() || ops.is_null() {
        set_last_error("vm_worker_run: entrypoint or ops is null");
        return VM_ERR_BAD_ARGUMENT;
    }
    // An empty entrypoint is the shape a module gets when the host forgot to configure one, and it
    // is a configuration error rather than a request failure.
    // SAFETY: the caller promised a NUL-terminated string.
    if unsafe { CStr::from_ptr(entrypoint) }.to_bytes().is_empty() {
        set_last_error("vm_worker_run: entrypoint is empty");
        return VM_ERR_BAD_ARGUMENT;
    }

    let attached = match ENGINE.lock() {
        Ok(guard) => guard
            .as_ref()
            .is_some_and(|engine| engine.attached.contains(&std::thread::current().id())),
        Err(_) => {
            set_last_error("vm_worker_run: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    if !attached {
        let running = ENGINE.lock().is_ok_and(|guard| guard.is_some());
        set_last_error(if running {
            "vm_worker_run: this thread never registered"
        } else {
            "vm_worker_run: no engine is running"
        });
        return if running {
            VM_ERR_NOT_ATTACHED
        } else {
            VM_ERR_NOT_STARTED
        };
    }

    // SAFETY: the caller promised a valid table with both callbacks present, which the header makes
    // required; a null is reported rather than called.
    let ops = unsafe { &*ops };
    let (Some(take), Some(send)) = (ops.take_request, ops.send_response) else {
        set_last_error("vm_worker_run: take_request and send_response are both required");
        return VM_ERR_BAD_ARGUMENT;
    };

    let mut served: usize = 0;
    loop {
        // **A lane that ends its loop on purpose.** `VOLUCER_FIXTURE_WORKER_ENDS_AFTER=N` returns the
        // documented "end your loop" once this lane has answered N requests, which is the only way to
        // exercise lane replacement without a real interpreter crashing. Each lane counts its own
        // `served`, so a replacement starts from zero and can be told apart from its predecessor.
        let end_after: usize = std::env::var("VOLUCER_FIXTURE_WORKER_ENDS_AFTER")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if end_after > 0 && served >= end_after {
            return VM_OUTCOME_OK;
        }
        let mut raw = std::mem::MaybeUninit::<VmWorkerRequest>::zeroed();
        // SAFETY: `raw` is writable and the host's contract is to fill it and answer 1/0/negative.
        let taken = unsafe { take(raw.as_mut_ptr(), ops.context) };
        match taken {
            1 => {}
            // A graceful end: drain, recycle, or shutdown. Reported as a clean loop end, because a
            // lane that stopped being handed work is not a failure.
            0 => return VM_OUTCOME_OK,
            _ => {
                set_last_error("vm_worker_run: the host's take_request failed");
                return VM_ERR_START_FAILED;
            }
        }
        // SAFETY: the host said it filled the struct.
        let request = unsafe { raw.assume_init() };
        served += 1;

        // SAFETY: the host promised the pointers are valid until this iteration's `send`.
        let path = unsafe { text(request.path, request.path_len) };

        // A streamed request body is pulled through the host's `read_body` callback.
        let mut streamed_body = String::new();
        let mut body_error: c_int = 0;
        if request.body_streamed != 0 {
            match ops.read_body {
                Some(read) => loop {
                    let mut data: *const c_char = std::ptr::null();
                    let mut len: usize = 0;
                    // SAFETY: the host's callback contract; `data` is valid until the next call.
                    let rc = unsafe { read(&mut data, &mut len, 7, ops.context) };
                    if rc == 1 {
                        if !data.is_null() && len > 0 {
                            // SAFETY: `data` is valid for `len` bytes for this call.
                            let bytes =
                                unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
                            streamed_body.push_str(&String::from_utf8_lossy(bytes));
                        }
                        continue;
                    }
                    if rc < 0 {
                        body_error = rc;
                    }
                    break;
                },
                None => body_error = -1,
            }
        }
        let payload: &str = if request.body_streamed != 0 {
            &streamed_body
        } else {
            // SAFETY: the host promised the pointers are valid until this iteration's `send`.
            unsafe { text(request.body, request.body_len) }
        };

        if body_error != 0 {
            let (status, text) = match body_error {
                -2 => (413, "body too large"),
                -3 => (408, "body timed out"),
                _ => (502, "body read failed"),
            };
            let headers = [VmWorkerPair {
                name: b"Content-Type".as_ptr().cast(),
                name_len: 12,
                value: b"text/plain".as_ptr().cast(),
                value_len: 10,
            }];
            let response = VmWorkerResponse {
                status,
                headers: headers.as_ptr(),
                header_count: 1,
                body: text.as_ptr().cast(),
                body_len: text.len(),
            };
            // SAFETY: `response` lives for the call.
            unsafe { send(&response, ops.context) };
            continue;
        }

        if (path.ends_with("stream.fixture") || path.ends_with("truncate.fixture"))
            && ops.open_response.is_some()
        {
            let headers = [VmWorkerPair {
                name: b"Content-Type".as_ptr().cast(),
                name_len: 12,
                value: b"text/plain".as_ptr().cast(),
                value_len: 10,
            }];
            if let Some(open) = ops.open_response {
                // SAFETY: the callback contract; header pairs live for the call.
                unsafe { open(200, headers.as_ptr().cast::<VmHeader>(), 1, ops.context) };
            }
            if let Some(write) = ops.write_response_chunk {
                for chunk in ["alpha-", "beta-", "gamma"] {
                    // SAFETY: the chunk lives for the call.
                    let rc = unsafe { write(chunk.as_ptr().cast(), chunk.len(), ops.context) };
                    if rc == 0 {
                        break;
                    }
                }
            }
            if let Some(end) = ops.end_response {
                let complete = i32::from(!path.ends_with("truncate.fixture"));
                // SAFETY: the callback contract.
                unsafe { end(complete, ops.context) };
            }
            continue;
        }

        // The body echoes the path, which is what makes the host-facing test able to assert that
        // one request's data reached one response and did not leak into the next. A WebSocket event
        // also names its event, connection and payload, so an end-to-end test can see that the
        // event's parameters and body reached the lane.
        let body = match request.ws_kind {
            VM_WS_NONE if request.body_streamed != 0 => {
                format!("worker {served}: {path} body={payload}")
            }
            VM_WS_NONE => format!("worker {served}: {path}"),
            kind => {
                let event = match kind {
                    VM_WS_OPEN => "open",
                    VM_WS_MESSAGE => "message",
                    VM_WS_CLOSE => "close",
                    _ => "unknown",
                };
                format!(
                    "worker {served}: {path} event={event} connection={} binary={} payload={payload}",
                    request.ws_connection, request.ws_binary
                )
            }
        };
        let headers = [VmWorkerPair {
            name: b"Content-Type".as_ptr().cast(),
            name_len: 12,
            value: b"text/plain".as_ptr().cast(),
            value_len: 10,
        }];
        let response = VmWorkerResponse {
            status: 200,
            headers: headers.as_ptr(),
            header_count: 1,
            body: body.as_ptr().cast(),
            body_len: body.len(),
        };
        // SAFETY: `response` and the buffers it points at live for this call.
        unsafe { send(&response, ops.context) };
    }
}

/// Run one request and leave it open, for a host testing the split lifecycle.
///
/// The fixture has no destructors to run at teardown, so all this proves is the *contract*: a
/// deferred request is counted as open on this thread, a second execute while one is open is
/// refused rather than corrupting the first, and `vm_request_finish` reports whether it closed one.
///
/// # Safety
///
/// As [`vm_execute`].
#[no_mangle]
pub unsafe extern "C" fn vm_execute_deferred(
    request: *const VmRequest,
    out: *mut VmResponse,
) -> c_int {
    if OPEN_DEFERRED.with(std::cell::Cell::get) {
        set_last_error("vm_execute_deferred: a deferred request is already open on this thread");
        return VM_ERR_BAD_ARGUMENT;
    }
    // SAFETY: the caller's contract is the same as for `vm_execute`.
    let rc = unsafe { vm_execute(request, out) };
    if rc == VM_OK {
        OPEN_DEFERRED.with(|open| open.set(true));
    }
    rc
}

/// Tear down the deferred request on this thread; `1` if one was open, `0` otherwise.
#[no_mangle]
pub extern "C" fn vm_request_finish() -> c_int {
    i32::from(OPEN_DEFERRED.with(|open| open.replace(false)))
}

thread_local! {
    /// Whether this thread has a deferred request the host has not finished. Mirrors the part of
    /// the PHP shim's `g_request_active` the host can observe.
    static OPEN_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// # Safety
///
/// `request` must point at a valid `vm_request` whose every pointer is valid for its stated length,
/// and `out` must be a writable `vm_response` that the host has not already filled.
#[no_mangle]
pub unsafe extern "C" fn vm_execute(request: *const VmRequest, out: *mut VmResponse) -> c_int {
    if request.is_null() || out.is_null() {
        set_last_error("vm_execute: request or response is null");
        return VM_ERR_BAD_ARGUMENT;
    }

    let started = match ENGINE.lock() {
        Ok(guard) => guard
            .as_ref()
            .is_some_and(|engine| engine.attached.contains(&std::thread::current().id())),
        Err(_) => {
            set_last_error("vm_execute: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    if !started {
        // The distinction matters: an unstarted engine and an unregistered thread are different
        // operator mistakes, and the header names both.
        let running = ENGINE.lock().is_ok_and(|guard| guard.is_some());
        let message = if running {
            "vm_execute: this thread never called vm_thread_attach"
        } else {
            "vm_execute: no engine is running"
        };
        set_last_error(message);
        return if running {
            VM_ERR_NOT_ATTACHED
        } else {
            VM_ERR_NOT_STARTED
        };
    }

    // SAFETY: the caller promised a valid request.
    let request = unsafe { &*request };
    // SAFETY: each field is documented to be valid for its length.
    let (method, uri, query, script, content_type, cookie, body) = unsafe {
        (
            text(request.method, request.method_len),
            text(request.uri, request.uri_len),
            text(request.query, request.query_len),
            text(request.script, request.script_len),
            text(request.content_type, request.content_type_len),
            text(request.cookie, request.cookie_len),
            text(request.body, request.body_len),
        )
    };
    if script.is_empty() {
        set_last_error("vm_execute: the request has no script");
        return VM_ERR_BAD_ARGUMENT;
    }

    // The script's own name decides how the request ends. A real module decides this from what the
    // interpreter did; the fixture decides it from the path so a host's handling of each outcome can
    // be tested with a file name.
    //
    // **`crash.fixture` is the one outcome that does not come back as a response.** It is what a real
    // module gets from a native extension that segfaults, calls `abort()`, or writes past its own
    // memory: the process dies and there is no exception to catch, which is the trade this backend
    // documents. A test needs a request that really does this, from a really separate process, or the
    // claim that "a crashing extension takes the listener" is only a comment.
    if script.ends_with("crash.fixture") {
        // `process::abort` rather than a panic: a panic unwinds, and unwinding through the host's
        // frames would be a different failure (and a `catch_unwind` at the boundary could survive it).
        // An abort is what a native crash actually does, and it cannot be caught.
        std::process::abort();
    }
    let outcome = if script.ends_with("exit.fixture") {
        VM_OUTCOME_EXIT
    } else if script.ends_with("bailout.fixture") {
        VM_OUTCOME_BAILOUT
    } else if script.ends_with("timeout.fixture") {
        VM_OUTCOME_TIMEOUT
    } else {
        VM_OUTCOME_OK
    };
    let had_fatal = i32::from(script.ends_with("fatal.fixture"));

    // Status from a server entry, so a test can prove the environment crossed intact.
    // SAFETY: the request's server array was promised valid.
    let status = unsafe { server_value(request, "FIXTURE_STATUS") }
        .and_then(|value| value.parse::<c_int>().ok())
        .unwrap_or(200);

    // A deliberate delay, so a host can prove its lanes run concurrently rather than one after
    // another. Nothing else here takes time, and a parallelism test over four instant calls proves
    // nothing at all — it would pass just as happily with a global lock around the whole ABI.
    if let Some(millis) = unsafe { server_value(request, "FIXTURE_SLEEP_MS") }
        .and_then(|value| value.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(millis));
    }

    // A body that proves every borrowed field arrived: the request line, the script, the content
    // type and cookie when present, and then the raw request body.
    let mut body_out = format!("{method} {uri}");
    if !query.is_empty() {
        body_out.push('?');
        body_out.push_str(query);
    }
    body_out.push('\n');
    body_out.push_str(script);
    body_out.push('\n');
    if !content_type.is_empty() {
        body_out.push_str("content-type: ");
        body_out.push_str(content_type);
        body_out.push('\n');
    }
    if !cookie.is_empty() {
        body_out.push_str("cookie: ");
        body_out.push_str(cookie);
        body_out.push('\n');
    }
    body_out.push_str(body);

    // Two entries with the same name, because "repeats are preserved rather than joined" is a claim
    // a response type has to earn and a single header cannot test.
    let headers = vec![
        ("Content-Type".to_string(), "text/plain".to_string()),
        ("X-Fixture".to_string(), "alpha".to_string()),
        ("X-Fixture".to_string(), "beta".to_string()),
    ];
    let log = format!("fixture served {method} {uri}\n");

    // One allocation owns every buffer, and the response points into it. This is the ownership
    // model the header requires: the module owns the bytes until `vm_response_free`, so handing out
    // slices of a local would be a use-after-free of the very kind the ABI exists to prevent.
    let held = Box::new(Held {
        body: body_out.into_bytes(),
        headers,
        log: log.into_bytes(),
        raw_headers: Vec::new(),
    });
    let mut held = held;
    held.raw_headers = held
        .headers
        .iter()
        .map(|(name, value)| VmHeader {
            name: name.as_ptr().cast(),
            name_len: name.len(),
            value: value.as_ptr().cast(),
            value_len: value.len(),
        })
        .collect();

    let response = VmResponse {
        outcome,
        status,
        body: held.body.as_ptr().cast(),
        body_len: held.body.len(),
        headers: held.raw_headers.as_mut_ptr(),
        header_count: held.raw_headers.len(),
        log: held.log.as_ptr().cast(),
        log_len: held.log.len(),
        had_fatal,
        owner: Box::into_raw(held).cast(),
    };
    // SAFETY: the caller promised `out` is writable and not already filled.
    unsafe { out.write(response) };
    VM_OK
}

/// Pull a streamed request body through `source` to the end.
///
/// # Safety
///
/// `source.read_body` must obey the header's contract.
unsafe fn read_streamed_body(source: &VmBodySource) -> std::result::Result<Vec<u8>, c_int> {
    let Some(read) = source.read_body else {
        return Err(-1);
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `buf` is writable for its length; the callback may block.
        let n = unsafe { read(buf.as_mut_ptr().cast(), buf.len(), source.context) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
            continue;
        }
        if n == 0 {
            break;
        }
        return Err(n as c_int);
    }
    Ok(out)
}

/// Run one script with the body pulled through `source`.
///
/// # Safety
///
/// `request`, `source` and `out` must be valid for the call.
#[no_mangle]
pub unsafe extern "C" fn vm_execute_streaming(
    request: *const VmRequest,
    source: *const VmBodySource,
    out: *mut VmResponse,
) -> c_int {
    if request.is_null() || source.is_null() || out.is_null() {
        set_last_error("vm_execute_streaming: request, source or response is null");
        return VM_ERR_BAD_ARGUMENT;
    }
    let started = match ENGINE.lock() {
        Ok(guard) => guard
            .as_ref()
            .is_some_and(|engine| engine.attached.contains(&std::thread::current().id())),
        Err(_) => {
            set_last_error("vm_execute_streaming: the engine lock is poisoned");
            return VM_ERR_START_FAILED;
        }
    };
    if !started {
        set_last_error("vm_execute_streaming: this thread never called vm_thread_attach");
        return VM_ERR_NOT_ATTACHED;
    }
    // SAFETY: the caller promised valid pointers.
    let request = unsafe { &*request };
    // SAFETY: as above.
    let source = unsafe { &*source };
    // SAFETY: each field is valid for its length.
    let (method, uri, script) = unsafe {
        (
            text(request.method, request.method_len),
            text(request.uri, request.uri_len),
            text(request.script, request.script_len),
        )
    };
    if script.is_empty() {
        set_last_error("vm_execute_streaming: the request has no script");
        return VM_ERR_BAD_ARGUMENT;
    }
    let body = match unsafe { read_streamed_body(source) } {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(code) => {
            let (status, text) = match code {
                -2 => (413, "Request Entity Too Large"),
                -3 => (408, "Request Timeout"),
                _ => (502, "Bad Gateway"),
            };
            let held = Box::new(Held {
                body: text.as_bytes().to_vec(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                log: Vec::new(),
                raw_headers: Vec::new(),
            });
            let mut held = held;
            held.raw_headers = held
                .headers
                .iter()
                .map(|(name, value)| VmHeader {
                    name: name.as_ptr().cast(),
                    name_len: name.len(),
                    value: value.as_ptr().cast(),
                    value_len: value.len(),
                })
                .collect();
            let response = VmResponse {
                outcome: -5,
                status,
                body: held.body.as_ptr().cast(),
                body_len: held.body.len(),
                headers: held.raw_headers.as_mut_ptr(),
                header_count: held.raw_headers.len(),
                log: std::ptr::null(),
                log_len: 0,
                had_fatal: 0,
                owner: Box::into_raw(held).cast(),
            };
            // SAFETY: `out` is writable.
            unsafe { out.write(response) };
            return VM_OK;
        }
    };
    let body_out = format!("streamed {method} {uri}\n{body}");
    let held = Box::new(Held {
        body: body_out.into_bytes(),
        headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
        log: Vec::new(),
        raw_headers: Vec::new(),
    });
    let mut held = held;
    held.raw_headers = held
        .headers
        .iter()
        .map(|(name, value)| VmHeader {
            name: name.as_ptr().cast(),
            name_len: name.len(),
            value: value.as_ptr().cast(),
            value_len: value.len(),
        })
        .collect();
    let response = VmResponse {
        outcome: VM_OUTCOME_OK,
        status: 200,
        body: held.body.as_ptr().cast(),
        body_len: held.body.len(),
        headers: held.raw_headers.as_mut_ptr(),
        header_count: held.raw_headers.len(),
        log: std::ptr::null(),
        log_len: 0,
        had_fatal: 0,
        owner: Box::into_raw(held).cast(),
    };
    // SAFETY: `out` is writable.
    unsafe { out.write(response) };
    VM_OK
}

/// # Safety
///
/// `response` must be null, or point at a `vm_response` this module filled and that has not been
/// freed. Calling it twice is documented as harmless, so it must also accept an already-cleared one.
#[no_mangle]
pub unsafe extern "C" fn vm_response_free(response: *mut VmResponse) {
    if response.is_null() {
        return;
    }
    // SAFETY: the caller promised a valid, writable response.
    let owner = unsafe { (*response).owner };
    if !owner.is_null() {
        // SAFETY: `execute` put exactly this pointer here, from `Box::into_raw`, and it is freed
        // once because the field is cleared immediately after.
        drop(unsafe { Box::from_raw(owner.cast::<Held>()) });
    }
    // SAFETY: as above. Zeroing is what makes a second call a no-op.
    unsafe { response.write(VmResponse::zeroed()) };
}

/// # Safety
///
/// Part of the C ABI. The returned pointer is valid until this thread's next failing call.
#[no_mangle]
pub extern "C" fn vm_last_error() -> *const c_char {
    LAST_ERROR.with(|cell| cell.borrow().as_ptr())
}

/// The buffers one response owns.
///
/// `raw_headers` is built after `headers` so its pointers are into strings that are already in their
/// final allocation; the box is what keeps them there until `vm_response_free`.
struct Held {
    body: Vec<u8>,
    headers: Vec<(String, String)>,
    log: Vec<u8>,
    raw_headers: Vec<VmHeader>,
}

/// The config text the engine was started with, for a test that wants to prove `AbiConfig` crossed intact.
///
/// Not part of the ABI — nothing can call it through the loader — so it exists only for a test that
/// links this crate directly rather than loading it.
#[must_use]
pub fn started_config() -> String {
    INI.lock()
        .map_or_else(|_| String::new(), |config| config.clone())
}
