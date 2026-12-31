//! `[sites.*.websockets]`: the table that turns one path of one site into a WebSocket endpoint.
//!
//! # Why a table and not a route
//!
//! A route answers "which backend serves this path". A WebSocket endpoint answers three more
//! questions that have no place in a route — how many connections may be open, how large a message may
//! be, and how long an idle one may stay — and it changes what a request on that path *is*: the
//! connection stops being an HTTP request and becomes a socket. Expressing that as a route property
//! would make every consumer of a route consider a case it can never see.
//!
//! It is also, deliberately, **one path per site**. A deployment that wants three endpoints writes
//! three sites or three paths on one site; what it cannot do is describe a pattern, because a
//! connection's identity would then depend on a match rather than on a declaration, and a
//! `websocket.publish` would have to know which endpoint a client arrived on to know what it was in.
//!
//! # What this table does not configure, and why
//!
//! - **TLS.** A route inherits the listener's; a `ws://` connection is what a `wss://` one becomes once
//!   the socket is Volucer's, so there is nothing here that could differ.
//! - **Compression.** `permessage-deflate` is an extension, and this server negotiates none — see
//!   `crate::config::websockets`'s note on extensions. A key here would be a promise the framing does not
//!   keep.
//! - **The handler.** `backend` names a configured backend. What that backend's application does with a
//!   message is not a configuration question.

use serde::{Deserialize, Serialize};

use crate::quantity::{ByteSize, TimeSpan};

/// One WebSocket endpoint: a path, a backend, and the bounds a connection is held to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketConfig {
    /// The path the handshake is accepted on, e.g. `/ws`.
    ///
    /// Matched **exactly**, including a trailing slash. A prefix match was rejected because the
    /// handshake has to be claimed before the body path runs, and a claim that consumed `/ws/anything`
    /// would take a path an application's own router may need — for an ordinary request that happens to
    /// start with the same letters.
    pub path: String,

    /// The backend whose workers serve this endpoint's events.
    ///
    /// Must be a kind that has a worker channel to send a request down: `worker` or `attach`. The other
    /// three are refused by name, because the failure they would produce is not a slow endpoint but an
    /// endpoint that accepts a connection and then has nothing to ask.
    pub backend: String,

    /// The most connections this endpoint may hold at once.
    ///
    /// **`0` is refused** rather than read as unlimited. Every other `0` in this file either means
    /// something specific or is refused; an uncapped socket count is a file-descriptor budget with no
    /// ceiling, and the moment it matters is the moment an attacker opens connections faster than the
    /// server reaps them.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,

    /// How many frames may be waiting for one connection before it is closed with `1011`.
    ///
    /// The bound is the back-pressure policy: a client that cannot read this many frames is told to
    /// reconnect rather than allowed to grow a queue. Small on purpose — a live channel is not a
    /// message queue, and a client that needs history should re-read it from the application.
    #[serde(default = "default_outbound_queue")]
    pub outbound_queue: usize,

    /// The largest single frame accepted or sent, in bytes.
    #[serde(default = "default_max_frame")]
    pub max_frame: ByteSize,

    /// The largest assembled message accepted, across all of its fragments.
    ///
    /// Separate from `max_frame_bytes` because the attack they defend against is different: a single
    /// large frame is refused from its header, while a million tiny fragments are refused only by the
    /// accumulated length. A message limit smaller than the frame limit is legal and means "one frame,
    /// but not a large one".
    #[serde(default = "default_max_message")]
    pub max_message: ByteSize,

    /// How long a connection may be idle before the server pings it, in milliseconds. `0` disables.
    ///
    /// The ping needs no application: it is a frame this server writes itself, and the pong it waits for
    /// is what tells it a NAT did not silently drop the flow. Disabling it is for a deployment whose
    /// clients are known to answer and whose proxy keeps the connection alive.
    #[serde(default = "default_idle_ping")]
    pub idle_ping: TimeSpan,

    /// The subprotocols this endpoint speaks, in the operator's preference order.
    ///
    /// Empty means "negotiate nothing", and an empty list is **not** the same as "accept anything": a
    /// client that offers `chat.v2` to an endpoint with no list gets no `Sec-WebSocket-Protocol` back,
    /// which tells it that this endpoint implements no named protocol rather than that it implements
    /// one it does not.
    #[serde(default)]
    pub subprotocols: Vec<String>,

    /// Browser origins allowed to open this endpoint, e.g. `["https://app.example.com"]`.
    ///
    /// Empty means **same-origin only**: when a request carries an `Origin` header, its scheme,
    /// host and port must match the request's own. A non-browser client sends no `Origin` and is
    /// not refused by this rule. Cross-site WebSocket hijacking relies on the browser attaching
    /// cookies to a cross-origin handshake, which this check prevents.
    #[serde(default)]
    pub origins: Vec<String>,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            path: String::new(),
            backend: String::new(),
            max_connections: default_max_connections(),
            outbound_queue: default_outbound_queue(),
            max_frame: default_max_frame(),
            max_message: default_max_message(),
            idle_ping: default_idle_ping(),
            subprotocols: Vec::new(),
            origins: Vec::new(),
        }
    }
}

