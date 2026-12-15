//! The two backends volucer does not start: `external`, which names an address, and `attach`,
//! which dials a relay a supervisor owns.

use super::*;

/// How long a request to an `external` backend may take, when configuration says nothing.
///
/// Thirty seconds, which is the constant the two pools have used since a deadline existed at all —
/// one number so that an operator moving a backend from `spawn_cgi` to `external` does not silently
/// acquire a different one.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// How long a supervised `attach` master has to answer its first handshake, by default.
///
/// Longer than a `worker`'s readiness poll and longer than [`HANDSHAKE_TIMEOUT`]-shaped constants
/// elsewhere, because the gate is waiting for a whole application boot in a process this server
/// has just started — and because the same number is the bound on how long a command that cannot
/// start is allowed to look like one that is starting.
///
/// [`HANDSHAKE_TIMEOUT`]: https://docs.rs/volucer-server
pub const DEFAULT_ATTACH_READY_MS: u64 = 15_000;

/// An already-running FastCGI server — php-fpm, or a preforking `php-cgi`.
///
/// **There is no pool size to discover and none to enforce**, which is what this type's shape
/// says. The pool is somebody else's: its size lives in `pm.max_children` or `PHP_FCGI_CHILDREN`,
/// in configuration volucer has no access to.
///
/// `FCGI_GET_VALUES` is the protocol's capacity channel and it is worth knowing what each server
/// does with it, because the two PHP ones disagree — measured, not assumed:
///
/// | server | asked for `FCGI_MAX_CONNS` / `FCGI_MAX_REQS` |
/// | --- | --- |
/// | preforking `php-cgi` | answered, and correct: `4` for `PHP_FCGI_CHILDREN=4` |
/// | `php-fpm` | answered with **nothing** — a present but empty result |
///
/// Nor does either *enforce* the figure: a `php-cgi` advertising 4 served 32 simultaneous requests
/// across exactly 4 children with zero refusals, queuing the excess in the children's backlog. So
/// the number is a hint about the pool's width, never a limit a client is held to.
///
/// Which is why volucer does not query it at runtime. There is a `get_values` client and it is
/// deliberately not wired into `serve`: a discovery round trip on the accept path, against a
/// server that answers `max_connections` with an empty result and needs 1.5 s after start before
/// it answers anything at all, would trade a reliable queue for an unreliable gauge. It is
/// available in `volucer check`, where a human is waiting, and only on request.
///
/// What volucer does instead is [`ExternalConfig::max_connections`]: an operator-supplied ceiling,
/// off by default, for the case where a misbehaving front-end would otherwise pile up connections
/// faster than the pool can drain them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalConfig {
    /// php-fpm listener: `unix:/run/php/php8.3-fpm.sock` or `127.0.0.1:9000`.
    ///
    /// Also accepts a preforking `php-cgi -b`, which is the same FastCGI protocol and the same
    /// fork model as php-fpm. It is reachable this way with no extra mode; what it does not offer
    /// is the warm channel, so it measures like `spawn_cgi` rather than like `worker`.
    ///
    /// **Empty exactly when this backend names a [`blue`](Self::blue)/[`green`](Self::green) pair**,
    /// the same rule [`UpstreamConfig::origin`] follows. A pair states two addresses, so one `socket`
    /// beside it would be a second statement of a fact the pair already makes.
    ///
    /// [`UpstreamConfig::origin`]: crate::config::UpstreamConfig::origin
    #[serde(default)]
    pub socket: String,

    /// Which side of a pair starts active. Absent means [`PairSide::Blue`].
    ///
    /// **Read at startup only, and deliberately not reloadable**, exactly as
    /// [`UpstreamConfig::active`] is and for the same reason: it states which side the *file* starts
    /// on, while the live answer belongs to the running process and moves with `POST
    /// /external/switch`. Making it reloadable would let an unrelated `SIGHUP` flip traffic back
    /// mid-deploy, which is the failure a pair exists to avoid.
    ///
    /// [`UpstreamConfig::active`]: crate::config::UpstreamConfig::active
    #[serde(default)]
    pub active: Option<PairSide>,

    /// The first side of a blue/green pair.
    ///
    /// **A pair is what makes a PHP major-version upgrade deployable.** `systemctl reload php8.3-fpm`
    /// hands over to a new master of *the same binary*, so it cannot change the interpreter; the only
    /// way to run two versions at once is two pools on two sockets, which is what this table is.
    ///
    /// A pair also adds the one thing a reload cannot: **rollback**. `systemctl reload` has already
    /// replaced the generation that worked, whereas a pair keeps both sides running and
    /// `volucer external switch` moves traffic back with a single request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blue: Option<ExternalSideConfig>,

    /// The second side of a blue/green pair. See [`Self::blue`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub green: Option<ExternalSideConfig>,

    /// How many requests may be in flight against this backend at once. **Unset means no cap.**
    ///
    /// This is a *back-pressure* control, not a pool-size declaration: volucer still does not know
    /// how many children the far side has, and setting this above that number changes nothing.
    /// Setting it below is what makes it useful — a request beyond the cap waits for a slot
    /// instead of opening another connection, which turns an unbounded pile-up into a queue the
    /// front-end's own limits can drain.
    ///
    /// Unset is the default because the far side already queues: a `php-cgi` advertising 4 served
    /// 32 simultaneous requests across exactly 4 children with no refusals. A cap therefore adds a
    /// wait without removing anything a correct deployment would notice, and on a *wrong* one (a
    /// front-end opening thousands of connections) it is the only thing that helps.
    ///
    /// `0` is refused rather than read as "no cap". `Option::None` already means that, and a zero
    /// here would otherwise be a backend that can never serve a request, discovered on the first
    /// one rather than at startup.
    #[serde(default)]
    pub max_connections: Option<usize>,

    /// How long one request to this backend may take before volucer gives up on it, in milliseconds.
    ///
    /// **The key `worker` and `spawn_cgi` already have, and it was missing here for the wrong
    /// reason.** Those two kinds own the process, so a deadline is enforced by killing it; an
    /// `external` backend's children belong to `php-fpm`, so there is nothing to kill — which is
    /// precisely why the deadline has to exist here. Without one, an `external` request whose
    /// child accepts the request and never answers holds a connection, a `max_connections` permit
    /// and (on the awaited path) a runtime task for ever, and volucer has no supervisor to notice.
    ///
    /// Thirty seconds, the same default and for the same reason: it is what the hard-coded value
    /// used to be before it became a key. `0` is refused rather than read as "no limit", because a
    /// request with no deadline is indistinguishable from a hung one until the pool has lost every
    /// connection it had.
    ///
    /// **It bounds the exchange, not the whole relayed body.** A streamed response legitimately
    /// takes longer than any per-request figure, so what this measures on that path is "the
    /// backend stopped producing", one read at a time — the same rule the other two kinds follow.
    #[serde(default)]
    pub request_timeout: Option<TimeSpan>,

    /// A command that reloads the server this backend points at, for a roll.
    ///
    /// **The `external` kind is the one volucer does not supervise**, so a sweep has no process of
    /// its own to replace and used to answer `unmanaged` with "reload php-fpm yourself". This key is
    /// how an operator writes that instruction once, in the file, instead of reissuing it on every
    /// deploy.
    ///
    /// `php-fpm`'s own `SIGUSR2` is exactly the hand-over volucer implements for `spawn_cgi` — a new
    /// master, then the old one drains its children — so
    ///
    /// ```toml
    /// reload = "systemctl reload php8.3-fpm"
    /// # or: reload = "kill -USR2 /run/php/php8.3-fpm.pid"
    /// ```
    ///
    /// is the whole mechanism for this kind. It is run with the same discipline as every other
    /// process volucer starts (drained output, killed with the process on shutdown), bounded by
    /// [`ExternalConfig::reload_timeout`], and reported as `replaced` on exit `0` or `failed` with
    /// the status otherwise.
    ///
    /// **No overlap key here**: a reload command hands the overlap decision to `php-fpm`, which has
    /// already made it. Absent remains the default, so a deployment that never asked keeps today's
    /// answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload: Option<String>,

    /// How long a `reload` command may take before it is killed and reported as failed.
    ///
    /// Thirty seconds by default, the same order as [`Self::request_timeout_ms`]: a hand-over boots
    /// a master, and an application that takes longer to boot than a request may take to run is still
    /// a legitimate application. `0` is refused for the reason every other timeout in this file is —
    /// it would be "wait for ever" spelled as a number.
    #[serde(default)]
    pub reload_timeout: Option<TimeSpan>,

    /// Which control namespaces this backend's application may call over `[rpc]`.
    ///
    /// **The same allow-list a worker's channel gets**, and deliberately the same key with the same
    /// meaning: a `worker` reaches `kv`, `lock` and `jobs` over the stream that carries its requests,
    /// and an `external` backend's application reaches them over the `[rpc]` listener instead. One
    /// declaration, two transports, so there is no way for a deployment to grant a cache to its
    /// workers and forget to grant the same cache to the same application's other half.
    ///
    /// The default is the empty list, which is the safe one: a connection to the call plane is a
    /// remote-execution surface, and an application that names nothing reaches nothing. `[rpc]` must
    /// also be configured for the grant to mean anything — see [`Config::rpc_grants`], and note that
    /// [`Config::validate`] refuses the grant without the listener rather than leaving a grant that
    /// cannot be used.
    ///
    /// The empty default is also what keeps every existing configuration valid: a file written
    /// before this key existed reaches exactly what it reached before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,

    /// Request headers this pool must never receive from a client. See
    /// [`UpstreamConfig::strip_headers`](super::UpstreamConfig::strip_headers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strip_headers: Vec<String>,
}

