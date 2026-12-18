use super::wire;
use super::*;

/// The runtime that drives an attached pool's connections.
///
/// # Why the pool owns a runtime
///
/// Because it cannot borrow the front-end's. A `WorkerPool` is built by `Dispatcher::from_config`,
/// which runs **before** any listener exists — the backends are started first so a misconfigured
/// one is reported before a port is occupied — so at the moment a worker is booted there is no
/// front-end runtime to adopt a socket into.
///
/// The consequence is a rule, not a preference: a connection's waker belongs to whichever runtime
/// first polls it, and that runtime must outlive the connection. A socket whose runtime was shut
/// down fails its next poll with *"a Tokio 1.x context was found, but it is being shutdown"*
/// (measured). So this runtime is held for the pool's whole life, and it is the one a *synchronous*
/// caller bridges to — the FastCGI front-end, the control plane, the tests.
///
/// The HTTP front-end does **not** bridge here: it awaits an attached slot's connection on its own
/// runtime, because that is the runtime that first polls it. Bridging would park one front-end
/// thread per in-flight request, and twelve of those is the whole runtime.
///
/// # Why there is exactly one of these
///
/// A pool with twelve attached slots costs one runtime with a small pool of threads, not twelve.
/// The connections are idle most of the time and the work is I/O-bound, so the thread count is what
/// decides whether this is cheap: a runtime sized to the slot count would rebuild, thread for
/// thread, the population the exchange threads already were — the cost this change removes.
pub struct AsyncRuntime {
    /// `Option` so the destructor can take it and shut it down without blocking.
    ///
    /// **A bare `Runtime` cannot be dropped inside a runtime.** Its destructor performs a blocking
    /// shutdown, and `tokio` panics on that: *"Cannot drop a runtime in a context where blocking is
    /// not allowed"*. A socket or `attach` pool's last reference can be released by a connection task
    /// on the listener's runtime — the ordinary case at shutdown, not an exotic one — so a bare field
    /// would turn a clean shutdown into a panic in the front-end.
    runtime: Option<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for AsyncRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.runtime {
            Some(runtime) => f
                .debug_struct("AsyncRuntime")
                .field("threads", &runtime.metrics().num_workers())
                .finish_non_exhaustive(),
            None => f
                .debug_struct("AsyncRuntime")
                .field("runtime", &"stopped")
                .finish(),
        }
    }
}

impl Drop for AsyncRuntime {
    fn drop(&mut self) {
        // `shutdown_background` never blocks, so it is legal from inside a runtime and is the only
        // teardown that is safe from both contexts. The consequence is that worker threads finish
        // whatever they are doing rather than being joined — which is why the slots are stopped
        // *before* the pool drops this: by then there is nothing left for a thread to be in the
        // middle of.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl AsyncRuntime {
    /// Start a runtime sized for `slots` attached connections.
    ///
    /// Two to four threads, not `slots`. The connections are readiness-driven rather than blocking,
    /// so one thread holds many; a pool that gave each connection a thread would be the design this
    /// replaces.
    ///
    /// `backend` only names the threads, and it is a parameter because more than one pool can own a
    /// runtime in one process — a `spawn_cgi` pool and a `worker` pool on the socket transport are
    /// both this type — so `volucer-attach` on all of them would make a profile or a `ps` unable to
    /// say which pool a thread belonged to.
    pub(crate) fn start(backend: &str, slots: usize) -> std::io::Result<Self> {
        let threads = slots.clamp(2, 4);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .thread_name(format!("volucer-b{backend}"))
            .build()?;
        Ok(AsyncRuntime {
            runtime: Some(runtime),
        })
    }

    /// The handle a synchronous caller bridges through, or `None` once the runtime is stopped.
    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        match &self.runtime {
            Some(runtime) => runtime.handle().clone(),
            // Unreachable while a pool exists: the `Option` is only emptied by `Drop`, which runs
            // after every slot has been stopped. Reported as its own runtime rather than panicked,
            // because a panic in a `Drop` chain aborts the process.
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        }
    }

    /// Run `self`'s context for the lifetime of the returned guard.
    ///
    /// For the one thing that needs a runtime *context* rather than a future: constructing a
    /// `tokio` connection, whose driver is resolved from the current handle at that moment and must
    /// outlive it. A `spawn_cgi` slot uses this to adopt a connection onto this runtime before
    /// storing it, because the socket will later be polled by whichever runtime asks next.
    ///
    /// **The guard must not be held across an `await`.** It is thread-local state, so a yield point
    /// inside it would leave this runtime entered for whatever unrelated task the thread ran next.
    #[cfg(unix)]
    pub(crate) fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        match &self.runtime {
            Some(runtime) => runtime.enter(),
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        }
    }

    /// Adopt a handshaken connection, so a runtime may drive it.
    ///
    /// The two calls that make adoption legal are in `Stream::prepare_for_async`, and the caller runs
    /// them first: **non-blocking**, or `tokio` refuses the descriptor outright, and **timeouts
    /// cleared**, or a pending operation against `SO_RCVTIMEO` is documented to panic.
    ///
    /// **The runtime entered here is the one that owns the socket's waker, for its whole life.**
    /// `from_std` resolves its driver from the *current* handle at the moment it is called; it does
    /// not defer registration to the first poll. Adopting under a runtime that is then dropped
    /// registers the socket against a dead driver, and every later poll on it fails with *"a Tokio
    /// 1.x context was found, but it is being shutdown"* even though the adoption itself succeeded.
    /// That is not a theory: it was 12 worker replacements per server start at 12 workers and 105 at
    /// 96, one per slot, because a failed replacement leaves the slot with no exchange.
    pub(super) fn adopt(
        &self,
        reader: &volucer_fcgi::Stream,
        writer: &volucer_fcgi::Stream,
        fail: impl Fn(volucer_fcgi::FcgiError) -> ServerError,
    ) -> Result<(wire::AsyncStream, wire::AsyncStream)> {
        let _inside = match &self.runtime {
            Some(runtime) => runtime.handle().enter(),
            None => unreachable!("the pool runtime is only stopped when the pool is dropped"),
        };
        let to_async = |stream: &volucer_fcgi::Stream| -> Result<wire::AsyncStream> {
            wire::AsyncStream::from_std(stream)
                .map_err(|source| fail(volucer_fcgi::FcgiError::Io(source)))
        };
        Ok((to_async(reader)?, to_async(writer)?))
    }
}

