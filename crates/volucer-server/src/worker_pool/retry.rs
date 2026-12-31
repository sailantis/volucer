use super::*;

/// A failed attempt at one request, and whether it may be made again.
#[derive(Debug)]
pub(super) struct AttemptError {
    /// Why the attempt failed.
    pub(super) source: WorkerError,
    /// Whether the request may be sent to the backend again.
    pub(super) retryable: bool,
}

/// The same decision, at the boundary of one whole backend call.
///
/// Carried out of `attempt` so `request` can act on it without recomputing the
/// stage-and-verb rule, and so that a retry decision is made exactly once, in
/// `invoke`, where the failing exchange actually happened.
#[derive(Debug)]
pub(super) struct FailedAttempt {
    /// The backend-level failure, reported if the retry is not made or also fails.
    pub(super) source: ServerError,
    /// Whether the request may be sent to the backend again.
    pub(super) retryable: bool,
}

/// Whether a failed request may be sent to the backend again.
///
/// Two conditions, and both are needed. The stage decides what the failure proves
/// about whether the application ran; the verb decides whether running it twice
/// would matter. Neither alone is enough, and using the stage alone is the bug that
/// makes an application execute a `POST` twice.
pub(super) fn may_retry(stage: RequestStage, request: &Request) -> bool {
    // A WebSocket event is delivered once. A handler that ran and died has already seen it, and no
    // stage can distinguish that from a send that never left — so a replay would deliver the same
    // chat message twice.
    if request.websocket.is_some() {
        return false;
    }
    match stage {
        // The bytes never left, so there is nothing to run twice.
        RequestStage::Sending => true,
        // The request was delivered. A replay is a second execution, which is only
        // acceptable for a method that means the same thing twice.
        RequestStage::Reading => is_idempotent(request),
    }
}

/// Whether replaying this request cannot cause a second write.
///
/// HTTP defines which methods are idempotent, and that is the criterion a pool
/// retry needs. `GET`, `HEAD`, `OPTIONS` and `TRACE` are safe by definition; `PUT`
/// and `DELETE` are idempotent by definition. `POST` and `PATCH` are neither, so a
/// retried one is a second write — and the pool deliberately does not make that
/// decision for an application.
///
/// The check reads the method from the CGI parameters, which is the same place
/// `request_header` reads it, so a retry cannot disagree with the frame that was
/// sent. An absent or unrecognised method is treated as not idempotent: the safe
/// answer is to report the failure rather than to guess.
pub(super) fn is_idempotent(request: &Request) -> bool {
    matches!(
        text_param(&request.params, "REQUEST_METHOD").as_deref(),
        Some("GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_request() -> Request {
        Request {
            params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
            websocket: Some(volucer_fcgi::WebSocketEvent {
                connection: 1,
                kind: volucer_fcgi::WebSocketEvent::MESSAGE,
                binary: false,
            }),
            ..Request::default()
        }
    }

    #[test]
    fn a_websocket_event_is_never_replayed() {
        // The client sent it once. A handler that ran and failed has already seen it, so a replay
        // would deliver the same message twice — the `GET` verb must not make it look idempotent.
        let request = event_request();
        assert!(!may_retry(RequestStage::Sending, &request));
        assert!(!may_retry(RequestStage::Reading, &request));
        assert!(
            may_retry(RequestStage::Sending, &Request::default()),
            "an ordinary request that never left is still retried"
        );
    }
}
