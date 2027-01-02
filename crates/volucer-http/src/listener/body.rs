use super::*;

/// The body type every response uses.
///
/// A backend answer is a `Vec` that is already in memory, while a static file is
/// a stream, so the two have to meet somewhere. Boxing is that meeting point: one
/// allocation per response, against a static file that would otherwise have to be
/// buffered whole to be expressible.
///
/// **`Unsync`, and that is the whole point of the name.** The upstream path's body is
/// `hyper::body::Incoming`, which wraps `h2::RecvStream` and is therefore `Send` but **not**
/// `Sync`; `BoxBody` requires both, so an origin's response could not be expressed in it at
/// all. `hyper`'s server is what makes the looser bound the right one rather than a
/// compromise: it accepts any `B: Body + 'static` with no `Send` or `Sync`, and every
/// existing producer here — a few bytes, a `FileBody` — is `Send` regardless. So this is
/// one word, and the alternative would be two response types for no gain.
pub type ResponseBody = UnsyncBoxBody<Bytes, std::io::Error>;

/// A body made of bytes that are already in memory.
pub fn body_of(bytes: Bytes) -> ResponseBody {
    Full::new(bytes)
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed_unsync()
}

/// The same response with its body dropped and its head untouched.
///
/// What a `HEAD` answer needs, and the reason it is a helper rather than three lines at the call site is that the
/// subtlety is easy to get wrong: the head must survive *verbatim*, `Content-Length` included, because RFC 9110
/// §9.3.2 makes the `HEAD` response the `GET` response's header section. Only the bytes go.
///
/// **Not `mem::take` on the parts**, because a response can carry an extension this must preserve — an `OnUpgrade`
/// that a granted `CONNECT` left for [`serve_connection`] to await — and rebuilding the response from a builder
/// drops it.
pub(super) fn discard_body(response: Response<ResponseBody>) -> Response<ResponseBody> {
    let (parts, _) = response.into_parts();
    // `from_parts` moves the head, extensions included, so there is nothing left to copy back.
    Response::from_parts(parts, body_of(Bytes::new()))
}

/// A request body, in whichever shape the transport that accepted it delivered it.
///
/// Two shapes, because two transports deliver it in two shapes. `hyper` hands over an
/// [`Incoming`] stream, which must stay a stream for the upstream path to forward it without
/// holding it. The HTTP/3 front-end has already drained its body into memory by the time it can
/// build a request — a QUIC request stream is a thing the application reads, not a
/// `hyper` body — so what it has is bytes.
///
/// **One enum rather than a type parameter on every function below.** [`handle`], [`prepare`],
/// [`upstream`] and [`read_body`] are each entered once per request from either transport, so a
/// `B: Body` parameter would monomorphise the whole request path twice to express a difference
/// that is one match arm in [`read_body`] and one in [`Payload::into_upstream`]. It also keeps
/// the `spawn_blocking` closure from capturing a second type parameter it cannot name.
pub enum Payload {
    /// A body still on the wire, forwarded without being buffered.
    Streamed(Incoming),
    /// A body the transport has already read.
    Buffered(Bytes),
}

impl Payload {
    /// The body as the type the upstream dispatcher accepts.
    ///
    /// `UpstreamBody` and [`ResponseBody`] are the same type spelled twice — an
    /// `UnsyncBoxBody<Bytes, io::Error>` — which is why the buffered arm needs no conversion
    /// beyond [`body_of`]'s boxing. The streamed arm is wrapped in [`TimedBody`] so a client that
    /// stops sending mid-body does not hold the upstream connection indefinitely: `timeout` is
    /// `[server] body_read_timeout`, the same gap limit the CGI and worker paths apply.
    pub(super) fn into_upstream(self, timeout: Duration) -> volucer_upstream::UpstreamBody {
        match self {
            Payload::Streamed(body) => TimedBody::new(body, timeout).boxed_unsync(),
            Payload::Buffered(bytes) => body_of(bytes),
        }
    }
}

