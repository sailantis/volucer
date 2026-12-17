//! The HTTP front-end: a `hyper` listener in front of the same dispatcher the
//! FastCGI front-end uses.
//!
//! # Why this is a separate crate
//!
//! This is the **only** place in volucer where async code runs, and it is
//! separated on purpose. `hyper` needs a `tokio` runtime, while every backend is
//! blocking by construction: a worker slot is one process on a pipe and serves
//! one request at a time, and `php-cgi`/`php-fpm` process requests sequentially.
//! So the runtime is confined here, and the boundary between the two worlds is a
//! single call — `tokio::task::spawn_blocking` — rather than a property of the
//! whole program.
//!
//! The rule to keep is one line long: **never call a blocking backend from an
//! async context except through `spawn_blocking`**. Reaching the dispatcher
//! directly would stall the runtime's worker thread, and enough of those stalls
//! would starve every other connection.
//!
//! The static layer is the one part of this crate that does its filesystem work
//! on the runtime, through `tokio::fs`, which is why it is not behind
//! `spawn_blocking` — and why a `std::fs::File` is opened off the runtime and
//! handed to `tokio::fs::File`. See [`listener::open_file`].
//!
//! # What is deliberately not here
//!
//! TLS, HTTP/2 over TLS (ALPN) and HTTP/3. `hyper` handles HTTP/1.1 and,
//! over plaintext, HTTP/2 negotiated by the **prior-knowledge** path — a client
//! that opens with the connection preface. `alpn_h2_negotiates_a_real_http_2_connection` asserts
//! a SETTINGS frame actually arrives.
//!
//! **`Upgrade: h2c` is still not offered, and it is now a protocol decision rather than a gap.**
//! The listener serves `serve_connection_with_upgrades`, because a protocol switch is what makes
//! a proxied WebSocket work (see `listener`'s `Tunnel`) — but `hyper` completes an upgrade only
//! when a service *answers* `101`, and nothing here answers `101` for `h2c`. So an `h2c` offer is
//! answered in HTTP/1.1 because no one grants it, not because the machinery is missing.
//! `an_upgrade_h2c_offer_is_answered_in_http_1_1` pins that, and the WebSocket suite pins that the
//! same connection does switch when an origin grants one.
//!
//! **HTTP/3 is [`http3`], and it is `quinn` plus `h3` rather than `hyper`** — HTTP/3 is QUIC, a
//! different transport, not a newer framing layer. It is behind the non-default `http3` feature
//! and reachable only through [`Http3Listener`], which hands requests to the same `prepare`,
//! `upstream` and `to_cgi` this crate already had. Nothing below the listener knows which
//! transport a request arrived on.
//!
//! A SETTINGS frame is **not** enough to say the `h2` path works, and that was learned the hard
//! way: `h2` carries the host name in `:authority` and sends no `Host`, so every `h2` request
//! reached the site table with no name and was served by the default site. The request path now
//! reads either (`listener::request_host`), and
//! `an_http_2_request_with_only_an_authority_serves_the_named_site` sends a real `:authority`
//! request over `h2` rather than only checking that the connection opens.

mod cache_path;
pub mod compress;
mod date;
pub mod error;
#[cfg(feature = "http3")]
pub mod http3;
pub mod listener;
pub mod relay_body;
pub mod static_files;
pub mod status;
pub mod tls;

pub use error::HttpError;
#[cfg(feature = "http3")]
pub use http3::{Http3Listener, RunningHttp3};
pub use listener::{
    from_cgi, to_cgi, to_cgi_routed, H3Counters, HttpLimits, HttpListener, HttpShutdown, HttpStats,
    ListenerSettings, Payload, ReloadHandle, ReloadHandles, Reloaded, Resolved, RunningHttp,
    TlsSettings, Tunnel,
};
pub use status::{
    AlwaysReady, CacheControl, CacheControlGate, CacheGrant, CacheOutcome, CacheSettings,
    MetricsSource, PairControl, PairGrant, PairRoutes, PairSwitchGate, PoolCacheControl, Readiness,
    RunningStatus, StatusServices, StatusShutdown, WorkerControl, WorkerGrant, WorkerResetGate,
};
pub use tls::{
    CertificateSet, Certs, ServerCertificate, SiteCertificate, SiteCertificatePair, SniResolver,
    TlsError,
};
pub use volucer_watch::{
    AccessCell, GrpcGrantsMap, RateLimitCell, Registry, SharedState, Swappable, DEFAULT_SITE_KEY,
};