impl ExternalConfig {
    /// The deadline for one request, resolved or refused.
    ///
    /// **Refused rather than read as "no limit"**, the same rule the other two pools apply to the
    /// same key: a request with no deadline holds a connection and a permit for ever, and on this
    /// backend nothing will ever take them back — `php-fpm` recycles a child after `pm.max_requests`
    /// requests, and a child stuck in a read is not finishing one.
    pub fn request_timeout(
        &self,
        backend: &str,
    ) -> std::result::Result<std::time::Duration, String> {
        match self.request_timeout {
            None => Ok(std::time::Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS)),
            Some(timeout) if timeout.is_zero() => Err(format!(
                "backends.{backend}: request_timeout = {timeout} would give a request no deadline \
                 at all, so one hung request could hold a connection for ever; write a span such \
                 as \"30s\" instead"
            )),
            Some(timeout) => Ok(timeout.as_duration()),
        }
    }

    /// The deadline for the `reload` command, resolved or refused.
    ///
    /// Same rule as [`Self::request_timeout`], for the same reason: a reload that never returns would
    /// hold the sweep for ever, and every later deploy would queue behind it.
    pub fn reload_timeout(
        &self,
        backend: &str,
    ) -> std::result::Result<std::time::Duration, String> {
        match self.reload_timeout {
            None => Ok(std::time::Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS)),
            Some(timeout) if timeout.is_zero() => Err(format!(
                "backends.{backend}: reload_timeout = {timeout} would give the reload command no \
                 deadline, so a reload that hangs would hold every later sweep; write a span such \
                 as \"30s\" instead"
            )),
            Some(timeout) => Ok(timeout.as_duration()),
        }
    }

    /// Whether this backend declares a blue/green pair.
    pub fn is_pair(&self) -> bool {
        self.blue.is_some() || self.green.is_some()
    }

    /// Which side starts active. [Blue](PairSide::Blue) when the file says nothing.
    pub fn active(&self) -> PairSide {
        self.active.unwrap_or(PairSide::Blue)
    }

    /// Every configured side with its defaults resolved, in declaration order.
    ///
    /// A single-address backend answers with exactly one side, so a caller never has to branch on
    /// "is this a pair" to iterate — the same contract [`UpstreamConfig::sides`] gives, and the
    /// reason a report about one side and a report about two are one loop.
    ///
    /// **Empty when there is no address at all**, which `Config::validate` refuses; answering an
    /// empty list here rather than panicking keeps this a description of the file rather than a
    /// second validator.
    ///
    /// [`UpstreamConfig::sides`]: crate::config::UpstreamConfig::sides
    pub fn sides(&self) -> Vec<ResolvedExternalSide> {
        let reload_timeout = ExternalConfig::default_reload_timeout();
        let timeout = |written: Option<TimeSpan>| {
            written
                .filter(|span| !span.is_zero())
                .map(TimeSpan::as_duration)
                .unwrap_or(reload_timeout)
        };

        if !self.is_pair() {
            return if self.socket.trim().is_empty() {
                Vec::new()
            } else {
                vec![ResolvedExternalSide {
                    side: PairSide::Blue,
                    // **The backend-level keys, used as this one side's.** A single-address backend
                    // has no side table to put them in, so the backend's own fields are the side's —
                    // the same relationship `UpstreamConfig::sides` states, and what makes `reload`
                    // work without a pair.
                    socket: self.socket.clone(),
                    reload: self.reload.clone(),
                    reload_timeout: timeout(self.reload_timeout),
                }]
            };
        }

        let mut sides = Vec::with_capacity(2);
        for (side, written) in [
            (PairSide::Blue, self.blue.as_ref()),
            (PairSide::Green, self.green.as_ref()),
        ] {
            let Some(written) = written else { continue };
            sides.push(ResolvedExternalSide {
                side,
                socket: written.socket.clone(),
                // **The side's own `reload` only.** Unlike an `upstream` there is nothing to merge:
                // `external` has no `command`, no `working_dir` and no `env`, because volucer starts
                // neither pool. A backend-level `reload` beside a pair is refused by validation,
                // since it could not say *which* pool to reload.
                reload: written.reload.clone(),
                reload_timeout: timeout(written.reload_timeout),
            });
        }
        sides
    }

    /// The configured side for one of the two halves, if the file names it.
    pub fn side(&self, side: PairSide) -> Option<&ExternalSideConfig> {
        match side {
            PairSide::Blue => self.blue.as_ref(),
            PairSide::Green => self.green.as_ref(),
        }
    }

    /// The address of one side, as written — the pair's own, or the single `socket`.
    pub fn socket_of(&self, side: PairSide) -> Option<&str> {
        if self.is_pair() {
            self.side(side).map(|side| side.socket.as_str())
        } else if side == PairSide::Blue {
            Some(self.socket.as_str())
        } else {
            None
        }
    }

    /// How long a `reload` command may take when the file names no bound.
    ///
    /// Thirty seconds, the same order as [`Self::reload_timeout`] and for the same reason: a hand-over
    /// boots a master, and an application that takes longer to boot than a request may take to run is
    /// still a legitimate application. Shared with `upstream` through
    /// [`UpstreamSideConfig::default_reload_timeout`] so the two kinds cannot drift.
    ///
    /// [`UpstreamSideConfig::default_reload_timeout`]: crate::config::UpstreamSideConfig::default_reload_timeout
    pub fn default_reload_timeout() -> std::time::Duration {
        crate::config::UpstreamSideConfig::default_reload_timeout()
    }
}

