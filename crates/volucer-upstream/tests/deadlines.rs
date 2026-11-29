//! The two upstream deadlines, and what each one is allowed to end.
//!
//! Both are driven against a real socket in this process, because the failure each one prevents is a
//! *timing* failure: an origin that accepts a connection and says nothing, and an origin that starts
//! a body and stops. A unit test over a synthetic `Body` can prove the idle timer fires; it cannot
//! prove it does not fire on a body that is merely slow, which is the half that would break
//! server-sent events.

use std::future::Future;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Body, Frame};
use volucer_upstream::{with_idle_timeout, Origin, UpstreamBody, UpstreamClient, UpstreamRequest};

/// An origin that accepts one connection and then never answers.
///
/// The connection is **held** rather than closed: closing it would look like a network failure and
/// the point is that the origin is listening and silent, which is the shape a wedged application
/// server actually has.
struct SilentOrigin {
    address: std::net::SocketAddr,
}

impl SilentOrigin {
    fn start() -> SilentOrigin {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("a local address");
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            // Read the head so the connection is genuinely a completed request, then hold it open
            // until the test process exits. Nothing is ever written.
            let mut reader = BufReader::new(stream.try_clone().expect("a cloned handle"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            while let Ok(read) = reader.read_line(&mut line) {
                if read == 0 || line == "\r\n" {
                    break;
                }
                line.clear();
            }
            std::thread::sleep(Duration::from_secs(30));
            let _ = &stream;
        });
        SilentOrigin { address }
    }
}

fn client(address: std::net::SocketAddr) -> UpstreamClient<Empty<Bytes>> {
    let origin = Origin::parse(&format!("http://{address}")).expect("a loopback origin");
    UpstreamClient::new(origin, None).expect("a client")
}

fn request() -> UpstreamRequest<Empty<Bytes>> {
    volucer_upstream::prepare_request(
        hyper::HeaderMap::new(),
        hyper::Method::GET,
        "/".parse().expect("a path"),
        hyper::Version::HTTP_11,
        Empty::<Bytes>::new(),
        None,
        true,
        volucer_upstream::ForwardedFor::Append,
        &[],
    )
}

/// A body of `chunks` frames, each delivered after `gap`.
///
/// A stream body rather than a buffered one, because a body that is already complete would be
/// returned by the first `poll_frame` and never exercise a timer at all.
fn trickle(chunks: usize, gap: Duration) -> UpstreamBody {
    use futures_util_fn::ChunkStream;
    BodyExt::boxed_unsync(ChunkStream::new(chunks, gap))
}

/// The minimal `Stream` the fixture needs, written out rather than pulled from a new dependency.
mod futures_util_fn {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    pub struct ChunkStream {
        remaining: usize,
        gap: Duration,
        ready: Pin<Box<tokio::time::Sleep>>,
    }

    impl ChunkStream {
        pub fn new(remaining: usize, gap: Duration) -> Self {
            ChunkStream {
                remaining,
                gap,
                ready: Box::pin(tokio::time::sleep(gap)),
            }
        }
    }

    impl hyper::body::Body for ChunkStream {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
            let this = self.get_mut();
            if this.remaining == 0 {
                return Poll::Ready(None);
            }
            match this.ready.as_mut().poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(()) => {
                    this.remaining -= 1;
                    this.ready = Box::pin(tokio::time::sleep(this.gap));
                    Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"x")))))
                }
            }
        }
    }
}

#[tokio::test]
async fn a_request_reaches_a_silent_origin_only_until_the_dispatcher_gives_up() {
    // The client itself has no deadline: it is the reusable half, and a caller that wants to wait
    // for ever must be able to. What the *backend* promises is tested through the same shape the
    // dispatcher uses — `tokio::time::timeout` around `request`.
    let origin = SilentOrigin::start();
    let client = client(origin.address);

    let started = Instant::now();
    let answer = tokio::time::timeout(Duration::from_millis(150), client.request(request())).await;

    assert!(
        answer.is_err(),
        "an origin that accepted the connection and answered nothing must not complete the \
         request, and the fixture is broken if it did"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline must be what ended the wait, not the fixture's own sleep: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn an_idle_body_ends_with_an_error_rather_than_a_clean_truncation() {
    // One frame after a long gap, with a much shorter idle window: the first frame arrives, the
    // window expires, and what the client must *not* see is a clean end — that would tell it the
    // response was complete.
    let body = trickle(1, Duration::from_secs(30));
    let mut wrapped = with_idle_timeout(body, Duration::from_millis(50));

    let error = wrapped
        .frame()
        .await
        .expect("the wrapper must produce a frame")
        .expect_err("a stalled body must end with an error, not a frame");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::TimedOut,
        "the error must be the deadline, so the log names the right cause: {error}"
    );
}

#[tokio::test]
async fn a_body_that_keeps_sending_is_never_ended_by_its_idle_window() {
    // Five frames 20 ms apart against a 300 ms window: the total lifetime is well past the window,
    // so a *total* deadline would fail this and a per-gap one passes. That is the property that
    // keeps server-sent events and large downloads working.
    let body = trickle(5, Duration::from_millis(20));
    let mut wrapped = with_idle_timeout(body, Duration::from_millis(300));

    for index in 0..5 {
        let frame = wrapped
            .frame()
            .await
            .unwrap_or_else(|| panic!("frame {index} went missing"))
            .unwrap_or_else(|error| panic!("frame {index} was ended by the idle window: {error}"));
        assert!(frame.into_data().is_ok());
    }
    assert!(
        wrapped.frame().await.is_none(),
        "the wrapped body must still report its own end of stream"
    );
}

#[tokio::test]
async fn the_wrapper_preserves_a_declared_length() {
    // A response the origin measured must keep its `Content-Length`, or the front-end would switch
    // it to chunked for no reason other than that a timer was configured.
    let body: UpstreamBody = BodyExt::boxed_unsync(BodyExt::map_err(
        http_body_util::Full::new(Bytes::from_static(b"measured")),
        std::io::Error::other,
    ));
    let wrapped = with_idle_timeout(body, Duration::from_secs(1));
    assert_eq!(
        wrapped.size_hint().exact(),
        Some(8),
        "the wrapper changes when a body ends, never how long it is"
    );
}

#[test]
fn a_silent_origin_is_reachable_at_all() {
    // Guards the fixture rather than the feature: if the origin stopped accepting, the timeout test
    // above would pass for the wrong reason.
    let origin = SilentOrigin::start();
    let stream = std::net::TcpStream::connect(origin.address).expect("the fixture accepts");
    let mut writer = &stream;
    writer
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .expect("the fixture reads");
}
