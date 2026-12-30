//! The message payloads, and the JSON codec behind them.
//!
//! Payloads are JSON in version 1. That choice is behind [`Codec`] so the wire
//! framing never has to change if profiling ever justifies msgpack: the header,
//! the checksum and the framing are payload-agnostic by construction.
//!
//! Bodies are deliberately **not** JSON. A request's body travels in [`Body`]
//! frames as raw bytes, because base64 inside JSON inflates an upload by a third
//! and makes the runtime do work per byte on the hot path.
//!
//! The field names here are part of the protocol, because the PHP SDK decodes
//! the same JSON. Renaming a field is a protocol change.

use serde::{Deserialize, Serialize};

/// The server's opening frame: the protocol version, and the policies it wants used.
///
/// A dedicated struct rather than the `RequestHeader` this used to reuse. Two reasons: a
/// `RequestHeader` travels on *every* request, so a policy field there would add bytes to
/// the hot path, and a `HELLO` carrying request-shaped JSON read as though a request were
/// being described. The field names are part of the protocol, because the PHP SDK decodes
/// the same JSON.
///
/// `no_checksum` defaults to `false`, which is the fail-safe direction: a peer that does not
/// know the field keeps verifying checksums, and a server that says nothing means "required".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The protocol version the server speaks.
    ///
    /// Previously absent, because the reused `RequestHeader` had no such field and the SDK
    /// defaulted it to its own. Stating it makes a mismatched pair visible at the first frame.
    pub protocol_version: u8,
    /// Whether the worker may omit the per-frame checksum.
    #[serde(default)]
    pub no_checksum: bool,
}

/// The PHP and volucer versions a worker reports at handshake.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    /// The worker's own protocol version, so a mismatched SDK is caught at
    /// handshake rather than on the first request.
    pub protocol_version: u8,
    /// `PHP_VERSION`.
    #[serde(default)]
    pub php_version: String,
    /// `PHP_SAPI`.
    #[serde(default)]
    pub sapi: String,
    /// The worker process id, for logging.
    #[serde(default)]
    pub pid: u32,
    /// What the worker's bootstrap reported, free-form and for logs only.
    #[serde(default)]
    pub runtime: String,
    /// Whether the worker agreed to omit the per-frame checksum.
    ///
    /// The worker's *answer*, not its preference: a server that requires checksums will not
    /// have offered, so an absent or `false` value means the worker is checksumming. Recorded
    /// so the pool can see what a worker actually agreed to rather than assuming it followed.
    #[serde(default)]
    pub no_checksum: bool,
    /// Whether this worker can accept a request body whose length it is not told up front.
    ///
    /// **The server must never stream a body to a worker that did not say this**, and the
    /// direction of that rule is what makes the feature safe to add to a live protocol. An SDK
    /// that predates this field decodes it as `false`, keeps receiving `body_len`, and behaves
    /// exactly as it did — whereas a server that streamed anyway would send a head whose
    /// `body_len` is absent, which an older SDK reads as `0`, concludes there is no body, and
    /// then reads the first `BODY` frame as the *response* to its own request. One missing
    /// field would desynchronise every request, so the capability is advertised by the party
    /// that would have to cope with the new shape, exactly like [`Self::no_checksum`].
    #[serde(default)]
    pub stream_request_body: bool,
    /// Whether this worker answers a `PING` with a `PONG`.
    ///
    /// **The server must never ping a worker that did not say this**, and the direction of the
    /// rule is the same one [`Self::stream_request_body`] follows, for a sharper reason: a
    /// worker that does not understand `PING` does not ignore it — it treats an unknown frame
    /// type as a protocol error and **exits**, because skipping a frame would silently misalign
    /// its reader. A server that probed for the capability by sending one would therefore kill
    /// every worker it asked, discover the answer by destroying the pool, and repeat that every
    /// idle period. So the party that has to cope is the party that advertises, exactly as with
    /// `stream_request_body`.
    ///
    /// An SDK that predates this field decodes it as `false` and is simply never pinged, which is
    /// the behaviour it had before the field existed. The PHP SDK has answered `PING` since its
    /// first commit, so it advertises `true`; a third-party worker on another runtime is the case
    /// this key exists for.
    #[serde(default)]
    pub answers_ping: bool,
    /// Which **master** boot this worker inherited, as unix milliseconds, or `0` for unknown.
    ///
    /// The field exists to make a deployment's progress observable, because the thing a deploy
    /// changes is not the child: an attached or forked worker inherits the master's heap, so a
    /// replacement child maps *the same classes and the same OPcache segment* and runs the same
    /// code. Restarting children therefore changes nothing, and "did the new code land" has no
    /// answer from `pid` alone — a pid turns over on every recycle, including recycles that loaded
    /// no new code at all.
    ///
    /// **Ordered, not opaque.** Unix milliseconds increase, so a pool mid-hand-over can be
    /// described rather than guessed at: a slot whose value is **lower** than another slot's in the
    /// same pool is a slot that has not migrated yet, while a slot whose value *changed* is one that
    /// did. That is the difference between reporting "three of sixteen still run the previous
    /// master, sweep again" and counting a no-op as a finished deploy, which is exactly the lie
    /// [`RespawnReport::is_complete`] refuses to tell.
    ///
    /// **Absent means unknown, and unknown is reported as unknown.** An SDK that predates this
    /// field decodes it as `0` and is simply never claimed to have been deployed; treating `0` as a
    /// boot time would make every old worker look like the oldest one in the pool. The direction is
    /// the same one [`Self::stream_request_body`] and [`Self::answers_ping`] follow: the party that
    /// has to cope is the party that advertises.
    ///
    /// [`RespawnReport::is_complete`]: volucer_server::RespawnReport::is_complete
    #[serde(default)]
    pub boot_id: u64,
    /// Whether this worker can serve a WebSocket connection's events.
    ///
    /// **The server must never route a WebSocket event to a worker that did not say this**, and the
    /// direction of that rule is the same one [`Self::stream_request_body`] and [`Self::answers_ping`]
    /// follow: the party that has to cope is the party that advertises. An SDK that predates the field
    /// decodes it as `false` and is simply never offered a connection, which is exactly the behaviour it
    /// had before — whereas a server that routed one anyway would send a request carrying `websocket`,
    /// which an older SDK does not know and therefore cannot answer meaningfully.
    ///
    /// The advertised capability is what a route's `backend` is checked against at configuration time and
    /// what a handshake is refused against at run time: a pool in which every worker said `false` refuses
    /// the upgrade rather than accepting it and failing on the first message.
    #[serde(default)]
    pub websocket: bool,
}

