//! Errors from supervision and dispatch.

/// A supervisor or dispatch failure.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("backend {backend:?} is misconfigured: {reason}")]
    Misconfigured { backend: String, reason: String },

    #[error("could not start {binary}: {source}")]
    Spawn {
        binary: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// volucer could not reach the relay an `attach` backend points at.
    ///
    /// Its own variant rather than [`ServerError::Spawn`] because there is no binary and no
    /// process: the thing that failed is a `connect`, and the operator's next move is to look at
    /// the supervisor that was supposed to be listening. Naming a relay in a message about a
    /// program would send them to the wrong half of the deployment.
    #[error("backend {backend:?} could not connect to its relay {relay:?}: {source}")]
    Attach {
        backend: String,
        relay: String,
        #[source]
        source: volucer_fcgi::FcgiError,
    },

    #[error("{binary} exited during startup with {status}{hint}")]
    StartupExited {
        binary: std::path::PathBuf,
        status: String,
        hint: Hint,
    },

    #[error("{binary} did not start listening on {address} within {timeout:?}{hint}")]
    StartupTimeout {
        binary: std::path::PathBuf,
        address: String,
        timeout: std::time::Duration,
        hint: Hint,
    },

    #[error("no backend named {backend:?} is configured")]
    NoWorker { backend: String },

    /// No backend is configured at all, so a request that names no file has nowhere to go.
    ///
    /// **Its own variant rather than [`ServerError::NoWorker`]**, and the distinction decides the
    /// status the client reads. `NoWorker` is transient — the named pool exists and every slot in
    /// it is momentarily taken — so a gateway answers *503 Service Unavailable* and invites a
    /// retry. A static-only deployment is not transient: nothing will ever be started by waiting,
    /// so a 503 would take a healthy node out of a load balancer's rotation over a configuration
    /// decision. This is a 500, which is what the CLI warns about at startup, and the reason
    /// phrase says so instead of claiming the server is overloaded.
    #[error("no backend is configured: a path naming no file cannot be answered")]
    NoBackend,

    #[error("all workers for backend {backend:?} are busy")]
    AllBusy { backend: String },

    #[error("a worker for backend {backend:?} failed: {source}")]
    Worker {
        backend: String,
        #[source]
        source: volucer_fcgi::FcgiError,
    },

    /// A failure reaching an HTTP origin, or coming back from one.
    ///
    /// Kept as the upstream crate's own type rather than flattened into `reason: String`,
    /// because the front-end has to choose between a 502 and a 504 and only this error knows
    /// which failure a deadline produces — the same reason [`ServerError::Worker`] keeps
    /// `FcgiError` instead of its message.
    #[error("backend {backend:?} could not reach its origin: {source}")]
    Upstream {
        backend: String,
        #[source]
        source: volucer_upstream::UpstreamError,
    },

    /// The named backend speaks HTTP, and this is not the HTTP front-end.
    ///
    /// Not a misconfiguration and not an unreachable origin: the request arrived on the wrong
    /// protocol for this backend kind. The FastCGI front-end has no way to hand an upstream a
    /// request at all, so the honest answer is a 500 that names the mistake rather than a 502
    /// from a connection that was never attempted.
    #[error(
        "backend {backend:?} is an HTTP upstream, which cannot be reached over FastCGI; \
         a request for it must arrive on the HTTP listener"
    )]
    WrongProtocol { backend: String },

    #[error("backend {backend:?} could not speak the worker protocol: {source}")]
    WorkerProtocol {
        backend: String,
        #[source]
        source: volucer_worker::WorkerError,
    },

    /// An embedded language module refused to run a request.
    ///
    /// Its own variant rather than a [`ServerError::Worker`]: there is no socket and no protocol here, so
    /// an `FcgiError` would describe a transport that does not exist. The module's own sentence is what
    /// names the cause — a bad script path, an engine that went away, a panic contained by the ABI — and
    /// it is carried verbatim because it is the only text that can.
    #[error("backend {backend:?} interpreter refused the request: {reason}")]
    Embedded { backend: String, reason: String },

    /// A job could not be handed back to its pipeline.
    ///
    /// **Its own variant rather than a driver error passed through**, because the two are different
    /// failures with different consequences and only one of them is recoverable: a driver that refused a
    /// push is an application's problem, while a driver that refused a *nack* means a job a consumer has
    /// already run is now stuck reserved until its lease expires — which is why the caller has to be able
    /// to name it rather than read "the queue failed".
    #[error("a job could not be handed back to its pipeline: {reason}")]
    JobHandoff { reason: String },

    #[error("bad FastCGI protocol: {reason}")]
    BadProtocol { reason: String },

    /// The request body was larger than `server.max_body_bytes`.
    ///
    /// Its own variant rather than a [`ServerError::BadProtocol`] because the request was
    /// *well-formed* and refused: a front-end has to answer `413`, which a protocol error cannot
    /// mean, and a client that sent a large upload must be told exactly that. It is also not a
    /// [`ServerError::AllBusy`]: nothing was attempted, so retrying the same body changes nothing.
    #[error("the request body exceeds the {limit} byte limit (server.max_body)")]
    BodyTooLarge { limit: usize },

    #[error(transparent)]
    Config(#[from] volucer_core::Error),

    #[error("no listener is configured; set server.http, server.https or server.fastcgi")]
    NoListener,

    #[error("a listener could not start: {reason}")]
    Listener { reason: String },

    /// A `volucer service` verb failed — an install, an uninstall, or a control code.
    ///
    /// Its own variant rather than [`ServerError::Listener`] because "a listener could not start"
    /// above an "access denied while creating a service" message is a misdirection: nothing is
    /// listening, and the operator is being told to look at the wrong thing. The reason already
    /// names the action and the fix, so this adds only the context that it was a service command.
    #[error("service command failed: {reason}")]
    Service { reason: String },

    /// A `volucer plugin` verb failed — a package whose digests did not match, an unreadable
    /// manifest, or a target directory that was already occupied.
    ///
    /// Its own variant rather than [`ServerError::Io`] because the reason is the installer's own
    /// sentence, which names the file and what was wrong with it; wrapping it as an `io::Error`
    /// would lose that text for the one-line message an operator reads.
    #[error("package command failed: {reason}")]
    Plugin { reason: String },

    /// A `volucer health` probe failed.
    ///
    /// Its own variant rather than [`ServerError::Listener`] because the failure is on the *client*
    /// side of a connection to a server that is already running: the operator's next move is to
    /// read the container's health log, not to look for a port in use. The message is folded in
    /// rather than kept as a `#[source]` because the detail that matters to an orchestrator is the
    /// one line of it — a `HEALTHCHECK` records the whole rendered message, and a chain rendered
    /// across three lines would be three lines of `docker inspect` for one cause.
    #[error("{reason}")]
    Probe { reason: String },

    #[error(transparent)]
    Fcgi(#[from] volucer_fcgi::FcgiError),

    #[error("the peer sent a management record where a request was expected")]
    UnsupportedManagementRecord,

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// An explanation appended to a startup failure, when one is known.
///
/// A field rather than a separate error variant because the *failure* is the same whether or
/// not the cause is known; what changes is whether the operator is told what to do about it.
/// The one case it is used for is the most likely way a worker fails to start: the server was
/// built for the socket transport and the worker is a `Worker::create()` one, which waits on
/// stdin and dies when it is at end-of-file. That message alone — "exited during startup with
/// exit code 255" — sends a reader looking at PHP, where nothing is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hint(pub Option<&'static str>);

impl std::fmt::Display for Hint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(text) => write!(f, " — {text}"),
            None => Ok(()),
        }
    }
}

