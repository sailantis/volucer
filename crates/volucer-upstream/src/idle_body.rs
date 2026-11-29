//! A response body that gives up on an origin that stops sending.
//!
//! # Why this is separate from the request deadline
//!
//! The two bound different failures, and only one of them can have a fixed deadline.
//!
//! - **The request deadline** (the wait for a response head) answers "is this origin serving at
//!   all". It belongs to the whole exchange up to the first frame and is applied by the dispatcher,
//!   which knows the backend's policy.
//! - **This** answers "did this origin die mid-response". A body has no length to divide, so the
//!   only honest deadline is the gap between frames. Applying one to the body *as a whole* would
//!   kill a large download and a server-sent-events stream, both of which are legitimate and both of
//!   which take longer than any number an operator would name.
//!
//! That is the same distinction the FastCGI relayed path already makes — "the deadline is per
//! chunk, not per body" — reached here through `hyper`'s `Body` trait rather than a blocking read.
//!
//! # Why it is opt-in
//!
//! An idle SSE stream *is* a body with a long gap between frames, and it is intended. A default
//! deadline would therefore break the one thing an `upstream` backend exists to carry that the CGI
//! kinds cannot, so the operator names the number and the absence of the key means "never".
//!
//! # What the client sees when it expires
//!
//! An `io::Error` of kind `TimedOut`, which the HTTP front-end relays as a truncated body — never a
//! clean end. Ending cleanly would tell the client it had received the whole response, which is the
//! one outcome a stalled body must not produce; the same rule `volucer-http`'s `RelayBody` follows
//! for a FastCGI truncation.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use tokio::time::{sleep, Sleep};

use crate::client::UpstreamBody;

/// Wrap an origin's body so a gap longer than `idle` ends it with an error.
pub fn with_idle_timeout(body: UpstreamBody, idle: Duration) -> UpstreamBody {
    BodyExt::boxed_unsync(IdleTimeoutBody {
        inner: body,
        idle,
        // `None` until the first frame is asked for. A body that is never polled — a `HEAD`
        // response, or a request whose client disconnected — therefore starts no timer at all, and
        // costs one `Option` check rather than a `Sleep` that is armed and dropped.
        //
        // Boxed because `Sleep` is `!Unpin`: a pinned box is `Unpin` itself, which is what lets the
        // body be polled through `Pin<&mut Self>` without unsafe projection.
        deadline: None,
    })
}

/// See [`with_idle_timeout`].
struct IdleTimeoutBody {
    inner: UpstreamBody,
    idle: Duration,
    /// The timer for the frame currently being awaited, re-armed after each one.
    deadline: Option<Pin<Box<Sleep>>>,
}

impl Body for IdleTimeoutBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();

        // **A ready frame is taken even if the timer has already expired.** Polling the body first
        // and the timer second is what makes a frame that arrived within the window win the race:
        // the wakeup that set the timer off and the wakeup that delivered data are usually the
        // same one, and checking the clock first would fail a frame that was already in hand.
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(frame)) => {
                // Re-armed per frame: the deadline is a gap, not a budget.
                this.deadline = Some(Box::pin(sleep(this.idle)));
                return Poll::Ready(Some(frame));
            }
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => {}
        }

        let idle = this.idle;
        let deadline = this.deadline.get_or_insert_with(|| Box::pin(sleep(idle)));
        match deadline.as_mut().poll(cx) {
            Poll::Ready(()) => {
                // Dropped rather than re-armed: the body is finished, and a timer left behind would
                // keep a runtime entry alive until the response object was dropped.
                this.deadline = None;
                Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the origin stopped sending: no body frame arrived within \
                     `stream_idle_timeout_ms`",
                ))))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        // **Forwarded unchanged**, so a response the origin measured keeps its `Content-Length` and
        // the front-end does not have to switch it to chunked. This wrapper changes when a body
        // ends, never how long it is.
        self.inner.size_hint()
    }
}
