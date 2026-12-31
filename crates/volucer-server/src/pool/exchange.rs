use std::time::Duration;

#[cfg(unix)]
use volucer_fcgi::AsyncClient;
use volucer_fcgi::{Client, Endpoint, Request, Response};

use crate::error::{Result, ServerError};

/// Send one request over a slot's address, returning the connection it used.
///
/// **A free function rather than a `Slot` method**, and that is what makes `children` work:
/// the slot's lock is not held here, so several requests can be in flight against one address
/// at once. Everything the request needs about the slot is its `endpoint`, which is copied
/// before this is called.
///
/// `take` is a connection this slot already owned, or `None` to open one. Returning the
/// connection rather than storing it keeps the slot free of state that would have to be
/// synchronised across a request.
pub(super) fn exchange(
    endpoint: &Endpoint,
    request: &Request,
    take: Option<Client>,
    backend: &str,
    timeout: Duration,
) -> Result<(Response, Client)> {
    // Reuse the connection only when the previous request said it may be
    // reused; a CGI backend may close after every request, and assuming
    // otherwise is how a pool ends up writing into a dead socket.
    //
    // **Named**, not hardcoded: this used to report every failure as
    // `backend: "spawn_cgi"`, so a deployment with two FastCGI backends could not tell which
    // one refused the request from the error — and the log line named a configuration block
    // that may not even exist under that name.
    let mut client = match take {
        Some(client) if client.is_reusable() => client,
        _ => Client::connect(endpoint, Some(timeout)).map_err(|source| ServerError::Worker {
            backend: backend.to_string(),
            source,
        })?,
    };

    let mut attempt = 0;
    loop {
        match client.request(request) {
            Ok(response) => return Ok((response, client)),
            // One retry on a transport error: a slot may have recycled between requests
            // without the address changing, and `php-cgi` closes the connection even when
            // keep-alive was requested.
            //
            // **But not when the deadline expired**, and that condition is not a detail: a timed-out
            // request has already been waited for once, so retrying it spends a second whole budget
            // on a worker that is plainly not answering. Measured: a three-second fixture with
            // `request_timeout_ms = 1000` answered after 2.1 s rather than one second.
            Err(err)
                if attempt == 0
                    && retryable(&err)
                    && crate::backend::request_is_idempotent(request)
                    && !crate::backend::is_deadline_expired(&err) =>
            {
                attempt += 1;
                client = Client::connect(endpoint, Some(timeout)).map_err(|source| {
                    ServerError::Worker {
                        backend: backend.to_string(),
                        source,
                    }
                })?;
            }
            Err(source) => {
                // **Named as the deadline it is**, rather than passed through as a socket timeout.
                // `os error 10060` and "a connection attempt failed" are what the OS says when a
                // read times out; the operator configured `request_timeout_ms`, and the message has
                // to say so or the fix is a search for a network problem that does not exist.
                if crate::backend::is_deadline_expired(&source) {
                    return Err(ServerError::Worker {
                        backend: backend.to_string(),
                        source: volucer_fcgi::FcgiError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "the backend did not answer within {} ms — that is the deadline \
                                 `request_timeout_ms` sets for this backend, not a network timeout",
                                timeout.as_millis()
                            ),
                        )),
                    });
                }
                return Err(ServerError::Worker {
                    backend: backend.to_string(),
                    source,
                });
            }
        }
    }
}

pub(super) fn is_connection_error(err: &volucer_fcgi::FcgiError) -> bool {
    crate::backend::is_transport_error(err)
}

