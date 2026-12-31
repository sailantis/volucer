//! The channel: the request/response exchange on top of the frame codec.
//!
//! [`WorkerChannel`] owns both directions of a worker's pipe and implements the
//! exchange described in `docs/worker-protocol.md`. It is generic over
//! `Write`/`Read` so the tests can drive it over a `Cursor` — the same code path
//! the pool uses over real pipes.
//!
//! Two decisions are worth stating because they are the ones a reader would
//! otherwise expect to be different:
//!
//! - **`body_len` is authoritative *and* the last body frame is flagged.** The
//!   length lets the worker size its read before receiving a byte and lets a
//!   truncated body be detected instead of hanging; the flag is a cheap second
//!   check that catches a desynchronised stream. Neither alone is enough.
//! - **Unsolicited frames are collected, never discarded.** A worker's log line
//!   arriving in the middle of a response is normal, so the reader skips it and
//!   hands it back rather than failing the request.

use std::io::{BufReader, BufWriter, Read, Write};

use crate::error::{Result, WorkerError};
use crate::header::{flags, write_frame, Checksum, Header, MessageType};
use crate::message::{
    Ack, Call, Codec, Control, ErrorReport, Hello, HelloAck, JobHeader, Json, LogRecord,
    MetricRecord, RequestEnd, RequestHeader, ResponseHead, Return,
};

/// The largest body slice sent in one frame.
///
/// Bounded so a large upload does not require the whole body in memory twice and
/// so a frame length stays far from the protocol's sanity limit.
pub const MAX_BODY_CHUNK: usize = 64 * 1024;

/// The capacity of [`BoundedChannel`]'s buffers.
///
/// Sized to hold a whole small request, a response head and an `End` frame — `MAX_BODY_CHUNK`
/// is twice this and the writer flushes rather than splitting a frame, so a full body chunk
/// cannot deadlock behind a full buffer (see [`BoundedChannel`]). The reader's buffer only
/// needs to cover a frame header plus a payload worth reading in one go; a larger buffer would
/// not remove a syscall, because a frame larger than it still takes several.
const BUFFER_CAPACITY: usize = 8 * 1024;

/// The largest response body that will be reserved up front from the head's declaration.
///
/// A response head arrives before its body and declares the body's length, so the body can be
/// sized once instead of regrowing. The reservation is capped because the declaration is the
/// worker's to make: without a cap, a worker claiming a gigabyte would make the server commit
/// it before sending a byte, which turns a bad length into memory pressure rather than an
/// error. Past the cap the body still grows to whatever actually arrives — this only decides
/// whether the growth is paid up front.
///
/// Public because a second reader of the same frames exists (one over `AsyncRead`, in
/// `volucer-server`), and a cap that differed between them would make one path commit memory
/// the other refuses to — a difference in policy that would look like a difference in the
/// transport. Nothing on the wire depends on the value.
pub const BODY_RESERVE_LIMIT: usize = 1024 * 1024;

/// The writer half of a [`BoundedChannel`]: a buffered pipe that flushes per frame.
pub type BufferedWriter = BufWriter<Box<dyn Write + Send>>;

/// The reader half of a [`BoundedChannel`]: a buffered pipe shared by the exchange thread.
pub type BufferedReader = BufReader<Box<dyn Read + Send>>;

/// A [`WorkerChannel`] over a real pipe, with both directions buffered.
///
/// This exists because of what the channel does to an unbuffered pipe. Every frame is written
/// as a header and then a payload, and read as a header and then a payload, and each of those
/// calls lands on the operating system directly. On a pipe that makes a request cost two
/// `write(2)`s and at least two `read(2)`s for the frames plus one more for every payload,
/// where one of each would do — and each read is also a separate wakeup of the thread serving
/// the request, which is the expensive half on a pipe. `volucer-fcgi`'s client assembles a
/// whole FastCGI request and issues "one write, one flush" for the same reason; the worker
/// channel is the fastest deployment option and was the one left counting on each call landing
/// on a syscall.
///
/// The writer is flushed after every frame, by [`write_frame`] rather than here, and the
/// channel is half-duplex: the worker answers only once the request is complete, so a frame
/// left in the buffer would be a deadlock rather than a latency win.
///
/// ```text
///   channel frame            unbuffered pipe   this type
///   REQUEST: header+payload       2 writes        1 write(2)
///   RESPONSE head+payload         3 reads         1 read(2)  (typical)
///   BODY:   header+payload
///   END:    header+payload
/// ```
///
/// It is deliberately **not** `Debug`: a `BufReader` over `ChildStdout` is, but deriving it
/// would be a statement about state we do not want printed.
pub struct BoundedChannel {
    channel: WorkerChannel<BufferedWriter, BufferedReader>,
}

impl BoundedChannel {
    /// Wrap a worker's stdin and stdout, buffered in both directions.
    pub fn new(writer: impl Write + Send + 'static, reader: impl Read + Send + 'static) -> Self {
        BoundedChannel {
            channel: WorkerChannel::new(
                BufWriter::with_capacity(BUFFER_CAPACITY, Box::new(writer)),
                BufReader::with_capacity(BUFFER_CAPACITY, Box::new(reader)),
            ),
        }
    }

    /// Install what answers a `CALL` that arrives while a request is in flight.
    ///
    /// Forwarded to the inner channel; see [`WorkerChannel::set_call_handler`].
    pub fn set_call_handler(&mut self, handler: Box<CallHandler>) {
        self.channel.set_call_handler(handler);
    }

    /// The request id that will be used next, forwarded from the inner channel.
    pub fn next_request_id(&self) -> u32 {
        self.channel.next_request_id()
    }

    /// Perform the handshake: send `HELLO`, require a matching `HELLO_ACK`.
    pub fn handshake(&mut self) -> Result<HelloAck> {
        self.channel.handshake()
    }

    /// Set the checksum policy this channel offers at handshake and then uses.
    ///
    /// Must be called before [`BoundedChannel::handshake`], which is where the offer is made.
    pub fn offer_no_checksum(&mut self, offer: bool) {
        self.channel.offer_no_checksum(offer);
    }

    /// Send a request and collect its whole response.
    pub fn request(&mut self, request: &RequestHeader, body: &[u8]) -> Result<WorkerResponse> {
        self.channel.request(request, body)
    }

    /// Take the telemetry the worker has emitted and nobody has read yet.
    ///
    /// Forwarded for a different caller than the request path: a request's records arrive on its
    /// `WorkerResponse`, while a job has no response object, so the pool draining one has to reach the
    /// channel's own buffer. Nothing else reads this, and the request path deliberately does not — see
    /// `ChannelExchange`'s job answer for why the two differ.
    pub fn take_metrics(&mut self) -> Vec<MetricRecord> {
        self.channel.take_metrics()
    }

    /// The same request, with the send and receive phases kept apart.
    ///
    /// The pool needs the stage, not the response: a failure while sending can be replayed
    /// for any method, one while reading only for an idempotent one. See
    /// [`WorkerChannel::request_staged`].
    pub fn request_staged(
        &mut self,
        request: &RequestHeader,
        body: &[u8],
        on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        self.channel.request_staged(request, body, on_stage)
    }

    /// A request whose head was encoded on the caller's side of the thread boundary.
    ///
    /// The pool's path: it borrows the head out of the CGI environment, so it encodes there and
    /// sends the bytes rather than an owned header. See [`WorkerChannel::request_encoded`].
    pub fn request_encoded(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        self.channel.request_encoded(head, body, on_stage)
    }

    /// A request whose body is still arriving, forwarded frame by frame as it comes.
    ///
    /// The counterpart of [`BoundedChannel::request_encoded`] for a body whose length is not known.
    /// See [`WorkerChannel::request_encoded_streaming`], which owns the reasoning.
    pub fn request_encoded_streaming(
        &mut self,
        head: Vec<u8>,
        chunks: impl FnMut() -> Result<Option<Vec<u8>>>,
        on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        self.channel
            .request_encoded_streaming(head, chunks, on_stage)
    }

    /// Send a request and return as soon as its head has arrived, leaving the body to drain.
    ///
    /// Forwarded from [`WorkerChannel::request_streamed`], which owns the reasoning.
    pub fn request_streamed(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        on_stage: impl FnMut(RequestStage),
    ) -> Result<Delivery> {
        self.channel.request_streamed(head, body, on_stage)
    }

    /// Whether a streamed body is still on this channel's pipe.
    pub fn is_streaming(&self) -> bool {
        self.channel.is_streaming()
    }

    /// Whether the streamed response reached its `END` frame.
    pub fn stream_finished(&self) -> bool {
        self.channel.stream_finished()
    }

    /// The terminal frame of a drained stream, once it has been read.
    pub fn stream_end(&self) -> Option<&crate::RequestEnd> {
        self.channel.stream_end()
    }

    /// The next non-empty body chunk, or `None` when the streamed body is over.
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        self.channel.next_chunk()
    }

    /// Log lines this worker has emitted and not yet taken.
    pub fn logs(&self) -> &[LogRecord] {
        self.channel.logs()
    }

    /// Log lines the response being streamed has produced so far.
    pub fn streamed_logs(&self) -> &[LogRecord] {
        self.channel.streamed_logs()
    }

    /// Metric samples the response being streamed has produced so far.
    pub fn streamed_metrics(&self) -> &[MetricRecord] {
        self.channel.streamed_metrics()
    }

    /// Metric samples this worker has emitted and not yet taken.
    pub fn metrics(&self) -> &[MetricRecord] {
        self.channel.metrics()
    }

    /// Hand one job to a consumer and wait for its terminal answer.
    ///
    /// The consumer side's counterpart of `request_encoded`, and the reason it takes an owned
    /// [`JobHeader`] where the request path borrows: nothing on this side encodes the head into bytes
    /// the channel cannot build, because the job's fields come from a driver's `Reserved` rather than
    /// from a CGI environment with a lifetime.
    pub fn job(
        &mut self,
        head: JobHeader,
        body: &[u8],
        on_stage: impl FnMut(RequestStage),
    ) -> Result<Ack> {
        self.channel.job(head, body, on_stage)
    }

    /// Write one frame from a payload that is already encoded.
    pub fn send_frame(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
        extra_flags: u16,
    ) -> Result<()> {
        self.channel
            .send_frame(message_type, request_id, payload, extra_flags)
    }

    /// Ask a worker for its health without serving a request.
    pub fn ping(&mut self) -> Result<()> {
        self.channel.ping()
    }

    /// Send a control message and wait for its acknowledgement.
    pub fn control(&mut self, control: &Control) -> Result<()> {
        self.channel.control(control)
    }
}

/// A borrowed `RequestHeader`, with `body_len` supplied by the caller.
///
/// Exists so the request frame can be serialized without cloning the header, and so the header
/// can be *built* without owning anything: every field is borrowed from wherever it came from,
/// and `headers` is an iterator of borrowed pairs rather than a `Vec` of owned `String`s. Field
/// names and order match [`RequestHeader`] exactly — that is a protocol requirement, not a style
/// preference, because the PHP SDK decodes this JSON — so the two must be changed together, and
/// the derive is deliberately still what decides the field names.
/// `the_borrowed_request_frame_is_byte_identical_to_the_owned_encoding` is what enforces it.
///
/// `I` and `P` are generic because the server reads the request headers out of the CGI
/// environment and can produce them on the fly: a `&[(String, String)]` would force it to collect
/// owned pairs into a `Vec` first, which is the allocation this type exists to avoid. The explicit
/// bound replaces serde's inferred `I: Serialize`, which an iterator does not implement.
#[derive(serde::Serialize)]
#[serde(bound(serialize = "I: Iterator<Item = P> + Clone, P: serde::Serialize"))]
pub struct RequestHeaderJson<'a, I, P = (&'a str, &'a str)>
where
    I: Iterator<Item = P> + Clone,
    P: serde::Serialize,
{
    pub method: &'a str,
    pub uri: &'a str,
    pub protocol: &'a str,
    pub headers: BorrowedHeaders<'a, I>,
    pub remote_addr: &'a str,
    /// The authenticated user, or absent. See [`crate::message::RequestHeader::remote_user`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_user: Option<&'a str>,
    /// The verified client certificate, or absent. See
    /// [`crate::message::RequestHeader::client_cert`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<&'a crate::message::ClientCert>,
    /// The body's declared length, or `None` when it is unknown because it is being streamed.
    ///
    /// Serialized with `skip_serializing_if`, so an unknown length is an **absent** key rather
    /// than a `0`. The two must stay distinguishable: `0` is a correctly empty body, and a reader
    /// that could not tell them apart would wait for `BODY` frames a `GET` never sends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_len: Option<u64>,
    pub script_filename: &'a str,
    pub https: bool,
    /// The WebSocket event this request reports, or absent on every ordinary request.
    ///
    /// Borrowed and skipped when absent, so an ordinary request's JSON is byte-for-byte what it was
    /// before this field existed — which is what lets one exchange type serve a WebSocket event
    /// without making every HTTP request pay for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub websocket: Option<&'a crate::message::WebSocketEvent>,
}

/// The request's headers, as a sequence of serializable pairs.
///
/// Wrapped rather than serialized directly because serde has no built-in way to say "serialize
/// this iterator as an array of two-element arrays": the iterator is not `Serialize`, and
/// `collect` would be the allocation the wrapper exists to avoid. `Clone` is part of the contract
/// — serializing a sequence of unknown length asks for the iterator once, so cloning is what makes
/// the borrow in `Serialize::serialize` enough.
pub struct BorrowedHeaders<'a, I>(I, std::marker::PhantomData<&'a ()>);

impl<'a, I> BorrowedHeaders<'a, I> {
    /// Wrap an iterator of header pairs for serialization.
    pub fn new(pairs: I) -> Self {
        BorrowedHeaders(pairs, std::marker::PhantomData)
    }
}

impl<'a, I, P> serde::Serialize for BorrowedHeaders<'a, I>
where
    I: Iterator<Item = P> + Clone,
    P: serde::Serialize,
{
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(None)?;
        for pair in self.0.clone() {
            sequence.serialize_element(&pair)?;
        }
        sequence.end()
    }
}

/// A `RequestHeader`'s own header pairs, borrowed as `&str`.
///
/// Exists so [`RequestHeader::draft`](crate::RequestHeader::draft) can name the iterator it hands
/// to the codec: a `Map<Iter, fn(..)>` would name the same thing through a function pointer, and a
/// `Clone` iterator adapter names it without one.
#[derive(Clone)]
pub struct HeaderPairs<'a>(pub std::slice::Iter<'a, (String, String)>);

impl<'a> Iterator for HeaderPairs<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// Which half of a request `WorkerChannel::request_staged` reached.
///
/// The distinction exists for one reason: a caller that may retry a non-idempotent
/// request needs to know whether the request could have been delivered. A failure
/// while [`RequestStage::Sending`] proves it could not; one while
/// [`RequestStage::Reading`] means it may have been.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestStage {
    /// The `REQUEST` frame and its body were being written.
    Sending,
    /// The request was written in full; the response was being read.
    Reading,
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: Header,
    pub payload: Vec<u8>,
}

