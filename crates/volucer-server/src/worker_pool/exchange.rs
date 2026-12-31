//! One worker's channel and the thread that owns it, for the worker's whole life:
//! a request is posted to the thread and the answer comes back on a channel, so a
//! read with no portable timeout still has one. This is the fix for the
//! per-request thread cost; see [`ChannelExchange`].

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;
use volucer_worker::codec::RequestStage;
use volucer_worker::codec::WorkerResponse;
use volucer_worker::{Ack, BoundedChannel, JobHeader, MessageType, WorkerError};

/// How often [`ChannelExchange::round_trip_streaming`] re-checks whether a body has finished.
///
/// Short enough that the switch to the worker's own deadline is imperceptible, long enough that a
/// long upload does not spin. It is a *poll* rather than a notification because the one thing being
/// watched for is written by the exchange thread and read by this one, and a second channel for a
/// single boolean would be more machinery than the fact deserves.
const BODY_TICK: Duration = Duration::from_millis(50);

/// Both directions of one worker's pipes, buffered.
///
/// Buffered because every frame is written as a header and then a payload and read the same
/// way: over an unbuffered `ChildStdin`/`ChildStdout` each of those calls is its own syscall,
/// and each read its own wakeup of the exchange thread. See [`BoundedChannel`].
pub(super) type Channel = BoundedChannel;

/// What the exchange thread is asked to do, and what the caller is told.
///
/// `WorkerChannel::request` and `send_frame` answer one exchange each, so the
/// `request_id` that matches a response lives inside the channel and the caller
/// only has to say which call it made. Both answer `None` for a response, because
/// the only exchange that produces one is [`Exchange::Request`] — the handshake is
/// already done by the time this thread starts.
/// When the current streamed response last produced a chunk, so a watchdog can tell a slow body
/// from a stalled worker. Shared between the exchange thread that pumps the body and the pool.
#[derive(Debug)]
pub(super) struct StreamActivity {
    started: std::time::Instant,
    last_micros: std::sync::atomic::AtomicU64,
    finished: std::sync::atomic::AtomicBool,
}