/// One side of an `external` blue/green pair, as **written**.
///
/// The keys here are the ones that can differ between two FastCGI pools: where each listens, and how
/// each is told to hand over. Everything that describes the *hop* — `max_connections`,
/// `request_timeout`, the grants, `strip_headers` — stays on [`ExternalConfig`], because those are a
/// statement about this backend rather than about which of two sockets is answering it.
///
/// **No `command`, `working_dir` or `env`**, which is the whole difference from
/// [`UpstreamSideConfig`](crate::config::UpstreamSideConfig): volucer never starts a FastCGI server, so
/// a key that described starting one would describe a process nobody here spawns. `max_connections` is
/// likewise backend-level, because it is one budget for the application rather than one per pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalSideConfig {
    /// Where this side's FastCGI server listens. Same grammar as [`ExternalConfig::socket`].
    pub socket: String,

    /// A command that makes this side hand over in place, for a roll.
    ///
    /// The same key [`ExternalConfig::reload`] is, per side, so a pair can reload both pools on a
    /// deploy without a cut-over. **There is no `{pid}` placeholder here and there must not be**:
    /// volucer did not start either server, so the pid is systemd's to know —
    /// `reload = "systemctl reload php8.3-fpm@blue"` is the honest spelling, and one that named a pid
    /// would be substituting a value from nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload: Option<String>,

    /// How long this side's `reload` command may take before it is killed and reported as failed.
    #[serde(default)]
    pub reload_timeout: Option<TimeSpan>,
}