fn default_max_connections() -> usize {
    512
}

fn default_outbound_queue() -> usize {
    32
}

fn default_max_frame() -> ByteSize {
    ByteSize::from_bytes(1024 * 1024)
}

fn default_max_message() -> ByteSize {
    ByteSize::from_bytes(4 * 1024 * 1024)
}

fn default_idle_ping() -> TimeSpan {
    TimeSpan::from_secs(30)
}

impl WebSocketConfig {
    /// The framing bounds this endpoint implies.
    pub fn frame_limits(&self) -> volucer_websocket::Limits {
        volucer_websocket::Limits {
            max_frame_bytes: self.max_frame.as_usize(),
            max_message_bytes: self.max_message.as_usize(),
        }
    }

    /// The registry bounds this endpoint implies.
    pub fn registry_limits(&self) -> volucer_websocket::RegistryLimits {
        volucer_websocket::RegistryLimits {
            max_connections: self.max_connections,
            outbound_queue: self.outbound_queue,
            max_frame_bytes: self.max_frame.as_usize(),
            max_message_bytes: self.max_message.as_usize(),
        }
    }

    /// The idle ping interval, or `None` when it is disabled.
    pub fn idle_ping(&self) -> Option<std::time::Duration> {
        (!self.idle_ping.is_zero()).then(|| self.idle_ping.as_duration())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_that_names_only_the_two_required_keys_gets_the_documented_bounds() {
        // The defaults are the numbers the plan publishes, and a table that states nothing else has
        // to produce exactly them — otherwise "the default is 512 connections" is a claim about
        // documentation rather than about behaviour.
        let config: WebSocketConfig = toml::from_str(
            r#"
path = "/ws"
backend = "app"
"#,
        )
        .expect("a minimal table");

        assert_eq!(config.path, "/ws");
        assert_eq!(config.backend, "app");
        assert_eq!(config.max_connections, 512);
        assert_eq!(config.outbound_queue, 32);
        assert_eq!(config.max_frame.as_usize(), 1024 * 1024);
        assert_eq!(config.max_message.as_usize(), 4 * 1024 * 1024);
        assert_eq!(
            config.idle_ping(),
            Some(std::time::Duration::from_millis(30_000))
        );
        assert!(config.subprotocols.is_empty());
    }

    #[test]
    fn a_misspelled_key_is_refused_by_name() {
        // The same `deny_unknown_fields` argument the neighbouring tables make: `max_connection`
        // silently ignored is a cap that is not there, and the symptom — a file-descriptor exhaustion
        // under load — appears months later and nowhere near the typo.
        let error = toml::from_str::<WebSocketConfig>(
            r#"
path = "/ws"
backend = "app"
max_connection = 10
"#,
        )
        .expect_err("a misspelled key must be refused");
        assert!(error.to_string().contains("max_connection"), "{error}");
    }

    #[test]
    fn a_zero_idle_ping_disables_it_rather_than_pinging_every_millisecond() {
        // `0` meaning "every zero milliseconds" would be a busy loop; it means "off" here, which is
        // what the other `0`s in this file that are not refused also mean.
        let config = WebSocketConfig {
            idle_ping: TimeSpan::from_secs(0),
            ..WebSocketConfig::default()
        };
        assert_eq!(config.idle_ping(), None);
    }

    #[test]
    fn the_two_limit_pairs_reach_the_types_that_enforce_them() {
        // One number, two consumers: the reader refuses a frame by it and the call plane refuses a
        // payload by it. A `max_frame_bytes` here that the registry did not see would be a route whose
        // `websocket.send` could ask for a frame its own writer refuses.
        let config = WebSocketConfig {
            max_frame: ByteSize::from_bytes(64),
            max_message: ByteSize::from_bytes(128),
            max_connections: 7,
            outbound_queue: 3,
            ..WebSocketConfig::default()
        };
        let frames = config.frame_limits();
        assert_eq!(frames.max_frame_bytes, 64);
        assert_eq!(frames.max_message_bytes, 128);
        let registry = config.registry_limits();
        assert_eq!(registry.max_frame_bytes, 64);
        assert_eq!(registry.max_message_bytes, 128);
        assert_eq!(registry.max_connections, 7);
        assert_eq!(registry.outbound_queue, 3);
    }
}