/// The client certificate a TLS listener verified (mutual TLS).
///
/// Carried in the request head's `client_cert` only when the connection presented a certificate
/// that verified against `[server.tls].client_ca`; absent otherwise. The same two values are the
/// CGI variables `SSL_CLIENT_S_DN` and `SSL_CLIENT_S_DN_CN`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCert {
    /// The subject distinguished name, as `SSL_CLIENT_S_DN` carries it.
    #[serde(default)]
    pub subject: String,
    /// The subject's common name, when the certificate has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cn: Option<String>,
}

/// What the server tells a worker when asking it to serve a request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestHeader {
    pub method: String,
    /// The full request target, e.g. `/index.php/foo?x=1`.
    pub uri: String,
    #[serde(default)]
    pub protocol: String,
    /// Request headers, preserving order and case as received.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Client address, for `REMOTE_ADDR`.
    #[serde(default)]
    pub remote_addr: String,
    /// The user a front end authenticated, for `REMOTE_USER`.
    ///
    /// **Absent on a request nobody authenticated**, so such a head is byte-for-byte what it was
    /// before this field existed, and an SDK that predates it ignores the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_user: Option<String>,
    /// The client certificate the TLS listener verified, for mutual TLS.
    ///
    /// **Absent when no certificate was presented**, so an unauthenticated connection's head is
    /// byte-for-byte what it was before this field existed. Only a listener that configured
    /// `[server.tls].client_ca` ever sets it; behind a proxy that terminates TLS itself it is
    /// populated only when the proxy forwards the `SSL_CLIENT_*` variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<ClientCert>,
    /// How many body bytes follow in `Body` frames.
    ///
    /// **Absent when the length is not known**, which is what request-body streaming means: the
    /// server forwards frames as the client produces them, so it cannot state a total before the
    /// first one. An *absent* field rather than `0`, and for the reason
    /// [`ResponseHead::body_len`] spells out: `0` already means "correctly empty", and a reader
    /// that treated every zero as "read until `LAST`" would wait for frames that a `GET` will
    /// never send.
    ///
    /// Only a worker that set [`HelloAck::stream_request_body`] is ever sent a head without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_len: Option<u64>,
    /// The absolute script the server routed to.
    #[serde(default)]
    pub script_filename: String,
    /// Whether the request arrived over TLS.
    #[serde(default)]
    pub https: bool,
    /// What this request is, when it is not an HTTP request at all.
    ///
    /// **`None` on every ordinary request**, which is the whole of the interoperability story: an SDK
    /// that predates this field decodes an absent key as `None` and serves the request exactly as it
    /// always did. The field is additive in the strict sense — a request without it is byte-for-byte
    /// the frame it was before the field existed, because [`serde`] skips the key.
    ///
    /// One field rather than a new [`crate::MessageType`], and that is the load-bearing decision. A new
    /// frame type would be an unknown frame type to every deployed SDK, and an unknown frame type is not
    /// ignored by this protocol: a worker treats it as an error and **exits**, because skipping a frame
    /// would silently misalign its reader. A field inside the request's own JSON cannot do that.
    ///
    /// Only a worker that set [`HelloAck::websocket`] is ever sent a request carrying it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket: Option<WebSocketEvent>,
}

/// What happened on a WebSocket connection, for the request that reports it.
///
/// # Why the message is a `REQUEST` with this attached
///
/// The alternative — a `WEBSOCKET` frame the application answers — would describe a second exchange and
/// a second way to reply, and the whole point of the Phase-2 design is that there is **one** way: the
/// pool is asked to run something, and the answer is an ordinary `RESPONSE`. So a message arriving down a
/// socket becomes a request whose body *is* the message, whose `uri`/`headers` are the handshake's (so an
/// application can authenticate once, at `Open`), and which carries this struct to say which connection
/// and which kind of event.
///
/// # The three kinds and what an application must do with each
///
/// - [`WsKind::Open`] — the connection was accepted and its handshake completed. `uri` and `headers` are
///   the client's, so this is where an application authenticates and decides which channels to join. Its
///   reply's status decides whether the connection stays: anything but `2xx` closes it.
/// - [`WsKind::Message`] — one message arrived. The body is the payload; `binary` says which frame type to
///   send back. The reply is sent to this connection.
/// - [`WsKind::Close`] — the connection ended, for any reason including a deploy. **No reply is sent and
///   none should be produced**; the request exists so a handler can clean up per-connection state.
///
/// `Close` arrives once per connection and cannot be retried, so a handler that allocates per connection
/// must free there rather than rely on a timeout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSocketEvent {
    /// The connection's id, as the registry numbers it.
    ///
    /// The same number a `websocket.*` call uses, so a handler can reply to a *different* connection
    /// than the one that spoke — which is what a chat room needs and what makes a connection id worth
    /// carrying at all.
    pub connection: u64,
    /// Which of the three events this is.
    pub kind: WsKind,
    /// Whether the message arrived as a binary frame.
    ///
    /// Meaningful for [`WsKind::Message`] only, and stated here rather than as a header because it
    /// belongs to the *request*: an application that reads it from a header would have to know which
    /// header name this server chose, which is the kind of implicit coupling a typed field avoids.
    #[serde(default)]
    pub binary: bool,
}

