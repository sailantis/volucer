//! A response body relayed from a FastCGI backend while it is still being produced.
//!
//! # Why this is here rather than in `volucer-server`
//!
//! `volucer-server` owns the reader — a blocking FastCGI client on a leased slot — and hands over a
//! channel. This side owns what `hyper` needs, which is a `Body` implementation: `poll_frame`,
//! `size_hint` and a way to say "this ended early". Those are `hyper`'s types, and `volucer-server`
//! has no business depending on the server half of `hyper` to provide them.
//!
//! # The three things this has to get right
//!
//! 1. **No declared length.** A relayed response cannot know its `Content-Length`, which is the whole
//!    reason it is relayed: the size_hint is `None` and `hyper` frames it as chunked. That is also
//!    why a relayed response is never compressed — see `relay::Relayed`.
//! 2. **A truncation is an error, not an end.** If the backend stopped before `END_REQUEST`, the body
//!    must end with an error so the connection is torn down without a terminating chunk. Ending
//!    cleanly would tell the client it had received the whole thing, which is the one outcome a
//!    relayed response must never produce.
//! 3. **A client that goes away frees the backend.** Dropping this body drops the receiver, which
//!    makes the reader's next `blocking_send` fail — so the reader stops, drains to `END_REQUEST` if
//!    it can, and the slot is usable again.
//!
//! (2) and (3) are why the body holds `finished` rather than inferring completion from the channel:
//! a channel that closes looks identical whether the backend finished or the reader thread panicked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};

use crate::listener::ResponseBody;

/// A response body arriving over a bounded channel from a thread reading the backend.
pub struct RelayBody {
    chunks: volucer_server::relay::Chunks,
    /// Set by the reader thread once `END_REQUEST` has been seen.
    finished: Arc<AtomicBool>,
    /// Set once the body has reported an error, so it is reported exactly once.
    failed: bool,
}

impl RelayBody {
    /// Wrap the channel a backend's reader thread feeds.
    pub fn new(chunks: volucer_server::relay::Chunks, finished: Arc<AtomicBool>) -> Self {
        RelayBody {
            chunks,
            finished,
            failed: false,
        }
    }

    /// Box it as the response body type.
    pub fn boxed(self) -> ResponseBody {
        http_body_util::BodyExt::boxed_unsync(self)
    }
}

/// A relayed gRPC response body: the application's frames, then one trailer section.
///
/// The chunks are passed through untouched (the application owns gRPC's length-delimited framing);
/// the trailers come from the application's `grpc-status`/`grpc-message` response headers and are
/// emitted only when the relayed body ended cleanly. A truncated stream ends with the inner error,
/// so no success status is appended to an incomplete reply.
pub struct GrpcStreamBody {
    inner: RelayBody,
    trailers: Option<hyper::HeaderMap>,
    done: bool,
}

impl GrpcStreamBody {
    /// Wrap a relayed body and the trailers to emit once it ends.
    pub fn new(
        chunks: volucer_server::relay::Chunks,
        finished: Arc<AtomicBool>,
        trailers: hyper::HeaderMap,
    ) -> Self {
        GrpcStreamBody {
            inner: RelayBody::new(chunks, finished),
            trailers: Some(trailers),
            done: false,
        }
    }

    /// Box it as the response body type.
    pub fn boxed(self) -> ResponseBody {
        http_body_util::BodyExt::boxed_unsync(self)
    }
}

impl Body for GrpcStreamBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if self.done {
            return Poll::Ready(None);
        }
        match std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(err))) => {
                self.done = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.done = true;
                match self.trailers.take() {
                    Some(trailers) => Poll::Ready(Some(Ok(Frame::trailers(trailers)))),
                    None => Poll::Ready(None),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        if self.done {
            SizeHint::with_exact(0)
        } else {
            // Unknown, like `RelayBody`: HTTP/1.1 needs chunked framing to write trailers.
            SizeHint::default()
        }
    }
}

/// The error a truncated relayed response ends with.
///
/// A sentence rather than a code, because the only thing a reader of it can learn is which of the two
/// truncations happened — and both are the same answer to a client, which is "the connection is
/// closing because what you have is not the whole response".
fn truncated() -> std::io::Error {
    std::io::Error::other("the backend stopped before completing the streamed response")
}

impl Body for RelayBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if self.failed {
            return Poll::Ready(None);
        }
        match self.chunks.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => {
                // The sender is gone: either the reader finished the response or it gave up on it.
                // Only the flag distinguishes the two, and reporting a giveaway as a clean end is
                // how a truncated download reaches a client with a 200.
                if self.finished.load(Ordering::Acquire) {
                    Poll::Ready(None)
                } else {
                    self.failed = true;
                    Poll::Ready(Some(Err(truncated())))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.failed
    }

    fn size_hint(&self) -> SizeHint {
        // **Deliberately unknown.** A relayed response has no length to declare — that is the
        // property that put it on this path — so `hyper` frames it as chunked. Reporting an exact
        // length here would be a length the response has already contradicted.
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    fn trailers() -> hyper::HeaderMap {
        let mut map = hyper::HeaderMap::new();
        map.insert("grpc-status", hyper::header::HeaderValue::from_static("0"));
        map
    }

    #[tokio::test]
    async fn a_streamed_grpc_body_forwards_chunks_and_appends_trailers() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender.send(Bytes::from_static(b"one")).await.expect("send");
        sender.send(Bytes::from_static(b"two")).await.expect("send");
        drop(sender);
        let finished = Arc::new(AtomicBool::new(true));
        let mut body = GrpcStreamBody::new(receiver, Arc::clone(&finished), trailers());

        let mut data = Vec::new();
        let mut seen_trailers = None;
        while let Some(frame) = body.frame().await {
            let frame = frame.expect("no error");
            match frame.into_data() {
                Ok(bytes) => data.extend_from_slice(&bytes),
                Err(frame) => {
                    seen_trailers = Some(frame.into_trailers().expect("trailers"));
                }
            }
        }
        assert_eq!(data, b"onetwo");
        assert_eq!(
            seen_trailers
                .expect("a trailer section")
                .get("grpc-status")
                .and_then(|value| value.to_str().ok()),
            Some("0")
        );
    }

    #[tokio::test]
    async fn a_truncated_grpc_stream_ends_with_an_error_and_no_trailers() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        drop(sender);
        let finished = Arc::new(AtomicBool::new(false));
        let mut body = GrpcStreamBody::new(receiver, finished, trailers());

        let frame = body.frame().await.expect("a frame");
        assert!(frame.is_err(), "truncation must surface as an error");
        assert!(body.frame().await.is_none(), "and not as a trailer section");
    }
}