#[cfg(test)]
mod tests {
    /// A connection adopted by the pool is driven by the pool's runtime, not by a throwaway.
    ///
    /// **This is the regression test for a bug that was invisible for four phases.** `from_std`
    /// resolves a socket's driver from the *current* runtime handle at the moment it is called, so
    /// adopting under a transient runtime registers the socket against a driver that is dropped
    /// moments later. Every subsequent poll then fails with *"a Tokio 1.x context was found, but it
    /// is being shutdown"* — which the pool reports as a failed worker and answers as a 502. One
    /// per slot, in the same millisecond, on the first request after startup: 12 replacements at 12
    /// workers, 105 at 96.
    ///
    /// The test proves both directions rather than only the fixed one, because a test that can
    /// only pass is not evidence. Adopting under the pool's runtime leaves a live driver that
    /// simply waits; adopting under a throwaway — which is what the bug did — leaves a driver that
    /// reports the shutdown. The second arm is why this file records the failure mode and not just
    /// the fix.
    ///
    /// The shape matters. It adopts from a thread with **no** runtime context, which is the
    /// production case (a pool is built on the main thread). A version written as `#[tokio::test]`
    /// would adopt under the test's own runtime, which outlives the connection, and would pass
    /// against the broken code too.
    #[cfg(unix)]
    #[test]
    fn a_connection_adopted_outside_a_runtime_is_driven_by_the_pools_own() {
        use super::super::wire;
        use super::*;

        /// Adopt one end of a socket pair from **outside** a runtime, as a pool built on the main
        /// thread does. The caller supplies the context, because entering it is the whole question.
        fn adopt_pair() -> (volucer_fcgi::Stream, volucer_fcgi::Stream) {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
            // The peer is leaked deliberately: it must stay open and silent for the length of the
            // test, and a `tokio` socket dropped on one side would close it and turn the wait into
            // a readable EOF instead of the timeout this is looking for.
            std::mem::forget(theirs);
            let reader = ours
                .try_clone()
                .expect("a second handle on the same socket");
            ours.set_nonblocking(true)
                .expect("non-blocking, as adoption requires");
            reader
                .set_nonblocking(true)
                .expect("non-blocking, as adoption requires");
            let stream = volucer_fcgi::Stream::Unix(ours);
            let read_stream = volucer_fcgi::Stream::Unix(reader);
            stream.prepare_for_async().expect("prepared for a runtime");
            read_stream
                .prepare_for_async()
                .expect("prepared for a runtime");
            (stream, read_stream)
        }

        /// Wait for one byte that never comes, and classify what happened.
        fn poll_once(runtime: &tokio::runtime::Runtime, stream: &mut wire::AsyncStream) -> String {
            let mut one = [0u8; 1];
            let outcome = runtime.block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    tokio::io::AsyncReadExt::read(stream, &mut one),
                )
                .await
            });
            match outcome {
                // Alive and waiting on a silent peer: exactly what a live driver does.
                Err(_elapsed) => String::new(),
                Ok(Ok(read)) => format!("read {read} bytes from a silent peer"),
                Ok(Err(err)) => err.to_string(),
            }
        }

        let pool_runtime = AsyncRuntime::start("test", 2).expect("the pool runtime");
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the test must adopt from outside a runtime, or it cannot reproduce the bug"
        );
        // The runtime itself, borrowed once and used for both polls: `AsyncRuntime` gives out a
        // `Handle` for callers that bridge, but this test has to drive a raw future.
        let runtime = pool_runtime
            .runtime
            .as_ref()
            .expect("the pool runtime is live until it is dropped");
        let fail = |source: volucer_fcgi::FcgiError| ServerError::WorkerProtocol {
            backend: "test".to_string(),
            source: volucer_worker::WorkerError::Io(match source {
                volucer_fcgi::FcgiError::Io(err) => err,
                other => std::io::Error::other(other.to_string()),
            }),
        };

        // --- the pool's own runtime outlives the connection, so the driver stays live ---
        let (stream, read_stream) = adopt_pair();
        let (mut driver, _writer) = pool_runtime
            .adopt(&read_stream, &stream, fail)
            .expect("adoption");
        let complaint = poll_once(runtime, &mut driver);
        assert!(
            complaint.is_empty(),
            "a connection adopted by the pool must stay driven by it, but the wait failed: \
             {complaint}"
        );

        // --- a throwaway runtime does not, which is the bug this pins ---
        let (stream2, read_stream2) = adopt_pair();
        let throwaway = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a throwaway runtime");
        let (mut driver2, _writer2) = {
            let _inside = throwaway.handle().enter();
            (
                wire::AsyncStream::from_std(&read_stream2).expect("adopted"),
                wire::AsyncStream::from_std(&stream2).expect("adopted"),
            )
        };
        drop(throwaway);
        let verdict = poll_once(runtime, &mut driver2);
        assert!(
            verdict.contains("being shutdown"),
            "adopting under a runtime that is then dropped must be detectable, or this test \
             could not have caught the bug; got: {verdict:?}"
        );
    }
}