/// Which event on a connection a request reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WsKind {
    /// The handshake completed and the connection is live.
    Open,
    /// A message arrived.
    Message,
    /// The connection ended.
    Close,
}

impl RequestHeader {
    /// Look up a header case-insensitively, the way HTTP requires.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The content type, if the client sent one.
    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// A borrowed view of this header, with `body_len` supplied by the caller.
    ///
    /// Every field is borrowed, so this allocates nothing. It exists so an owned
    /// `RequestHeader` can be framed without cloning it, and so the frame's shape has one
    /// definition: the `body_len` that matters is the length of the body about to be framed,
    /// which the caller holds and this type cannot see.
    ///
    /// `Some(len)` frames exactly that many bytes; `None` says the length is unknown and the
    /// body ends at the `LAST` frame, which is only legal for a worker that advertised
    /// [`HelloAck::stream_request_body`].
    pub fn draft(
        &self,
        body_len: Option<u64>,
    ) -> crate::codec::RequestHeaderJson<'_, crate::codec::HeaderPairs<'_>> {
        crate::codec::RequestHeaderJson {
            method: &self.method,
            uri: &self.uri,
            protocol: &self.protocol,
            headers: crate::codec::BorrowedHeaders::new(crate::codec::HeaderPairs(
                self.headers.iter(),
            )),
            remote_addr: &self.remote_addr,
            remote_user: self.remote_user.as_deref(),
            client_cert: self.client_cert.as_ref(),
            body_len,
            script_filename: &self.script_filename,
            https: self.https,
            websocket: self.websocket.as_ref(),
        }
    }
}

/// The response head a worker sends before its body.
///
/// `Default` is hand-written rather than derived so it agrees with the serde
/// defaults below: an omitted field and a constructed default must not mean
/// different things.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseHead {
    /// HTTP status code.
    #[serde(default = "default_status")]
    pub status: u16,
    /// Response headers, in the order the application produced them.
    ///
    /// Serialized as the list of pairs it is. **Deserialized from either a list of pairs or a
    /// map**, because the two are the same response written by two runtimes and the server is the
    /// only place that can accept both.
    ///
    /// A PSR-7 response holds its headers as `array<string, list<string>>` — a map, since a field
    /// such as `Set-Cookie` repeats — while this protocol carries an ordered `Vec<(String, String)>`.
    /// Requiring the worker to unfold the map puts a per-request loop, and a decision about
    /// repeated fields, in every application that ever answers a request: the kind of translation
    /// that gets copied, and then copied wrongly. Accepting both shapes here costs one branch at
    /// the decode site and removes the conversion from the application entirely.
    ///
    /// The map form emits one pair per value, so a repeated field keeps every value and the
    /// front-end writes one header line per pair. Order within a field is the order the
    /// application added them; order between fields is the map's, which PSR-7 does not define.
    #[serde(default, deserialize_with = "headers_from_pairs_or_map")]
    pub headers: Vec<(String, String)>,
    /// How many body bytes follow in `Body` frames.
    ///
    /// **Authoritative for a buffered response, and ignored for a streamed one.** A worker that
    /// knows its body's length declares it, and the reader then checks the declaration against what
    /// actually arrives — an error rather than a truncated response read as a complete one.
    ///
    /// A worker that does *not* know the length, because it is generating the body as it goes,
    /// declares `0` and sets [`flags::STREAMED`](crate::header::flags::STREAMED) on the header
    /// frame instead. The two spellings are kept apart deliberately: `body_len: 0` with no flag is a
    /// genuinely empty body, so a reader that treated a zero length as "unknown" would read the
    /// *next request's* frames as this response's body. That is the failure the explicit flag
    /// exists to prevent.
    #[serde(default)]
    pub body_len: u64,
}

impl Default for ResponseHead {
    fn default() -> Self {
        ResponseHead {
            status: default_status(),
            headers: Vec::new(),
            body_len: 0,
        }
    }
}

fn default_status() -> u16 {
    200
}

/// Accept a response's headers as **either** a list of pairs or a map of name to values.
///
/// The list of pairs is what this protocol speaks and what a worker SDK built for it sends. The map
/// is what every PSR-7 response already holds, and what a framework's `Response::getHeaders()`
/// returns: `array<string, list<string>>`, with a flat `array<string, string>` also accepted because
/// a framework that returns one value per name is still describing headers.
///
/// **This belongs here rather than in the application** for the same reason `ResponseHead::default`
/// is hand-written here: it is a property of what the protocol accepts, not of what any one
/// application does. A conversion in application code is a conversion every application must copy,
/// and the copy is where a repeated field silently becomes the string `"Array"`.
///
/// Implemented as a visitor, **not** by decoding to `serde_json::Value` first. The pair path is the
/// hot one — it is what every worker in production sends — and this crate pins the allocations a
/// response costs (`tests/allocations.rs`), so materialising an intermediate value per head would be
/// a per-request regression paid by every deployment to support a shape one SDK version uses. The
/// visitor allocates exactly what `Vec<(String, String)>` needs in both shapes: the strings, and the
/// one vector.
fn headers_from_pairs_or_map<'de, D>(deserializer: D) -> Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_any(HeadersVisitor)
}

/// The visitor behind [`headers_from_pairs_or_map`].
struct HeadersVisitor;