/// A completed request: head, body and terminal status.
#[derive(Debug, Clone, Default)]
pub struct WorkerResponse {
    pub head: ResponseHead,
    /// The response body, reassembled from `Body` frames. The pool relays this
    /// into a FastCGI `STDOUT` stream without re-parsing it.
    pub body: Vec<u8>,
    pub end: RequestEnd,
    /// Log lines and metrics the worker emitted while serving this request.
    pub logs: Vec<LogRecord>,
    /// Metrics the worker emitted while serving this request.
    pub metrics: Vec<MetricRecord>,
}

impl WorkerResponse {
    /// The HTTP status the application chose.
    pub fn status(&self) -> u16 {
        self.head.status
    }

    /// Whether the worker is willing to serve another request.
    pub fn keep_alive(&self) -> bool {
        self.end.keep_alive
    }
}

/// A handler is not `Debug`, so the impl is written out and says so rather than deriving a bound the
/// channel does not otherwise need.
impl<W: Write, R: Read> std::fmt::Debug for WorkerChannel<W, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerChannel")
            .field("next_request_id", &self.next_request_id)
            .field("logs", &self.logs.len())
            .field("metrics", &self.metrics.len())
            .field("checksum", &self.checksum)
            .field("offer_no_checksum", &self.offer_no_checksum)
            .field("call_handler", &self.call_handler.is_some())
            .finish_non_exhaustive()
    }
}

/// Both directions of a worker's pipe.
pub struct WorkerChannel<W: Write, R: Read> {
    writer: W,
    reader: R,
    next_request_id: u32,
    logs: Vec<LogRecord>,
    metrics: Vec<MetricRecord>,
    /// Number of oldest records dropped from `logs`/`metrics` to keep the buffers bounded.
    log_base: u64,
    metric_base: u64,
    /// Where the request frame's JSON is built.
    ///
    /// Belongs to the channel because the channel outlives a request, so a sequence of requests
    /// costs one allocation for the head rather than a `Vec` per request. Cleared, never shrunk,
    /// so the capacity that made the last request free is kept.
    payload: Vec<u8>,
    /// Where each reply frame is read, so the reader reuses one buffer instead of allocating —
    /// and zeroing — a `Vec` per frame.
    ///
    /// Belongs to the channel for the same reason `payload` does. A frame's payload is copied
    /// out of it (into the body, or decoded) before the next read, because the next read
    /// overwrites it.
    scratch: Vec<u8>,
    /// Set while a streamed response is being drained.
    ///
    /// The body frames are still on this channel's pipe, so nothing else may be sent until it is
    /// drained or the channel is closed. Kept here rather than in a sink value because that would
    /// make [`Delivery`] generic over the channel's `W`/`R` — see [`StreamedHead`].
    streaming: Option<Streaming>,
    /// The agreed checksum policy, in force after the handshake.
    ///
    /// [`Checksum::Required`] until [`WorkerChannel::handshake`] has agreed otherwise, which
    /// is what keeps the handshake itself checksummed in both directions: the agreement is
    /// carried *in* frames, and a frame that could turn the check off would be able to do so
    /// before anyone had agreed to it.
    checksum: Checksum,
    /// Whether `HELLO` offers the worker the option of omitting the checksum.
    ///
    /// The *offer*, kept apart from `checksum` (the policy actually in force) so that the two
    /// cannot be confused: offering does not change a single byte of any frame until the
    /// worker has answered with the same offer accepted.
    offer_no_checksum: bool,
    /// What answers a `CALL` that arrives while a request is in flight.
    ///
    /// **A callback rather than a service registry, and that is the layering.** The read loop is where
    /// a call is *seen*, but it is not where one is *served*: whether `kv.get` means anything is a
    /// question about the process's configuration, and this crate is the frame layer. So the channel
    /// hands the call to whoever built it and writes back the answer — which keeps "the frame layer
    /// does not know what a KV store is" true while still letting a call be answered from the one place
    /// that can read the stream.
    ///
    /// `Box<dyn Fn>` rather than a generic parameter, because that would put the handler's type into
    /// [`WorkerChannel`]'s signature and therefore into every function that touches a channel — the
    /// handshake, the pool, the tests — for a callback only the read loop calls. One allocation per
    /// worker, at boot.
    ///
    /// Absent means a `CALL` is answered with a refusal rather than ignored, which is what a worker
    /// built by a caller that registered no methods should get: a dropped call leaves the server
    /// waiting until its deadline, and a deadline is a kill.
    call_handler: Option<Box<CallHandler>>,
}

/// Answers a [`Call`] that arrived while a request was in flight.
///
/// `Send` because a channel is moved to the exchange thread, and `Fn` rather than `FnMut` because the
/// handler is shared by every call in the worker's life and has no per-call state of its own — anything
/// it accumulates belongs behind its own lock.
pub type CallHandler = dyn Fn(&Call) -> Return + Send;

impl<W: Write, R: Read> WorkerChannel<W, R> {
    /// Wrap a writer (the worker's stdin) and a reader (its stdout).
    pub fn new(writer: W, reader: R) -> Self {
        WorkerChannel {
            writer,
            reader,
            next_request_id: crate::FIRST_REQUEST_ID,
            logs: Vec::new(),
            metrics: Vec::new(),
            log_base: 0,
            metric_base: 0,
            payload: Vec::new(),
            scratch: Vec::new(),
            streaming: None,
            checksum: Checksum::Required,
            offer_no_checksum: false,
            call_handler: None,
        }
    }

    /// Install what answers a `CALL` that arrives while a request is in flight.
    ///
    /// Set once, by whoever built the channel, before the first request. See
    /// [`WorkerChannel::call_handler`] for why this is a callback rather than a registry.
    pub fn set_call_handler(&mut self, handler: Box<CallHandler>) {
        self.call_handler = Some(handler);
    }

    /// The checksum policy in force, which is [`Checksum::Required`] until the handshake.
    pub fn checksum_policy(&self) -> Checksum {
        self.checksum
    }

    /// Offer, in `HELLO`, to let this worker omit the per-frame checksum.
    ///
    /// An offer and not a decision: the policy in force does not change until the worker
    /// answers with `no_checksum` in its `HELLO_ACK`, and it never changes at all if the
    /// worker does not understand the field. Must be called before
    /// [`WorkerChannel::handshake`], because that is the only frame the offer is made in.
    pub fn offer_no_checksum(&mut self, offer: bool) {
        self.offer_no_checksum = offer;
    }

    /// Push everything written so far through to the writer.
    ///
    /// A no-op for an unbuffered writer; the meaningful call for a [`BufWriter`]. The channel
    /// never flushes on its own — [`write_frame`] does it after each frame, because whether a
    /// frame may be batched depends on what follows it, which only the caller knows.
    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    /// The request id that will be used next.
    pub fn next_request_id(&self) -> u32 {
        self.next_request_id
    }

    /// Log lines seen so far, including those collected during requests.
    pub fn take_logs(&mut self) -> Vec<LogRecord> {
        std::mem::take(&mut self.logs)
    }

    /// Metric samples seen so far.
    pub fn take_metrics(&mut self) -> Vec<MetricRecord> {
        std::mem::take(&mut self.metrics)
    }

    /// Log lines this worker has emitted and not yet taken.
    pub fn logs(&self) -> &[LogRecord] {
        &self.logs
    }

    /// Log lines the response being streamed has produced so far.
    pub fn streamed_logs(&self) -> &[LogRecord] {
        match &self.streaming {
            Some(streaming) => {
                let start = streaming.log_mark.saturating_sub(self.log_base) as usize;
                &self.logs[start.min(self.logs.len())..]
            }
            None => &self.logs,
        }
    }

    /// Metric samples the response being streamed has produced so far.
    pub fn streamed_metrics(&self) -> &[MetricRecord] {
        match &self.streaming {
            Some(streaming) => {
                let start = streaming.metric_mark.saturating_sub(self.metric_base) as usize;
                &self.metrics[start.min(self.metrics.len())..]
            }
            None => &self.metrics,
        }
    }

    /// Metric samples this worker has emitted and not yet taken.
    pub fn metrics(&self) -> &[MetricRecord] {
        &self.metrics
    }

    /// Perform the handshake: send `HELLO`, require a matching `HELLO_ACK`.
    ///
    /// The version check happens here, at boot, rather than on the first request
    /// — a mismatched SDK is a configuration problem and should look like one.
    pub fn handshake(&mut self) -> Result<HelloAck> {
        let hello = Hello {
            protocol_version: crate::PROTOCOL_VERSION,
            no_checksum: self.offer_no_checksum,
        };
        self.send_json(MessageType::Hello, crate::UNSOLICITED, &hello, 0)?;

        let (header, payload) = self.expect(MessageType::HelloAck, "handshake")?;
        let ack: HelloAck = Json::decode(&payload)?;
        if ack.protocol_version != crate::PROTOCOL_VERSION {
            return Err(WorkerError::UnsupportedVersion {
                found: ack.protocol_version,
                expected: crate::PROTOCOL_VERSION,
            });
        }

        // Adopt the policy only now, and only when it was offered: an `ack` from a worker that
        // did not understand the field decodes as `false`, and one from a worker that refused is
        // `false` too. Either way this end keeps verifying, which is the safe direction — a
        // worker cannot be sent unchecked frames it never agreed to.
        let adopted = Checksum::from_handshake(self.offer_no_checksum, ack.no_checksum);
        if self.offer_no_checksum && !ack.no_checksum {
            tracing::debug!("worker did not accept skipping the checksum; keeping it on");
        }
        self.checksum = adopted;

        tracing::debug!(
            frame = header.message_type as u8,
            php = %ack.php_version,
            sapi = %ack.sapi,
            pid = ack.pid,
            no_checksum = ack.no_checksum,
            stream_request_body = ack.stream_request_body,
            answers_ping = ack.answers_ping,
            "worker handshake complete"
        );
        Ok(ack)
    }

    /// Send a request and collect its whole response.
    ///
    /// Blocking by design: the pool gives each worker a thread so a slow
    /// application cannot stall a listener, and the pipe read itself has no
    /// portable timeout — the pool enforces one by killing the worker, which
    /// unblocks the read on every platform.
    pub fn request(&mut self, request: &RequestHeader, body: &[u8]) -> Result<WorkerResponse> {
        self.request_staged(request, body, |_| {})
    }

    /// Send one job and collect the consumer's terminal answer.
    ///
    /// The mirror of [`WorkerChannel::request_encoded`] and deliberately not that function with a
    /// different frame type. Three things differ, and each is the reason this exists:
    ///
    /// - **Nothing is collected but the terminal frame.** A request's answer is a head, a body and an
    ///   `END`; a job's is one `ACK`, because a consumer's output is a log line rather than a response
    ///   body and a job has no HTTP status to report.
    /// - **`LOG` and `METRIC` are absorbed, not attached.** They still accumulate on the channel for a
    ///   scrape, but there is no response object to hang them on, and inventing one would make a job
    ///   look like a request that happened to have no body.
    /// - **An `ERROR` frame is not fatal when it is recoverable**, which it already is not for a
    ///   request — the arm below is shared for that reason.
    ///
    /// The stage reporting is the same mechanism a request uses, and for the same reason: a failure
    /// while writing means the job never reached the consumer and the server may requeue it, while a
    /// failure while reading means the consumer may be running it right now and only the lease can
    /// resolve that. See `docs/worker-protocol.md`'s *server's side of the contract*.
    pub fn job(
        &mut self,
        head: JobHeader,
        body: &[u8],
        mut on_stage: impl FnMut(RequestStage),
    ) -> Result<Ack> {
        let request_id = self.take_request_id();
        // The length is stamped from the bytes about to be framed, so the declaration and the frames
        // cannot disagree — the same rule `send_request` follows, and for the same reason: a caller that
        // could set this could set it wrong, and the consumer would then read the wrong number of bytes.
        let head = JobHeader {
            body_len: body.len() as u64,
            ..head
        };
        let payload = Json::encode(&head)?;

        on_stage(RequestStage::Sending);
        self.send_frame(MessageType::Job, request_id, &payload, 0)?;
        self.send_body(request_id, body)?;

        on_stage(RequestStage::Reading);
        self.collect_job(request_id)
    }

    /// Allocate a request id, reserving 0 for unsolicited frames.
    ///
    /// Wraps rather than overflowing; the wrap skips [`crate::UNSOLICITED`] so an id is
    /// never spent on the value that means "not a request". Named `take_` rather than
    /// `next_` so it does not read like the [`WorkerChannel::next_request_id`] accessor it
    /// sits next to — this one advances, that one only looks.
    fn take_request_id(&mut self) -> u32 {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == crate::UNSOLICITED {
            self.next_request_id = crate::FIRST_REQUEST_ID;
        }
        request_id
    }