impl StreamActivity {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(StreamActivity {
            started: std::time::Instant::now(),
            last_micros: std::sync::atomic::AtomicU64::new(0),
            finished: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub(super) fn touch(&self) {
        self.last_micros.store(
            self.started.elapsed().as_micros() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(super) fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether no chunk has arrived for at least `timeout`.
    pub(super) fn stalled_for(&self, timeout: std::time::Duration) -> bool {
        if self.is_finished() {
            return false;
        }
        let now = self.started.elapsed().as_micros() as u64;
        let last = self.last_micros.load(std::sync::atomic::Ordering::Relaxed);
        std::time::Duration::from_micros(now.saturating_sub(last)) >= timeout
    }
}

pub(super) enum Exchange {
    /// Send one request and collect its whole response.
    ///
    /// The head arrives **already encoded**. The pool's translation borrows the CGI environment —
    /// that is what `borrowed_request` is for — and a borrow cannot travel to this thread, because
    /// on a timeout the thread outlives the call that made it. So the pool serializes the head and
    /// sends the bytes, and the worker cannot tell which side of the boundary encoded them.
    Request { head: Vec<u8>, body: Vec<u8> },
    /// Send one request whose body is still arriving, forwarding frames as they come.
    ///
    /// The counterpart of [`Exchange::Request`] for a request whose length is not yet known. The
    /// head goes out with `body_len` **absent** and `STREAMED` set, and `chunks` is asked for each
    /// piece until it returns `None`, at which point a `LAST` frame closes the body.
    ///
    /// # Why the body is a pull closure and not a `Vec`
    ///
    /// The whole point is that the bytes are not held. A `Vec` here would make this
    /// `Exchange::Request` with a different head, and the memory cost — the 1 GB upload — would be
    /// unchanged. A closure is what lets the front-end decide *how* the pieces are obtained: the
    /// HTTP listener blocks on a bounded channel that the connection's frame loop fills, so a
    /// client faster than the worker applies backpressure to the client instead of growing a
    /// buffer. Collecting the pieces here first would reproduce the bug.
    RequestStreaming {
        head: Vec<u8>,
        chunks: Box<dyn FnMut() -> std::result::Result<Option<Vec<u8>>, WorkerError> + Send>,
        /// Set once the last body frame has been written.
        ///
        /// **The request deadline starts here, not when the exchange is posted.** `request_timeout_ms`
        /// is a bound on how long a *worker* may take, and while the client is still uploading the
        /// worker has not been asked anything yet — a deadline that covered the upload would make a
        /// slow but legitimate upload look like a hung application, and would turn a 256 MiB POST over
        /// a slow link into a `504` at the thirty-second mark. The flag is shared with the caller so
        /// the wait it does can be split in two: unbounded while the body arrives (bounded instead by
        /// the client's own connection), then the ordinary deadline once the worker owes an answer.
        body_done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// Send one job and collect the consumer's terminal answer.
    ///
    /// The head arrives **already built** rather than already encoded, and the asymmetry with
    /// [`Exchange::Request`] is the reason the two are separate variants instead of one with a flag:
    /// a request head borrows a CGI environment and therefore *must* cross this boundary as bytes,
    /// while a job head is built from a driver's `Reserved` and owns everything in it. Encoding it
    /// here costs nothing extra and keeps `volucer-worker` the only place that knows the job frame's
    /// shape.
    Job { head: JobHeader, body: Vec<u8> },
    /// Send one frame from an already-encoded payload.
    Send {
        message_type: MessageType,
        request_id: u32,
        payload: Vec<u8>,
        extra_flags: u16,
    },
    /// Send one request and hand back its head, relaying the body as it arrives.
    ///
    /// The counterpart of [`Exchange::Request`] and the reason it is a separate variant rather than
    /// a flag: this one **does not finish**. `Request` returns when the response is complete, and
    /// this returns when the *head* is complete — the channel stays out of the free list, and this
    /// thread stays inside `run`, until the last body frame has been forwarded.
    ///
    /// Progress travels on `events` rather than on this exchange's answer slot, because the caller
    /// stops waiting long before the work is done: [`round_trip`](ChannelExchange::round_trip) is
    /// one answer to one exchange, and this exchange has two answers and a body between them. See
    /// [`StreamEvent`] for the three things the caller is told and in what order.
    ///
    /// `relay` is the deployment's policy, consulted **after** the head arrives — the worker, not the
    /// server, decides whether to stream, so a response the policy refuses (an error page, an
    /// `X-Sendfile` instruction, a measured body) has to be collected and returned whole instead.
    ///
    /// `on_end` runs on this thread after the last frame is read and before the caller is told the
    /// exchange is over, which is the only point at which both "the slot is free again" and "the
    /// body channel is closed" are true. It is a `Box<dyn FnOnce>` rather than a channel because the
    /// pool's half of it is not `Send`-agnostic data: it releases a lease and may respawn a worker,
    /// which is work, not a message.
    Streamed {
        head: Vec<u8>,
        body: Vec<u8>,
        relay: volucer_fcgi::Relay,
        events: std::sync::mpsc::Sender<StreamEvent>,
        on_end: Box<dyn FnOnce(StreamDone) + Send>,
        activity: Arc<StreamActivity>,
    },
    /// Send one request and answer on a `tokio` channel, so the caller can `await` it.
    ///
    /// The counterpart of [`Exchange::Request`] for the HTTP front-end, and it exists because the
    /// *wait* is the cost. A request reaches a worker on this thread and nowhere else — that is the
    /// invariant the whole file is built on — but the thread that *posts* it does not have to be
    /// parked while the worker thinks. Blocking it is what made a `c=100` run carry 150 threads and
    /// spend 31 µs of every request on thread hand-offs (measured; see the branch this came from).
    ///
    /// # Why a second variant rather than a second answer type
    ///
    /// The answer travels as `Result<Option<Completed>, …>` on `answers` for every other exchange, and
    /// a `tokio` sender cannot be substituted for that without making the thread's own loop async. So
    /// this carries its own sender and the thread's arm sends on it directly. Everything else — the
    /// stage tracking, the timeout, the worker's fate on a fatal error — stays exactly where it was.
    RequestAsync {
        head: Vec<u8>,
        body: Vec<u8>,
        /// Told once, whatever the outcome, because the caller is awaiting it with a deadline.
        answer:
            tokio::sync::oneshot::Sender<Result<Option<Completed>, (RequestStage, WorkerError)>>,
    },
    /// Send one request, hand the caller its opening asynchronously, and relay the body into a
    /// `tokio` channel.
    ///
    /// The counterpart of [`Exchange::Streamed`] for the HTTP front-end, and the two arrive
    /// together because a response this server promised to relay cannot fall back to buffering just
    /// because the *caller* is async. `on_end` still runs on this thread — it releases the slot, and
    /// it is the only point at which the body channel is closed *and* the slot may be reused.
    RequestStreamedAsync {
        head: Vec<u8>,
        body: Vec<u8>,
        relay: volucer_fcgi::Relay,
        activity: Arc<StreamActivity>,
        /// The opening, told once. `Head` means the caller already has a response head and the body
        /// is arriving on `crate::relay`'s channel; the other two are complete answers.
        opening: tokio::sync::oneshot::Sender<StreamEvent>,
        on_end: Box<dyn FnOnce(StreamDone) + Send>,
    },
    /// Ask an idle worker for its health.
    ///
    /// An exchange rather than a lock on the channel, and that is the whole reason this variant
    /// exists: [`ChannelExchange`]'s thread owns the channel exclusively and its loop is
    /// `while let Ok(exchange) = work_rx.recv()`, so the only safe way to reach the channel from
    /// anywhere else is to ask that thread to do it. A timer that reached in with `try_recv`, or
    /// that waited with `blocking_recv`, would either race the thread or panic inside a blocking
    /// region — the second of those is the exact defect CI caught in the async hand-off, and it
    /// presented as a `502` on every request rather than as a crash.
    Ping,
}

/// What a streamed exchange tells its caller, in order.
///
/// Exactly one message, and then the sender is dropped — which is itself the "nothing more is
/// coming" signal. There is deliberately nothing after it on this channel: the *end* of a streamed
/// response is reported through `on_end`, because by then the caller's slot has to be released and
/// releasing it is work rather than a message.
pub(super) enum StreamEvent {
    /// A streamed response whose body is arriving.
    Head(crate::relay::StreamHead),
    /// The whole response instead of a stream, because the relay policy refused to relay it.
    ///
    /// Not a failure: an error page, a `X-Sendfile` instruction and a body the worker measured are
    /// all responses this server must answer with as it always did, and re-framing any of them as
    /// chunked would break the feature that depends on it.
    Buffered(volucer_worker::codec::WorkerResponse),
    /// Nothing was opened, and the request may be retried under the ordinary rule.
    Failed(StreamFailure),
}

/// A failure before a response existed.
///
/// `stage` is carried so the pool can apply the same replay rule it applies to an ordinary request:
/// a failure in the send phase cannot have run anything, and one in the read phase may have.
pub(super) struct StreamFailure {
    pub(super) stage: RequestStage,
    pub(super) message: String,
}

impl StreamFailure {
    fn from_error(err: &WorkerError) -> Self {
        StreamFailure {
            // A `request_streamed` failure is always in the read phase unless the head frame could
            // not be written, and the codec reports that by failing before any read happens. The
            // distinction is made by the staging callback, which has already run by now — so this
            // only has to be wrong-never rather than wrong-sometimes: `Reading` is the conservative
            // of the two, because it is the one that limits a replay to idempotent verbs.
            stage: RequestStage::Reading,
            message: err.to_string(),
        }
    }
}

/// How a streamed exchange ended.
pub(super) struct StreamDone {
    /// The worker's terminal frame, when there was one.
    ///
    /// `Some` is the only evidence that the worker finished the exchange and may serve again.
    pub(super) end: Option<volucer_worker::RequestEnd>,
    /// Whether the response was delivered **whole**, whether as a stream that reached `END` or as a
    /// buffered answer.
    ///
    /// Two facts rather than one, and the difference is load-bearing: a buffered response has no
    /// streamed state at all, so `end` is `None` for it — and reading that as "truncated" would
    /// replace the worker after *every* ordinary request, which turns a one-worker pool into a
    /// stream of respawns. `None` with `complete == true` means "a body that was measured, so there
    /// is no terminal frame to find".
    pub(super) complete: bool,
    /// Why the body did not reach its end, when it did not.
    pub(super) failure: Option<String>,
    /// The worker's own telemetry records, when the answer came back buffered.
    ///
    /// **Carried rather than read off the response**, because the response leaves this path as a
    /// rendered `Response` and rendering is where the records would be lost. A streamed exchange that
    /// the relay policy refused — an error page, a `X-Sendfile`, a measured body — is an ordinary
    /// answer by the time anybody sees it, and it is exactly the kind of answer an application emits
    /// metrics with, so dropping them made every refused relay silently metricless.
    pub(super) metrics: Vec<volucer_worker::MetricRecord>,
}
/// What the exchange thread is to do with a finished exchange.
///
/// The distinction is load-bearing rather than bookkeeping. `answers` is read by `round_trip`,
/// which takes the *next* message on it as its own, so an exchange whose outcome travels on a
/// channel it owns must not also leave one here. Leaving one behind makes the next round trip — an
/// ordinary request, an unsolicited frame write, or a keepalive's `PING` — read a stranger's answer
/// and act on it, and for a ping that means reporting a health check that was never sent.
///
/// This is why the choice is a return value and not a comment: a variant added without deciding
/// will not compile.
enum Outcome {
    /// One answer, for whoever is waiting in `round_trip`.
    Publish(std::result::Result<Option<Completed>, WorkerError>),
    /// The outcome already left through a sender this exchange was built with.
    Private,
}

impl Exchange {
    /// Run this exchange on a live channel.
    ///
    /// `on_stage` is called as the request moves from writing to reading, so a
    /// failure can be attributed to the half it happened in. Only
    /// [`Exchange::Request`] and [`Exchange::Job`] have two phases; every other exchange reports
    /// `Reading` once, because a control or a frame write has nothing to read and its result
    /// is not retried.
    fn run(self, channel: &mut Channel, on_stage: &mut dyn FnMut(RequestStage)) -> Outcome {
        match self {
            Exchange::Request { head, body } => {
                // The stage is reported by the channel as it moves from writing to reading, which
                // is the only place that can know where a failure happened.
                let result = channel.request_encoded(head, &body, &mut *on_stage);
                Outcome::Publish(result.map(|response| Some(Completed::Response(response))))
            }
            Exchange::RequestAsync { head, body, answer } => {
                // The whole exchange, run here and nowhere else: this thread still owns the pipes,
                // and the only thing that changed is that the *caller* is not parked while it runs.
                // `Private`: the outcome travels on `answer`, and `answers` has no reader for this
                // variant — publishing it would leave a stale reply for the next round trip, which
                // is a real defect rather than a tidiness issue (a `PING` would consume it and
                // report health it never checked).
                //
                // The stage is tracked here rather than by `start`'s closure, because this arm is the
                // one that has to hand it *beside* the error: the caller decides whether a replay is
                // sound from it.
                let mut stage = RequestStage::Sending;
                let outcome = {
                    let mut track = |reported: RequestStage| {
                        stage = reported;
                        on_stage(reported);
                    };
                    channel
                        .request_encoded(head, &body, &mut track)
                        .map(|response| Some(Completed::Response(response)))
                        .map_err(|source| (stage, source))
                };
                // A receiver that has gone means the caller gave up (a deadline, or a dropped
                // connection). The response is simply dropped, exactly as a timed-out
                // `round_trip` drops it.
                let _ = answer.send(outcome);
                Outcome::Private
            }
            Exchange::RequestStreamedAsync {
                head,
                body,
                relay,
                activity,
                opening,
                on_end,
            } => {
                // `Private`: every outcome leaves through `opening` and `on_end`, so `answers` must
                // be left alone. Publishing here would put a reply on it that the next round trip
                // reads as its own.
                //
                // `opening` is consumed by the first emission, so the remaining events after a
                // `Head` have nowhere to go — which is correct: after the head the caller reads the
                // body on `crate::relay`'s channel, and the pump reports the ending through
                // `on_end`.
                let opening = std::cell::RefCell::new(Some(opening));
                pump_streamed(
                    channel,
                    head,
                    &body,
                    relay,
                    &activity,
                    &mut |event| match opening.borrow_mut().take() {
                        Some(sender) => sender.send(event).is_ok(),
                        // A second event means there was more than one opening, which the pump
                        // cannot produce; treat it as "nobody is listening".
                        None => false,
                    },
                    on_end,
                    &mut *on_stage,
                );
                Outcome::Private
            }
            Exchange::RequestStreaming {
                head,
                mut chunks,
                body_done,
            } => {
                // The closure blocks while the next piece is not ready, and that is the
                // backpressure: this thread is the only writer to the worker's pipe, so while it
                // waits it is not sending, and the client's frames stop being polled. An error
                // means the body ended early — a client disconnect, or a frame that failed to
                // read — and reporting that as a clean end would make a truncated upload look
                // complete. The pool kills the slot on it, because an unterminated stream leaves
                // the worker's pipes mid-body.
                //
                // The terminating `None` is intercepted to raise `body_done`, which is what starts
                // the caller's deadline: until then it is waiting on the client, not on the worker.
                let mut timed = || {
                    let next = chunks();
                    if matches!(next, Ok(None) | Err(_)) {
                        body_done.store(true, std::sync::atomic::Ordering::Release);
                    }
                    next
                };
                let result = channel.request_encoded_streaming(head, &mut timed, &mut *on_stage);
                // Raised on every exit, including a failed send: the caller must not go on waiting
                // forever for a body that will never be completed.
                body_done.store(true, std::sync::atomic::Ordering::Release);
                Outcome::Publish(result.map(|response| Some(Completed::Response(response))))
            }
            Exchange::Job { head, body } => {
                let result = channel.job(head, &body, &mut *on_stage);
                // The telemetry the consumer emitted while handling the job travels back with the
                // answer, drained from the channel's lifetime buffer. A request finds its records on
                // the response object; a job has no response object, so without this they would sit
                // in the channel until the consumer was recycled — which is exactly when a scrape can
                // no longer see them.
                Outcome::Publish(
                    result.map(|ack| Some(Completed::Job(ack, channel.take_metrics()))),
                )
            }
            Exchange::Send {
                message_type,
                request_id,
                payload,
                extra_flags,
            } => {
                on_stage(RequestStage::Reading);
                Outcome::Publish(
                    channel
                        .send_frame(message_type, request_id, &payload, extra_flags)
                        .map(|()| None),
                )
            }
            Exchange::Ping => {
                // The stage is `Reading` because there is nothing to send that could fail
                // meaningfully: the only outcome the pool acts on is whether a `PONG` came back.
                on_stage(RequestStage::Reading);
                Outcome::Publish(channel.ping().map(|()| None))
            }
            Exchange::Streamed {
                head,
                body,
                relay,
                events,
                on_end,
                activity,
            } => {
                // `Private`: `run`'s return value would otherwise be queued on the answer channel
                // that `round_trip` reads, and this caller stops reading after one message — so it
                // would sit there until the *next* request's `round_trip` consumed it and failed
                // for a reason that had nothing to do with it. Every outcome therefore leaves
                // through `events` (for the opening) and `on_end` (for the ending), which are this
                // exchange's own channels and nobody else's.
                pump_streamed(
                    channel,
                    head,
                    &body,
                    relay,
                    &activity,
                    &mut |event| events.send(event).is_ok(),
                    on_end,
                    &mut *on_stage,
                );
                Outcome::Private
            }
        }
    }
}

/// Send one request, hand its opening back, and then relay the body into the caller's channel.
///
/// # Why the pump runs here and not in `relay.rs`
///
/// `relay::spawn_reader` owns its own thread because the FastCGI client is a separate object on a
/// separate slot. A worker's pipe is already owned by exactly one thread — this one, for the worker's
/// whole life — and two readers on one pipe would interleave frames. So the *loop* lives here and the
/// *back-pressure policy* lives in `relay.rs`, which is also where the FastCGI path gets it. That
/// split is why a slow client stalls an application the same way whichever backend it is on.
///
/// # The five outcomes, and why each is told apart
///
/// - **Nothing opened.** `events` says why, and nothing has been promised to a client. This is the
///   same class of failure as an ordinary request's, so the pool applies the same retry rule.
/// - **A response the relay policy refuses.** Collected whole and handed over as `Buffered`, which
///   is what makes an error page, an `X-Sendfile` instruction and a measured body behave exactly as
///   they did before this existed.
/// - **Head, then a protocol error mid-body.** The head is already on the wire, so the only honest
///   signal left is a closed channel with `finished == false`, which the front-end renders as a
///   truncated response rather than a complete one.
/// - **Head, then the client went away.** `blocking_send` fails; the pump stops forwarding but keeps
///   reading to `LAST`/`END` — a pipe abandoned mid-response would leave the worker blocked writing
///   into a full one, and the slot would never be usable again.
/// - **Head, then the end.** The ordinary case: `END` arrived, so `finished` is true.
///
/// # Why this returns nothing
///
/// The caller stops listening after one message, so there is no return value anybody would read.
/// `on_end` is that caller's only channel for the ending, and it runs on this thread after the last
/// frame — which is the only moment at which both "the body channel is closed" and "the slot may be
/// reused" are true at once.
#[allow(clippy::too_many_arguments)]
fn pump_streamed(
    channel: &mut Channel,
    head: Vec<u8>,
    body: &[u8],
    relay: volucer_fcgi::Relay,
    activity: &StreamActivity,
    emit: &mut dyn FnMut(StreamEvent) -> bool,
    on_end: Box<dyn FnOnce(StreamDone) + Send>,
    on_stage: &mut dyn FnMut(RequestStage),
) {
    let started = std::time::Instant::now();
    let verdict = crate::relay::Verdict::new();
    let (sender, receiver) = crate::relay::channel();
    // Whether the worker actually streamed. A buffered answer takes the other arm and has no terminal
    // frame — `stream_end()` is `None` for it — so this is what lets the ending tell "measured" from
    // "truncated" without guessing.
    let mut saw_stream = false;
    // A buffered answer's records, which the caller cannot read off the response it renders.
    let mut buffered_metrics: Vec<volucer_worker::MetricRecord> = Vec::new();

    let outcome = match channel.request_streamed(head, body, &mut *on_stage) {
        Ok(volucer_worker::Delivery::Streamed(streamed)) => {
            saw_stream = true;
            // **The policy is consulted here, after the head, and that is the only place it can
            // be.** Whether a response may be relayed is a question about its status, its
            // `Content-Length` and whether it names a file — none of which exist until the head
            // has arrived. Asking the worker "will you stream?" first and the policy second would
            // mean the worker had already started emitting a body this server must not relay.
            let head_bytes = super::response::render_head(&streamed.head);
            let (_, parsed) = volucer_fcgi::parse_response_headers(&head_bytes);
            if !relay.admits(streamed.head.status, &parsed) {
                // Refused, so it is collected whole and returned as an ordinary response. The rest
                // of the body is already on the pipe and `next_chunk` is the only thing that can
                // read it, so this is a drain that happens to build the body — not a second
                // implementation of `request`.
                let mut collected = Vec::new();
                let drained = loop {
                    match channel.next_chunk() {
                        Ok(Some(chunk)) => {
                            activity.touch();
                            collected.extend_from_slice(&chunk);
                        }
                        Ok(None) => break Ok(()),
                        Err(err) => break Err(err),
                    }
                };
                drop(sender);
                match drained {
                    Ok(()) => {
                        let mut response = volucer_worker::codec::WorkerResponse {
                            head: streamed.head,
                            body: collected,
                            ..Default::default()
                        };
                        if let Some(end) = channel.stream_end() {
                            response.end = end.clone();
                        }
                        response.logs = channel.streamed_logs().to_vec();
                        response.metrics = channel.streamed_metrics().to_vec();
                        buffered_metrics.clone_from(&response.metrics);
                        let _ = emit(StreamEvent::Buffered(response));
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            } else {
                let answered = crate::relay::StreamHead {
                    head: head_bytes,
                    head_duration: started.elapsed(),
                    body: receiver,
                    verdict: verdict.clone(),
                };
                // Emitted through a closure that cannot fail in the async case, so the answer to
                // "will anybody read this body?" is passed in rather than inferred from a send.
                if !emit(StreamEvent::Head(answered)) {
                    // Nobody will read this body, so pumping it is pointless — but the pipe still
                    // has to reach `END`, or the worker blocks writing into a full one and the slot
                    // is lost.
                    drain_stream(channel, activity)
                } else {
                    pump_body(channel, &sender, &verdict, activity)
                }
            }
        }
        // The worker measured its response, so there is nothing to relay. It is a complete response
        // and the caller answers with it exactly as `request` would have.
        Ok(volucer_worker::Delivery::Buffered(response)) => {
            drop(sender);
            buffered_metrics.clone_from(&response.metrics);
            let _ = emit(StreamEvent::Buffered(response));
            Ok(())
        }
        Err(err) => {
            drop(sender);
            // Nothing was opened, so the caller is still waiting: told on `events` rather than
            // through `on_end`, which is only installed once a response exists.
            let _ = emit(StreamEvent::Failed(StreamFailure::from_error(&err)));
            Err(err)
        }
    };

    // **Always run, and run last.** The pool's slot is only handed back here, so an exchange that
    // ended without this would leave a slot reserved for ever — a pool that silently shrinks by one
    // per streamed response, which is the failure mode this whole design has to avoid.
    //
    // The end frame is read *before* the callback so the caller can decide whether the worker is
    // reusable from evidence rather than from an absence. `complete` distinguishes the two kinds of
    // `None`: a buffered answer has no terminal frame because its body was measured, and a stream
    // that stopped has none because it was truncated. Reading the first as the second would replace
    // the worker after every ordinary request.
    let end = match outcome {
        Ok(()) => channel.stream_end().cloned(),
        Err(_) => None,
    };
    let body_ended = matches!(outcome, Ok(()));
    activity.finish();
    on_end(StreamDone {
        end: end.clone(),
        complete: body_ended && (end.is_some() || !saw_stream),
        failure: outcome.as_ref().err().map(|err| err.to_string()),
        metrics: buffered_metrics,
    });
}
/// Forward every remaining body chunk into `sender`, and publish the verdict.
fn pump_body(
    channel: &mut Channel,
    sender: &crate::relay::Sender,
    verdict: &crate::relay::Verdict,
    activity: &StreamActivity,
) -> std::result::Result<(), WorkerError> {
    loop {
        match channel.next_chunk() {
            Ok(Some(chunk)) => {
                activity.touch();
                // **A client that went away is not a reason to stop reading.** `blocking_send`
                // returns `Err` once the receiver is dropped, and walking off here would leave the
                // worker blocked writing into a full pipe — the slot would never be reusable.
                if sender.blocking_send(bytes::Bytes::from(chunk)).is_err() {
                    return drain_stream(channel, activity);
                }
            }
            Ok(None) => {
                let stderr = super::response::render_logs(channel.streamed_logs());
                verdict.publish(&stderr, true);
                return Ok(());
            }
            Err(err) => {
                // Left unfinished, deliberately: that is what makes the front-end report a
                // truncation rather than present a short body as the whole response.
                verdict.publish(&[], false);
                tracing::warn!(%err, "a streamed worker response failed part way through");
                return Err(err);
            }
        }
    }
}

/// Read a streamed body to its end without forwarding it.
///
/// The one caller is "the client went away", and the reason it exists is the pipe rather than the
/// client: a worker mid-body keeps writing, and a reader that walks off leaves it blocked forever.
fn drain_stream(
    channel: &mut Channel,
    activity: &StreamActivity,
) -> std::result::Result<(), WorkerError> {
    loop {
        match channel.next_chunk() {
            Ok(Some(_)) => {
                activity.touch();
                continue;
            }
            Ok(None) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

/// What one exchange produced.
///
/// An enum rather than a generic because the exchange thread is one thread per worker for that
/// worker's whole life, and it is created by `start` before anybody knows which exchange it will be
/// asked to run first. So the *thread* is not generic and this is: the answer travels as a value, and
/// the two callers destructure the variant they asked for. A caller that finds the other one has a bug
/// in this file, not a protocol condition, which is why both arms report it as a closed worker.
pub(super) enum Completed {
    Response(WorkerResponse),
    /// The consumer's answer, and the telemetry it emitted while producing it.
    ///
    /// The records travel *with* the answer rather than being fetched later, because the buffer lives
    /// inside the exchange thread and the pool has no other way to reach it. A request path gets the
    /// same records on `WorkerResponse`; a job has no such object, so the exchange brings them back
    /// itself.
    Job(Ack, Vec<volucer_worker::MetricRecord>),
}

/// A worker's pipes, and the thread that owns them.
///
/// **This is the fix for the per-request thread cost.** A pipe read has no
/// portable timeout on any platform volucer runs on, so the deadline has to be
/// enforced by something outside the read: the worker process is killed, which is
/// what makes the read return. A thread is what can then be given up on — but it
/// does *not* have to be a new thread per request. One thread per worker, alive
/// for the worker's whole life, does the same job and is created once: a request
/// is posted to it on a channel, and the deadline is a `recv_timeout` on that
/// channel. Measured on the trivial handler this was worth about half the arm's
/// throughput (worker 20,422 rps vs `spawn_cgi` 29,950 at concurrency 32).
///
/// Two consequences, both deliberate:
///
/// - **A timeout still leaks this thread and its pipes.** The thread is blocked
///   in `read` and will not return, so nothing may be sent to it again — the
///   caller drops the whole exchange and kills the worker, and the process exit
///   is what finally ends the read. Sending a second request to a worker whose
///   first one timed out is the one thing that must not happen, and dropping the
///   exchange is what makes it impossible.
/// - **A write error means the thread has ended.** The sender is kept for the
///   whole call rather than re-sent, so nothing is delivered to a stale request's
///   answer.
#[derive(Debug)]
pub(super) struct ChannelExchange {
    work: Option<Sender<Exchange>>,
    /// The thread's answers, exactly one per exchange.
    answers: mpsc::Receiver<Answer>,
    /// Set once the thread has ended, so a write to a dead thread is reported as
    /// "closed" rather than as an unexplained send failure.
    ended: bool,
}

/// The thread's answers, exactly one per exchange.
///
/// A failure carries the [`RequestStage`] it happened in, because that is what says
/// whether the request could have been delivered.
type Answer = std::result::Result<Option<Completed>, (RequestStage, WorkerError)>;

impl ChannelExchange {
    /// Start the exchange thread that owns a freshly handshaken worker's pipes.
    ///
    /// Takes ownership of the channel and never gives it back: the thread ends
    /// when the channel is dropped, which is what `close` arranges.
    pub fn start(mut channel: Channel) -> Self {
        let (work_tx, work_rx) = mpsc::channel::<Exchange>();
        let (answer_tx, answers) = mpsc::channel();

        std::thread::spawn(move || {
            while let Ok(exchange) = work_rx.recv() {
                // The stage is tracked here, in the only place that can know it: a
                // failure is stamped with the half of the request it happened in.
                // The default is the send phase, so a failure before the callback
                // fires is still attributed to the write.
                let mut stage = RequestStage::Sending;
                match exchange.run(&mut channel, &mut |reported| stage = reported) {
                    // The exchange published its own answer, or it answers on a channel of its
                    // own; either way nothing is owed to `answers`.
                    Outcome::Private => {}
                    // Exactly one answer per exchange, and this is the only place one is queued.
                    // A receiver that has gone means the caller dropped the exchange, which happens
                    // on a timeout: the answer goes with the thread, and the caller has already
                    // decided not to wait.
                    Outcome::Publish(result) => {
                        if answer_tx
                            .send(result.map_err(|source| (stage, source)))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        ChannelExchange {
            work: Some(work_tx),
            answers,
            ended: false,
        }
    }

    /// Run one request, giving up after `timeout`.
    ///
    /// One copy of the request body per request, and it is worth being honest about why:
    /// the work item is moved to the exchange thread, so it must own its bytes, and a
    /// channel of borrowed data would need a lifetime the standard library's channels
    /// cannot express. Removing that copy means `Request::body` becoming something cheap to
    /// share (`Arc<[u8]>`), which is a change to the FastCGI layer every backend shares —
    /// not worth it while the cost is one `memcpy` the previous design also paid. What is
    /// gone is the thread, which was the measured cost.
    ///
    /// The *head* is not copied by the channel either: it arrives already encoded, and the channel
    /// writes it straight out. What it costs is one `Vec` per request, and that is the price of
    /// crossing this thread boundary at all — the body copy below pays the same price for the same
    /// reason. Building the JSON is what the pool used to do, but *borrowing* the header for the
    /// worker is what it does now, and nine `String`s became one buffer.
    pub fn request(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        timeout: Duration,
    ) -> std::result::Result<WorkerResponse, (RequestStage, WorkerError)> {
        let exchange = Exchange::Request {
            head,
            body: body.to_vec(),
        };

        match self.round_trip(exchange, timeout) {
            Ok(Some(Completed::Response(response))) => Ok(response),
            // `request` always answers with a response, so a `None` — or a job's answer arriving for
            // a request — would be the thread misbehaving rather than a protocol condition.
            Ok(_) => Err((
                RequestStage::Reading,
                WorkerError::Closed("the exchange thread answered without a response".to_string()),
            )),
            Err(failure) => Err(failure),
        }
    }

    /// Hand one request to a worker whose body is still arriving.
    ///
    /// The same shape as [`Self::request`] — post an exchange, wait on a channel, let the timeout be
    /// the caller's — because the exchange thread is the only thing that touches the worker's pipe
    /// and it must run whichever exchange it is told to. The difference is entirely in
    /// [`Exchange::RequestStreaming`]: the body arrives on a channel instead of in a `Vec`, so the
    /// 1 GB upload costs one frame's buffer rather than 1 GB.
    ///
    /// # The wait is in two parts, and that is the point
    ///
    /// `timeout` is the deadline on the *worker*, not on the client. While the body is still
    /// arriving the worker has not been asked anything, so waiting on `timeout` would fail an
    /// upload that is merely slow — a 256 MiB POST over a phone link takes longer than the thirty
    /// seconds this pool allows a worker to think. So the first part of the wait has no deadline of
    /// its own and ends when the exchange thread reports the body complete, and only then does
    /// `timeout` begin. The client's connection is what bounds the first part, which is the only
    /// party that can do anything about it.
    ///
    /// The caller must have checked that the worker advertised `stream_request_body`; the head it
    /// passes has no `body_len` and carries `flags::STREAMED`, which only such a worker is willing
    /// to decode.
    pub fn request_streaming(
        &mut self,
        head: Vec<u8>,
        chunks: Box<dyn FnMut() -> std::result::Result<Option<Vec<u8>>, WorkerError> + Send>,
        timeout: Duration,
    ) -> std::result::Result<WorkerResponse, (RequestStage, WorkerError)> {
        let body_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exchange = Exchange::RequestStreaming {
            head,
            chunks,
            body_done: std::sync::Arc::clone(&body_done),
        };

        match self.round_trip_streaming(exchange, timeout, body_done) {
            Ok(Some(Completed::Response(response))) => Ok(response),
            Ok(_) => Err((
                RequestStage::Reading,
                WorkerError::Closed("the exchange thread answered without a response".to_string()),
            )),
            Err(failure) => Err(failure),
        }
    }

    /// Hand one job to a consumer and wait for its terminal answer.
    ///
    /// The same shape as `request` — post an exchange, wait on a channel, let the timeout be the
    /// caller's — because there is one exchange thread per worker and it runs whichever exchange it
    /// is told to. That is the point of the design: a job is not a second thread, a second pipe or a
    /// second protocol; it is one more thing the same thread can be asked to do.
    pub fn job(
        &mut self,
        head: JobHeader,
        body: &[u8],
        timeout: Duration,
    ) -> std::result::Result<(Ack, Vec<volucer_worker::MetricRecord>), (RequestStage, WorkerError)>
    {
        let exchange = Exchange::Job {
            head,
            body: body.to_vec(),
        };

        match self.round_trip(exchange, timeout) {
            Ok(Some(Completed::Job(ack, metrics))) => Ok((ack, metrics)),
            Ok(_) => Err((
                RequestStage::Reading,
                WorkerError::Closed(
                    "the exchange thread answered a job without an outcome".to_string(),
                ),
            )),
            Err(failure) => Err(failure),
        }
    }

    /// Hand one request to a worker and come back as soon as its **head** is known.
    ///
    /// # Why this does not use `round_trip`
    ///
    /// `round_trip` posts an exchange and waits for one answer on `answers`, and it also marks the
    /// channel `ended` on a timeout. Neither is right here: this exchange produces *two* messages
    /// and a body between them, and the caller is expected to stop waiting after the first. So the
    /// exchange carries its own `events` sender, and the timeout below covers only the wait for the
    /// opening message — the deadline that covers the body is the slot's own, enforced by the
    /// front-end dropping the receiver and this thread draining to `END`.
    ///
    /// `Ok(Err(..))` is a response the relay policy refused, which the caller answers with as it
    /// always did. `Err` is a failure with nothing sent, and is `RequestStage`-tagged so the pool can
    /// decide whether the request may be replayed — the same rule as an ordinary request, which is
    /// only true because the head is the point this function returns at.
    pub fn request_streamed(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        timeout: Duration,
        relay: volucer_fcgi::Relay,
        activity: Arc<StreamActivity>,
        on_end: Box<dyn FnOnce(StreamDone) + Send>,
    ) -> std::result::Result<
        std::result::Result<volucer_worker::codec::WorkerResponse, crate::pool::RelayOpening>,
        (RequestStage, WorkerError),
    > {
        if self.ended {
            return Err((
                RequestStage::Reading,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            ));
        }
        let Some(work) = self.work.as_ref() else {
            return Err((
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has already ended".to_string()),
            ));
        };

        let (events_tx, events) = mpsc::channel();
        work.send(Exchange::Streamed {
            head,
            body: body.to_vec(),
            relay,
            activity,
            events: events_tx,
            on_end,
        })
        .map_err(|_| {
            self.ended = true;
            (
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            )
        })?;

        // The opening message, or the reason there is none. A timeout here is the *send* deadline
        // rather than a body deadline: nothing has been handed to a client yet, so the worker may
        // be killed and the request replayed under the ordinary rule.
        let opening = match events.recv_timeout(timeout) {
            Ok(opening) => opening,
            Err(RecvTimeoutError::Timeout) => {
                return Err((RequestStage::Reading, WorkerError::Timeout(timeout)))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.ended = true;
                return Err((
                    RequestStage::Reading,
                    WorkerError::Closed("the exchange thread ended without answering".to_string()),
                ));
            }
        };

        match opening {
            // The whole response instead of a stream, and `on_end` has already run by then: it is
            // the last thing `pump_streamed` does on every path, before it returns.
            StreamEvent::Buffered(response) => Ok(Ok(response)),
            StreamEvent::Head(stream_head) => {
                let relayed = stream_head.into_relayed();
                Ok(Err(crate::pool::RelayOpening::new(relayed)))
            }
            StreamEvent::Failed(failure) => {
                self.ended = true;
                Err((failure.stage, WorkerError::Closed(failure.message)))
            }
        }
    }

    /// Ask an idle worker for its health, giving up after `timeout`.
    ///
    /// Posted as an [`Exchange::Ping`] rather than taking the channel, because the thread that owns
    /// the channel is the only thing permitted to touch it. `round_trip` is reused for the wait so
    /// the timeout, the `ended` bookkeeping and the "thread is gone" reporting are the same code as
    /// every other exchange's, which is the reason a keepalive cannot drift away from the rest.
    pub fn ping(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<(), (RequestStage, WorkerError)> {
        match self.round_trip(Exchange::Ping, timeout) {
            // `Ping` never produces a completion: the answer is the absence of an error.
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err((
                RequestStage::Reading,
                WorkerError::Closed(
                    "the exchange thread answered a ping with a completion".to_string(),
                ),
            )),
            Err(failure) => Err(failure),
        }
    }

    /// Write one frame, without waiting for anything to come back.
    ///
    /// The payload arrives already encoded — `CONTROL drain` is a fixed byte
    /// string — so this needs no serializer and does not force one on this crate.
    /// A control frame is unsolicited, so its id is not a request id and is not
    /// correlated: the answer is drained because the thread produces one per
    /// exchange, and leaving it in the channel would make the *next* request read
    /// it and fail for a reason that has nothing to do with the request.
    pub fn send(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
        extra_flags: u16,
    ) -> std::result::Result<(), WorkerError> {
        let exchange = Exchange::Send {
            message_type,
            request_id,
            payload: payload.to_vec(),
            extra_flags,
        };

        match self
            .round_trip(exchange, Duration::from_secs(1))
            .map_err(|(_, source)| source)?
        {
            // `Send` writes a frame and reads nothing, so its answer carries no
            // completion and never can.
            None => Ok(()),
            Some(_) => Err(WorkerError::Closed(
                "the exchange thread answered a frame write with a completion".to_string(),
            )),
        }
    }
    /// End the exchange thread by closing the worker's stdin.
    ///
    /// Dropping the sender ends the thread's `recv`, and dropping the channel then
    /// closes the pipes. This is the shutdown signal that cannot fail, and it is
    /// deliberately not a method on `WorkerChannel`: the worker sees end-of-file on
    /// its next read and exits under its own control.
    pub fn close(self) {
        let ChannelExchange { work, answers, .. } = self;
        drop(work);
        drop(answers);
    }

    /// Post one exchange and wait for its answer.
    ///
    /// Exactly one exchange is in flight per worker at a time, so the single
    /// answer on `answers` is necessarily this one's and no request id needs to
    /// travel with it to say so. That is a property of the slot's lock, and it is
    /// why this is not a general-purpose multiplexer.
    /// [`Self::round_trip`], with the deadline starting only once the body has been sent.
    ///
    /// Two phases, and the split is the feature:
    ///
    /// - **Until `body_done`**, there is no deadline. The exchange thread is pulling the body from
    ///   the client through the caller's closure, and how long that takes is the client's business.
    ///   This loop polls the flag on a short tick rather than blocking on the answer channel, because
    ///   the answer cannot arrive before the body does and the flag is the only signal that it has.
    /// - **After `body_done`**, the ordinary `timeout` applies, measured from that moment. That is the
    ///   deadline the pool's configuration has always meant: how long a *worker* may take.
    ///
    /// A worker that dies mid-upload surfaces as `Disconnected` in the first phase, which is reported
    /// as the failure it is rather than waited out.
    fn round_trip_streaming(
        &mut self,
        exchange: Exchange,
        timeout: Duration,
        body_done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::result::Result<Option<Completed>, (RequestStage, WorkerError)> {
        if self.ended {
            return Err((
                RequestStage::Reading,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            ));
        }

        let Some(work) = self.work.as_ref() else {
            return Err((
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has already ended".to_string()),
            ));
        };

        work.send(exchange).map_err(|_| {
            self.ended = true;
            (
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            )
        })?;

        // Phase one: the client is still uploading. Polled rather than blocked on the answer, because
        // there is no answer to wait for yet and the only thing that can change is the flag.
        while !body_done.load(std::sync::atomic::Ordering::Acquire) {
            match self.answers.recv_timeout(BODY_TICK) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.ended = true;
                    return Err((
                        RequestStage::Reading,
                        WorkerError::Closed("the worker's exchange thread has ended".to_string()),
                    ));
                }
            }
        }

        // Phase two: the body is in, so the worker owes an answer within its own deadline.
        match self.answers.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                Err((RequestStage::Reading, WorkerError::Timeout(timeout)))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.ended = true;
                Err((
                    RequestStage::Reading,
                    WorkerError::Closed("the worker's exchange thread has ended".to_string()),
                ))
            }
        }
    }

    /// Post one streamed request, handing back the opening as a future to await.
    ///
    /// The counterpart of [`Self::request_streamed`] for an async caller. The body is then forwarded
    /// by the exchange thread into `crate::relay`'s channel, and the ending arrives through `on_end`
    /// on that same thread — neither of which the caller waits for, which is the whole point: a client
    /// that stops reading must not pin a runtime thread.
    ///
    /// # Why it takes `&self` and returns the wait rather than doing it
    ///
    /// The pool has to post this **under its slot lock and release the lock for the wait**, and it
    /// must not take the exchange out of the slot to do so: `Slot::is_available` asks whether the
    /// exchange is `Some`, so a slot whose exchange had been moved out looks like a dead worker and
    /// the pool respawns it — which is a respawn loop, measured at 2.4k rps before this was fixed.
    /// Cloning the sender is what makes that possible, and returning the wait is what lets the caller
    /// drop the guard before awaiting.
    pub fn post_streamed_async(
        &self,
        head: Vec<u8>,
        body: &[u8],
        relay: volucer_fcgi::Relay,
        activity: Arc<StreamActivity>,
        on_end: Box<dyn FnOnce(StreamDone) + Send>,
    ) -> std::result::Result<
        impl std::future::Future<
                Output = std::result::Result<crate::pool::Opened, (RequestStage, WorkerError)>,
            > + Send,
        (RequestStage, WorkerError),
    > {
        let (opening_tx, opening) = tokio::sync::oneshot::channel();
        let work = self.sender()?;
        work.send(Exchange::RequestStreamedAsync {
            head,
            body: body.to_vec(),
            relay,
            activity,
            opening: opening_tx,
            on_end,
        })
        .map_err(|_| {
            (
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            )
        })?;

        Ok(async move {
            match opening.await {
                // The relay policy refused it, so this is an ordinary complete response and is
                // handed back exactly as `request_streamed`'s `Ok(Ok(response))` would be.
                Ok(StreamEvent::Buffered(response)) => Ok(crate::pool::Opened::Buffered(
                    crate::pool::rendered(response),
                )),
                Ok(StreamEvent::Head(head)) => Ok(crate::pool::Opened::Relayed(
                    crate::pool::RelayOpening::new(head.into_relayed()),
                )),
                Ok(StreamEvent::Failed(failure)) => {
                    Err((failure.stage, WorkerError::Closed(failure.message)))
                }
                // The channel is closed only if the exchange thread ended without answering.
                Err(_) => Err((
                    RequestStage::Reading,
                    WorkerError::Closed("the exchange thread ended without answering".to_string()),
                )),
            }
        })
    }

    /// Post one request, handing back a future that yields its response.
    ///
    /// The counterpart of [`Self::request`] for a caller that is itself async. The exchange thread is
    /// unchanged — it is still the only thing that touches this worker's pipe — and the deadline is
    /// enforced by the *caller*, who still owns the exchange and can therefore kill the worker, which
    /// is what makes the blocked read on the exchange thread return.
    ///
    /// **The only difference is that nothing is parked while the worker thinks.** A `std` channel's
    /// `recv_timeout` blocks the calling thread; a `oneshot` does not, so the front-end's runtime
    /// thread is free to drive other connections.
    pub fn post_request_async(
        &self,
        head: Vec<u8>,
        body: &[u8],
    ) -> std::result::Result<
        impl std::future::Future<
                Output = std::result::Result<WorkerResponse, (RequestStage, WorkerError)>,
            > + Send,
        (RequestStage, WorkerError),
    > {
        let (answer, awaited) = tokio::sync::oneshot::channel();
        let work = self.sender()?;
        work.send(Exchange::RequestAsync {
            head,
            body: body.to_vec(),
            answer,
        })
        .map_err(|_| {
            (
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            )
        })?;

        Ok(async move {
            match awaited.await {
                Ok(Ok(Some(Completed::Response(response)))) => Ok(response),
                Ok(Ok(_)) => Err((
                    RequestStage::Reading,
                    WorkerError::Closed(
                        "the exchange thread answered without a response".to_string(),
                    ),
                )),
                Ok(Err(failure)) => Err(failure),
                // Closed only if the thread ended without answering — `round_trip`'s `Disconnected`.
                Err(_) => Err((
                    RequestStage::Reading,
                    WorkerError::Closed("the worker's exchange thread has ended".to_string()),
                )),
            }
        })
    }

    /// The work sender, or the reason this exchange cannot accept one.
    ///
    /// Shared by the three synchronous post sites and the two async ones, because "the thread is gone"
    /// is one condition and the answer to it must not vary by protocol. `&self` rather than `&mut self`
    /// is what lets an async caller post under a lock it then releases.
    fn sender(&self) -> std::result::Result<&Sender<Exchange>, (RequestStage, WorkerError)> {
        if self.ended {
            return Err((
                RequestStage::Reading,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            ));
        }
        self.work.as_ref().ok_or((
            RequestStage::Sending,
            WorkerError::Closed("the worker's exchange thread has already ended".to_string()),
        ))
    }

    fn round_trip(
        &mut self,
        exchange: Exchange,
        timeout: Duration,
    ) -> std::result::Result<Option<Completed>, (RequestStage, WorkerError)> {
        // Fail fast once the thread is known to be gone. Without this the send below
        // would succeed — the sender is still alive, only the answer end is closed —
        // and the call would block until the timeout for a worker that cannot answer.
        if self.ended {
            return Err((
                RequestStage::Reading,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            ));
        }

        let Some(work) = self.work.as_ref() else {
            return Err((
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has already ended".to_string()),
            ));
        };

        work.send(exchange).map_err(|_| {
            self.ended = true;
            (
                RequestStage::Sending,
                WorkerError::Closed("the worker's exchange thread has ended".to_string()),
            )
        })?;

        match self.answers.recv_timeout(timeout) {
            Ok(result) => result,
            // Timed out. The thread is blocked in a read on this worker, so the
            // caller has to kill the worker: that is what makes the read return so
            // the thread can exit and drop the pipes.
            Err(RecvTimeoutError::Timeout) => {
                Err((RequestStage::Reading, WorkerError::Timeout(timeout)))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.ended = true;
                Err((
                    RequestStage::Reading,
                    WorkerError::Closed("the exchange thread ended without answering".to_string()),
                ))
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use volucer_worker::message::{Json, RequestEnd, ResponseHead};
    use volucer_worker::{write_frame, Checksum, Codec, Header, MessageType, RequestHeader};

    /// A worker on the far end of a **loopback** pair, driven by the test instead of by a process.
    ///
    /// Written against the wire format on purpose. The defect under test is bookkeeping on *this*
    /// side of the connection, so the far end should be as dumb as possible: it serves `REQUEST`,
    /// answers `PING`, and panics on a frame the test did not mean to send.
    ///
    /// Loopback rather than a unix socket so the test runs on every platform. The defect is in the
    /// exchange thread, which does not know what it is reading from, and this is the one transport
    /// available everywhere — the pipes Linux uses by default have no such fixture.
    fn scripted_worker(incoming: TcpListener, requests: usize) -> std::thread::JoinHandle<usize> {
        std::thread::spawn(move || {
            let (their_side, _) = incoming.accept().unwrap();
            let mut reader = std::io::BufReader::new(their_side.try_clone().unwrap());
            let mut writer = std::io::BufWriter::new(their_side);
            let mut served = 0usize;
            let mut pings = 0usize;
            while let Ok(Some((header, _))) =
                Header::read_frame_with(&mut reader, Checksum::Required)
            {
                let id = header.request_id;
                match header.message_type {
                    MessageType::Request => {
                        served += 1;
                        let payload = Json::encode(&ResponseHead {
                            status: 200,
                            headers: Vec::new(),
                            body_len: 0,
                        })
                        .unwrap();
                        write_frame(
                            &mut writer,
                            &Header::new(MessageType::Response, id, &payload).unwrap(),
                            &payload,
                        )
                        .unwrap();
                        let payload = Json::encode(&RequestEnd::default()).unwrap();
                        write_frame(
                            &mut writer,
                            &Header::new(MessageType::End, id, &payload).unwrap(),
                            &payload,
                        )
                        .unwrap();
                    }
                    MessageType::Ping => {
                        pings += 1;
                        write_frame(
                            &mut writer,
                            &Header::new(MessageType::Pong, id, b"").unwrap(),
                            b"",
                        )
                        .unwrap();
                    }
                    other => {
                        panic!("the scripted worker was sent {other:?}, which it does not serve")
                    }
                }
                if served >= requests && pings > 0 {
                    break;
                }
            }
            pings
        })
    }

    /// A connected [`ChannelExchange`] over a loopback connection.
    ///
    /// `ChannelExchange::start` is the only constructor and it takes the channel the handshake would
    /// have produced, so the test builds exactly that rather than a parallel path.
    fn connected(requests: usize) -> (ChannelExchange, std::thread::JoinHandle<usize>) {
        let incoming = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = incoming.local_addr().unwrap();
        let peer = scripted_worker(incoming, requests);
        let ours = TcpStream::connect(address).unwrap();
        let channel = BoundedChannel::new(ours.try_clone().unwrap(), ours);
        (ChannelExchange::start(channel), peer)
    }

    fn a_request(uri: &str) -> Vec<u8> {
        Json::encode(&RequestHeader {
            method: "GET".to_string(),
            uri: uri.to_string(),
            ..RequestHeader::default()
        })
        .unwrap()
    }

    /// **An async request must not answer the exchange that follows it.**
    ///
    /// `post_request_async` hands its outcome to the caller on a private channel, and the exchange
    /// thread's loop *also* queues `run`'s return value on the shared `answers` channel. Both async
    /// arms were written as returning `Ok(None)` on the theory that nobody reads it — but
    /// `round_trip` reads exactly that channel and takes the next message as its own, so the leftover
    /// is consumed by whatever runs next.
    ///
    /// The assertion is on the **following** exchange rather than on the request itself, because the
    /// request reports its own answer correctly. The harm is one exchange later, which is why a test
    /// written against the request alone passes against the leak.
    #[test]
    fn an_async_request_does_not_answer_the_next_exchange() {
        let (mut exchange, peer) = connected(2);

        let waiting = exchange.post_request_async(a_request("/"), b"").unwrap();
        let response = block_on(waiting).expect("the worker answers");
        assert_eq!(response.head.status, 200);

        let response = exchange
            .request(a_request("/next"), b"", Duration::from_secs(2))
            .expect("the next exchange must be answered by the worker, not by a leftover");
        assert_eq!(response.head.status, 200);

        exchange.close();
        peer.join().expect("the scripted worker stayed in step");
    }

    /// The keepalive's own consequence of the same leak, stated separately because it is why this
    /// matters: a keepalive that silently reports health is worse than none.
    ///
    /// `ping` accepts `Ok(None)` as "the worker answered", so a leftover makes the health check
    /// report success and leaves the *real* `PONG` on `answers` for the next exchange to trip over.
    #[test]
    fn a_ping_cannot_break_the_exchange_after_it() {
        let (mut exchange, peer) = connected(2);

        let waiting = exchange.post_request_async(a_request("/"), b"").unwrap();
        block_on(waiting).expect("the worker answers");

        exchange
            .ping(Duration::from_secs(2))
            .expect("the worker is alive and answers pings");

        let response = exchange
            .request(a_request("/after-the-ping"), b"", Duration::from_secs(2))
            .expect("a ping must not desynchronise the connection");
        assert_eq!(response.head.status, 200);

        exchange.close();
        peer.join().expect("the scripted worker stayed in step");
    }

    /// The control: a synchronous exchange and a ping both reach the wire in order, so the two tests
    /// above are measuring the leftover rather than a peer that never answers.
    #[test]
    fn a_ping_after_a_synchronous_exchange_reaches_the_worker() {
        let (mut exchange, peer) = connected(1);

        exchange
            .send(MessageType::Ping, 0, b"", 0)
            .expect("the worker answers a frame");

        exchange
            .ping(Duration::from_secs(2))
            .expect("the worker is alive and answers pings");

        exchange.close();
        let pings = peer.join().expect("the scripted worker stayed in step");
        assert_eq!(pings, 2, "both frames must reach the worker");
    }

    /// Poll one future to completion on this thread.
    ///
    /// The exchange's async future is driven by the caller's runtime in production, and this test
    /// only needs one `poll` loop — so a trivial executor is more honest than `#[tokio::test]`, which
    /// would also change the runtime the future runs under.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};

        struct ThreadWaker(std::thread::Thread);
        impl Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }
    #[test]
    fn stream_activity_reports_a_stall_until_chunks_or_the_end() {
        let activity = StreamActivity::new();
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            activity.stalled_for(Duration::from_millis(1)),
            "no chunk after the deadline is a stall"
        );
        activity.touch();
        assert!(
            !activity.stalled_for(Duration::from_secs(60)),
            "a fresh chunk clears the stall"
        );
        activity.finish();
        assert!(
            !activity.stalled_for(Duration::from_millis(1)),
            "a finished stream is never stalled"
        );
    }
}