impl<'de> serde::de::Visitor<'de> for HeadersVisitor {
    type Value = Vec<(String, String)>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "a list of [name, value] pairs, or a map of name to a string or a list of strings",
        )
    }

    /// The protocol's own shape: `[["Content-Type", "text/plain"], ...]`.
    fn visit_seq<A>(self, mut pairs: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut headers = Vec::with_capacity(pairs.size_hint().unwrap_or(0));
        // A pair is decoded through `(String, String)`, which is what the protocol declares and what
        // rejects a pair of the wrong arity or a non-string element with serde's own message.
        while let Some((name, value)) = pairs.next_element::<(String, String)>()? {
            headers.push((name, value));
        }
        Ok(headers)
    }

    /// The PSR-7 shape: `{"Content-Type": ["text/plain"], "Set-Cookie": ["a=1", "b=2"]}`. One pair
    /// per value, in order, so a repeated field keeps every value.
    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut headers = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some(name) = map.next_key::<String>()? {
            // `OneOrMany` accepts a bare string or a list of them, so a flat map and a PSR-7 map are
            // the same code path. It never stringifies a list into `"Array"`: the list is unfolded.
            //
            // The field's name travels into the seed so the error names *which* header was malformed.
            // A response that is missing `Content-Type` answers faster than a correct one, so "some
            // value was not a string" is not an actionable message.
            let values = map.next_value_seed(HeaderValueSeed { name: name.clone() })?;
            for value in values {
                headers.push((name.clone(), value));
            }
        }
        Ok(headers)
    }
}

/// A header field's value: one string, or a list of them.
///
/// Deserialised through a visitor rather than an untagged enum because a list must stay a list. This
/// is the type that makes `{"Set-Cookie": ["a=1", "b=2"]}` two header lines; folding it as though it
/// were a string is what produced the literal `"Array"` at the call sites this replaced.
struct OneOrMany(Vec<String>);

/// [`OneOrMany`] carrying the field name, so a malformed value names the header it belongs to.
struct HeaderValueSeed {
    name: String,
}

impl<'de> serde::de::DeserializeSeed<'de> for HeaderValueSeed {
    type Value = Vec<String>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer
            .deserialize_any(OneOrManyVisitor)
            .map(|OneOrMany(values)| values)
            .map_err(|error| {
                serde::de::Error::custom(format!("the response header {:?}: {}", self.name, error))
            })
    }
}

struct OneOrManyVisitor;

impl<'de> serde::de::Visitor<'de> for OneOrManyVisitor {
    type Value = OneOrMany;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a string or a list of strings")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(OneOrMany(vec![value.to_owned()]))
    }

    /// The flat form: `{"Content-Type": "text/plain"}`.
    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(OneOrMany(vec![value]))
    }

    /// The PSR-7 form: `{"Set-Cookie": ["a=1", "b=2"]}`.
    fn visit_seq<A>(self, mut values: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut collected = Vec::with_capacity(values.size_hint().unwrap_or(0));
        while let Some(value) = values.next_element::<String>()? {
            collected.push(value);
        }
        Ok(OneOrMany(collected))
    }
}

/// The terminal message for a request: how it went, and what it cost.
///
/// `app_status` is the *application's* exit status and is **not** the HTTP
/// status. A worker that throws can report `app_status = 1` while the response
/// head still carries `status = 500`; conflating the two is how a protocol ends
/// up unable to express a failed request that produced a valid error page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnd {
    /// The application's own status. Non-zero is normal and not a protocol
    /// failure.
    #[serde(default)]
    pub app_status: i32,
    /// The worker's peak resident set in bytes, so the pool can recycle on a
    /// threshold without having to ask the operating system.
    #[serde(default)]
    pub peak_memory_bytes: u64,
    /// How long the application spent handling the request, in microseconds.
    /// Measured by the worker, so it excludes volucer's own overhead and makes
    /// the two comparable when profiling.
    #[serde(default)]
    pub duration_us: u64,
    /// Whether this worker is willing to serve another request. A worker that
    /// handled a fatal error reports `false` and is replaced instead of reused.
    #[serde(default = "default_true")]
    pub keep_alive: bool,
}

