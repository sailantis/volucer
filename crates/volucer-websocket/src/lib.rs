//! The WebSocket protocol, as a library with no socket in it.
//!
//! # Why a crate, and what it deliberately is not
//!
//! Every rule in this crate is checkable against a document: RFC 6455 says a client's frames are
//! masked, that a close frame carries a code, that a text message is UTF-8, and that the accept
//! value is SHA-1 over the key and a constant. None of that depends on a listener, a worker pool or
//! a configuration file, and keeping it in its own crate means the parts that *do* depend on those
//! — where a route lives, which backend answers, whether a site is at its cap — cannot be smuggled
//! into a protocol decision by accident.
//!
//! So this crate has no `TcpListener`, no `hyper` and no reference to a worker. It takes headers in
//! and gives headers back ([`handshake`]), it takes bytes in and gives messages back ([`frame`]),
//! and it holds the set of live connections ([`registry`]) because that set is the one thing the
//! front-end and the dispatcher must agree on.
//!
//! # The two halves of a connection
//!
//! A WebSocket is bidirectionality with a policy in the middle, and the policy is worth stating
//! because it is the whole reason this feature is affordable:
//!
//! - **Client ↔ Volucer is bidirectional.** The socket is Volucer's, in both directions, and no
//!   application process is involved in reading or writing it.
//! - **Volucer ↔ the application is request/response.** A message arriving down the socket becomes
//!   an ordinary worker `REQUEST`; the reply becomes a frame. The pool's one-request-at-a-time,
//!   half-duplex invariant is untouched, which is what makes N connections independent of the number
//!   of worker processes.
//!
//! That second line is the design driver. A connection here costs a socket and a few hundred bytes
//! of registry; it does **not** cost a worker slot, and a thousand idle connections therefore hold
//! no worker at all. A message that arrives occupies a slot for as long as its handler runs and
//! then releases it.
//!
//! # Reading order
//!
//! - [`handshake`] — the opening handshake, and why `Sec-WebSocket-Accept` is not a security
//!   decision.
//! - [`frame`] — RFC 6455 §5 framing: opcodes, masking, fragmentation, control frames.
//! - [`conn`] — one connection: a reader, a writer, the liveness deadline and the close handshake.
//! - [`registry`] — who is connected, which channel they are in, and the bounded queue whose bound
//!   is this crate's back-pressure policy.

pub mod base64;
pub mod conn;
pub mod error;
pub mod frame;
pub mod handshake;
pub mod registry;

pub use error::{
    CloseCode, CloseInitiator, FrameError, FrameResult, HandshakeError, HandshakeResult,
};
pub use frame::{Frame, Limits, OpCode, MAX_CONTROL_PAYLOAD};
pub use handshake::{Accept, Request, VERSION};
pub use registry::{
    Channel, ConnectionId, ConnectionRegistry, Outbound, PublishOutcome, RegistryLimits,
    SharedFrame,
};