impl ExternalSideConfig {
    /// A side that points at an address somebody else serves.
    pub fn new(socket: impl Into<String>) -> Self {
        ExternalSideConfig {
            socket: socket.into(),
            reload: None,
            reload_timeout: None,
        }
    }
}

/// A side with every default resolved, so the server, `check` and the docs read one answer.
///
/// Built by [`ExternalConfig::sides`] rather than stored, for the reason every other resolved value in
/// this crate is: the configuration model deserialises straight from TOML and a derived field would
/// have to be filled in after every load, including on a reload.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedExternalSide {
    /// Which side this is. `Blue` for a single-address backend, which has no pair to be a half of.
    pub side: PairSide,
    /// The address, exactly as written.
    pub socket: String,
    /// How it is told to hand over in place.
    pub reload: Option<String>,
    /// How long that may take.
    pub reload_timeout: std::time::Duration,
}

impl ResolvedExternalSide {
    /// Whether volucer starts and supervises this side's process. **Always `false`**, and stated as a
    /// method rather than a field so a reader of the status route and a reader of this type agree.
    pub fn is_supervised(&self) -> bool {
        false
    }

    /// Whether this side names a `reload` command, so a roll runs it instead of cutting over.
    pub fn reloads(&self) -> bool {
        self.reload
            .as_deref()
            .is_some_and(|reload| !reload.trim().is_empty())
    }
}