/// Hand-written for the same reason as [`ResponseHead::default`]: a constructed
/// default must not contradict the serde default for an omitted field.
impl Default for RequestEnd {
    fn default() -> Self {
        RequestEnd {
            app_status: 0,
            peak_memory_bytes: 0,
            duration_us: 0,
            keep_alive: default_true(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// A log record emitted by a worker, outside any request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    /// RFC 5424-ish level name: `emergency`, `alert`, `critical`, `error`,
    /// `warning`, `notice`, `info`, `debug`.
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub message: String,
    /// The request this log line belongs to, when it happened inside one.
    #[serde(default)]
    pub request_id: u32,
}

/// A metric sample.
///
/// `PartialEq` only — an `f64` cannot be `Eq` (`NaN != NaN`), and a metric is a
/// measurement rather than an identifier, so exact equality is not a
/// meaningful claim to make about it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricRecord {
    pub name: String,
    /// Kept as `f64` because a metric that could only be an integer would be
    /// useless for latency and memory ratios.
    pub value: f64,
    #[serde(default)]
    pub unit: String,
}

/// A control message from the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Control {
    /// Stop accepting new work and exit once the current request finishes.
    Drain,
    /// Exit immediately; the current request is lost.
    Shutdown,
    /// Re-run the worker's bootstrap without exiting, for a boot cache.
    Reload,
    /// Ask the worker to report its memory usage.
    Report,
}

/// A call the server makes to a running worker.
///
/// **The request is the method and its parameters, and the server never interprets either.** A call
/// is `"<namespace>.<verb>"` — `kv.get`, `lock.acquire`, `metrics.observe` — and the params are JSON
/// the namespace's handler understands. Keeping the payload opaque here is what lets the frame layer
/// stay ignorant of what a KV store is: the exchange thread hands the call to a handler and writes
/// back whatever comes out.
///
/// `name` rather than `method` because `method` is already the HTTP verb on [`RequestHeader`], and two
/// fields called `method` in one protocol is how a reader comes to believe a call carries an HTTP
/// request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    /// `"<namespace>.<verb>"`, e.g. `kv.get`.
    pub name: String,
    /// The parameters, as the namespace's handler expects them. JSON, and opaque here.
    #[serde(default)]
    pub params: serde_json::Value,
    /// The `traceparent` this call belongs to, so a span can continue across the call.
    ///
    /// Carried from the start rather than added later, because it costs a field now and is a protocol
    /// change once anything is deployed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// Which backend made this call, for a call that arrived on the `[rpc]` listener.
    ///
    /// **Absent on a worker's channel, and that absence is meaningful.** A worker's registry is built
    /// for its own backend and installed on that backend's channels, so a call arriving there has
    /// already been attributed by the connection it came on — a token would be a second answer to a
    /// question the topology has settled. A call arriving on `[rpc]` has no such connection: the
    /// socket is shared by every granted backend, so the identity has to travel with the call.
    ///
    /// A `#[serde(default)]` field rather than a handshake, because a CGI process is recreated per
    /// request: any state established up front is paid for on every request, while sixty-four bytes
    /// on a call that is about to do I/O anyway is not. It also means a stale connection cannot hold
    /// a grant that a reloaded configuration has withdrawn — the token is judged per call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// The worker's answer to a [`Call`].
///
/// **An error is a successful `Return` with `ok: false`**, not an `ERROR` frame. The distinction
/// matters: an `ERROR` frame describes a protocol failure and can be unrecoverable, while a call that
/// could not be served — an unknown method, a backend that timed out, a lock whose state is unknown —
/// is an ordinary answer to an ordinary question. Sending `ERROR` for those would make a missing KV
/// entry look like a broken worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Return {
    /// Whether the call was served.
    pub ok: bool,
    /// The result, when `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Why it was not, when not `ok`. Free-form, and read by a human.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether the failure left the call's effect in an unknown state.
    ///
    /// **A third answer, not a boolean pair.** `ok: false` with `unknown: false` means nothing
    /// happened — an unknown method, a value that is not there. `ok: false` with `unknown: true` means
    /// the call may or may not have taken effect: a lock acquired before the reply was lost, a write
    /// that was sent and not acknowledged. The caller must resolve that by asking, and an API that
    /// collapsed the two would make "the write failed" and "the write may have happened" the same
    /// answer — which is how a retry duplicates a side effect. This is the ambiguity RoadRunner's
    /// own lock implementation has, modelled explicitly rather than
    /// left to a comment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
}

impl Return {
    /// A served call.
    pub fn ok(result: serde_json::Value) -> Self {
        Return {
            ok: true,
            result: Some(result),
            error: None,
            unknown: false,
        }
    }

    /// A call that did not happen.
    pub fn refused(reason: impl Into<String>) -> Self {
        Return {
            ok: false,
            result: None,
            error: Some(reason.into()),
            unknown: false,
        }
    }

    /// A call whose effect cannot be determined.
    pub fn unknown_state(reason: impl Into<String>) -> Self {
        Return {
            ok: false,
            result: None,
            error: Some(reason.into()),
            unknown: true,
        }
    }
}

/// A job handed to a consumer, for the payload of a [`crate::MessageType::Job`].
///
/// # Why this is not a `RequestHeader`
///
/// The two look alike — an id, a name, a body — and sharing one struct would have saved this type. It
/// would also have made "is this an HTTP request or a job?" a question answered by which fields happen
/// to be non-empty, which is exactly the ambiguity [`crate::MessageType::Job`] exists to remove. The
/// three fields below are the ones RoadRunner's own consumer receives: a task name, a string header
/// bag, and an opaque payload.
///
/// **The payload travels in `BODY` frames, not here**, exactly as a request body does and for the same
/// reason: base64 inside JSON inflates an upload by a third and makes the runtime do work per byte.
/// `body_len` is the declaration that lets the consumer size its read before a byte of it arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobHeader {
    /// The pipeline this job came from, so a consumer can tell two queues apart in a log.
    pub pipeline: String,
    /// The driver's id for the job, unique within its pipeline.
    ///
    /// Worth sending separately from the task name because it is what an application writes down when
    /// it wants to find this job again in a dashboard, and because the reservation that acknowledges it
    /// is *not* derivable from it — see [`crate::MessageType::Ack`].
    pub id: String,
    /// The application's task name, e.g. `App\Jobs\SendEmail`. Opaque to the server.
    pub task: String,
    /// Application metadata, in the order the driver stored it. **String values only.**
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// How many times this job has been reserved, counting this one.
    ///
    /// The number an application's retry policy reads. The server neither sets a limit nor acts on it:
    /// retry, backoff and dead-lettering stay the application's.
    #[serde(default)]
    pub attempts: u32,
    /// How many payload bytes follow in `BODY` frames.
    #[serde(default)]
    pub body_len: u64,
    /// The `traceparent` this job belongs to, so a job's span continues the producer's trace.
    ///
    /// A field rather than a reserved header, because headers are the *application's* and a server that
    /// wrote a key into them would be one rename away from corrupting an application that used it. Same
    /// argument as [`Call::traceparent`], and the same field name so both directions read alike.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
}