/// Open a connection that a runtime — `runtime`, specifically — owns.
///
/// **Synchronous on purpose, and the two calls it makes are the reason.** A `tokio` connection
/// resolves its driver from the *current* runtime context at the moment it is constructed
/// (`from_std`), and that runtime must outlive the connection. `AsyncClient::connect` is a future,
/// so which runtime it registers under depends on who polls it — the *caller's* — and a slot's warm
/// connection is later polled by whoever asks next. Registering it on the caller's runtime and
/// storing it in the slot is therefore the same bug `AsyncRuntime` documents: a socket whose driver
/// is gone fails its next poll with *"a Tokio 1.x context was found, but it is being shutdown"*.
///
/// So the transport is opened with the blocking `Endpoint::connect` (a loopback connect or a unix
/// socket: no name server, no park worth avoiding) and handed to `adopt`, which runs
/// `prepare_for_async` and `from_std`. Both happen inside `enter`, and **neither is across an
/// `await`** — an `EnterGuard` is thread-local state, so holding one across a yield point would
/// leave the pool's runtime "entered" for whatever unrelated task the thread ran next.
///
/// A `?` here cannot leak the guard: it is a plain binding dropped at the end of the function.
#[cfg(unix)]
pub(super) fn connect_awaited(
    runtime: &crate::worker_pool::AsyncRuntime,
    endpoint: &Endpoint,
    backend: &str,
    timeout: Duration,
) -> Result<AsyncClient> {
    let _entered = runtime.enter();
    let stream = endpoint
        .connect(Some(timeout))
        .map_err(|source| crate::backend::deadline_or_worker(backend, timeout, source))?;
    let adopted = volucer_fcgi::adopt(&stream).map_err(|source| ServerError::Worker {
        backend: backend.to_string(),
        source,
    })?;
    Ok(AsyncClient::from_stream(adopted))
}

/// [`exchange`], across an `await`.
///
/// The same sequence and the same two decisions: reuse the connection only when the previous request
/// said it may be reused, and retry once on a transport error — but not when the deadline expired,
/// because a timed-out request has already been waited for once.
///
/// Returns the connection so the caller can put it back, exactly as [`exchange`] does: a slot's warm
/// connection is what makes the next request to it cheap, and on this path it is also what keeps the
/// connection on the runtime that owns its waker.
///
/// # The deadline is enforced here, by `tokio::time::timeout`
///
/// **It has to be, because this path has no socket timeout at all.** The blocking client's deadline
/// is its `SO_RCVTIMEO`, set by `Endpoint::connect`; `prepare_for_async` *clears* it, since a pending
/// `epoll` operation against a receive timeout is documented to panic. `timeout` therefore reaches
/// this function as a connect budget and a number to quote in the error message, and without a
/// wrapper a backend that accepts the request and never answers would hold this future — and the
/// slot's [`PermitGuard`] — for ever, shrinking the pool one request at a time until nothing is
/// admitted. The wrapper is what makes `request_timeout_ms` mean the same thing on both paths.
///
/// Nothing is retried after an expiry: a timed-out request has already been waited for once, and
/// spending a second budget on a process that is plainly not answering is what
/// [`crate::backend::is_deadline_expired`] exists to prevent.
#[cfg(unix)]
pub(super) async fn exchange_async(
    runtime: &crate::worker_pool::AsyncRuntime,
    endpoint: &Endpoint,
    request: &Request,
    take: Option<AsyncClient>,
    backend: &str,
    timeout: Duration,
) -> Result<(Response, AsyncClient)> {
    let mut client = match take {
        Some(client) if client.is_reusable() => client,
        _ => connect_awaited(runtime, endpoint, backend, timeout)?,
    };

    let mut attempt = 0;
    loop {
        match tokio::time::timeout(timeout, client.request(request)).await {
            Ok(Ok(response)) => return Ok((response, client)),
            // **The connection is not returned after an expiry.** It is mid-exchange with a
            // process that did not answer, so the next request must not find it in the slot: it is
            // dropped with `client`, which closes the socket and hands the child back.
            Ok(Err(err))
                if attempt == 0
                    && retryable(&err)
                    && !crate::backend::is_deadline_expired(&err) =>
            {
                attempt += 1;
                client = connect_awaited(runtime, endpoint, backend, timeout)?;
            }
            Ok(Err(source)) => {
                return Err(crate::backend::deadline_or_worker(backend, timeout, source))
            }
            Err(_) => return Err(crate::backend::deadline_expired(backend, timeout)),
        }
    }
}

/// The retry predicate, kept named so the intent is visible at the call site.
pub(super) fn retryable(err: &volucer_fcgi::FcgiError) -> bool {
    is_connection_error(err)
}
