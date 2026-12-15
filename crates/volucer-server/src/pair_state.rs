//! What a pair looks like from outside, for the status route and the CLI.
//!
//! # Why this is not in `upstream_pool`
//!
//! Two backend kinds can be a pair, and a report about one is the same document either way: a name, a
//! kind, which side is answering, and each side's address. The *server-side* state stays where it
//! belongs — `upstream_pool::UpstreamSlots` and `external_pool::ExternalSlots` — but the shape a
//! reader parses lives here, so `/upstream` and `/external` cannot answer two subtly different
//! documents that a single client type would then have to learn.
//!
//! Serialized, because `GET /…` and `volucer … list` both publish this and the CLI reads it back
//! through the same type — the arrangement `WorkerStatus` already has, and for the same reason: a
//! hand-written JSON shape on the client side is a second definition that drifts silently.

use volucer_core::config::{PairKind, PairSide};

/// One backend's blue/green state, for the status route and the CLI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairState {
    /// The backend's configured name.
    pub backend: String,
    /// Which kind of backend this is, so one client can read two routes.
    ///
    /// A field rather than two types, because the route already knows which kind it served and the
    /// document is otherwise identical; a second type would be a second `serde` shape to keep in step
    /// for no information a reader did not already have.
    pub kind: PairKind,
    /// Whether this backend declares two sides. `false` for the ordinary single-address backend,
    /// which reports one side so a reader still learns its address and pid.
    pub pair: bool,
    /// Which side is answering now.
    pub active: PairSide,
    /// Every side, in declaration order.
    pub sides: Vec<PairSideState>,
}

impl PairState {
    /// Whether this report is about a pair of `kind`, which is what `/upstream` and `/external`
    /// filter on.
    pub fn is(&self, kind: PairKind) -> bool {
        self.kind == kind
    }
}

/// One side of a pair, as the status route reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairSideState {
    /// Which side this is.
    pub side: PairSide,
    /// The address as written in the file, because that is what an operator compares against it.
    ///
    /// An origin for an `upstream` (`http://127.0.0.1:3000`) and a socket spec for an `external`
    /// (`unix:/run/php/php8.3-fpm.sock`); the report's `kind` says which. Named `address` rather than
    /// `origin` for that reason — a socket is nobody's origin.
    pub address: String,
    /// Whether this side is the one answering.
    pub active: bool,
    /// Whether volucer starts this side's process.
    pub supervised: bool,
    /// The process id, when volucer started one. `None` for a side somebody else runs, which is the
    /// difference between "there is no pid" and "there is a pid and it is 0".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Whether this side names a `reload` command, so a roll runs it instead of cutting over.
    pub reloads: bool,
    /// The port, when the address has one. Printed so a reader can check it against the side's own
    /// `{port}` substitution without parsing the URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}