    /// Write the request frame, declaring `body_len` for the body frames that follow.
    ///
    /// The length is stamped in here, from the bytes that are about to be framed, so the declared
    /// length and the bytes sent cannot disagree. That used to be done with
    /// `RequestHeader { body_len, ..request.clone() }`, which deep-cloned five `String`s and two
    /// more per header on every request to change one integer; the borrowed view in
    /// [`RequestHeaderJson`] serializes to byte-identical JSON without copying anything, and into
    /// this channel's own buffer rather than a `Vec` per request.
    fn send_request<I, P>(&mut self, head: RequestHeaderJson<'_, I, P>, body: &[u8]) -> Result<u32>
    where
        I: Iterator<Item = P> + Clone,
        P: serde::Serialize,
    {
        let request_id = self.take_request_id();
        // Taken out of `self` for the duration of the write, so `self` can still be borrowed
        // mutably to write the frame while the buffer is in hand.
        let mut payload = std::mem::take(&mut self.payload);
        payload.clear();
        let head = RequestHeaderJson {
            body_len: Some(body.len() as u64),
            ..head
        };

        let mut outcome = Json::encode_into(&mut payload, &head);
        if outcome.is_ok() {
            outcome = self.send_frame(MessageType::Request, request_id, &payload, 0);
        }
        if outcome.is_ok() {
            outcome = self.send_body(request_id, body);
        }

        // Home on every path, including a failure: a failed request must not cost the next one
        // its capacity.
        self.payload = payload;
        outcome.map(|()| request_id)
    }

    /// Send a request whose body arrives in pieces, ending at a `LAST` frame.
    ///
    /// # Why this is a separate function rather than a mode of [`Self::send_request`]
    ///
    /// `send_request` declares the body's length because it holds the whole body, and that
    /// declaration is what lets a worker size its buffer once and check it arrived complete. Here
    /// the length *cannot* be known — the bytes are still on the client's socket — so the head goes
    /// out with `body_len` absent and the `STREAMED` bit set, and `LAST` becomes the only end
    /// signal. The two spellings stay apart for the reason
    /// [`flags::STREAMED`](crate::header::flags::STREAMED) gives: a `body_len` of `0` already means
    /// a correctly empty body.
    ///
    /// `chunks` is called until it reports end-of-input, and each piece is written out before the
    /// next is asked for. That ordering is the whole point: a caller reading those pieces from a
    /// client socket applies backpressure to the client, so a 1 GB upload costs one frame's buffer
    /// rather than 1 GB. A caller that collected the pieces into a `Vec` first would get identical
    /// bytes on the wire and all of the memory back.
    ///
    /// A worker must have advertised [`HelloAck::stream_request_body`] before this is called;
    /// nothing here can check that, because the capability lives on the pool's side of the thread
    /// boundary. `Exchange::StreamedRequest` is the only caller and the pool gates it there.
    pub fn request_encoded_streaming(
        &mut self,
        head: Vec<u8>,
        mut chunks: impl FnMut() -> Result<Option<Vec<u8>>>,
        mut on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        let request_id = self.take_request_id();

        on_stage(RequestStage::Sending);
        self.send_frame(MessageType::Request, request_id, &head, flags::STREAMED)?;

        // The frames are written as they are produced. `LAST` goes on whichever frame ends the
        // body, which for an empty one is a zero-length frame — a streamed request that happens to
        // have no body still has to say so, or the worker waits for one that will never come.
        loop {
            let chunk = match chunks() {
                Ok(chunk) => chunk,
                Err(err) => {
                    // **The head is already on the wire with `STREAMED` set**, so this worker is
                    // mid-request and cannot be reused: it is waiting for `LAST` and would read the
                    // next request's frames as this body. The caller kills the slot on a fatal
                    // error, and an incomplete stream is fatal for exactly this reason.
                    return Err(err);
                }
            };
            match chunk {
                // An empty piece carries no information, and a stream of them would spin here.
                Some(bytes) if bytes.is_empty() => continue,
                Some(bytes) => self.send_frame(MessageType::Body, request_id, &bytes, 0)?,
                None => {
                    // Terminal frame, empty when nothing was sent. `LAST` is the only end signal
                    // for a streamed body, so it is written even for an empty one.
                    self.send_frame(MessageType::Body, request_id, &[], flags::LAST)?;
                    break;
                }
            }
        }

        on_stage(RequestStage::Reading);
        self.collect_response(request_id)
    }

    /// Send a request whose head was encoded on the caller's side of the thread boundary.
    ///
    /// This is how the pool reaches the channel, and it is decided by where the two halves live.
    /// The pool's head *borrows* the CGI environment — that is the point of `borrowed_request`,
    /// which exists so a request does not build nine `String`s that are dropped unread — and a
    /// borrow cannot travel to the exchange thread, because on a timeout the thread outlives the
    /// call that made it. So the head arrives already encoded, as bytes.
    ///
    /// That costs one `Vec` per request, so the head's allocation moves rather than disappears.
    /// It is still worth doing, because the exchange already copied the body into a `Vec` to move
    /// it across: the head is now carried in that same copy, and the request pays one buffer where
    /// the owned translation paid eleven.
    ///
    /// The JSON goes straight out as the `REQUEST` payload — no framing, no re-serialization — and
    /// the worker cannot tell which side of the process boundary encoded it.
    pub fn request_encoded(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        mut on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        let request_id = self.take_request_id();

        // Everything up to the last byte of the body is the send phase. The callbacks are
        // reported before returning, so a failure that happens *during* the write is still
        // attributed to `Sending`.
        on_stage(RequestStage::Sending);
        self.send_frame(MessageType::Request, request_id, &head, 0)?;
        self.send_body(request_id, body)?;

        on_stage(RequestStage::Reading);
        self.collect_response(request_id)
    }

    /// The same request, with the send and receive phases kept apart.
    ///
    /// The two failure modes look nearly identical on the wire but prove different
    /// things, and a caller that may retry the request has to know which happened:
    ///
    /// - A failure in [`RequestStage::Sending`] means the `REQUEST` frame or one of
    ///   its body frames could not be written. Nothing was delivered, so replaying
    ///   the request cannot execute it twice — for *any* method.
    /// - A failure in [`RequestStage::Reading`] means the request was written in
    ///   full and the answer was not read. The application may be running it right
    ///   now, so a replay is a second execution and only an idempotent method can
    ///   accept that.
    ///
    /// [`WorkerChannel::request`] is the version for callers that cannot retry and
    /// do not care which phase failed.
    pub fn request_staged(
        &mut self,
        request: &RequestHeader,
        body: &[u8],
        mut on_stage: impl FnMut(RequestStage),
    ) -> Result<WorkerResponse> {
        // Everything up to the last byte of the body is the send phase. The callbacks are
        // reported before returning, so a failure that happens *during* the write is still
        // attributed to `Sending`.
        on_stage(RequestStage::Sending);
        let request_id = self.send_request(request.draft(Some(body.len() as u64)), body)?;

        on_stage(RequestStage::Reading);
        self.collect_response(request_id)
    }

    /// Ask a worker for its health without serving a request.
    ///
    /// The keepalive the pool runs on an idle slot, and the reason it exists: a worker's read on
    /// its channel can carry a deadline (`default_socket_timeout` in PHP, `settimeout` in Python),
    /// and a deadline that lands on an *idle* read cannot be told from the server closing the
    /// channel — both return end-of-file. An SDK that reads it that way ends the worker, so a pool
    /// left quiet past the deadline loses every slot at once. A `PING` inside that window is what
    /// keeps the read from ever being idle, and it costs one frame per period.
    ///
    /// Telemetry cannot reach the match below: `expect_any` absorbs log and
    /// metric frames before returning, so the only thing that arrives here is a
    /// real `PONG` — or a genuine mistake.
    pub fn ping(&mut self) -> Result<()> {
        self.send_json(MessageType::Ping, crate::UNSOLICITED, &(), 0)?;
        let (header, _payload) = self.expect_any("a ping answer")?;
        match header.message_type {
            MessageType::Pong => Ok(()),
            other => Err(WorkerError::NotA {
                expected: MessageType::Pong.name(),
                actual: other,
            }),
        }
    }

    /// Ask a worker to stop accepting work and exit when it is idle.
    pub fn drain(&mut self) -> Result<()> {
        self.control(&Control::Drain)
    }

    /// Ask a worker to exit immediately.
    pub fn shutdown(&mut self) -> Result<()> {
        self.control(&Control::Shutdown)
    }

    /// Send a control message and wait for its acknowledgement.
    ///
    /// As in [`WorkerChannel::ping`], telemetry is absorbed before it can reach
    /// this match.
    pub fn control(&mut self, control: &Control) -> Result<()> {
        self.send_json(MessageType::Control, crate::UNSOLICITED, control, 0)?;
        let (header, payload) = self.expect_any("a control acknowledgement")?;
        match header.message_type {
            MessageType::ControlAck => Ok(()),
            MessageType::Error => {
                let report: ErrorReport = Json::decode(&payload)?;
                Err(WorkerError::Remote {
                    message: report.message,
                })
            }
            other => Err(WorkerError::NotA {
                expected: MessageType::ControlAck.name(),
                actual: other,
            }),
        }
    }

    /// Read frames until the request is finished.
    ///
    /// The frame buffer is taken out of `self` for the duration, as `send_request` takes the
    /// payload buffer and for the same reason: the loop needs `&mut self` (for `absorb_log`)
    /// while the bytes it is reading live in a buffer owned by `self`. It goes home on every
    /// path, so a request that fails does not cost the next one its capacity.
    fn collect_response(&mut self, request_id: u32) -> Result<WorkerResponse> {
        let mut frame_buffer = std::mem::take(&mut self.scratch);
        let outcome = self.read_response(request_id, &mut frame_buffer);
        self.scratch = frame_buffer;
        outcome
    }

    /// The read loop of [`WorkerChannel::collect_response`].
    fn read_response(
        &mut self,
        request_id: u32,
        frame_buffer: &mut Vec<u8>,
    ) -> Result<WorkerResponse> {
        let mut response = WorkerResponse::default();
        let mut have_head = false;
        let mut streamed = false;
        let mut body = Vec::new();
        let mut expected_body = 0u64;
        let mut seen_last_body = false;
        // Unsolicited telemetry accumulates in the channel's lifetime buffers as
        // it arrives; remembering where this request started separates "the logs
        // this request produced" from "the logs this worker has ever produced".
        let log_mark = self.log_base + self.logs.len() as u64;
        let metric_mark = self.metric_base + self.metrics.len() as u64;

        loop {
            // Reuses one buffer for every frame, so a response costs no per-frame allocation
            // and no per-frame zero-fill. The bytes are consumed (copied into the body, or
            // decoded) before the next read overwrites them.
            let policy = self.checksum;
            let Some((header, len)) =
                Header::read_into_with(&mut self.reader, frame_buffer, policy)?
            else {
                return Err(WorkerError::Closed(format!(
                    "the worker closed its output while answering request {request_id}"
                )));
            };
            let payload = &frame_buffer[..len];

            match header.message_type {
                MessageType::Response => {
                    if header.request_id != request_id {
                        return Err(WorkerError::WrongRequestId {
                            expected: request_id,
                            actual: header.request_id,
                        });
                    }
                    if have_head {
                        return Err(WorkerError::Remote {
                            message: format!("request {request_id} was answered twice"),
                        });
                    }
                    let head: ResponseHead = Json::decode(payload)?;
                    // **A streamed head is read here too, and has to be.** `request_streamed` is
                    // the caller that *wants* a stream; this loop is the caller that cannot have
                    // one — the FastCGI front-end relays whole records, and `Backend::request`
                    // returns a `Response`. A worker does not know which kind of caller it is
                    // talking to, so it may legitimately answer a buffered request with a
                    // `STREAMED` head, and refusing that would make one deployment's front-end
                    // decide whether an application's response is legal.
                    //
                    // What changes is only the end signal: `body_len` is not authoritative, so the
                    // length check below is skipped and `LAST` becomes the one that matters. The
                    // memory cost is the same as buffering any other response, which is exactly what
                    // this caller asked for.
                    streamed = header.flags & flags::STREAMED != 0;
                    if !streamed {
                        // The head arrives before the body, so the body can be sized once instead
                        // of regrowing frame by frame. The declaration is checked against what
                        // actually arrives below, and the reservation is capped, so a worker that
                        // declares a length it does not send cannot make this allocate it.
                        let declared = usize::try_from(head.body_len).unwrap_or(usize::MAX);
                        if declared <= BODY_RESERVE_LIMIT {
                            body.reserve(declared);
                        }
                        expected_body = head.body_len;
                    }
                    response.head = head;
                    have_head = true;
                }
                MessageType::Body => {
                    if header.request_id != request_id {
                        return Err(WorkerError::WrongRequestId {
                            expected: request_id,
                            actual: header.request_id,
                        });
                    }
                    if !have_head {
                        return Err(WorkerError::Remote {
                            message: format!("request {request_id} sent a body before its head"),
                        });
                    }
                    body.extend_from_slice(payload);
                    if header.flags & flags::LAST != 0 {
                        seen_last_body = true;
                    }
                }
                MessageType::End => {
                    if header.request_id != request_id {
                        return Err(WorkerError::WrongRequestId {
                            expected: request_id,
                            actual: header.request_id,
                        });
                    }
                    response.end = Json::decode(payload)?;
                    break;
                }
                MessageType::Log => self.absorb_log(payload),
                MessageType::Metric => self.absorb_metric(payload),
                MessageType::Event => {
                    tracing::trace!(request_id = header.request_id, "worker sent an event");
                }
                MessageType::Call => {
                    // Handled *before* the catch-all below, which treats an unexpected type as fatal.
                    // A call is not an unexpected frame: it is the application asking for something
                    // while its request is in flight, and it is answered rather than failed.
                    //
                    // The server allocated this id from the far end of the range (see
                    // `FIRST_CALL_ID`), so a call arriving under a request's id is a bug on the wire
                    // rather than something to serve — answered with an error rather than dropped,
                    // because a dropped call leaves the worker waiting until its own deadline.
                    let call: Call = Json::decode(payload)?;
                    let answer = match &self.call_handler {
                        Some(handler) if header.request_id >= crate::FIRST_CALL_ID_HALF => {
                            // `catch_unwind` because the handler runs *here*, on the exchange thread
                            // that owns this worker's pipes for its whole life: an escaping panic would
                            // poison the channel and take the worker with it, and the failure mode
                            // would be a request path that dies with no log line saying why. A panic is
                            // a bug in a handler, and the right answer is a refused call.
                            //
                            // `AssertUnwindSafe` because the closure captures `&Call` and a `&dyn Fn`;
                            // neither is mutated, and the whole point is that a panicking handler must
                            // not be allowed to leave the channel in a state we then trust.
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handler(&call)
                            }))
                            .unwrap_or_else(|_| {
                                tracing::error!(
                                    call = %call.name,
                                    "a call handler panicked; the call is refused"
                                );
                                Return::refused("the call handler panicked")
                            })
                        }
                        Some(_) => Return::refused(format!(
                            "call {} arrived with request id {}, which is a request's range",
                            call.name, header.request_id
                        )),
                        None => Return::refused(format!(
                            "no call handler is installed, so {} cannot be served",
                            call.name
                        )),
                    };
                    self.send_json(MessageType::Return, header.request_id, &answer, 0)?;
                }
                MessageType::Error => {
                    let report: ErrorReport = Json::decode(payload)?;
                    if report.recoverable {
                        tracing::warn!(%report.message, "worker reported a recoverable error");
                    } else {
                        return Err(WorkerError::Remote {
                            message: report.message,
                        });
                    }
                }
                other => {
                    return Err(WorkerError::NotA {
                        expected: "a response frame",
                        actual: other,
                    })
                }
            }
        }

        if !have_head {
            return Err(WorkerError::Remote {
                message: format!("request {request_id} ended without a response head"),
            });
        }
        // Two independent checks, because either one catching a bug is cheaper
        // than debugging a truncated response in production. **Neither applies to a streamed head**:
        // there is no declared length to compare against, and `LAST` is checked instead — which is
        // the same trade `next_chunk` makes, for the same reason.
        if streamed {
            // A `STREAMED` head that also declared a length is a worker bug: the sender and the
            // reader disagree about the body's end signal. Refused rather than resolved, exactly as
            // `request_streamed` refuses it, so the two readers cannot disagree about what is legal.
            if response.head.body_len != 0 {
                return Err(WorkerError::Remote {
                    message: format!(
                        "request {request_id} set STREAMED and declared {} body bytes; a streamed \
                         response declares no length",
                        response.head.body_len
                    ),
                });
            }
            if !seen_last_body {
                return Err(WorkerError::Remote {
                    message: format!(
                        "request {request_id} ended a streamed body without a LAST frame"
                    ),
                });
            }
        } else {
            if body.len() as u64 != expected_body {
                return Err(WorkerError::Remote {
                    message: format!(
                        "request {request_id} declared {} body bytes but sent {}",
                        expected_body,
                        body.len()
                    ),
                });
            }
            if expected_body > 0 && !seen_last_body {
                return Err(WorkerError::Remote {
                    message: format!("request {request_id} did not flag its last body frame"),
                });
            }
        }

        response.body = body;
        // Cloned rather than moved: the channel's buffers are documented as the
        // lifetime view (`take_logs`), so a caller that wants everything the
        // worker ever said keeps getting it, while a caller that wants this
        // request's telemetry finds it on the response.
        let log_start = log_mark.saturating_sub(self.log_base) as usize;
        let metric_start = metric_mark.saturating_sub(self.metric_base) as usize;
        response.logs = self.logs[log_start.min(self.logs.len())..].to_vec();
        response.metrics = self.metrics[metric_start.min(self.metrics.len())..].to_vec();
        Ok(response)
    }

    /// Read frames until a job's terminal `ACK` arrives.
    ///
    /// A separate loop from [`WorkerChannel::read_response`] rather than a mode of it, because the two
    /// accept different frames and refusing a frame is the whole point of having the loop: a `RESPONSE`
    /// arriving while a job is in flight means the worker has confused two exchanges, and the honest
    /// answer is a fatal protocol error rather than a guess about which it meant.
    ///
    /// The frame buffer is taken and put back on every path, exactly as `collect_response` does, so a
    /// failed job does not cost the next one its capacity.
    fn collect_job(&mut self, request_id: u32) -> Result<Ack> {
        let mut frame_buffer = std::mem::take(&mut self.scratch);
        let outcome = self.read_job(request_id, &mut frame_buffer);
        self.scratch = frame_buffer;
        outcome
    }

    /// The read loop of [`WorkerChannel::collect_job`].
    fn read_job(&mut self, request_id: u32, frame_buffer: &mut Vec<u8>) -> Result<Ack> {
        loop {
            let policy = self.checksum;
            let Some((header, len)) =
                Header::read_into_with(&mut self.reader, frame_buffer, policy)?
            else {
                return Err(WorkerError::Closed(format!(
                    "the worker closed its output while answering job {request_id}"
                )));
            };
            let payload = &frame_buffer[..len];

            match header.message_type {
                MessageType::Ack => {
                    if header.request_id != request_id {
                        return Err(WorkerError::WrongRequestId {
                            expected: request_id,
                            actual: header.request_id,
                        });
                    }
                    return Json::decode(payload);
                }
                // Telemetry is absorbed wherever it appears, and is *not* attached to anything: a job
                // has no response object, and a scrape reads the channel's lifetime buffers anyway.
                MessageType::Log => self.absorb_log(payload),
                MessageType::Metric => self.absorb_metric(payload),
                MessageType::Event => {
                    tracing::trace!(request_id = header.request_id, "worker sent an event");
                }
                // A call is served here for the same reason it is served during a request: the handler
                // runs on the exchange thread, and a consumer mid-job is as entitled to reach the
                // server as a request handler is. Without this arm a consumer that cached something
                // while handling a job would deadlock until its lease ran out.
                MessageType::Call => {
                    let call: Call = Json::decode(payload)?;
                    let answer = match &self.call_handler {
                        Some(handler) if header.request_id >= crate::FIRST_CALL_ID_HALF => {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handler(&call)
                            }))
                            .unwrap_or_else(|_| {
                                tracing::error!(
                                    call = %call.name,
                                    "a call handler panicked; the call is refused"
                                );
                                Return::refused("the call handler panicked")
                            })
                        }
                        Some(_) => Return::refused(format!(
                            "call {} arrived with request id {}, which is a request's range",
                            call.name, header.request_id
                        )),
                        None => Return::refused(format!(
                            "no call handler is installed, so {} cannot be served",
                            call.name
                        )),
                    };
                    self.send_json(MessageType::Return, header.request_id, &answer, 0)?;
                }
                MessageType::Error => {
                    let report: ErrorReport = Json::decode(payload)?;
                    if report.recoverable {
                        tracing::warn!(%report.message, "worker reported a recoverable error");
                    } else {
                        return Err(WorkerError::Remote {
                            message: report.message,
                        });
                    }
                }
                other => {
                    return Err(WorkerError::NotA {
                        expected: "a job acknowledgement",
                        actual: other,
                    })
                }
            }
        }
    }

    /// Send the body as `Body` frames, flagging the last one.
    fn send_body(&mut self, request_id: u32, body: &[u8]) -> Result<()> {
        if body.is_empty() {
            return Ok(());
        }

        let checksum = self.checksum;
        let mut chunks = body.chunks(MAX_BODY_CHUNK).peekable();
        while let Some(chunk) = chunks.next() {
            let last = chunks.peek().is_none();
            let mut header = Header::with_checksum(MessageType::Body, request_id, chunk, checksum)?;
            if last {
                header.flags |= flags::LAST;
            }
            write_frame(&mut self.writer, &header, chunk)?;
        }
        Ok(())
    }

    /// Serialize `value` and write it as one frame.
    ///
    /// The counterpart of [`WorkerChannel::send_frame`] for a caller that holds a value rather
    /// than bytes. The pool relays a control frame it built elsewhere through the other one.
    pub fn send_json<T: serde::Serialize>(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        value: &T,
        extra_flags: u16,
    ) -> Result<()> {
        let payload = Json::encode(value)?;
        self.send_frame(message_type, request_id, &payload, extra_flags)
    }

    /// Write one frame from a payload that is already encoded.
    ///
    /// The counterpart of [`WorkerChannel::send_json`] for a caller that holds
    /// bytes rather than a value — the pool relays a serialized control frame it
    /// built elsewhere, and re-encoding it here would mean this crate's server
    /// side needed a serializer of its own.
    pub fn send_frame(
        &mut self,
        message_type: MessageType,
        request_id: u32,
        payload: &[u8],
        extra_flags: u16,
    ) -> Result<()> {
        let mut header = Header::with_checksum(message_type, request_id, payload, self.checksum)?;
        header.flags |= extra_flags;
        write_frame(&mut self.writer, &header, payload)
    }

    /// Read one frame, tolerating nothing: a malformed frame is an error.
    pub fn read_frame(&mut self) -> Result<Option<Frame>> {
        let policy = self.checksum;
        let Some((header, payload)) = Header::read_frame_with(&mut self.reader, policy)? else {
            return Ok(None);
        };
        Ok(Some(Frame { header, payload }))
    }

    /// Read one frame, requiring a specific type.
    fn expect(&mut self, expected: MessageType, what: &'static str) -> Result<(Header, Vec<u8>)> {
        let (header, payload) = self.expect_any(what)?;
        if header.message_type != expected {
            return Err(WorkerError::NotA {
                expected: expected.name(),
                actual: header.message_type,
            });
        }
        Ok((header, payload))
    }

    /// Read one frame, absorbing telemetry and refusing a clean close.
    fn expect_any(&mut self, what: &'static str) -> Result<(Header, Vec<u8>)> {
        loop {
            let Some(frame) = self.read_frame()? else {
                return Err(WorkerError::Closed(format!(
                    "the worker closed its output while sending {what}"
                )));
            };
            match frame.header.message_type {
                MessageType::Log => self.absorb_log(&frame.payload),
                MessageType::Metric => self.absorb_metric(&frame.payload),
                _ => return Ok((frame.header, frame.payload)),
            }
        }
    }

    fn absorb_log(&mut self, payload: &[u8]) {
        match Json::decode::<LogRecord>(payload) {
            Ok(record) => {
                tracing::debug!(level = %record.level, "worker: {}", record.message);
                push_bounded(&mut self.logs, &mut self.log_base, record);
            }
            // A log line is not worth failing a request over.
            Err(err) => tracing::warn!(%err, "ignoring an unreadable worker log record"),
        }
    }

    fn absorb_metric(&mut self, payload: &[u8]) {
        match Json::decode::<MetricRecord>(payload) {
            Ok(record) => push_bounded(&mut self.metrics, &mut self.metric_base, record),
            Err(err) => tracing::warn!(%err, "ignoring an unreadable worker metric"),
        }
    }

    /// Read one frame, answering the parts of the protocol that are not the response's.
    ///
    /// One implementation for the buffered and the streamed loop, because the four things it absorbs
    /// — telemetry, events, calls and recoverable errors — have to behave identically in both.
    /// Written twice they would eventually differ, and the difference would be a call that is
    /// answered while a body is buffered and dropped while it is streamed.
    ///
    /// `what` names the exchange in the closed-stream error, so a job and a request each say which
    /// one ended. `Ok(None)` is a frame that was entirely absorbed.
    fn read_one(
        &mut self,
        request_id: u32,
        frame_buffer: &mut Vec<u8>,
        what: &str,
    ) -> Result<Option<ResponseFrame>> {
        let policy = self.checksum;
        let Some((header, len)) = Header::read_into_with(&mut self.reader, frame_buffer, policy)?
        else {
            return Err(WorkerError::Closed(format!(
                "the worker closed its output while {what} request {request_id}"
            )));
        };
        // Copied out where the caller keeps it, because the next read overwrites the buffer.
        let payload = frame_buffer[..len].to_vec();

        let answer = match header.message_type {
            MessageType::Response => {
                if header.request_id != request_id {
                    return Err(WorkerError::WrongRequestId {
                        expected: request_id,
                        actual: header.request_id,
                    });
                }
                Some(ResponseFrame::Response(
                    Json::decode(&payload)?,
                    header.flags & flags::STREAMED != 0,
                ))
            }
            MessageType::Body => {
                if header.request_id != request_id {
                    return Err(WorkerError::WrongRequestId {
                        expected: request_id,
                        actual: header.request_id,
                    });
                }
                Some(ResponseFrame::Body(
                    payload,
                    header.flags & flags::LAST != 0,
                ))
            }
            MessageType::End => {
                if header.request_id != request_id {
                    return Err(WorkerError::WrongRequestId {
                        expected: request_id,
                        actual: header.request_id,
                    });
                }
                Some(ResponseFrame::End(Json::decode(&payload)?))
            }
            MessageType::Log => {
                self.absorb_log(&payload);
                None
            }
            MessageType::Metric => {
                self.absorb_metric(&payload);
                None
            }
            MessageType::Event => {
                tracing::trace!(request_id = header.request_id, "worker sent an event");
                None
            }
            MessageType::Call => {
                self.answer_call(&header, &payload)?;
                None
            }
            MessageType::Error => {
                let report: ErrorReport = Json::decode(&payload)?;
                if report.recoverable {
                    tracing::warn!(%report.message, "worker reported a recoverable error");
                    None
                } else {
                    return Err(WorkerError::Remote {
                        message: report.message,
                    });
                }
            }
            other => {
                return Err(WorkerError::NotA {
                    expected: "a response frame",
                    actual: other,
                })
            }
        };
        Ok(answer)
    }

    /// Serve a `CALL` that arrived while a request was in flight.
    fn answer_call(&mut self, header: &Header, payload: &[u8]) -> Result<()> {
        let call: Call = Json::decode(payload)?;
        let answer = match &self.call_handler {
            Some(handler) if header.request_id >= crate::FIRST_CALL_ID_HALF => {
                // `catch_unwind` because the handler runs *here*, on the exchange thread that owns
                // this worker's pipes for its whole life: an escaping panic would poison the channel
                // and take the worker with it, and the failure mode would be a request path that
                // dies with no log line saying why.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&call)))
                    .unwrap_or_else(|_| {
                        tracing::error!(
                            call = %call.name,
                            "a call handler panicked; the call is refused"
                        );
                        Return::refused("the call handler panicked")
                    })
            }
            Some(_) => Return::refused(format!(
                "call {} arrived with request id {}, which is a request's range",
                call.name, header.request_id
            )),
            None => Return::refused(format!(
                "no call handler is installed, so {} cannot be served",
                call.name
            )),
        };
        self.send_json(MessageType::Return, header.request_id, &answer, 0)
    }

    /// Send a request and return as soon as its head has arrived, leaving the body to drain.
    ///
    /// # Why this is two phases and not one
    ///
    /// A streamed response has to let the front-end choose a status, a content type and a framing
    /// **before** the first body byte reaches the client. That is the point of streaming, and it is
    /// impossible if the head is only known once the body is complete — which is exactly what
    /// [`WorkerChannel::request`] waits for.
    ///
    /// # The buffered answer is not refused
    ///
    /// A worker that declares a length still has its response read in full and returned as
    /// [`Delivery::Buffered`]. Which arm is taken belongs to the worker and the application, not to
    /// a server guess, so one worker can serve both kinds and the caller never has to know.
    pub fn request_streamed(
        &mut self,
        head: Vec<u8>,
        body: &[u8],
        mut on_stage: impl FnMut(RequestStage),
    ) -> Result<Delivery> {
        let request_id = self.take_request_id();

        on_stage(RequestStage::Sending);
        self.send_frame(MessageType::Request, request_id, &head, 0)?;
        self.send_body(request_id, body)?;

        on_stage(RequestStage::Reading);

        // Read up to and including the head, then stop. Telemetry and calls before it are answered
        // in place by `read_one`, so a worker that logs on the way to its first byte is unaffected.
        loop {
            let mut frame_buffer = std::mem::take(&mut self.scratch);
            let outcome = self.read_one(request_id, &mut frame_buffer, "answering");
            self.scratch = frame_buffer;

            match outcome? {
                Some(ResponseFrame::Response(head, true)) => {
                    if head.body_len != 0 {
                        // Both spellings at once is a worker bug that must not be resolved by
                        // preferring one: the sender and the reader disagree about the body's end
                        // signal, and guessing produces either a truncated body or a frame read as
                        // payload.
                        return Err(WorkerError::Remote {
                            message: format!(
                                "request {request_id} set STREAMED and declared {} body bytes; a \
                                 streamed response declares no length",
                                head.body_len
                            ),
                        });
                    }
                    self.streaming = Some(Streaming {
                        request_id,
                        seen_last: false,
                        ended: None,
                        log_mark: self.log_base + self.logs.len() as u64,
                        metric_mark: self.metric_base + self.metrics.len() as u64,
                    });
                    return Ok(Delivery::Streamed(StreamedHead { head, request_id }));
                }
                Some(ResponseFrame::Response(head, false)) => {
                    self.streaming = None;
                    let mut response = self.collect_body(request_id, head, false)?;
                    response.logs = std::mem::take(&mut self.logs);
                    response.metrics = std::mem::take(&mut self.metrics);
                    return Ok(Delivery::Buffered(response));
                }
                Some(ResponseFrame::Body(_, _)) => return Err(body_before_head(request_id)),
                Some(ResponseFrame::End(end)) => {
                    return Err(WorkerError::Remote {
                        message: format!(
                            "request {request_id} ended without a response head (app status {})",
                            end.app_status
                        ),
                    })
                }
                None => continue,
            }
        }
    }

    /// Whether a streamed body is still on this channel's pipe.
    ///
    /// **A channel mid-stream must not be used for another request**, and must not be returned to a
    /// pool: the frames still on the pipe belong to the response being drained, and the next
    /// exchange would read them as its own. A caller that abandons a stream has to close the channel
    /// — which is what tells the worker its client went away.
    pub fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

    /// Whether the streamed response reached its `END` frame.
    ///
    /// A streamed body ends at `LAST`, and `END` follows it, so **`false` means the body was
    /// truncated**. A front-end must not present that as complete: for HTTP/1.1 the only honest
    /// signal left is closing the connection without the terminating chunk.
    pub fn stream_finished(&self) -> bool {
        self.streaming.as_ref().is_some_and(Streaming::is_finished)
    }

    /// The terminal frame of a drained stream, once it has been read.
    pub fn stream_end(&self) -> Option<&crate::RequestEnd> {
        self.streaming.as_ref()?.ended.as_ref()
    }

    /// The next non-empty body chunk, or `None` when the streamed body is over.
    ///
    /// `None` means `LAST` was seen **and** the terminal `END` was read, so a `None` is the only
    /// signal a caller needs. An empty chunk is never returned: a `BODY` frame with no payload is
    /// legal and carries only `LAST`, and forwarding a zero-length write per chunk is a framing
    /// error to some clients.
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(request_id) = self.streaming.as_ref().map(|s| s.request_id) else {
            return Err(WorkerError::Remote {
                message: "next_chunk was called with no streamed response in progress".to_string(),
            });
        };

        loop {
            if self.streaming.as_ref().is_some_and(Streaming::is_finished) {
                return Ok(None);
            }
            let mut frame_buffer = std::mem::take(&mut self.scratch);
            let outcome = self.read_one(request_id, &mut frame_buffer, "streaming");
            self.scratch = frame_buffer;

            match outcome? {
                Some(ResponseFrame::Body(chunk, last)) => {
                    if let Some(state) = self.streaming.as_mut() {
                        state.seen_last |= last;
                    }
                    if !chunk.is_empty() {
                        return Ok(Some(chunk));
                    }
                }
                // A second head mid-body means the worker began answering a different request on
                // this stream, which is a protocol error rather than something to tolerate.
                Some(ResponseFrame::Response(_, _)) => {
                    return Err(WorkerError::Remote {
                        message: format!("request {request_id} was answered twice"),
                    })
                }
                Some(ResponseFrame::End(end)) => {
                    let seen_last = self.streaming.as_ref().is_some_and(|s| s.seen_last);
                    if !seen_last {
                        // `END` without `LAST` is a worker that did not flag the end of a body it
                        // was streaming. Reported rather than accepted, because accepting it would
                        // make a truncated body look complete — the one thing streaming must never
                        // do.
                        return Err(WorkerError::Remote {
                            message: format!(
                                "request {request_id} ended a streamed body without a LAST frame"
                            ),
                        });
                    }
                    if let Some(state) = self.streaming.as_mut() {
                        state.ended = Some(end);
                    }
                    return Ok(None);
                }
                None => continue,
            }
        }
    }

    /// Read a response body to its `END`, given a head already decoded.
    ///
    /// The shared buffered tail, including the two independent truncation checks that are the reason
    /// a short body is *detected* rather than presented as complete. `streamed` says the worker sent
    /// `STREAMED`, in which case there is no declared length to check against and the body's size is
    /// whatever arrived.
    fn collect_body(
        &mut self,
        request_id: u32,
        head: ResponseHead,
        streamed: bool,
    ) -> Result<WorkerResponse> {
        let mut response = WorkerResponse {
            head,
            ..WorkerResponse::default()
        };
        let mut body = Vec::new();
        let mut seen_last_body = false;
        if !streamed {
            // The head arrives before the body, so the body can be sized once instead of regrowing
            // frame by frame. The reservation is capped, so a worker that declares a length it does
            // not send cannot make this allocate it.
            let declared = usize::try_from(response.head.body_len).unwrap_or(usize::MAX);
            if declared <= BODY_RESERVE_LIMIT {
                body.reserve(declared);
            }
        }
        let expected_body = if streamed { 0 } else { response.head.body_len };

        loop {
            let mut frame_buffer = std::mem::take(&mut self.scratch);
            let outcome = self.read_one(request_id, &mut frame_buffer, "answering");
            self.scratch = frame_buffer;

            match outcome? {
                Some(ResponseFrame::Body(chunk, last)) => {
                    body.extend_from_slice(&chunk);
                    if last {
                        seen_last_body = true;
                    }
                }
                Some(ResponseFrame::End(end)) => {
                    response.end = end;
                    break;
                }
                Some(ResponseFrame::Response(_, _)) => {
                    return Err(WorkerError::Remote {
                        message: format!("request {request_id} was answered twice"),
                    })
                }
                None => continue,
            }
        }

        if body.len() as u64 != expected_body {
            return Err(WorkerError::Remote {
                message: format!(
                    "request {request_id} declared {expected_body} body bytes but sent {}",
                    body.len()
                ),
            });
        }
        if expected_body > 0 && !seen_last_body {
            return Err(WorkerError::Remote {
                message: format!("request {request_id} did not flag its last body frame"),
            });
        }

        response.body = body;
        Ok(response)
    }
}