impl JobHeader {
    /// Look up a header case-insensitively.
    ///
    /// Case-insensitive because these are PSR-7-shaped headers and the SDK exposes them that way, so
    /// a consumer that reads `X-Retry` and a producer that wrote `x-retry` must agree.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What a consumer decided about a job: the payload of a [`crate::MessageType::Ack`].
///
/// # Why this is one frame and not three
///
/// RoadRunner's consumer protocol has five answer types — `NoError`, `Error`, `ACK`, `NACK`, `REQUEUE`
/// — and three of them are the same decision written differently. What the queue can actually do with
/// an answer is exactly three things, so this is a three-variant enum and the frame type says which:
///
/// - [`JobOutcome::Ack`] — done, forget it. The server acknowledges the reservation.
/// - [`JobOutcome::Requeue`] — not done, and it should be tried again. The server negatively
///   acknowledges, which returns the job to its pipeline.
/// - [`JobOutcome::Reject`] — not done, and it should **not** be tried again. The server acknowledges
///   the reservation without a failure, because the alternative is a job that comes back for ever.
///
/// # Why the outcome is not the `ok` of a `Return`
///
/// Because "the consumer failed" and "the job failed" are different facts and the queue only acts on
/// the second. A consumer whose handler threw has produced a failure *result*; whether the job should
/// run again is a decision only the application can make — the same reason the server imposes no retry
/// policy at all. The two are separate fields here so that a consumer can report a reason without the
/// reason implying a requeue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum JobOutcome {
    /// The job was handled. The reservation is acknowledged.
    Ack,
    /// The job was not handled and should be handed out again.
    ///
    /// **The server does not delay it.** A retry delay is the application's — RoadRunner's consumer can
    /// say `withDelay`, and the honest way to offer that here is for the application to push a new job
    /// rather than for the server to hold a reservation open, because a held reservation is
    /// indistinguishable from a consumer that crashed.
    Requeue {
        /// Why it was requeued, for the log. Free-form, and read by a human.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The job failed and must not be retried. The reservation is acknowledged rather than nacked,
    /// because a job that has been decided against is not a job that is waiting.
    Reject {
        /// Why, for the log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl JobOutcome {
    /// The name of this outcome, as the protocol document and the SDK spell it.
    ///
    /// An associated function rather than a `Display` impl, so a log line can name an outcome as a
    /// `&'static str` without allocating.
    pub fn name(&self) -> &'static str {
        match self {
            JobOutcome::Ack => "ack",
            JobOutcome::Requeue { .. } => "requeue",
            JobOutcome::Reject { .. } => "reject",
        }
    }

    /// The reason, if the consumer gave one.
    pub fn reason(&self) -> Option<&str> {
        match self {
            JobOutcome::Ack => None,
            JobOutcome::Requeue { reason } | JobOutcome::Reject { reason } => reason.as_deref(),
        }
    }
}

/// The terminal frame of a `JOB` exchange: what the consumer decided, and what it cost.
///
/// # Why this wraps [`JobOutcome`] rather than being it
///
/// Because a job has no `END` frame, and the three things `END` carries are the three things the
/// pool recycles on: `peak_memory_bytes` against `memory_limit_mb`, `keep_alive` for a consumer that
/// asks to be replaced, and `duration_us` for the profile. A job exchange that reported only the
/// outcome would make `[jobs.pool] memory_limit_mb` a setting the configuration accepts and nothing
/// reads — which is worse than not offering it, because an operator would have no way to tell.
///
/// Flattened rather than nested for a wire reason: the frame already says it is an `ACK`, so an
/// envelope inside it would be a second copy of the same fact, and flattening keeps the JSON
/// `{"outcome":"ack","peak_memory_bytes":…}` rather than adding a level that every reader has to
/// traverse. Adding these fields is additive in the protocol's sense — a consumer that does not know
/// them sends an object the server reads with defaults, and the pool then recycles on memory limits it
/// cannot see, which is exactly what a worker that does not report does today.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// Whether the job was handled, should be retried, or was given up on.
    ///
    /// The only field that decides something the *server* does; the rest are what it reports.
    #[serde(flatten)]
    pub outcome: JobOutcome,
    /// The consumer's peak resident set in bytes, for `memory_limit_mb`.
    ///
    /// Per job and not per process, for the reason `RequestEnd::peak_memory_bytes` documents: the SDK
    /// resets PHP's high-water mark after reading it, so this describes the job that just finished.
    #[serde(default)]
    pub peak_memory_bytes: u64,
    /// Whether this consumer is willing to handle another job.
    ///
    /// A consumer that reports `false` is replaced rather than reused — the same signal as
    /// `RequestEnd::keep_alive`, and the mechanism an application uses when it has put itself into a
    /// state it cannot clean up. **Defaulting to `true`**, so a consumer that says nothing is reused:
    /// the fail-safe direction is the one that does not silently recycle a worker on every job.
    #[serde(default = "default_true")]
    pub keep_alive: bool,
    /// How long the application spent handling the job, in microseconds.
    #[serde(default)]
    pub duration_us: u64,
}

impl Default for Ack {
    fn default() -> Self {
        Ack {
            outcome: JobOutcome::Ack,
            peak_memory_bytes: 0,
            keep_alive: default_true(),
            duration_us: 0,
        }
    }
}

/// A description of a failure, used in `Error` frames.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReport {
    #[serde(default)]
    pub message: String,
    /// The request the failure belongs to, when it is not the frame's own id.
    #[serde(default)]
    pub request_id: u32,
    /// Whether the worker considers itself usable afterwards.
    #[serde(default)]
    pub recoverable: bool,
}

/// A payload encoder. JSON today; the indirection is the extension point.
pub trait Codec {
    fn encode<T: Serialize>(value: &T) -> crate::Result<Vec<u8>>;
    /// The same encoding, into a buffer the caller owns and will reuse.
    ///
    /// The request frame is encoded once per request, and the channel that sends it lives
    /// for many requests, so a `Vec` per request is pure churn: the bytes are handed to
    /// [`write_frame`] and dropped immediately. The buffer is cleared, not shrunk, so the
    /// capacity outlives the request that needed it.
    fn encode_into<T: Serialize + ?Sized>(out: &mut Vec<u8>, value: &T) -> crate::Result<()>;
    fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> crate::Result<T>;
}

