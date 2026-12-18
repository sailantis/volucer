use volucer_fcgi::{Request, Response};

use crate::backend::Backend;
use crate::error::{Result, ServerError};

use super::Dispatcher;
impl Dispatcher {
    /// The header names a client's own value must be dropped from before `backend` sees a request.
    ///
    /// Empty for an unknown name, which is the answer that changes nothing: a request already on its
    /// way to a `503` has not been made worse by a header surviving.
    pub fn stripped_headers(&self, backend: &str) -> &[String] {
        self.stripped_headers
            .get(backend)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Whether the address headers are appended to or replaced on the way to an origin.
    pub fn forwarded_for(&self) -> volucer_upstream::ForwardedFor {
        self.forwarded_for
    }

    /// Send a request to the backend its route selects.
    pub fn dispatch(&self, request: Request) -> Result<Response> {
        // The name is borrowed rather than cloned into a `String`. `backend_for` and
        // `dispatch_to` both only read `self`, so the borrow it returns is still live
        // when `dispatch_to` is called; owning the name was an allocation per request
        // that bought nothing.
        let name = self.backend_for(&request);
        self.dispatch_to(name, request)
    }

    /// Send a request to a named backend.
    ///
    /// **Takes the request by value.** Routing is resolved from the request itself, and the only arm
    /// that can use an owned one is the embedded pool's job queue — which is where the clone this
    /// replaces used to be. `dispatch_to` is reached from `dispatch`, whose callers build a request and
    /// hand it over, so ownership costs a move.
    pub fn dispatch_to(&self, name: &str, request: Request) -> Result<Response> {
        let backend = self.backend_named(name)?;
        backend.request(request)
    }

    /// [`Self::dispatch_to`], without parking the calling thread while a worker answers.
    ///
    /// The same lookup and the same errors; the difference is only whether this process keeps a
    /// thread for the duration of the exchange. See [`Backend::request_async`] for which backends
    /// can and cannot answer without a parked thread.
    pub async fn dispatch_to_async(&self, name: &str, request: Request) -> Result<Response> {
        let backend = self.backend_named(name)?;
        backend.request_async(request).await
    }

    /// [`Dispatcher::dispatch_to_relayed`], without parking the calling thread while a worker answers.
    ///
    /// Same lookup, same errors, same relay policy. See [`Backend::request_relayed_async`].
    pub async fn dispatch_to_relayed_async(
        &self,
        name: &str,
        request: Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        let backend = self.backend_named(name)?;
        backend.request_relayed_async(request, buffer, relay).await
    }

    /// Send a request to a named backend, relaying the response body when it is large.
    ///
    /// The same lookup, the same error shapes and the same route decision as [`Self::dispatch_to`]:
    /// the only difference is what happens to a body that does not fit. Which is why it is a second
    /// method on the same type rather than a mode on the first — a caller that cannot express a
    /// stream (the FastCGI front-end, which relays a whole record) asks for the buffered one and gets
    /// byte-identical behaviour to before this existed.
    pub fn dispatch_to_relayed(
        &self,
        name: &str,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        let backend = self.backend_named(name)?;
        backend.request_relayed(request, buffer, relay)
    }

    /// Send a request to the backend its route selects, relaying a large body.
    pub fn dispatch_relayed(
        &self,
        request: &Request,
        buffer: usize,
        relay: volucer_fcgi::Relay,
    ) -> Result<crate::pool::Delivery> {
        let name = self.backend_for(request);
        self.dispatch_to_relayed(name, request, buffer, relay)
    }

    /// Send a request to a named backend. Streamed bodies, and the route-selected form.
    ///
    /// Added beside [`Self::dispatch_to`] for the reason [`Self::dispatch_to_relayed`] exists beside
    /// it: a caller that has no stream (the FastCGI front-end, and the HTTP front-end for any
    /// backend that did not advertise the capability) asks for the buffered one and gets
    /// byte-identical behaviour.
    pub fn dispatch_to_streaming(
        &self,
        name: &str,
        request: &Request,
        chunks: Box<
            dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send,
        >,
    ) -> Result<Response> {
        let backend = self.backend_named(name)?;
        backend.request_streaming(request, chunks)
    }

    /// Send a request to the default backend, ignoring the route table.
    ///
    /// An alias used by the listener, where "default" is the meaningful word.
    /// Returns `NoBackend` for a static-only configuration, which is the one case
    /// where a request can arrive with nowhere to go.
    pub fn dispatch_to_default(&self, request: Request) -> Result<Response> {
        self.dispatch_to(&self.default, request)
    }

    /// The named backend, or the error that says which kind of miss this is.
    ///
    /// Two different failures share this lookup, and which one it is decides the status a client
    /// reads. No backends at all is the static-only deployment: the configuration has no dispatch
    /// target and never will, so it is a 500 and the CLI has already warned about it. A name that
    /// does not resolve in a deployment that *has* backends is the pool being momentarily exhausted,
    /// which is a transient 503.
    fn backend_named(&self, name: &str) -> Result<&Backend> {
        self.backends.get(name).ok_or_else(|| {
            if self.backends.is_empty() {
                ServerError::NoBackend
            } else {
                ServerError::NoWorker {
                    backend: name.to_string(),
                }
            }
        })
    }
}