/// The hint for a worker that died while the server was waiting for a socket connection.
///
/// The socket transport hands the worker a *socket* and sets the worker's stdin to
/// end-of-file, so that a worker reading the wrong stream fails instead of blocking. A worker
/// still calling `Worker::create()` therefore reads EOF and exits during its handshake, and
/// that is the one cause of a socket startup failure that the exit status cannot express.
///
/// It is worded as a condition rather than a diagnosis on purpose. The server knows only that
/// the worker exited while a connection was awaited; a missing file or a syntax error looks
/// exactly the same from here, and the worker's own stderr says which it was. So this names
/// the check to make and both ways out, rather than claiming a cause it has not established.
pub const SOCKET_WORKER_HINT: &str =
    "if the worker calls Volucer\\Worker::create(), it must call Volucer\\Worker::connect() \
     instead: that is what honours this transport, and it falls back to stdio when no socket is \
     offered, so it is safe either way. To keep the worker as it is, set `transport = \"pipe\"` on \
     the backend. Anything the worker wrote to stderr is logged above and will say which it was.";

impl ServerError {
    /// Whether the backend was reached but did not answer in time.
    ///
    /// A front-end needs this to choose between a 504 and a 502, and the
    /// knowledge belongs here rather than in each front-end: only this crate knows
    /// which failure a deadline produces for each backend kind.
    pub fn is_timeout(&self) -> bool {
        match self {
            ServerError::WorkerProtocol { source, .. } => {
                matches!(source, volucer_worker::WorkerError::Timeout(_))
            }
            ServerError::Worker { source, .. } | ServerError::Fcgi(source) => source.is_timeout(),
            // An origin that was reached and stayed silent is the one time `UpstreamError` calls
            // itself a timeout; everything else it reports is an origin that could not be reached.
            ServerError::Upstream { source, .. } => source.is_timeout(),
            ServerError::Io(io) => io.kind() == std::io::ErrorKind::TimedOut,
            _ => false,
        }
    }

    /// Whether no backend could take the request at all.
    ///
    /// Distinct from a backend that failed: nothing was attempted, so the honest
    /// answer is a 503 rather than a 502.
    ///
    /// [`ServerError::NoBackend`] is deliberately **not** here. A deployment with no
    /// backends at all will not become able to answer by being retried, so it is a 500
    /// rather than a 503 — see that variant for why the difference matters to a load
    /// balancer.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            ServerError::NoWorker { .. } | ServerError::AllBusy { .. }
        )
    }

    /// Whether an HTTP origin could not be reached at all.
    ///
    /// Distinct from [`ServerError::is_timeout`] and [`ServerError::is_busy`] because a gRPC failure
    /// maps the three differently: a timeout and a full pool are both `UNAVAILABLE` (transient, and
    /// what a client may retry), while an origin that answered and answered badly is `INTERNAL`.
    /// A refused connection is `Unreachable` upstream, which is neither busy nor a timeout — and
    /// mapping it to `INTERNAL` would be telling a client not to retry a network blip.
    pub fn is_unreachable_upstream(&self) -> bool {
        match self {
            ServerError::Upstream { source, .. } => source.is_unreachable(),
            // A `WrongProtocol` means the route resolved to a backend with no HTTP path, so the
            // origin was never dialled. Reported as *not* unreachable: it is a configuration
            // mistake, and `UNAVAILABLE` would invite a client to retry for ever.
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, ServerError>;
