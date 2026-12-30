use std::time::Instant;

use crate::backend::{Backend, UpstreamBody};
use crate::error::{Result, ServerError};
use crate::origin_pool::PoolRequest;
use crate::upstream_pool::UpstreamTarget;

use super::Dispatcher;
impl Dispatcher {
    /// The client for a named upstream backend, and which side it points at.
    ///
    /// **`None` for the four CGI-and-worker-shaped kinds**, so a caller that asks for the wrong one
    /// cannot accidentally reach an origin.
    ///
    /// **Owned rather than borrowed, and that is the blue/green change.** A borrow of the dispatcher
    /// would pin the *target the request started with* for as long as the guard lived, which is right;
    /// but a borrow of a field inside a boxed struct cannot outlive an `.await` boundary the dispatch
    /// crosses, and the whole point of an `ArcSwap` target is that a request holds the one it loaded
    /// while a flip moves the next one. So this hands back the `Arc` a request already needs, and the
    /// cost is one refcount bump on a path that then does a syscall.
    pub fn upstream(&self, backend: &str) -> Option<UpstreamTarget> {
        match self.backends.get(backend) {
            Some(Backend::Upstream { slots, .. }) => slots.select(),
            _ => None,
        }
    }

    /// Send an HTTP request to a named upstream backend.
    ///
    /// The one place the two request paths meet, and the reason it is a method here rather than in
    /// the front-end: choosing the backend, knowing whether it is an upstream, and holding the
    /// client are all the dispatcher's business, so the listener has exactly one call to make for
    /// either path.
    ///
    /// # The deadline is applied here, not in the client
    ///
    /// `volucer_upstream::UpstreamClient::request` stays free of deadlines on purpose: it is the
    /// reusable half, and a caller that wants to wait for ever — a test fixture, a tool that reads a
    /// deliberately slow origin — must be able to. What a *backend* promises is the deployment's
    /// policy, and the backend's own `request_timeout` is where that policy lives.
    ///
    /// Two deadlines, and they bound different things:
    ///
    /// - **The head.** `request_timeout` covers "dial, send, and get a status line back". That is
    ///   the failure an origin cannot recover from on its own: a wedged Next.js process accepts the
    ///   connection and never answers, and without this the connection, the pooled slot and the
    ///   client's patience are held indefinitely.
    /// - **The body.** `stream_idle_timeout` covers the gap *between* frames after the head has
    ///   arrived. It is opt-in because an idle server-sent-events stream is indistinguishable from a
    ///   stalled one, and choosing for the operator would break the feature the origin backend
    ///   exists to serve.
    ///
    /// A timeout surfaces as [`UpstreamError::Timeout`], which
    /// [`ServerError::is_timeout`](crate::ServerError::is_timeout) already maps to `504` — the same
    /// answer a `worker` or `external` deadline produces, so an operator sees one shape whatever the
    /// backend kind.
    pub async fn dispatch_upstream(
        &self,
        backend: &str,
        request: volucer_upstream::UpstreamRequest<UpstreamBody>,
    ) -> Result<volucer_upstream::UpstreamResponse> {
        let Some(target) = self.upstream(backend) else {
            // Reached only if a caller asked for the wrong kind, or if every member of an origin
            // pool is ejected and no half-open trial is currently allowed. The three cases get
            // three different answers; a pool with no member left is a 502, not the 500 a wrong
            // backend kind is.
            return Err(match self.backends.get(backend) {
                Some(Backend::Upstream { .. }) => ServerError::Upstream {
                    backend: backend.to_string(),
                    source: volucer_upstream::UpstreamError::Unreachable(
                        "every origin in this backend's pool is ejected".to_string(),
                    ),
                },
                Some(_) => ServerError::WrongProtocol {
                    backend: backend.to_string(),
                },
                None => ServerError::NoWorker {
                    backend: backend.to_string(),
                },
            });
        };
        let client = &target.client;
        let (request_timeout, stream_idle_timeout) = match self.backends.get(backend) {
            Some(Backend::Upstream {
                request_timeout,
                stream_idle_timeout,
                ..
            }) => (*request_timeout, *stream_idle_timeout),
            // `upstream()` above already proved this is an `Upstream`, and a second lookup rather
            // than a wider return type keeps `upstream()`'s borrow of the client free of the two
            // deadlines — which are `Copy` and could not be borrowed alongside it anyway.
            _ => (None, None),
        };

        let result = match request_timeout {
            Some(deadline) => match tokio::time::timeout(deadline, client.request(request)).await {
                Ok(result) => result,
                // The origin accepted the connection and then said nothing. Reported as the
                // timeout it is rather than as an unreachable origin, so the client gets a 504 and
                // the log says which deadline expired.
                Err(_elapsed) => Err(volucer_upstream::UpstreamError::Timeout),
            },
            None => client.request(request).await,
        };

        // **The pool health outcome is recorded here, where both the selected member and the
        // result are in hand.** A response head counts as a failure when it is a 5xx and a success
        // otherwise; a transport error counts only when it is the origin or the network (an
        // unreachable origin, a timeout or an I/O failure), not when this server could not build
        // the request. The 5xx answer is still returned to this client — the origin answered, and
        // the client is entitled to see what it said.
        let answer = match result {
            Ok(answer) => {
                if let Some(pool) = target.pool() {
                    let now = Instant::now();
                    if answer.status.is_server_error() {
                        record_pool_failure(pool, now);
                    } else if pool.record_success() {
                        tracing::info!(
                            backend,
                            target = %target.label(),
                            "upstream origin rejoined the pool after a successful request"
                        );
                    }
                }
                answer
            }
            Err(source) => {
                if let Some(pool) = target.pool() {
                    if source.is_unreachable() {
                        record_pool_failure(pool, Instant::now());
                    }
                }
                tracing::debug!(
                    backend,
                    target = %target.label(),
                    %source,
                    "the upstream request failed"
                );
                return Err(ServerError::Upstream {
                    backend: backend.to_string(),
                    source,
                });
            }
        };

        Ok(match stream_idle_timeout {
            Some(idle) => volucer_upstream::UpstreamResponse {
                status: answer.status,
                headers: answer.headers,
                // **Carried, not dropped.** A `101`'s `OnUpgrade` lives here, and the idle timeout
                // must not be the reason a protocol switch loses it. The timeout does not apply to
                // an upgraded connection anyway — there is no response body left to idle on.
                extensions: answer.extensions,
                version: answer.version,
                body: volucer_upstream::with_idle_timeout(answer.body, idle),
            },
            None => answer,
        })
    }
}

/// Record one pool member's failed request, logging the ejection when this failure crossed the
/// threshold (or re-ejected a member whose half-open trial failed).
fn record_pool_failure(pool: &PoolRequest, now: Instant) {
    if let Some(failures) = pool.record_failure(now) {
        tracing::warn!(
            origin = %pool.origin(),
            failures,
            threshold = pool.failure_threshold(),
            cooldown_ms = pool.cooldown().as_millis(),
            "upstream origin ejected from the pool"
        );
    }
}
