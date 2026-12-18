use super::*;

/// A request with no body must not open a pump, even when the backend can stream.
///
/// This is the regression that cost the `attach` arm its throughput: every request starts as a
/// streamed payload, so asking only "can this backend stream" opened a pump for `GET /` and
/// pushed a bodyless request onto the blocking path. The pool then grew a thread per concurrent
/// request — 20 threads idle against 132 at c=100 — because the hop is `spawn_blocking`.
///
/// `Full<Bytes>` is what a test can build; it reports `is_end_stream()` for an empty body, which
/// is the same answer `Incoming` gives for a request that sent none. That equivalence is the
/// assumption this test rests on, and it is the reason the production call site passes the real
/// `Incoming` rather than re-deriving the answer from headers.
#[test]
fn an_empty_body_is_never_pumped_even_when_the_backend_can_stream() {
    let empty = Full::new(Bytes::new());
    assert!(
        !pumps_this_body(&empty, true),
        "a body that has already ended cannot be streamed, so a backend's streaming \
             capability must not turn `GET /` into a pumped request"
    );
}

/// A request that does have a body must still be pumped — the fix must not trade the regression
/// for buffering every upload in heap.
///
/// `Full` over non-empty bytes reports `!is_end_stream()` on the first call, which is the shape
/// an upload has before its frames are read.
#[test]
fn a_body_that_is_still_arriving_is_pumped_when_the_backend_can_stream() {
    let upload = Full::new(Bytes::from_static(b"0123456789"));
    assert!(
        pumps_this_body(&upload, true),
        "a backend that advertised streaming must still be handed an upload as it arrives"
    );
}

/// And a backend that cannot stream never gets a pump, whatever the body looks like.
///
/// The capability half of the predicate: `spawn_cgi` and `external` cannot accept a body of
/// unknown length, so they keep the buffered path exactly as before.
#[test]
fn a_backend_that_cannot_stream_is_never_pumped() {
    let upload = Full::new(Bytes::from_static(b"0123456789"));
    assert!(
        !pumps_this_body(&upload, false),
        "a CGI backend needs CONTENT_LENGTH before it reads STDIN, so it must never be \
             handed a streamed body"
    );
}

/// A body the transport already read is passed on, and counted against the same limit.
///
/// The buffered arm exists for HTTP/3, which cannot hand over a stream. The risk it carries is
/// that the limit is skipped because "the transport already capped it" — so this asserts the
/// cap is applied here, by this function, whatever the caller did.
#[tokio::test]
async fn a_buffered_body_is_returned_whole_and_refused_over_the_limit() {
    let body = read_body(Payload::Buffered(Bytes::from_static(b"name=value")), 32)
        .await
        .expect("a body under the limit");
    assert_eq!(body, b"name=value");

    let err = read_body(Payload::Buffered(Bytes::from_static(b"0123456789")), 9)
        .await
        .expect_err("one byte over the limit");
    assert_eq!(err.status(), 413);
}

/// The boundary is inclusive, and it is asserted rather than assumed: a limit that refused a
/// body of exactly `max_body_bytes` would break every upload sized to the documented maximum.
#[tokio::test]
async fn a_buffered_body_of_exactly_the_limit_is_accepted() {
    let body = read_body(Payload::Buffered(Bytes::from_static(b"0123456789")), 10)
        .await
        .expect("a body of exactly the limit");
    assert_eq!(body.len(), 10);
}

/// The streamed arm's counting loop, driven with a body a test can build.
///
/// `read_body` cannot be reached with a real `Incoming` outside a connection, so the loop is
/// exercised through `drain` — the same code, given a body that yields frames on demand. Two
/// frames rather than one, because the bug this guards against is a limit checked per-frame
/// instead of cumulatively, which a single frame cannot tell apart from a correct check.
#[tokio::test]
async fn a_streamed_body_is_refused_when_the_frames_exceed_the_limit_together() {
    let body = Full::new(Bytes::from_static(b"12345"));
    assert_eq!(drain(body, 5).await.expect("exactly the limit"), b"12345");

    let body = Frames(vec![b"123".as_slice().into(), b"456".as_slice().into()]);
    let err = drain(body, 5)
        .await
        .expect_err("six bytes over a limit of five");
    assert_eq!(err.status(), 413);
}

/// A body made of the frames it was given, for the tests above.
///
/// Written here rather than taken from `http-body-util` because the only thing needed is "yield
/// these data frames in order", and a dependency added for three lines of test scaffolding is a
/// dependency in every future audit.
struct Frames(Vec<Bytes>);

impl Body for Frames {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        std::task::Poll::Ready(if this.0.is_empty() {
            None
        } else {
            let data = this.0.remove(0);
            Some(Ok(hyper::body::Frame::data(data)))
        })
    }
}