/// The JSON codec, which is what version 1 negotiates.
#[derive(Debug, Clone, Copy, Default)]
pub struct Json;

impl Codec for Json {
    fn encode<T: Serialize>(value: &T) -> crate::Result<Vec<u8>> {
        Ok(serde_json::to_vec(value)?)
    }

    fn encode_into<T: Serialize + ?Sized>(out: &mut Vec<u8>, value: &T) -> crate::Result<()> {
        out.clear();
        serde_json::to_writer(std::io::Cursor::new(&mut *out), value)?;
        Ok(())
    }

    fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> crate::Result<T> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_header_round_trips_and_finds_headers_case_insensitively() {
        let header = RequestHeader {
            method: "POST".to_string(),
            uri: "/index.php?x=1".to_string(),
            protocol: "HTTP/1.1".to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            remote_addr: "127.0.0.1".to_string(),
            remote_user: None,
            client_cert: None,
            body_len: Some(17),
            script_filename: "/srv/app/public/index.php".to_string(),
            https: true,
            websocket: None,
        };

        let encoded = Json::encode(&header).unwrap();
        let decoded: RequestHeader = Json::decode(&encoded).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(decoded.header("content-type"), Some("application/json"));
        assert_eq!(decoded.content_type(), Some("application/json"));
        assert!(decoded.header("absent").is_none());
    }

    #[test]
    fn a_missing_content_type_is_none_not_an_empty_string() {
        let header = RequestHeader::default();
        assert_eq!(header.content_type(), None);
    }

    #[test]
    fn a_response_without_a_status_defaults_to_200() {
        let decoded: ResponseHead = Json::decode(b"{}").unwrap();
        assert_eq!(decoded.status, 200);
        assert!(decoded.headers.is_empty());
    }

    /// The protocol's own shape, and the one the PHP SDK sends: a list of pairs.
    #[test]
    fn response_headers_arrive_as_a_list_of_pairs() {
        let decoded: ResponseHead = Json::decode(
            br#"{"status":200,"headers":[["Content-Type","text/plain; charset=utf-8"]]}"#,
        )
        .unwrap();

        assert_eq!(
            decoded.headers,
            vec![(
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string()
            )]
        );
    }

    /// What every PSR-7 `Response::getHeaders()` returns: a map of name to list of values. A worker
    /// that hands the map straight to the SDK must work, because the alternative is a conversion in
    /// application code — the thing this decoder exists to remove.
    #[test]
    fn response_headers_arrive_as_a_psr7_map() {
        let decoded: ResponseHead = Json::decode(
            br#"{"status":200,"headers":{"Content-Type":["text/plain; charset=utf-8"]}}"#,
        )
        .unwrap();

        assert_eq!(
            decoded.headers,
            vec![(
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string()
            )]
        );
    }