/// A body frame arrived before the head that describes it.
fn body_before_head(request_id: u32) -> WorkerError {
    WorkerError::Remote {
        message: format!("request {request_id} sent a body before its head"),
    }
}

/// One frame a response loop cares about, after the rest have been absorbed.
enum ResponseFrame {
    /// A response head, and whether it declared its body's length.
    Response(ResponseHead, bool),
    /// One body chunk, and whether it carried `LAST`.
    Body(Vec<u8>, bool),
    /// The terminal frame.
    End(crate::RequestEnd),
}

/// What a request answered with.
///
/// An enum rather than a flag on `WorkerResponse` because the two shapes are genuinely different:
/// one owns the bytes, the other is a state on the channel that the caller drains.
#[derive(Debug)]
pub enum Delivery {
    /// Every byte was read before this was returned. The request is complete.
    Buffered(WorkerResponse),
    /// The head is known and the body is still on the pipe. Drain it with
    /// [`WorkerChannel::next_chunk`], or close the channel.
    Streamed(StreamedHead),
}

/// A response whose body has not been read yet.
///
/// # Why a value rather than a sink holding the channel
///
/// A sink that borrowed the channel would be generic over its `W`/`R`, which would put those
/// parameters into [`Delivery`] and from there into every caller and test — for a type whose only
/// interesting content is a status and some headers. So the pending state lives **on the channel**:
/// this is the head the caller decides framing from, and [`WorkerChannel::next_chunk`] pulls the
/// body through the same channel that serves the next request afterwards. No borrow, no generics,
/// and only one thing can read the pipe either way.
#[derive(Debug, Clone)]
pub struct StreamedHead {
    /// The status and headers, available before any body byte.
    pub head: ResponseHead,
    /// The request id the body frames carry.
    pub request_id: u32,
}