/// A worker pool volucer connects to rather than starts — or, optionally, starts and supervises.
///
/// See [`BackendConfig::Attach`] for why this exists. The short version: it is the only shape
/// that lets a PHP process `fork()` its workers — and therefore share one OPcache and one booted
/// container instead of N — while keeping volucer's warm framed protocol rather than dropping to
/// FastCGI per request.
///
/// **The workers' own configuration is not here.** A supervisor that forked its children has
/// already decided their count and their handler; repeating either would be a number volucer
/// prints that nothing enforces. What is here is what volucer genuinely owns: where to connect,
/// how many connections to hold, when to recycle one, what the attached workers may call — and,
/// since [`Self::command`] exists, the **master's** lifecycle, which is the one process outside
/// that division.
///
/// # Why a master is a different proposition from a worker
///
/// A worker inherits nothing; an attached child inherits everything, including the classes and the
/// OPcache segment of the master that forked it. So the code a deployment changes is the
/// **master's**, and replacing children deploys nothing. That is what [`Self::command`] is for: a
/// deployment that lets volucer start the master also lets volucer start a *successor* master and
/// roll the pool onto it — the one operation an `attach` backend otherwise cannot do for itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachConfig {
    /// The relay the attached workers are reached on, e.g. `unix:/run/app/workers.sock`.
    ///
    /// **A path, not an address list.** The supervisor listens; volucer dials it `workers` times
    /// and holds each connection for the life of a slot. `unix:` is the form that matters — an
    /// `AF_UNIX` socket has no Nagle/delayed-ACK interaction, and a loopback TCP relay measured
    /// **38.96 ms per request against 0.06 ms** for the same protocol until `TCP_NODELAY` was set
    /// on both ends. A `host:port` is accepted because a supervisor may live in another
    /// container, and it is not the documented default for that reason.
    ///
    /// **Omittable, in which case [`RELAY_SOCKET_ENV`] supplies it.** The address is the one fact
    /// the configuration and the supervisor both have to know, and before this they stated it
    /// twice with nothing keeping the two copies equal — a mismatch starts, then fails on the
    /// first request. An environment variable read by both is the one form that lets a deployment
    /// write it once. Writing it here still wins, so a file that names a relay keeps meaning
    /// exactly what it says and a stale variable in the operator's shell cannot move it.
    #[serde(default)]
    pub relay: Option<String>,

    /// How many connections to the relay to hold, which is how many requests run at once.
    ///
    /// **No default, and `0` is refused.** `worker`'s `workers = 0` means "one per logical CPU",
    /// and that is exactly the wrong answer here: the supervisor already forked a specific
    /// number of children, so a volucer-side number that differed from it would either leave
    /// children unused or queue requests behind connections that have no child to answer them.
    /// The honest value is the number the supervisor forked, and only the operator knows it.
    pub workers: u32,

    /// Recycle a slot after this many requests, by closing the connection and dialling again.
    ///
    /// **`0` means never**, as it does for `max_requests` on a `worker` backend and
    /// `pm.max_requests` in php-fpm. Recycling here is cheap — the supervisor's child is already
    /// forked, so a reconnect costs a `connect` and a handshake rather than a framework boot —
    /// which makes it the natural place to bound an application leak the supervisor cannot see.
    #[serde(default)]
    pub max_requests: Option<u64>,

    /// How long one request may take before its slot is treated as lost, in milliseconds.
    ///
    /// Thirty seconds by default, the same constant the other pools use. `0` is refused rather
    /// than read as "no limit", for the reason [`ExternalConfig::request_timeout`] spells out: on
    /// this backend nothing else can end a request the far side accepted and never answered, so
    /// the deadline is the only thing that returns the slot.
    ///
    /// **The key was missing until now**, and that was a real gap rather than a deliberate
    /// omission: the pool builder hard-coded the constant while its comment claimed the value was
    /// configurable per backend — but an `attach` backend *is* its own table, so there was nowhere
    /// to write it, and `deny_unknown_fields` turned an attempt into a load error. A deployment
    /// whose attached application legitimately takes longer than thirty seconds had no knob at
    /// all.
    #[serde(default)]
    pub request_timeout: Option<TimeSpan>,

    /// The command that starts the master these workers are forked from.
    ///
    /// **Absent means the master is somebody else's process**, which is what every `attach`
    /// deployment was before this key existed: systemd, a container entrypoint, a shell. volucer
    /// dials the relay and owns nothing about the far side, and a sweep reports the pool as
    /// unmanaged rather than pretending to roll it.
    ///
    /// **Present means volucer starts the master**, waits until a child completes a handshake, and
    /// — this is the point — starts a *successor* when a sweep asks for one. That is the only way
    /// `attach` can deploy: the code lives in the master's heap, so a new version needs a new
    /// master, and a hand-over is two masters overlapping rather than one being restarted.
    ///
    /// The shape is deliberately [`UpstreamConfig::command`]'s, down to the tokenizer: one command
    /// line, split without a shell, so a deployment that needs shell syntax writes a script and
    /// names it. The `fork()` stays in the application — a PHP process cannot hand a socket to
    /// another one — so this key starts a supervisor, never the workers.
    ///
    /// [`UpstreamConfig::command`]: UpstreamConfig::command
    #[serde(default)]
    pub command: Option<String>,

    /// Working directory for the started master, when [`Self::command`] is set.
    ///
    /// Refused without it, because a working directory for a process nobody starts is a
    /// statement about nothing. Defaults to the server's own, as a worker's does.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,

    /// Extra environment variables for the started master, when [`Self::command`] is set.
    ///
    /// Refused without it, for the same reason. Note that `[server.env]` does **not** reach here:
    /// an attached master was not started by volucer before this key existed, and silently
    /// changing the environment of a process that used to be somebody else's would be a surprising
    /// way to adopt one.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// How long the started master has to answer its first handshake, in milliseconds.
    ///
    /// Refused without [`Self::command`]. The gate exists because a master that has just been
    /// started is booting an application: it has not bound the relay yet, and a sweep that assumed
    /// it had would report every slot as a hard failure. Fifteen seconds, which is longer than a
    /// framework boot and short enough that a command which cannot start is reported while an
    /// operator is still watching.
    #[serde(default)]
    pub ready_timeout: Option<TimeSpan>,

    /// How many consecutive failed starts of the master are tolerated before it is given up on.
    ///
    /// Refused without [`Self::command`]. The same hazard [`UpstreamConfig::restart_limit`]
    /// bounds: a command that exits in milliseconds — a typo in a path, a missing virtualenv —
    /// plus an unbounded restarter is a core burned and a log filled while the backend answers
    /// nothing.
    ///
    /// [`UpstreamConfig::restart_limit`]: UpstreamConfig::restart_limit
    #[serde(default)]
    pub restart_limit: Option<u32>,

    /// The delay before restarting the master after a failed start, in milliseconds.
    ///
    /// Refused without [`Self::command`]. Doubles per consecutive attempt up to a cap, as
    /// [`UpstreamConfig::restart_backoff_ms`] does.
    ///
    /// [`UpstreamConfig::restart_backoff_ms`]: UpstreamConfig::restart_backoff
    #[serde(default)]
    pub restart_backoff: Option<TimeSpan>,

    /// Whether the per-frame `crc32c` is verified. Defaults to required, as for a `worker`.
    #[serde(default)]
    pub checksum: ChecksumMode,

    /// Measure how long each request waited for a slot, and report it at shutdown.
    ///
    /// The same key with the same meaning and the same default as [`WorkerConfig::measure_wait`]:
    /// off, because the counters it fills are read once at shutdown, and paying a clock read per
    /// request for a figure nobody looks at is a cost with no consumer.
    #[serde(default)]
    pub measure_wait: bool,

    /// How often to ping an idle connection, in milliseconds. **`0` means never, and never is the
    /// default.**
    ///
    /// The same key with the same meaning as [`WorkerConfig::idle_ping_ms`], and it matters more
    /// here: an attached worker holds its connection for the life of a slot, and the supervisor's
    /// child may be reading it with a deadline it set for itself. A pool that went quiet used to
    /// lose every attached slot at the first request after the gap — measured as 96 children gone
    /// and 96 replacements — because the child read the deadline as end-of-file. A `PING` keeps the
    /// read from being idle.
    ///
    /// The capability gate applies unchanged: a worker that did not advertise
    /// [`HelloAck::answers_ping`] is never pinged, because one that does not understand `PING`
    /// exits rather than ignoring it.
    ///
    /// [`HelloAck::answers_ping`]: volucer_worker::HelloAck::answers_ping
    #[serde(default)]
    pub idle_ping: Option<TimeSpan>,

    /// Which control namespaces the attached workers may call.
    ///
    /// The same allow-list and the same reasoning as [`WorkerConfig::services`]: a connection is
    /// a remote-execution surface, and the safe default is the empty one.
    #[serde(default)]
    pub services: Vec<String>,

    /// Which gRPC services the attached workers may be asked to handle.
    ///
    /// The same allow-list and the same reasoning as [`WorkerConfig::grpc_services`].
    #[serde(default)]
    pub grpc_services: Vec<String>,

    /// Serve any gRPC service the attached workers are sent.
    ///
    /// The same opt-out as [`WorkerConfig::grpc_serve_any`], with the same rule that it is refused
    /// beside a non-empty [`Self::grpc_services`].
    #[serde(default)]
    pub grpc_serve_any: bool,

    /// Read the gRPC services from `.proto` files instead of naming them.
    ///
    /// The same key and the same reasoning as [`WorkerConfig::grpc_proto`], including the rule that
    /// it is refused beside both [`Self::grpc_services`] and [`Self::grpc_serve_any`].
    #[serde(default)]
    pub grpc_proto: Vec<PathBuf>,

    /// The names [`Self::grpc_proto`] resolved. See [`WorkerConfig::grpc_proto_services`].
    #[serde(skip)]
    pub grpc_proto_services: Vec<String>,

    /// Request headers these attached workers must never receive from a client. See
    /// [`UpstreamConfig::strip_headers`](super::UpstreamConfig::strip_headers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strip_headers: Vec<String>,
}