/// A request body forwarded to an upstream, with a maximum gap between frames.
///
/// `hyper`'s [`Incoming`] has no read timeout of its own — once it is handed to an upstream client
/// the client polls it for as long as the client is willing to wait. This wrapper arms a sleep
/// whenever the inner body is `Pending` and clears it on every frame, so the timeout bounds the
/// **gap** between chunks rather than the whole upload: a slow but steady client is never cut off,
/// and a client that stops mid-body fails the request body with `TimedOut`.
///
/// Generic over the inner body so the gap behaviour can be driven from a unit test with a body it
/// can construct; production only ever hands it an [`Incoming`].
pub(super) struct TimedBody<B> {
    inner: B,
    timeout: Duration,
    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl<B> TimedBody<B> {
    pub(super) fn new(inner: B, timeout: Duration) -> Self {
        TimedBody {
            inner,
            timeout,
            sleep: None,
        }
    }
}

impl<B> Body for TimedBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                this.sleep = None;
                std::task::Poll::Ready(Some(Ok(frame)))
            }
            std::task::Poll::Ready(Some(Err(err))) => {
                this.sleep = None;
                std::task::Poll::Ready(Some(Err(std::io::Error::other(err))))
            }
            std::task::Poll::Ready(None) => {
                this.sleep = None;
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => {
                let timeout = this.timeout;
                let sleep = this
                    .sleep
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
                match std::future::Future::poll(sleep.as_mut(), cx) {
                    std::task::Poll::Pending => std::task::Poll::Pending,
                    std::task::Poll::Ready(()) => {
                        this.sleep = None;
                        std::task::Poll::Ready(Some(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("the request body made no progress for {timeout:?}"),
                        ))))
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Read the request body, refusing anything over the limit.
///
/// Both shapes are checked against the same limit, and a `Buffered` body is checked rather than
/// trusted: the transport that buffered it applied its own cap, but a body that arrives here is
/// about to be handed to a backend with its length in `CONTENT_LENGTH`, and "somebody upstream
/// already checked" is the kind of invariant that is true until a second transport is added. The
/// check is a comparison, not a copy.
///
/// The frames of a `Streamed` body are counted as they arrive rather than checked afterwards, so
/// an oversized upload is refused without being buffered first.
///
/// `timeout` is the longest wait allowed between two frames; a client that stops sending is
/// answered `408 Request Timeout` rather than holding the request slot.
pub(super) async fn read_body(body: Payload, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
    match body {
        Payload::Streamed(body) => drain(body, limit, timeout).await,
        Payload::Buffered(bytes) => {
            if bytes.len() > limit {
                Err(HttpError::BodyTooLarge { limit })
            } else {
                Ok(bytes.to_vec())
            }
        }
    }
}

/// The length the *client* declared, for a request whose body is not in hand.
///
/// `None` when it declared none, which is what a `Transfer-Encoding: chunked` upload does. Returning
/// `None` rather than `0` is load-bearing: `build_params_for` omits `CONTENT_LENGTH` entirely for a
/// zero length, so a chunked upload gets no variable instead of a wrong one, and PHP's SDK — which
/// builds the same value from the bytes it actually receives — is not contradicted.
pub(super) fn declared_body_len(parts: &hyper::http::request::Parts) -> Option<u64> {
    parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse().ok())
}

/// How many request-body frames may be queued between the socket and a worker.///
/// Four of [`MAX_BODY_CHUNK`], so the queue holds at most 256 KiB — enough that a worker which is a
/// frame behind does not stall the read, small enough that the backpressure reaches the client while
/// it still matters. An unbounded queue would accept a whole upload into memory, which is the bug
/// this feature exists to remove.
const STREAM_BODY_FRAMES: usize = 4;

/// A request body being forwarded to a worker as the client produces it.
///
/// The join between the two halves of request-body streaming: an async pump on the runtime reads the
/// client's `Incoming` and pushes frames into a **bounded** `tokio::sync::mpsc` channel, and the
/// pool's exchange thread drains it with `blocking_recv`. Bounded is the whole feature — when the
/// worker falls behind, `send().await` parks the pump, the client's socket stops being polled, and
/// its own buffer fills. An unbounded channel would accept the whole upload into memory and
/// reproduce the bug this exists to remove.
pub(super) struct BodyPump {
    frames: tokio::sync::mpsc::Receiver<std::result::Result<Vec<u8>, volucer_worker::WorkerError>>,
}

impl BodyPump {
    /// Start reading `body`, refusing anything over `limit` in total and failing the body when no
    /// frame arrives for `timeout`.
    ///
    /// A stalled streamed upload is reported **in band** as a closed body rather than answered with
    /// a status: the request is already on its way to the backend, so there is no response head to
    /// turn into a `408`. The worker sees the body fail, the exchange ends, and the connection is
    /// closed because the client's body was never drained.
    pub(super) fn start(body: Incoming, limit: usize, timeout: Duration) -> Self {
        let (sender, frames) = tokio::sync::mpsc::channel(STREAM_BODY_FRAMES);
        tokio::spawn(async move {
            let mut body = body;
            let mut total = 0usize;
            loop {
                let frame = match tokio::time::timeout(timeout, body.frame()).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(_elapsed) => {
                        let _ = sender
                            .send(Err(volucer_worker::WorkerError::Closed(format!(
                                "reading the request body: no data for {timeout:?}"
                            ))))
                            .await;
                        return;
                    }
                };
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        // The failure travels **in band** rather than being swallowed by a dropped
                        // sender: a dropped sender and a finished body are both `None`, and a worker
                        // told the body ended when it was truncated would answer it as complete.
                        let _ = sender
                            .send(Err(volucer_worker::WorkerError::Closed(format!(
                                "reading the request body: {err}"
                            ))))
                            .await;
                        return;
                    }
                };
                let Some(data) = frame.data_ref() else {
                    continue;
                };
                total = total.saturating_add(data.len());
                if total > limit {
                    // Its own variant, so the front-end can answer `413` rather than the `502` a
                    // protocol failure produces. The client is the one who can act on this.
                    let _ = sender
                        .send(Err(volucer_worker::WorkerError::BodyTooLarge { limit }))
                        .await;
                    return;
                }
                // Parks while the worker is behind. That is the backpressure.
                if sender.send(Ok(data.to_vec())).await.is_err() {
                    // The pool gave up on this request. Nothing more can be delivered, and the slot
                    // is being killed, so stop reading rather than drain a body nobody wants.
                    return;
                }
            }
            // Dropping the sender is the "body ended" signal, and every exit above does it too.
        });
        BodyPump { frames }
    }

    /// The pull closure the exchange thread drives.
    ///
    /// # Why this waits with `futures` rather than `blocking_recv`
    ///
    /// The pull half of request-body streaming is deliberately synchronous — one thread per upload,
    /// and blocking on it *is* the backpressure. `Receiver::blocking_recv` looks like exactly that,
    /// but it panics unless it is given a **fresh** blocking region, and this closure cannot always
    /// have one:
    ///
    /// - On an exchange thread (`pipe` workers) there is no runtime at all, so it works.
    /// - On an **awaited** worker's connection — every `attach` slot, and now a spawned `socket`
    ///   worker too — the pool bridges to it with `block_in_place` + `Handle::block_on`, and the
    ///   second of those already holds the blocking region, so a nested one panics with "Cannot
    ///   block the current thread from within a runtime". That turned **every** request against
    ///   such a worker into a `502`, not only uploads: the pump is built for every request to a
    ///   worker that advertises `stream_request_body`.
    ///
    /// `futures::executor::block_on` has no such precondition. It parks the thread on a
    /// `ThreadNotify` waker instead of asking a runtime for a blocking region, so it is legal on a
    /// plain thread, inside `spawn_blocking`, and inside `Handle::block_on` alike. Parking is
    /// acceptable on all three because each is already a thread dedicated to this upload: an
    /// exchange thread, or a runtime thread that `block_in_place` has replaced.
    ///
    /// The backpressure is unchanged — the channel is bounded, so a slow worker parks the pump task
    /// in `send().await` and the client's socket stops being polled.
    pub(super) fn into_closure(
        mut self,
    ) -> Box<dyn FnMut() -> std::result::Result<Option<Vec<u8>>, volucer_worker::WorkerError> + Send>
    {
        Box::new(
            move || match futures::executor::block_on(self.frames.recv()) {
                Some(Ok(bytes)) => Ok(Some(bytes)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            },
        )
    }
}