/// Where a channel is in draining a streamed body.
///
/// `None` on the channel means it is not mid-stream, which is the state every buffered request
/// leaves it in.
#[derive(Debug)]
struct Streaming {
    request_id: u32,
    /// Whether the `LAST`-flagged body frame has arrived.
    seen_last: bool,
    /// The terminal frame, once it has been read.
    ended: Option<crate::RequestEnd>,
    log_mark: u64,
    metric_mark: u64,
}

/// Bound on telemetry records kept on one connection, so a long-lived worker that logs per request
/// does not grow the buffers for its whole life. The oldest records are dropped first.
const MAX_TELEMETRY_RECORDS: usize = 1024;

fn push_bounded<T>(buffer: &mut Vec<T>, base: &mut u64, record: T) {
    if buffer.len() >= MAX_TELEMETRY_RECORDS {
        let drop = buffer.len() - MAX_TELEMETRY_RECORDS + 1;
        buffer.drain(..drop);
        *base += drop as u64;
    }
    buffer.push(record);
}

impl Streaming {
    fn is_finished(&self) -> bool {
        self.ended.is_some()
    }
}

/// Writes the low-level helpers tests need.
pub fn write_hello_ack<W: Write>(writer: &mut W, ack: &HelloAck) -> Result<()> {
    let payload = Json::encode(ack)?;
    let header = Header::new(MessageType::HelloAck, crate::UNSOLICITED, &payload)?;
    write_frame(writer, &header, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::{crc32c, HEADER_LEN, PROTOCOL_VERSION};
    use crate::message::{HelloAck, JobOutcome};

    /// Builds the byte stream a worker would send, frame by frame.
    ///
    /// Driving the real codec over a `Cursor` rather than a mock is the point:
    /// these are the same code paths the pool runs over a live pipe.
    #[derive(Default)]
    struct WorkerScript {
        bytes: Vec<u8>,
    }

    impl WorkerScript {
        fn json<T: serde::Serialize>(
            &mut self,
            message_type: MessageType,
            request_id: u32,
            value: &T,
        ) -> &mut Self {
            let payload = Json::encode(value).unwrap();
            let header = Header::new(message_type, request_id, &payload).unwrap();
            write_frame(&mut self.bytes, &header, &payload).unwrap();
            self
        }

        fn body(&mut self, request_id: u32, chunk: &[u8], last: bool) -> &mut Self {
            let mut header = Header::new(MessageType::Body, request_id, chunk).unwrap();
            if last {
                header.flags |= flags::LAST;
            }
            write_frame(&mut self.bytes, &header, chunk).unwrap();
            self
        }

        /// A response head declaring `body_len` bytes.
        fn head(&mut self, request_id: u32, status: u16, body_len: u64) -> &mut Self {
            self.json(
                MessageType::Response,
                request_id,
                &ResponseHead {
                    status,
                    headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                    body_len,
                },
            )
        }

        fn channel(&self) -> WorkerChannel<Vec<u8>, std::io::Cursor<Vec<u8>>> {
            WorkerChannel::new(Vec::new(), std::io::Cursor::new(self.bytes.clone()))
        }
    }

    /// Decode the frames a channel wrote, so tests can assert on the request side.
    fn sent_frames(bytes: &[u8]) -> Vec<(Header, Vec<u8>)> {
        sent_frames_with(bytes, Checksum::Required)
    }

    /// The same, for a channel that may have written frames with no checksum in them.
    fn sent_frames_with(bytes: &[u8], policy: Checksum) -> Vec<(Header, Vec<u8>)> {
        let mut cursor = std::io::Cursor::new(bytes);
        let mut frames = Vec::new();
        while let Some(frame) = Header::read_frame_with(&mut cursor, policy).unwrap() {
            frames.push(frame);
        }
        frames
    }

    /// A worker script that answers `request_id` with exactly `body`.
    fn echoing(body: &str) -> WorkerScript {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, body.len() as u64)
            .body(1, body.as_bytes(), true)
            .json(MessageType::End, 1, &RequestEnd::default());
        script
    }

    /// A worker script that streams `chunks` for request 1, declaring no length.
    fn streaming(chunks: &[&str], last: bool) -> WorkerScript {
        let mut script = WorkerScript::default();
        // The head carries `STREAMED`, which is the only thing that distinguishes "unknown
        // length" from "empty body" — a zero `body_len` alone means a 204.
        let payload = Json::encode(&ResponseHead {
            status: 200,
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body_len: 0,
        })
        .unwrap();
        let mut header = Header::new(MessageType::Response, 1, &payload).unwrap();
        header.flags |= flags::STREAMED;
        write_frame(&mut script.bytes, &header, &payload).unwrap();

        for (index, chunk) in chunks.iter().enumerate() {
            let is_last = last && index + 1 == chunks.len();
            script.body(1, chunk.as_bytes(), is_last);
        }
        script.json(MessageType::End, 1, &RequestEnd::default());
        script
    }

    #[test]
    fn a_streamed_response_returns_its_head_before_its_body_is_read() {
        let script = streaming(&["one", "two", "three"], true);
        let mut channel = script.channel();

        let delivery = channel
            .request_streamed(b"{}".to_vec(), b"", |_| {})
            .expect("a streamed response must be accepted");

        let head = match delivery {
            Delivery::Streamed(head) => head,
            Delivery::Buffered(_) => panic!("a STREAMED head must not be buffered"),
        };
        assert_eq!(head.head.status, 200);
        assert_eq!(head.head.body_len, 0, "a streamed head declares no length");
        assert!(
            channel.is_streaming(),
            "the body is still on the pipe, and the channel must know it"
        );
        assert!(!channel.stream_finished(), "nothing has been drained yet");

        let mut chunks = Vec::new();
        while let Some(chunk) = channel.next_chunk().expect("draining must succeed") {
            chunks.push(String::from_utf8(chunk).unwrap());
        }
        assert_eq!(chunks, ["one", "two", "three"]);
        assert!(
            channel.stream_finished(),
            "END arrived after the last chunk"
        );
        assert!(
            !channel.is_streaming() || channel.stream_end().is_some(),
            "a finished stream carries its terminal frame"
        );
    }

    /// **A streamed body that ends without `LAST` is an error, not a short success.**
    ///
    /// This is the whole reason `LAST` is checked for a streamed response: the length cannot be, so
    /// `LAST` is the only thing distinguishing a complete body from a worker that died half way. A
    /// reader that accepted `END` without it would present a truncated 1 GB download as complete.
    #[test]
    fn a_streamed_body_without_last_is_a_truncation_rather_than_a_short_body() {
        let script = streaming(&["one", "two"], false);
        let mut channel = script.channel();
        channel
            .request_streamed(b"{}".to_vec(), b"", |_| {})
            .unwrap();

        let mut seen = Vec::new();
        let error = loop {
            match channel.next_chunk() {
                Ok(Some(chunk)) => seen.push(String::from_utf8(chunk).unwrap()),
                Ok(None) => panic!("a body with no LAST frame must not read as complete"),
                Err(err) => break err,
            }
        };
        assert_eq!(seen, ["one", "two"], "every byte arrived before the error");
        assert!(
            error.to_string().contains("without a LAST frame"),
            "the error has to name the missing frame: {error}"
        );
        assert!(!channel.stream_finished());
    }

    /// A `STREAMED` head that also declares a length is refused rather than resolved by guessing.
    #[test]
    fn a_streamed_head_must_not_also_declare_a_length() {
        let mut script = WorkerScript::default();
        let payload = Json::encode(&ResponseHead {
            status: 200,
            headers: Vec::new(),
            body_len: 7,
        })
        .unwrap();
        let mut header = Header::new(MessageType::Response, 1, &payload).unwrap();
        header.flags |= flags::STREAMED;
        write_frame(&mut script.bytes, &header, &payload).unwrap();
        script
            .body(1, b"nothing", true)
            .json(MessageType::End, 1, &RequestEnd::default());

        let mut channel = script.channel();
        let error = channel
            .request_streamed(b"{}".to_vec(), b"", |_| {})
            .expect_err("both end signals at once is a worker bug");
        assert!(error.to_string().contains("declares no length"), "{error}");
    }

    /// A worker that declares a length when streaming was asked for is still read in full.
    ///
    /// Which arm a response takes belongs to the worker, not to the server's guess, so one worker can
    /// serve both kinds and a caller that asked for a stream must cope with a buffered answer.
    #[test]
    fn a_declared_length_under_request_streamed_is_still_buffered() {
        let script = echoing("hello");
        let mut channel = script.channel();

        let delivery = channel
            .request_streamed(b"{}".to_vec(), b"", |_| {})
            .expect("a buffered answer to a streaming request is not a failure");
        match delivery {
            Delivery::Buffered(response) => assert_eq!(response.body, b"hello"),
            Delivery::Streamed(_) => panic!("a head without STREAMED must be buffered"),
        }
        assert!(
            !channel.is_streaming(),
            "a buffered answer leaves nothing on the pipe"
        );
    }

    /// `body_len: 0` with no flag is an empty body, and must not be read as a stream.
    ///
    /// The distinction the `STREAMED` flag exists for: reading every zero length as "unknown" would
    /// make a `204` consume the next request's frames as this response's body.
    #[test]
    fn a_zero_length_without_the_flag_is_an_empty_body_not_a_stream() {
        let mut script = WorkerScript::default();
        script
            .head(1, 204, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let delivery = channel
            .request_streamed(b"{}".to_vec(), b"", |_| {})
            .expect("an empty body is a complete response");
        match delivery {
            Delivery::Buffered(response) => {
                assert_eq!(response.status(), 204);
                assert!(response.body.is_empty());
            }
            Delivery::Streamed(_) => {
                panic!("a zero length without STREAMED is an empty body, not an unknown one")
            }
        }
    }

    /// **A buffered request must tolerate a `STREAMED` head.** This is the change that made the
    /// flag usable in both directions: a worker does not know which caller it is answering, so it
    /// may legitimately stream to a front-end that cannot relay — the FastCGI one writes whole
    /// records, and `Backend::request` returns a `Response`. Refusing would make one deployment's
    /// front-end decide whether an application's response is legal.
    ///
    /// What changes is only the end signal: no declared length to check, so `LAST` is the one that
    /// matters, and a body that stops without it is a truncation rather than a short success.
    #[test]
    fn a_buffered_request_reads_a_streamed_head_in_full() {
        let script = streaming(&["one", "two"], true);
        let mut channel = script.channel();

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("a STREAMED head is a legal answer to a buffered request");
        assert_eq!(response.body, b"onetwo");
        assert_eq!(
            response.head.body_len, 0,
            "the head still declares nothing, so the body is the reader's tally"
        );

        // And the negative control: without `LAST` the same frames are a truncation.
        let truncated = streaming(&["one", "two"], false);
        let mut channel = truncated.channel();
        let error = channel
            .request(&RequestHeader::default(), b"")
            .expect_err("a streamed body with no LAST must not read as complete");
        assert!(
            error.to_string().contains("without a LAST frame"),
            "{error}"
        );
    }

    #[test]
    fn a_request_and_its_response_round_trip_over_one_channel() {
        let script = echoing("hello");
        let mut channel = script.channel();

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("a well-formed exchange must succeed");

        assert_eq!(response.status(), 200);
        assert_eq!(response.body, b"hello");
        assert!(response.keep_alive());
        assert_eq!(response.head.body_len, 5);
        assert_eq!(
            response.head.headers,
            vec![("Content-Type".to_string(), "text/plain".to_string())]
        );
    }

    #[test]
    fn the_first_request_id_is_one_so_zero_stays_reserved() {
        let mut channel = echoing("x").channel();
        assert_eq!(channel.next_request_id(), crate::FIRST_REQUEST_ID);
        assert_eq!(channel.next_request_id(), 1);
        channel.request(&RequestHeader::default(), b"").unwrap();
        assert_eq!(channel.next_request_id(), 2);
    }

    #[test]
    fn the_request_frame_carries_the_declared_body_length() {
        let mut script = WorkerScript::default();
        script
            .head(1, 204, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        channel
            .request(&RequestHeader::default(), b"0123456789")
            .unwrap();

        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Request);
        assert_eq!(frames[0].0.request_id, 1);
        let sent: RequestHeader = Json::decode(&frames[0].1).unwrap();
        assert_eq!(sent.body_len, Some(10));
    }

    #[test]
    fn a_streamed_request_head_omits_body_len_and_sets_the_flag() {
        // **The wire contract the whole feature rests on.** A worker that advertised
        // `stream_request_body` is told nothing about the length, and `LAST` is the only end signal.
        // The key must be *absent* rather than zero: `0` is a correctly empty body, and an SDK that
        // could not tell the two apart would wait for frames a `GET` never sends.
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let pieces = vec![b"abc".to_vec(), b"defg".to_vec()];
        let mut iter = pieces.into_iter();
        channel
            .request_encoded_streaming(
                b"{\"method\":\"POST\",\"uri\":\"/\"}".to_vec(),
                || Ok(iter.next()),
                |_| {},
            )
            .unwrap();

        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Request);
        assert!(
            frames[0].0.flags & flags::STREAMED != 0,
            "an unknown length must be flagged, not merely omitted"
        );
        let sent: RequestHeader = Json::decode(&frames[0].1).unwrap();
        assert_eq!(
            sent.body_len, None,
            "an absent body_len is the wire spelling of \"the length is unknown\""
        );

        // The raw JSON is what the SDK actually reads, so the absence is checked there too.
        let text = String::from_utf8_lossy(&frames[0].1);
        assert!(
            !text.contains("body_len"),
            "the key must be omitted, not serialized as null: {text}"
        );

        // One frame per piece, and `LAST` on exactly the final one — including when the body ends
        // without any piece having carried it.
        assert_eq!(frames[1].1, b"abc");
        assert_eq!(frames[1].0.flags & flags::LAST, 0);
        assert_eq!(frames[2].1, b"defg");
        assert_eq!(frames[2].0.flags & flags::LAST, 0);
        assert_eq!(frames[3].1, b"");
        assert!(
            frames[3].0.flags & flags::LAST != 0,
            "an empty terminator is still a terminator"
        );
    }

    #[test]
    fn a_streamed_request_with_no_body_still_terminates() {
        // A `POST` with `Transfer-Encoding: chunked` and no bytes is a real request, and a worker
        // waiting for `LAST` would hang until the pool killed it.
        let mut script = WorkerScript::default();
        script
            .head(1, 204, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let mut calls = 0;
        channel
            .request_encoded_streaming(
                b"{}".to_vec(),
                || {
                    calls += 1;
                    Ok(None)
                },
                |_| {},
            )
            .unwrap();

        assert_eq!(calls, 1, "an empty body is one `None` and no frames");
        let frames = sent_frames(&channel.writer);
        // Only what the *channel writes* is here: the `REQUEST` and one empty terminator. The
        // response is read from the script, not written.
        assert_eq!(frames.len(), 2, "REQUEST and one empty BODY");
        assert_eq!(frames[1].0.message_type, MessageType::Body);
        assert_eq!(frames[1].1, b"");
        assert!(frames[1].0.flags & flags::LAST != 0);
    }

    #[test]
    fn the_borrowed_request_frame_is_byte_identical_to_the_owned_encoding() {
        // `send_request` serializes a *borrowed* view of the header rather than cloning it
        // to stamp in `body_len`, so the two encodings have to agree exactly. Field names,
        // order and defaults are protocol — the PHP SDK decodes this JSON.
        //
        // Comparing bytes rather than round-tripping is the whole point: every field of
        // `RequestHeader` except `method` and `uri` carries a serde default, so a field
        // missing from the borrowed view would not fail `Json::decode::<RequestHeader>` at
        // all. It would just arrive empty, which is exactly the kind of silence a
        // round-trip test cannot catch.
        let request = RequestHeader {
            method: "POST".to_string(),
            uri: "/items?page=2".to_string(),
            protocol: "HTTP/1.1".to_string(),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Trace".to_string(), "abc".to_string()),
            ],
            remote_addr: "10.0.0.7".to_string(),
            remote_user: Some("alice".to_string()),
            client_cert: Some(crate::message::ClientCert {
                subject: "CN=alice, O=Example".to_string(),
                cn: Some("alice".to_string()),
            }),
            body_len: Some(0),
            script_filename: "/srv/app/public/index.php".to_string(),
            https: true,
            websocket: None,
        };
        let body = b"{\"a\":1}";
        let expected = Json::encode(&RequestHeader {
            body_len: Some(body.len() as u64),
            ..request.clone()
        })
        .unwrap();

        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        channel.request(&request, body).unwrap();

        let frames = sent_frames(&channel.writer);
        assert_eq!(
            frames[0].1, expected,
            "the borrowed frame must encode identically to the cloned one"
        );
    }

    #[test]
    fn an_ordinary_request_is_byte_identical_to_what_it_was_before_websockets_existed() {
        // The whole interoperability claim in one assertion: a request that is not a WebSocket event
        // must not gain a key, not even a `null` one. An SDK that predates the field is not asked to
        // ignore it, because it never sees it.
        let request = RequestHeader::default();
        let encoded = String::from_utf8(Json::encode(&request.draft(Some(0))).unwrap()).unwrap();
        assert!(
            !encoded.contains("websocket"),
            "an ordinary request gained a websocket key: {encoded}"
        );
        // The same promise for the user a front end authenticated: nobody did, so there is no key.
        assert!(
            !encoded.contains("remote_user"),
            "an unauthenticated request gained a remote_user key: {encoded}"
        );
        // And the same for a client certificate: no handshake presented one.
        assert!(
            !encoded.contains("client_cert"),
            "an unauthenticated connection gained a client_cert key: {encoded}"
        );
        // And the owned encoding agrees with the borrowed one that has no length to declare, so
        // `draft` cannot drift from the type it mirrors.
        assert_eq!(
            String::from_utf8(Json::encode(&request.draft(None)).unwrap()).unwrap(),
            String::from_utf8(Json::encode(&request).unwrap()).unwrap()
        );
    }

    #[test]
    fn a_websocket_request_carries_the_connection_and_the_kind() {
        // The other half: when a request *is* an event, the three things an application needs are one
        // JSON object, and the message bytes are the body rather than an encoded field.
        for (kind, binary) in [
            (crate::message::WsKind::Open, false),
            (crate::message::WsKind::Message, true),
            (crate::message::WsKind::Close, false),
        ] {
            let event = crate::message::WebSocketEvent {
                connection: 17,
                kind,
                binary,
            };
            let request = RequestHeader {
                websocket: Some(event),
                ..RequestHeader::default()
            };
            let encoded =
                String::from_utf8(Json::encode(&request.draft(Some(5))).unwrap()).unwrap();
            assert!(encoded.contains("\"connection\":17"), "{encoded}");
            assert!(
                encoded.contains(&format!(
                    "\"kind\":\"{}\"",
                    match kind {
                        crate::message::WsKind::Open => "open",
                        crate::message::WsKind::Message => "message",
                        crate::message::WsKind::Close => "close",
                    }
                )),
                "{encoded}"
            );
            // `binary` is not skipped, so an ordinary text message says so explicitly: a reader that
            // had to distinguish "absent" from "false" would read a missing field as binary.
            assert!(
                encoded.contains(&format!("\"binary\":{binary}")),
                "{encoded}"
            );
        }
    }

    #[test]
    fn an_empty_request_body_sends_no_body_frames() {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        channel.request(&RequestHeader::default(), b"").unwrap();

        let types: Vec<MessageType> = sent_frames(&channel.writer)
            .into_iter()
            .map(|(header, _)| header.message_type)
            .collect();
        assert_eq!(types, vec![MessageType::Request]);
    }

    #[test]
    fn a_staged_request_reports_the_send_phase_before_the_read_phase() {
        // The send/read split is what lets the pool decide whether a failed
        // request may be replayed, so the order and the count are both load
        // bearing: exactly one call per phase, send first. A codec that reported
        // both after the fact, or read first, would make every failure look
        // replayable and could re-run a POST.
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let mut stages = Vec::new();
        channel
            .request_staged(&RequestHeader::default(), b"", |stage| stages.push(stage))
            .unwrap();

        assert_eq!(stages, vec![RequestStage::Sending, RequestStage::Reading]);
    }

    #[test]
    fn a_staged_request_that_fails_while_sending_is_reported_as_such() {
        // A body large enough to need several frames, against a writer that reports
        // the pipe closed: the write of the first frame fails, and the stage must say
        // so rather than reporting the read phase. That distinction is the
        // difference between "this POST was never delivered, retry is safe" and
        // "this POST may have run already, do not retry".
        let body = vec![b'z'; MAX_BODY_CHUNK * 4];

        let mut channel = WorkerChannel::new(ClosedWriter, std::io::Cursor::new(Vec::new()));
        let mut stages = Vec::new();
        let result =
            channel.request_staged(&RequestHeader::default(), &body, |stage| stages.push(stage));

        assert!(result.is_err(), "a write to a closed pipe must fail");
        assert_eq!(
            stages,
            vec![RequestStage::Sending],
            "the failure happened while sending, so the read phase was never reached"
        );
    }

    /// A writer that always reports the pipe as closed.
    #[derive(Debug)]
    struct ClosedWriter;

    impl std::io::Write for ClosedWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_large_request_body_is_chunked_and_the_last_chunk_is_flagged() {
        let body = vec![b'z'; MAX_BODY_CHUNK * 2 + 5];
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        channel.request(&RequestHeader::default(), &body).unwrap();

        let frames = sent_frames(&channel.writer);
        let bodies: Vec<&(Header, Vec<u8>)> = frames
            .iter()
            .filter(|(header, _)| header.message_type == MessageType::Body)
            .collect();
        assert_eq!(bodies.len(), 3, "a 128 KiB + 5 byte body is three chunks");
        assert_eq!(bodies[0].1.len(), MAX_BODY_CHUNK);
        assert_eq!(bodies[1].1.len(), MAX_BODY_CHUNK);
        assert_eq!(bodies[2].1.len(), 5);
        assert_eq!(bodies[0].0.flags & flags::LAST, 0);
        assert_eq!(bodies[1].0.flags & flags::LAST, 0);
        assert_ne!(
            bodies[2].0.flags & flags::LAST,
            0,
            "the last chunk is flagged"
        );

        let reassembled: Vec<u8> = bodies.iter().flat_map(|(_, c)| c.clone()).collect();
        assert_eq!(reassembled, body);
    }

    #[test]
    fn a_declared_body_length_that_does_not_match_is_rejected() {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 10) // claims ten bytes…
            .body(1, b"four", true) // …sends four
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(err.to_string().contains("declared 10"), "{err}");
        assert!(err.to_string().contains("sent 4"), "{err}");
    }

    #[test]
    fn a_body_whose_last_frame_is_unflagged_is_rejected() {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 4)
            .body(1, b"four", false) // the right length, but never flagged
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(err.to_string().contains("last body frame"), "{err}");
    }

    #[test]
    fn a_body_before_the_head_is_rejected() {
        let mut script = WorkerScript::default();
        script.body(1, b"premature", false).head(1, 200, 0).json(
            MessageType::End,
            1,
            &RequestEnd::default(),
        );
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(err.to_string().contains("before its head"), "{err}");
    }

    #[test]
    fn a_response_head_sent_twice_is_rejected() {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 0)
            .head(1, 500, 0)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(err.to_string().contains("answered twice"), "{err}");
    }

    #[test]
    fn an_end_without_a_head_is_rejected() {
        let mut script = WorkerScript::default();
        script.json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(err.to_string().contains("without a response head"), "{err}");
    }

    #[test]
    fn a_wrong_request_id_is_rejected_but_leaves_the_stream_usable() {
        let mut script = WorkerScript::default();
        script
            .head(999, 200, 0)
            .json(MessageType::End, 999, &RequestEnd::default());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(
            matches!(
                err,
                WorkerError::WrongRequestId {
                    expected: 1,
                    actual: 999
                }
            ),
            "{err}"
        );
        // A correlation bug is a bad request, not a broken pipe: the pool must
        // not discard a worker over it.
        assert!(!err.is_fatal());
    }

    #[test]
    fn a_worker_that_closes_mid_response_is_reported_as_closed() {
        let mut channel = WorkerScript::default().channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(matches!(err, WorkerError::Closed(_)), "{err}");
        assert!(err.is_fatal(), "a closed worker is not reusable");
    }

    #[test]
    fn telemetry_inside_a_response_is_collected_not_treated_as_an_error() {
        let mut script = WorkerScript::default();
        script
            .json(
                MessageType::Log,
                crate::UNSOLICITED,
                &LogRecord {
                    level: "warning".to_string(),
                    message: "deprecated call".to_string(),
                    request_id: 1,
                },
            )
            .head(1, 200, 2)
            .json(
                MessageType::Metric,
                crate::UNSOLICITED,
                &MetricRecord {
                    name: "db_ms".to_string(),
                    value: 1.5,
                    unit: "ms".to_string(),
                },
            )
            .body(1, b"ok", true)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("a log line must never fail a request");

        assert_eq!(response.body, b"ok");
        assert_eq!(response.logs.len(), 1);
        assert_eq!(response.logs[0].message, "deprecated call");
        assert_eq!(response.metrics.len(), 1);
        assert_eq!(response.metrics[0].value, 1.5);

        // The same records are also available once the response is consumed.
        assert_eq!(channel.take_logs().len(), 1);
        assert_eq!(channel.take_metrics().len(), 1);
        assert!(channel.take_logs().is_empty(), "take empties the buffer");
    }

    #[test]
    fn telemetry_buffers_are_bounded_and_keep_each_requests_own_records() {
        let mut script = WorkerScript::default();
        for i in 0..(MAX_TELEMETRY_RECORDS + 100) {
            script.json(
                MessageType::Log,
                crate::UNSOLICITED,
                &LogRecord {
                    level: "info".to_string(),
                    message: format!("line {i}"),
                    request_id: 1,
                },
            );
        }
        script.head(1, 200, 2).body(1, b"ok", true).json(
            MessageType::End,
            1,
            &RequestEnd::default(),
        );
        script.json(
            MessageType::Log,
            crate::UNSOLICITED,
            &LogRecord {
                level: "info".to_string(),
                message: "second".to_string(),
                request_id: 2,
            },
        );
        script.head(2, 200, 2).body(2, b"ok", true).json(
            MessageType::End,
            2,
            &RequestEnd::default(),
        );
        let mut channel = script.channel();

        let first = channel
            .request(&RequestHeader::default(), b"")
            .expect("first");
        assert_eq!(first.logs.len(), MAX_TELEMETRY_RECORDS);
        assert_eq!(
            first.logs.last().unwrap().message,
            format!("line {}", MAX_TELEMETRY_RECORDS + 99)
        );
        assert_eq!(channel.logs().len(), MAX_TELEMETRY_RECORDS);

        let second = channel
            .request(&RequestHeader::default(), b"")
            .expect("second");
        assert_eq!(second.logs.len(), 1, "only this request's record");
        assert_eq!(second.logs[0].message, "second");
        assert_eq!(
            channel.logs().len(),
            MAX_TELEMETRY_RECORDS,
            "the lifetime buffer stays bounded"
        );
    }

    #[test]
    fn a_non_recoverable_error_fails_the_request() {
        let mut script = WorkerScript::default();
        script.head(1, 500, 0).json(
            MessageType::Error,
            1,
            &ErrorReport {
                message: "fatal: out of memory".to_string(),
                request_id: 1,
                recoverable: false,
            },
        );
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(matches!(err, WorkerError::Remote { .. }), "{err}");
        assert!(err.to_string().contains("out of memory"), "{err}");
        assert!(!err.is_fatal());
    }

    #[test]
    fn a_recoverable_error_is_a_warning_and_the_request_continues() {
        let mut script = WorkerScript::default();
        script
            .head(1, 200, 2)
            .json(
                MessageType::Error,
                1,
                &ErrorReport {
                    message: "a notice".to_string(),
                    request_id: 1,
                    recoverable: true,
                },
            )
            .body(1, b"ok", true)
            .json(MessageType::End, 1, &RequestEnd::default());
        let mut channel = script.channel();

        let response = channel.request(&RequestHeader::default(), b"").unwrap();
        assert_eq!(response.body, b"ok");
    }

    #[test]
    fn an_unexpected_frame_type_fails_the_request() {
        let mut script = WorkerScript::default();
        script.json(MessageType::Pong, crate::UNSOLICITED, &());
        let mut channel = script.channel();

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(matches!(err, WorkerError::NotA { .. }), "{err}");
        assert!(err.to_string().contains("a response frame"), "{err}");
    }

    /// A call arriving mid-response is *served*, not failed.
    ///
    /// The distinction this pins is the whole of the feature: the read loop's catch-all treats an
    /// unexpected type as fatal — correctly, since a type it does not know means the two ends
    /// disagree about the protocol — and a `CALL` is not unexpected. The response still completes, and
    /// the call is answered on the way past.
    #[test]
    fn a_call_mid_response_is_answered_and_the_request_completes() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Call,
            crate::FIRST_CALL_ID,
            &Call {
                name: "kv.get".to_string(),
                params: serde_json::json!({ "key": "a" }),
                traceparent: None,
                token: None,
            },
        );
        script.head(1, 200, 2);
        script.body(1, b"ok", true);
        script.json(
            MessageType::End,
            1,
            &RequestEnd {
                app_status: 0,
                peak_memory_bytes: 0,
                duration_us: 0,
                keep_alive: true,
            },
        );

        let mut channel = script.channel();
        channel.set_call_handler(Box::new(|call: &Call| {
            assert_eq!(call.name, "kv.get", "the handler sees the call's name");
            assert_eq!(call.params["key"], "a", "and its parameters");
            Return::ok(serde_json::json!({ "value": "abc" }))
        }));

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("the request completes despite the call");
        assert_eq!(&response.body, b"ok");

        // And the answer was written, on the call's own id.
        let sent = sent_frames(&channel.writer);
        let answer = sent
            .iter()
            .find(|(header, _)| header.message_type == MessageType::Return)
            .expect("a RETURN frame");
        assert_eq!(answer.0.request_id, crate::FIRST_CALL_ID);
        let returned: Return = Json::decode(&answer.1).expect("a decodable answer");
        assert!(returned.ok);
        assert_eq!(returned.result, Some(serde_json::json!({ "value": "abc" })));
    }

    /// With no handler installed, a call is refused with an answer rather than ignored.
    ///
    /// Silence is the failure to avoid: a dropped `CALL` leaves the server waiting until its own
    /// deadline, and a deadline in this pool is a kill.
    #[test]
    fn a_call_with_no_handler_installed_is_refused_not_ignored() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Call,
            crate::FIRST_CALL_ID,
            &Call {
                name: "kv.get".to_string(),
                params: serde_json::Value::Null,
                traceparent: None,
                token: None,
            },
        );
        script.head(1, 200, 0);
        script.json(
            MessageType::End,
            1,
            &RequestEnd {
                app_status: 0,
                peak_memory_bytes: 0,
                duration_us: 0,
                keep_alive: true,
            },
        );

        let mut channel = script.channel();
        channel
            .request(&RequestHeader::default(), b"")
            .expect("the request completes");

        let sent = sent_frames(&channel.writer);
        let answer = sent
            .iter()
            .find(|(header, _)| header.message_type == MessageType::Return)
            .expect("an answer, not silence");
        let returned: Return = Json::decode(&answer.1).expect("a decodable answer");
        assert!(!returned.ok);
        assert!(
            !returned.unknown,
            "nothing happened, so nothing is ambiguous"
        );
        assert!(
            returned
                .error
                .as_deref()
                .is_some_and(|error| error.contains("kv.get")),
            "and the refusal names the method that could not be served: {returned:?}"
        );
    }

    /// A handler that panics refuses the call rather than taking the worker with it.
    ///
    /// The handler runs on the exchange thread that owns this worker's pipes for its whole life, so an
    /// escaping panic would poison the channel. The request must still complete.
    #[test]
    fn a_panicking_call_handler_refuses_the_call_and_keeps_the_worker() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Call,
            crate::FIRST_CALL_ID,
            &Call {
                name: "kv.get".to_string(),
                params: serde_json::Value::Null,
                traceparent: None,
                token: None,
            },
        );
        script.head(1, 200, 2);
        script.body(1, b"ok", true);
        script.json(
            MessageType::End,
            1,
            &RequestEnd {
                app_status: 0,
                peak_memory_bytes: 0,
                duration_us: 0,
                keep_alive: true,
            },
        );

        let mut channel = script.channel();
        channel.set_call_handler(Box::new(|_: &Call| panic!("a handler bug")));

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("the request still completes");
        assert_eq!(&response.body, b"ok");

        let sent = sent_frames(&channel.writer);
        let answer = sent
            .iter()
            .find(|(header, _)| header.message_type == MessageType::Return)
            .expect("an answer");
        let returned: Return = Json::decode(&answer.1).expect("a decodable answer");
        assert!(!returned.ok, "a panicking handler refuses the call");
        assert!(
            returned
                .error
                .as_deref()
                .is_some_and(|error| error.contains("panic")),
            "and says why: {returned:?}"
        );
    }

    /// A call whose id falls in the requests' half of the range is a wire bug, and is refused rather
    /// than served — because serving it would mean the two ends disagree about which id space they
    /// are in, and a correlation that is wrong is worse than a call that is refused.
    #[test]
    fn a_call_under_a_requests_id_is_refused() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Call,
            1,
            &Call {
                name: "kv.get".to_string(),
                params: serde_json::Value::Null,
                traceparent: None,
                token: None,
            },
        );
        script.head(1, 200, 0);
        script.json(
            MessageType::End,
            1,
            &RequestEnd {
                app_status: 0,
                peak_memory_bytes: 0,
                duration_us: 0,
                keep_alive: true,
            },
        );

        let mut channel = script.channel();
        channel.set_call_handler(Box::new(|_: &Call| {
            panic!("the handler must not be reached for an id in the request range")
        }));

        channel
            .request(&RequestHeader::default(), b"")
            .expect("the request completes");

        let sent = sent_frames(&channel.writer);
        let answer = sent
            .iter()
            .find(|(header, _)| header.message_type == MessageType::Return)
            .expect("an answer");
        let returned: Return = Json::decode(&answer.1).expect("a decodable answer");
        assert!(!returned.ok);
        assert!(
            returned
                .error
                .as_deref()
                .is_some_and(|error| error.contains("request's range")),
            "{returned:?}"
        );
    }

    #[test]
    fn request_ids_wrap_without_ever_using_the_reserved_zero() {
        let mut script = WorkerScript::default();
        script
            .head(u32::MAX, 200, 0)
            .json(MessageType::End, u32::MAX, &RequestEnd::default());
        let mut channel = script.channel();
        channel.next_request_id = u32::MAX;

        channel
            .request(&RequestHeader::default(), b"")
            .expect("the wrapped id must still correlate");

        assert_eq!(
            channel.next_request_id(),
            crate::FIRST_REQUEST_ID,
            "the wrap must skip the reserved zero"
        );
        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.request_id, u32::MAX);
    }

    #[test]
    fn the_handshake_accepts_a_matching_hello_ack() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::HelloAck,
            crate::UNSOLICITED,
            &HelloAck {
                protocol_version: PROTOCOL_VERSION,
                php_version: "8.3.31".to_string(),
                sapi: "cli".to_string(),
                pid: 4242,
                runtime: "php-cli".to_string(),
                no_checksum: false,
                stream_request_body: false,
                answers_ping: false,
                boot_id: 0,
                websocket: false,
            },
        );
        let mut channel = script.channel();

        let ack = channel.handshake().unwrap();
        assert_eq!(ack.pid, 4242);
        assert_eq!(ack.php_version, "8.3.31");

        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Hello);
        assert_eq!(frames[0].0.request_id, crate::UNSOLICITED);
    }

    #[test]
    fn the_handshake_rejects_a_mismatched_version_at_boot_not_first_request() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::HelloAck,
            crate::UNSOLICITED,
            &HelloAck {
                protocol_version: 9,
                ..HelloAck::default()
            },
        );
        let mut channel = script.channel();

        let err = channel.handshake().unwrap_err();
        assert!(
            matches!(
                err,
                WorkerError::UnsupportedVersion {
                    found: 9,
                    expected: 1
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn the_handshake_names_what_it_expected_when_the_worker_sends_the_wrong_frame() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Response,
            crate::UNSOLICITED,
            &ResponseHead::default(),
        );
        let mut channel = script.channel();

        let err = channel.handshake().unwrap_err();
        assert!(err.to_string().contains("HELLO_ACK"), "{err}");
    }

    /// The `HELLO` the server sent, decoded.
    ///
    /// Read under the lenient policy because the whole point of `HELLO` in the optional case
    /// is that it declares itself unchecked before the agreement has been reached.
    fn sent_hello(channel: &WorkerChannel<Vec<u8>, std::io::Cursor<Vec<u8>>>) -> Hello {
        let frames = sent_frames_with(&channel.writer, Checksum::Optional);
        assert_eq!(frames[0].0.message_type, MessageType::Hello);
        Json::decode(&frames[0].1).unwrap()
    }

    /// A script that acks a handshake with the given answer and then serves one request.
    fn handshake_then_serve(no_checksum: bool) -> WorkerScript {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::HelloAck,
            crate::UNSOLICITED,
            &HelloAck {
                protocol_version: PROTOCOL_VERSION,
                no_checksum,
                ..HelloAck::default()
            },
        );
        script.head(1, 200, 2).body(1, b"ok", true).json(
            MessageType::End,
            1,
            &RequestEnd::default(),
        );
        script
    }

    #[test]
    fn the_default_channel_offers_no_such_thing_as_an_unchecked_frame() {
        // The default is what every existing deployment gets, so the `HELLO` it sends must
        // still ask for checksums: `no_checksum: false`.
        let script = handshake_then_serve(false);
        let mut channel = script.channel();
        channel.handshake().unwrap();

        assert!(!sent_hello(&channel).no_checksum);
        assert_eq!(channel.checksum_policy(), Checksum::Required);
    }

    #[test]
    fn the_handshake_itself_is_always_checksummed() {
        // The rule the option rests on: a frame cannot turn the check off before both ends
        // have agreed, so the frames that carry the agreement must themselves be checked.
        // Otherwise a corrupt `HELLO_ACK` could claim agreement that was never given.
        let script = handshake_then_serve(true);
        let mut channel = script.channel();
        channel.offer_no_checksum(true);
        channel.handshake().unwrap();

        // Read *strictly*: the offer travels in the payload, so the frame that carries it
        // carries a real checksum, and a reader that requires one still accepts it.
        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Hello);
        assert_eq!(frames[0].0.flags & flags::NO_CHECKSUM, 0);
        assert_eq!(frames[0].0.checksum, crc32c(&frames[0].1));
    }

    #[test]
    fn an_optional_channel_adopts_the_policy_only_when_the_worker_agrees() {
        let script = handshake_then_serve(true);
        let mut channel = script.channel();
        channel.offer_no_checksum(true);
        channel.handshake().unwrap();

        assert!(sent_hello(&channel).no_checksum);
        assert_eq!(channel.checksum_policy(), Checksum::Optional);
    }

    #[test]
    fn a_worker_that_does_not_agree_leaves_the_channel_verifying() {
        // The fail-safe direction: an `ack` from a worker that never heard of the field
        // decodes as `false`, and this end keeps hashing rather than assuming agreement.
        let script = handshake_then_serve(false);
        let mut channel = script.channel();
        channel.offer_no_checksum(true);
        channel.handshake().unwrap();

        assert_eq!(
            channel.checksum_policy(),
            Checksum::Required,
            "a refusal must not be read as consent"
        );
    }

    #[test]
    fn an_optional_channel_leaves_the_checksum_field_zero_on_its_requests() {
        let script = handshake_then_serve(true);
        let mut channel = script.channel();
        channel.offer_no_checksum(true);
        channel.handshake().unwrap();
        channel
            .request(&RequestHeader::default(), b"")
            .expect("the exchange must still work unchecked");

        let frames = sent_frames_with(&channel.writer, Checksum::Optional);
        // frames[0] is the HELLO, which carries the offer; frames[1] is the request, which
        // by now is written under the agreed policy.
        let request = &frames[1].0;
        assert_eq!(request.message_type, MessageType::Request);
        assert_ne!(request.flags & flags::NO_CHECKSUM, 0);
        assert_eq!(request.checksum, 0);
    }

    #[test]
    fn an_optional_channel_reads_an_unchecked_reply() {
        // The reply side of the same policy: the worker, told it may omit the checksum,
        // answers with zeroed checksum fields, and the channel accepts them.
        let mut script = WorkerScript::default();
        script.json(
            MessageType::HelloAck,
            crate::UNSOLICITED,
            &HelloAck {
                protocol_version: PROTOCOL_VERSION,
                no_checksum: true,
                ..HelloAck::default()
            },
        );
        // The rest of the reply, written unchecked, which `WorkerScript` cannot do because it
        // always writes a checksummed frame.
        let unchecked = |message_type, request_id: u32, payload: &[u8], flags: u16| {
            let mut header =
                Header::with_checksum(message_type, request_id, payload, Checksum::Optional)
                    .unwrap();
            header.flags |= flags;
            let mut wire = Vec::new();
            write_frame(&mut wire, &header, payload).unwrap();
            wire
        };
        let head = Json::encode(&ResponseHead {
            status: 200,
            headers: Vec::new(),
            body_len: 2,
        })
        .unwrap();
        script
            .bytes
            .extend(unchecked(MessageType::Response, 1, &head, 0));
        script
            .bytes
            .extend(unchecked(MessageType::Body, 1, b"ok", flags::LAST));
        let end = Json::encode(&RequestEnd::default()).unwrap();
        script.bytes.extend(unchecked(MessageType::End, 1, &end, 0));

        let mut channel = script.channel();
        channel.offer_no_checksum(true);
        channel.handshake().unwrap();

        let response = channel
            .request(&RequestHeader::default(), b"")
            .expect("an unchecked but well-formed reply must be read");
        assert_eq!(response.body, b"ok");
    }

    #[test]
    fn a_job_and_its_acknowledgement_round_trip_over_one_channel() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Ack,
            1,
            &Ack {
                outcome: JobOutcome::Requeue {
                    reason: Some("the mail server was down".to_string()),
                },
                peak_memory_bytes: 8192,
                keep_alive: false,
                duration_us: 1500,
            },
        );
        let mut channel = script.channel();

        let head = JobHeader {
            pipeline: "emails".to_string(),
            id: "abc-1".to_string(),
            task: "App\\Jobs\\SendEmail".to_string(),
            headers: vec![("traceparent".to_string(), "00-abc-01".to_string())],
            attempts: 2,
            // Deliberately wrong: the channel stamps the real length from the bytes it frames, so a
            // caller cannot make the declaration and the frames disagree.
            body_len: 9999,
            traceparent: None,
        };
        let outcome = channel
            .job(head, b"{\"to\":\"a@b\"}", |_| {})
            .expect("a well-formed job exchange must succeed");

        assert_eq!(
            outcome,
            Ack {
                outcome: JobOutcome::Requeue {
                    reason: Some("the mail server was down".to_string())
                },
                peak_memory_bytes: 8192,
                keep_alive: false,
                duration_us: 1500,
            },
            "the recycling signals travel with the outcome, because a job has no END frame"
        );

        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Job);
        assert_eq!(frames[0].0.request_id, 1);
        let sent: JobHeader = Json::decode(&frames[0].1).unwrap();
        assert_eq!(sent.task, "App\\Jobs\\SendEmail");
        assert_eq!(sent.pipeline, "emails");
        assert_eq!(sent.attempts, 2);
        assert_eq!(sent.header("TraceParent"), Some("00-abc-01"));
        assert_eq!(
            sent.body_len,
            b"{\"to\":\"a@b\"}".len() as u64,
            "the declared length is the bytes actually framed, not what the caller claimed"
        );
        // The payload travels as raw bytes, never base64 inside the JSON: the frame after the head is
        // the body, and its bytes are the payload itself.
        assert_eq!(frames[1].0.message_type, MessageType::Body);
        assert_eq!(frames[1].1, b"{\"to\":\"a@b\"}");
        assert_ne!(frames[1].0.flags & flags::LAST, 0);
    }

    #[test]
    fn a_job_exchange_reports_the_send_phase_before_the_read_phase() {
        let mut script = WorkerScript::default();
        script.json(MessageType::Ack, 1, &Ack::default());
        let mut channel = script.channel();

        let mut stages = Vec::new();
        channel
            .job(JobHeader::default(), b"", |stage| stages.push(stage))
            .unwrap();

        assert_eq!(stages, vec![RequestStage::Sending, RequestStage::Reading]);
    }

    #[test]
    fn a_call_made_while_a_job_is_in_flight_is_answered() {
        // The consumer side needs this as much as the request side does: an application that caches
        // something while handling a job would otherwise block until its lease ran out.
        let mut script = WorkerScript::default();
        script
            .json(
                MessageType::Call,
                crate::FIRST_CALL_ID,
                &Call {
                    name: "kv.get".to_string(),
                    params: serde_json::json!({"key": "a"}),
                    traceparent: None,
                    token: None,
                },
            )
            .json(MessageType::Ack, 1, &Ack::default());
        let mut channel = script.channel();
        channel.set_call_handler(Box::new(|call: &Call| {
            assert_eq!(call.name, "kv.get");
            Return::ok(serde_json::json!(null))
        }));

        let outcome = channel.job(JobHeader::default(), b"", |_| {}).unwrap();
        assert_eq!(outcome, Ack::default());

        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Job);
        assert_eq!(frames[1].0.message_type, MessageType::Return);
        assert_eq!(
            frames[1].0.request_id,
            crate::FIRST_CALL_ID,
            "the answer goes back under the call's own id, not the job's"
        );
    }

    #[test]
    fn a_response_frame_arriving_for_a_job_is_a_protocol_error() {
        // The distinction the two frame types exist to draw. A worker that answered a job with a
        // `RESPONSE` has confused the two exchanges, and a server that guessed which it meant would be
        // guessing about whether the application's per-request state reset had run.
        let mut script = WorkerScript::default();
        script.head(1, 200, 0);
        let mut channel = script.channel();

        let error = channel
            .job(JobHeader::default(), b"", |_| {})
            .expect_err("a response to a job is a protocol failure");
        assert!(
            error.to_string().contains("a job acknowledgement"),
            "{error}"
        );
    }

    #[test]
    fn a_job_whose_consumer_closes_is_reported_as_closed() {
        // The consumer died mid-job. `Closed` rather than a timeout, and the distinction is what tells
        // the pool whether the *worker* is gone (replace it) or merely slow (kill it).
        let mut channel = WorkerScript::default().channel();
        let error = channel
            .job(JobHeader::default(), b"", |_| {})
            .expect_err("a consumer that vanished cannot answer");
        assert!(matches!(error, WorkerError::Closed(_)), "{error}");
    }

    #[test]
    fn a_job_ack_under_the_wrong_id_is_rejected_but_leaves_the_stream_usable() {
        let mut script = WorkerScript::default();
        script.json(MessageType::Ack, 7, &Ack::default());
        let mut channel = script.channel();

        let error = channel
            .job(JobHeader::default(), b"", |_| {})
            .expect_err("an answer for another job is a correlation failure");
        assert!(
            matches!(error, WorkerError::WrongRequestId { .. }),
            "{error}"
        );
        assert!(
            !error.is_fatal(),
            "a wrong id leaves the stream aligned, so the worker is worth keeping"
        );
    }

    #[test]
    fn telemetry_during_a_job_is_absorbed_rather_than_failing_it() {
        let mut script = WorkerScript::default();
        script
            .json(
                MessageType::Log,
                crate::UNSOLICITED,
                &LogRecord {
                    level: "info".to_string(),
                    message: "handled".to_string(),
                    request_id: 1,
                },
            )
            .json(
                MessageType::Metric,
                crate::UNSOLICITED,
                &MetricRecord {
                    name: "jobs.handled".to_string(),
                    value: 1.0,
                    unit: "count".to_string(),
                },
            )
            .json(MessageType::Ack, 1, &Ack::default());
        let mut channel = script.channel();

        assert_eq!(
            channel.job(JobHeader::default(), b"", |_| {}).unwrap(),
            Ack::default()
        );
        // Kept on the channel, because a job has no response object to attach them to and a scrape
        // reads the lifetime buffers.
        assert_eq!(channel.logs().len(), 1);
        assert_eq!(channel.metrics().len(), 1);
    }

    #[test]
    fn control_waits_for_an_acknowledgement() {
        let mut script = WorkerScript::default();
        script.json(MessageType::ControlAck, crate::UNSOLICITED, &());
        let mut channel = script.channel();

        channel.control(&Control::Reload).unwrap();
        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Control);
        let sent: Control = Json::decode(&frames[0].1).unwrap();
        assert_eq!(sent, Control::Reload);
    }

    #[test]
    fn drain_and_shutdown_send_their_own_control_kinds() {
        let mut script = WorkerScript::default();
        script
            .json(MessageType::ControlAck, crate::UNSOLICITED, &())
            .json(MessageType::ControlAck, crate::UNSOLICITED, &());
        let mut channel = script.channel();

        channel.drain().unwrap();
        channel.shutdown().unwrap();

        let kinds: Vec<Control> = sent_frames(&channel.writer)
            .into_iter()
            .map(|(_, payload)| Json::decode(&payload).unwrap())
            .collect();
        assert_eq!(kinds, vec![Control::Drain, Control::Shutdown]);
    }

    #[test]
    fn an_error_answering_a_control_becomes_a_remote_failure() {
        let mut script = WorkerScript::default();
        script.json(
            MessageType::Error,
            crate::UNSOLICITED,
            &ErrorReport {
                message: "cannot drain".to_string(),
                request_id: 0,
                recoverable: false,
            },
        );
        let mut channel = script.channel();

        let err = channel.drain().unwrap_err();
        assert!(err.to_string().contains("cannot drain"), "{err}");
    }

    #[test]
    fn ping_accepts_a_pong() {
        let mut script = WorkerScript::default();
        script.json(MessageType::Pong, crate::UNSOLICITED, &());
        let mut channel = script.channel();

        channel.ping().unwrap();
        let frames = sent_frames(&channel.writer);
        assert_eq!(frames[0].0.message_type, MessageType::Ping);
    }

    #[test]
    fn telemetry_before_a_pong_is_absorbed() {
        let mut script = WorkerScript::default();
        script
            .json(
                MessageType::Log,
                crate::UNSOLICITED,
                &LogRecord {
                    level: "info".to_string(),
                    message: "still alive".to_string(),
                    request_id: 0,
                },
            )
            .json(MessageType::Pong, crate::UNSOLICITED, &());
        let mut channel = script.channel();

        channel
            .ping()
            .expect("a log line must not fail a health check");
        assert_eq!(channel.take_logs().len(), 1);
    }

    #[test]
    fn ping_refuses_anything_that_is_not_a_pong() {
        let mut script = WorkerScript::default();
        script.head(crate::UNSOLICITED, 200, 0);
        let mut channel = script.channel();

        let err = channel.ping().unwrap_err();
        // The error names the type it wanted by its wire name, so a log line
        // reading "not a valid PONG" is unambiguous.
        assert!(err.to_string().contains("not a valid PONG"), "{err}");
    }

    #[test]
    fn a_corrupted_frame_on_the_worker_side_is_fatal() {
        let mut bytes = {
            let mut script = WorkerScript::default();
            script.head(1, 200, 2);
            script.bytes
        };
        // Flip a payload bit; the checksum must catch it.
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        let mut channel = WorkerChannel::new(Vec::new(), std::io::Cursor::new(bytes));

        let err = channel.request(&RequestHeader::default(), b"").unwrap_err();
        assert!(matches!(err, WorkerError::ChecksumMismatch { .. }), "{err}");
        assert!(err.is_fatal(), "framing has desynchronised");
    }

    #[test]
    fn the_codec_reports_its_own_constants() {
        // Pinned here as well as in the wire-format integration test, because a
        // silent change to either value is a protocol break.
        assert_eq!(HEADER_LEN, 16);
        assert_eq!(MAX_BODY_CHUNK, 64 * 1024);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }
}
