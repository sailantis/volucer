//! The HTTP listener: accept connections, translate to CGI, dispatch, answer.
//!
//! Both front-ends do the same job — read a client protocol, produce the CGI
//! environment, hand it to the one dispatcher, translate the answer back. The
//! difference is the transport and the dialect. That is why this module's real
//! work is two conversions, [`to_cgi`] and [`from_cgi`], with the network
//! machinery around them being as thin as the protocols allow.
//!
//! # The async boundary
//!
//! Every backend is blocking: a worker slot is one process on a pipe serving one
//! request at a time, and `php-cgi`/`php-fpm` process requests sequentially. So
//! the dispatcher is reached through `tokio::task::spawn_blocking`, never
//! directly. This is the single line that keeps the two worlds apart, and the
//! rule not to break is: **no blocking call in an async context**.
//!
//! # Request body handling
//!
//! The body is read into memory before dispatch, up to
//! [`HttpLimits::max_body_bytes`], **unless the backend can take it as it arrives**. A CGI
//! process cannot: the CGI protocol carries a body as one `STDIN` stream preceded by its length,
//! and `php-cgi` needs `CONTENT_LENGTH` before it will read any of it, so a streaming pass-through
//! is not available *for CGI*. A worker can, and advertises `stream_request_body` at handshake —
//! then the frames are forwarded from the client's socket to the worker's pipe through a bounded
//! channel, and a 256 MiB upload costs a few hundred kilobytes rather than 256.
//!
//! Multipart parsing is not done here either way — the bytes go to the SDK, or to PHP, which owns
//! `$_FILES` and `is_uploaded_file()`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::header::{
    HeaderName, HeaderValue, ALT_SVC, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE,
    STRICT_TRANSPORT_SECURITY, VARY,
};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};

use volucer_core::sites::Sites;
use volucer_core::SiteProtocol;
use volucer_fcgi::{RequestInfo, Route, Routing};
use volucer_server::{Dispatcher, ServerError};
use volucer_watch::{RegisteredFrontEnd, Registry, SharedState, Swappable};

use crate::cache_path;
use crate::error::{HttpError, Result};
use crate::static_files;

mod auth;
mod body;
mod cgi;
mod connection;
mod errors;
mod front_end;
mod prepare;
mod proxy_protocol;
mod reload;
mod request;
mod response;
mod server;
mod settings;
mod upstream;
mod websocket;

#[allow(unused_imports)]
use auth::*;
use body::*;
#[allow(unused_imports)]
use cgi::*;
#[allow(unused_imports)]
use connection::*;
#[allow(unused_imports)]
use errors::*;
#[allow(unused_imports)]
use front_end::*;
#[allow(unused_imports)]
use prepare::*;
#[allow(unused_imports)]
use proxy_protocol::*;
#[allow(unused_imports)]
use reload::*;
#[allow(unused_imports)]
use request::*;
#[allow(unused_imports)]
use response::*;
#[allow(unused_imports)]
use server::*;
#[allow(unused_imports)]
use settings::*;
#[allow(unused_imports)]
use upstream::*;
#[allow(unused_imports)]
use websocket::*;

pub use body::{body_of, Payload, ResponseBody};
pub(crate) use cgi::routes_without_a_stat;
pub use cgi::{to_cgi, to_cgi_routed, to_cgi_routed_streaming, to_cgi_streaming};
#[cfg(unix)]
pub(in crate::listener) use connection::adopt_tcp_listener;
pub(crate) use errors::error_response;
pub(crate) use front_end::{ConnectionRegistry, FrontEnd};
#[cfg(feature = "http3")]
pub(crate) use prepare::pre_body_checks;
pub use reload::{ReloadHandle, ReloadHandles};
#[cfg(feature = "http3")]
pub(crate) use request::{handle_http3, PreChecked};
pub(crate) use request::{request_host, HttpHeaders};
pub use response::from_cgi;
pub(crate) use server::LocalAddress;
pub use server::{HttpListener, RunningHttp, DEFAULT_SITE_KEY};
pub use settings::{
    H3Counters, HttpLimits, HttpShutdown, HttpStats, ListenerSettings, TlsSettings,
    WebSocketCounters,
};
pub use volucer_watch::{AccessCell, RateLimitCell, Reloaded, Resolved};
#[allow(unused_imports)]
pub(crate) use websocket::serve_websocket;
pub use websocket::{After, Owned, SwitchTransport, Tunnel, Tunnel3, WebSocketRoute};

#[cfg(test)]
mod tests;