/// The counting half of [`read_body`], over any `hyper` body.
///
/// Separate from `read_body` so the frame loop can be driven from a test with a `Full<Bytes>`
/// rather than needing a live connection to produce an [`Incoming`]: an upload limit that only
/// a socket can exercise is a limit whose off-by-one nobody checks.
pub(super) async fn drain<B>(body: B, limit: usize, timeout: Duration) -> Result<Vec<u8>>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut body = body;
    let mut out: Vec<u8> = Vec::new();
    // Arm the gap timer only while the body is actually pending: an already-complete body
    // (the common GET/HEAD case) resolves on the first poll without a timer per request.
    let mut sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        let next = std::future::poll_fn(|cx| match std::pin::Pin::new(&mut body).poll_frame(cx) {
            std::task::Poll::Ready(frame) => {
                sleep = None;
                std::task::Poll::Ready(Ok::<_, ()>(frame))
            }
            std::task::Poll::Pending => {
                let timeout = timeout;
                let wait = sleep.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
                match std::future::Future::poll(wait.as_mut(), cx) {
                    std::task::Poll::Ready(()) => std::task::Poll::Ready(Err(())),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            }
        })
        .await
        .map_err(|()| {
            HttpError::RequestTimeout(format!("the request body made no progress for {timeout:?}"))
        })?;
        let Some(frame) = next else {
            break;
        };
        let frame = frame
            .map_err(|err| HttpError::BadRequest(format!("reading the request body: {err}")))?;
        if let Some(data) = frame.data_ref() {
            if out.len().saturating_add(data.len()) > limit {
                return Err(HttpError::BodyTooLarge { limit });
            }
            out.extend_from_slice(data);
        }
    }

    Ok(out)
}

/// Whether this request's body should be pumped rather than read.
///
/// Two independent questions, and conflating them was a measured regression:
///
/// - **Can** this backend take a body of unknown length? That is
///   [`Dispatcher::streams_request_bodies`], a property of the pool, not of this request.
/// - **Does** this request have a body still to arrive? Every request starts as a streamed payload
///   because the HTTP transport has no other body type, so `GET /` is streamed too — with a body
///   that has already ended.
///
/// A body that has ended cannot be streamed, and opening a pump for it forced the blocking path for
/// an otherwise bodyless request. Kept as a named predicate rather than a match guard so the rule is
/// testable against `Full<Bytes>`, which is the only body a test can construct — [`Incoming`] needs a
/// live connection.
pub(super) fn pumps_this_body<B: Body>(body: &B, can_stream: bool) -> bool {
    can_stream && !body.is_end_stream()
}