    /// The case that motivated accepting a map at all. Folding a map without unfolding its values
    /// stringifies the list, and PHP's `(string)` on an array is the literal `"Array"` — a response
    /// that looks successful and has the wrong headers.
    #[test]
    fn a_repeated_field_keeps_every_value() {
        let decoded: ResponseHead =
            Json::decode(br#"{"headers":{"Set-Cookie":["a=1; Path=/","b=2; Path=/"]}}"#).unwrap();

        assert_eq!(
            decoded.headers,
            vec![
                ("Set-Cookie".to_string(), "a=1; Path=/".to_string()),
                ("Set-Cookie".to_string(), "b=2; Path=/".to_string()),
            ]
        );
    }

    /// A flat map of name to value is still a description of headers.
    #[test]
    fn response_headers_arrive_as_a_flat_map() {
        let decoded: ResponseHead =
            Json::decode(br#"{"headers":{"Content-Type":"text/plain"}}"#).unwrap();

        assert_eq!(
            decoded.headers,
            vec![("Content-Type".to_string(), "text/plain".to_string())]
        );
    }

    /// A repeated field must never be stringified: `"Array"` is what a fold without an inner loop
    /// produces, so a test that only checked the *name* survived would pass on the bug.
    #[test]
    fn a_header_value_is_never_the_word_array() {
        let decoded: ResponseHead =
            Json::decode(br#"{"headers":{"Set-Cookie":["a=1","b=2"]}}"#).unwrap();

        assert!(
            decoded.headers.iter().all(|(_, value)| value != "Array"),
            "a list value was stringified instead of unfolded: {:?}",
            decoded.headers
        );
    }

    /// A malformed value is an error rather than a silently dropped header, because a response that
    /// is missing `Content-Type` answers *faster* than a correct one.
    #[test]
    fn a_non_string_header_value_is_an_error() {
        let error = Json::decode::<ResponseHead>(br#"{"headers":{"X-Count":5}}"#).unwrap_err();
        let message = error.to_string();

        assert!(
            message.contains("X-Count") && message.contains("integer"),
            "the error should name the field and what arrived, got: {message}"
        );
    }

    /// An object where a pair belongs is an error, not a header named after the object.
    #[test]
    fn a_pair_that_is_not_two_strings_is_an_error() {
        let error = Json::decode::<ResponseHead>(br#"{"headers":[{"Content-Type":"text/plain"}]}"#)
            .unwrap_err();

        let message = error.to_string();
        // serde names the arity itself; the assertion is that this is an error at all and that it
        // describes a two-element sequence, rather than silently reading the object as one.
        // serde names the arity itself ("expected a tuple of size 2"); the assertion is that this is
        // an error at all, rather than the object being silently read as a single header.
        assert!(
            message.contains("tuple of size 2") || message.contains("pair"),
            "the error should explain the expected shape, got: {message}"
        );
    }

    /// A pair with a non-string element is an error rather than a coerced header.
    #[test]
    fn a_pair_of_the_wrong_types_is_an_error() {
        let error = Json::decode::<ResponseHead>(br#"{"headers":[["X-Count", 5]]}"#).unwrap_err();

        assert!(
            error.to_string().contains("string"),
            "the error should say a header value is a string, got: {error}"
        );
    }

    /// Both shapes must render identically, because the front-end writes the pairs it is given.
    #[test]
    fn the_two_shapes_produce_the_same_wire_bytes() {
        let as_pairs: ResponseHead = Json::decode(
            br#"{"status":201,"headers":[["Content-Type","text/plain"],["Set-Cookie","a=1"],["Set-Cookie","b=2"]]}"#,
        )
        .unwrap();
        let as_map: ResponseHead = Json::decode(
            br#"{"status":201,"headers":{"Content-Type":["text/plain"],"Set-Cookie":["a=1","b=2"]}}"#,
        )
        .unwrap();

        assert_eq!(as_pairs.status, as_map.status);
        assert_eq!(as_pairs.body_len, as_map.body_len);
        // Field order is the map's and PSR-7 does not define it, so compare as multisets — the
        // property that matters is that no pair is lost or invented.
        let mut pairs_sorted = as_pairs.headers.clone();
        let mut map_sorted = as_map.headers.clone();
        pairs_sorted.sort();
        map_sorted.sort();
        assert_eq!(pairs_sorted, map_sorted);
    }

    #[test]
    fn a_missing_keep_alive_means_keep_alive() {
        // The permissive default is deliberate: a worker that omits the field
        // is not asking to be replaced.
        let end: RequestEnd = Json::decode(b"{}").unwrap();
        assert!(end.keep_alive);
        assert_eq!(end.app_status, 0);
    }

    #[test]
    fn a_non_zero_app_status_survives_the_round_trip() {
        let end = RequestEnd {
            app_status: -1,
            peak_memory_bytes: 1024,
            duration_us: 42,
            keep_alive: false,
        };
        let decoded: RequestEnd = Json::decode(&Json::encode(&end).unwrap()).unwrap();
        assert_eq!(decoded, end);
    }

    #[test]
    fn control_messages_are_tagged_by_kind() {
        let encoded = Json::encode(&Control::Drain).unwrap();
        assert_eq!(String::from_utf8(encoded).unwrap(), r#"{"kind":"drain"}"#);
        let decoded: Control = Json::decode(br#"{"kind":"reload"}"#).unwrap();
        assert_eq!(decoded, Control::Reload);
    }

    #[test]
    fn a_job_header_round_trips_and_finds_headers_case_insensitively() {
        let head = JobHeader {
            pipeline: "emails".to_string(),
            id: "1a-2".to_string(),
            task: "App\\Jobs\\SendEmail".to_string(),
            headers: vec![("traceparent".to_string(), "00-abc-01".to_string())],
            attempts: 3,
            body_len: 12,
            traceparent: Some("00-abc-01".to_string()),
        };
        let decoded: JobHeader = Json::decode(&Json::encode(&head).unwrap()).unwrap();
        assert_eq!(decoded, head);
        assert_eq!(decoded.header("TraceParent"), Some("00-abc-01"));
        assert_eq!(decoded.header("nope"), None);
    }

    #[test]
    fn a_job_outcome_is_tagged_by_outcome_and_spells_its_three_names() {
        let encoded = Json::encode(&JobOutcome::Ack).unwrap();
        assert_eq!(String::from_utf8(encoded).unwrap(), r#"{"outcome":"ack"}"#);
        let decoded: JobOutcome =
            Json::decode(br#"{"outcome":"reject","reason":"bad payload"}"#).unwrap();
        assert_eq!(
            decoded,
            JobOutcome::Reject {
                reason: Some("bad payload".to_string())
            }
        );
        assert_eq!(decoded.name(), "reject");
        assert_eq!(decoded.reason(), Some("bad payload"));
        assert_eq!(JobOutcome::Ack.name(), "ack");
        assert_eq!(JobOutcome::Ack.reason(), None);
    }

    #[test]
    fn a_job_outcome_without_a_reason_omits_the_field() {
        assert_eq!(
            String::from_utf8(Json::encode(&JobOutcome::Requeue { reason: None }).unwrap())
                .unwrap(),
            r#"{"outcome":"requeue"}"#
        );
    }

    #[test]
    fn a_log_record_round_trips() {
        let record = LogRecord {
            level: "warning".to_string(),
            message: "deprecated call".to_string(),
            request_id: 9,
        };
        let decoded: LogRecord = Json::decode(&Json::encode(&record).unwrap()).unwrap();
        assert_eq!(decoded, record);
    }

    #[test]
    fn a_metric_keeps_fractional_values() {
        let metric = MetricRecord {
            name: "latency_ms".to_string(),
            value: 1.5,
            unit: "ms".to_string(),
        };
        let decoded: MetricRecord = Json::decode(&Json::encode(&metric).unwrap()).unwrap();
        assert_eq!(decoded.value, 1.5);
    }

    #[test]
    fn invalid_json_is_an_error_not_a_panic() {
        let err = Json::decode::<RequestHeader>(b"{not json").unwrap_err();
        assert!(matches!(err, crate::WorkerError::Json(_)), "{err}");
        assert!(err.is_fatal());
    }

    #[test]
    fn a_hello_ack_only_needs_the_version() {
        let ack: HelloAck = Json::decode(b"{\"protocol_version\":1}").unwrap();
        assert_eq!(ack.protocol_version, 1);
        assert!(ack.php_version.is_empty());
    }
}