impl AttachConfig {
    /// The relay to connect to: the configured one, or the environment's, or an error saying both
    /// are missing.
    ///
    /// One read per call rather than a `resolve()` step that writes the answer back into the
    /// configuration, because this is what [`validate`] and the pool both call and neither should
    /// have to know which of them ran first. It is also why a *reload* cannot leave a stale
    /// address behind: the pool is built once, and a reload does not rebuild backends.
    ///
    /// The configured value wins over the variable, and the trimming rule is the same on both —
    /// a stray `=` in a unit file produces an empty value, which must mean "unset" rather than
    /// "connect to nothing".
    ///
    /// [`validate`]: AttachConfig::validate
    pub fn relay(&self) -> std::result::Result<Cow<'_, str>, String> {
        if let Some(relay) = self
            .relay
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            return Ok(Cow::Borrowed(relay));
        }

        match std::env::var(RELAY_SOCKET_ENV) {
            Ok(address) if !address.trim().is_empty() => {
                // Owned only in this branch, and only the trimmed copy: the caller builds a `Spec`
                // that outlives this call, and a borrowed slice into the process environment would
                // not. The configured branch borrows, which is the one a test can assert on
                // without touching the environment at all.
                Ok(Cow::Owned(address.trim().to_string()))
            }
            _ => Err(format!(
                "backends.relay is not set, and {RELAY_SOCKET_ENV} is not in the environment; \
                 give the path the supervisor listens on, e.g. \"unix:/run/app/workers.sock\", \
                 or export {RELAY_SOCKET_ENV} to have both sides read one value"
            )),
        }
    }

    /// How long one request to this backend may take, resolved or refused.
    ///
    /// The rule and the default are [`ExternalConfig::request_timeout`]'s, so a deployment moving
    /// between the two backends does not acquire a different deadline silently.
    pub fn request_timeout(
        &self,
        backend: &str,
    ) -> std::result::Result<std::time::Duration, String> {
        match self.request_timeout {
            None => Ok(std::time::Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS)),
            Some(timeout) if timeout.is_zero() => Err(format!(
                "backends.{backend}.request_timeout = {timeout} would give a request no deadline \
                 at all, so one hung request could hold a slot for ever; write a span such as \
                 \"30s\" instead"
            )),
            Some(timeout) => Ok(timeout.as_duration()),
        }
    }

    /// How long a started master has to complete its first handshake.
    ///
    /// Only meaningful beside [`Self::command`], which [`Self::validate`] enforces. Fifteen seconds
    /// because the gate is waiting for a whole application boot — a framework, a container, a
    /// warm-up — and because it is also the bound on how long a command that cannot start is
    /// allowed to look like one that is starting.
    pub fn ready_timeout(&self) -> std::time::Duration {
        self.ready_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_ATTACH_READY_MS),
            TimeSpan::as_duration,
        )
    }

    /// Whether volucer starts the master, and may therefore hand over to a successor.
    pub fn supervises_master(&self) -> bool {
        self.command.is_some()
    }

    /// Refuse a table whose values cannot mean what they look like.
    ///
    /// Checked at configuration load so that a bad relay is a startup error naming the key,
    /// rather than a pool of slots that all fail to connect on the first request.
    pub fn validate(&self, backend: &str) -> std::result::Result<(), String> {
        if self.workers == 0 {
            return Err(format!(
                "backends.{backend}.workers must be at least 1: a supervisor that forked its \
                 children already decided how many there are, and a connection count of zero \
                 would leave every one of them unreachable"
            ));
        }
        // `0` is refused rather than read as "no limit": a request with no deadline holds its
        // connection and its slot for ever, and on this backend nothing else can take them back.
        // The same rule and the same wording as `ExternalConfig::request_timeout`, because an
        // operator moving a deployment between the two should not have to learn a second answer.
        if self.request_timeout.is_some_and(TimeSpan::is_zero) {
            return Err(format!(
                "backends.{backend}.request_timeout = {} would give a request no deadline at \
                 all, so one hung request could hold a slot for ever; write a span such as \"30s\" \
                 instead",
                self.request_timeout.expect("just checked")
            ));
        }
        if self.ready_timeout.is_some_and(TimeSpan::is_zero) {
            return Err(format!(
                "backends.{backend}.ready_timeout = {} would give a starting master no time to \
                 bind its relay, so every sweep would report a failure it could not have waited \
                 out; write a span such as \"15s\"",
                self.ready_timeout.expect("just checked")
            ));
        }
        // Absent means "nothing to split", so an empty command is not silently the same as no
        // command: it is a key that was meant to start something and names nothing.
        if let Some(command) = &self.command {
            if command.trim().is_empty() {
                return Err(format!(
                    "backends.{backend}.command is empty; remove the key to keep the master \
                     somebody else's process, or give the command that starts it"
                ));
            }
        }
        // The relay is resolved here as well as by the pool, so a table with neither a `relay` nor
        // the environment variable is refused at load rather than when the pool is built.
        // The same parser the `external` and `spawn_cgi` sockets use, because it is the same
        // question: is this a `unix:` path or a `host:port`, and is the path absolute?
        let relay = self
            .relay()
            .map_err(|reason| format!("backends.{backend}: {reason}"))?;
        parse_listener(relay.as_ref()).map_err(|err| format!("backends.{backend}.relay: {err}"))?;

        // The same two checks a `worker` backend's grants get, and duplicated here rather than
        // shared because an `attach` table has no `WorkerConfig` to borrow: a name that is not a
        // protobuf service is a grant that can admit nothing, and `grpc_serve_any` beside a list is
        // two statements about one thing.
        let mut seen = std::collections::BTreeSet::new();
        for service in &self.grpc_services {
            if !is_valid_grpc_service(service) {
                return Err(format!(
                    "backends.{backend}.grpc_services contains {service:?}, which is not a \
                     protobuf service name; a service is identifiers joined by dots, e.g. \
                     \"greeter.Greeter\" — check the name in the application's `.proto`, with its \
                     package"
                ));
            }
            if !seen.insert(service) {
                return Err(format!(
                    "backends.{backend}.grpc_services names {service:?} twice"
                ));
            }
        }
        // The supervision keys describe a process this deployment starts, so a table with none of
        // them named and one of them set is a statement about nothing. Refused by name rather than
        // ignored, which is the rule `upstream` follows for the same keys.
        for (key, present) in [
            ("working_dir", self.working_dir.is_some()),
            ("env", !self.env.is_empty()),
            ("ready_timeout_ms", self.ready_timeout.is_some()),
            ("restart_limit", self.restart_limit.is_some()),
            ("restart_backoff_ms", self.restart_backoff.is_some()),
        ] {
            if present && self.command.is_none() {
                return Err(format!(
                    "backends.{backend}.{key} is set without a `command`; volucer starts no \
                     process for this backend, so the key would describe one that does not \
                     exist. Add `command`, or remove {key}"
                ));
            }
        }
        if self.grpc_serve_any && !self.grpc_services.is_empty() {
            return Err(format!(
                "backends.{backend}.grpc_serve_any is set beside a non-empty grpc_services; they \
                 are two statements about what this backend may be asked to serve. Remove the \
                 list, or remove grpc_serve_any to keep the allow-list"
            ));
        }
        // The third statement about the same set, refused beside both of the others for the reason
        // the `worker` table refuses it: only one of the three can be the answer.
        if !self.grpc_proto.is_empty() {
            if !self.grpc_services.is_empty() {
                return Err(format!(
                    "backends.{backend}.grpc_proto is set beside a non-empty grpc_services; both \
                     name the services this backend may be asked to serve, and only one of them \
                     can be the answer. Remove grpc_services to let the `.proto` files decide, or \
                     remove grpc_proto to keep the list"
                ));
            }
            if self.grpc_serve_any {
                return Err(format!(
                    "backends.{backend}.grpc_proto is set beside grpc_serve_any; serving every \
                     service makes reading the `.proto` files pointless. Remove one of them"
                ));
            }
            if let Some(empty) = self
                .grpc_proto
                .iter()
                .find(|path| path.as_os_str().is_empty())
            {
                return Err(format!(
                    "backends.{backend}.grpc_proto contains {empty:?}, which names no file; give a \
                     `.proto` path or a directory, relative to the configuration file"
                ));
            }
        }
        Ok(())
    }
}
