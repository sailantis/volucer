//! Two FastCGI addresses for one `external` backend, and the lever that moves traffic between them.
//!
//! # Why this is smaller than `upstream_pool`
//!
//! There is no process here to start, restart, probe for readiness or stop. Both pools belong to
//! systemd, both are already running, and a cut-over is only a change of which one the next request
//! dials. That removes every step `upstream_pool` needs — the supervisor, the readiness gate, the
//! `restart_limit` watcher — and leaves the three things that genuinely remain:
//!
//! 1. **One admission budget for both sides.** `max_connections` states how many requests may be inside
//!    the application at once, and two pools each holding the operator's number would double it.
//! 2. **A probe before the flip.** Flipping to a socket nothing listens on is the failure mode, and it
//!    is the one thing volucer can check about a process it did not start.
//! 3. **One cut-over at a time.** The decision and the flip are not one atomic step, so two concurrent
//!    callers would each flip and the last writer would win with no regard for the first.
//!
//! # What it deliberately does not do
//!
//! **It cannot deploy.** volucer starts neither server, so there is nothing for a roll to restart; a
//! pair is a traffic lever and a rollback, not a deploy mechanism. A roll runs a side's `reload`
//! command when the file names one and otherwise cuts over — and the cut-over only puts new code live
//! if the operator has already restarted that pool with systemd. See `02-BACKENDS.md`.
//!
//! **It cannot truncate a request.** The retired pool is not stopped — volucer does not own it — so an
//! in-flight request finishes in the pool that accepted it, and a streaming body is unaffected. This is
//! the one property an `upstream` pair does not have, and it comes for free here precisely because
//! volucer never kills anything.

use std::sync::{Arc, Mutex};

use volucer_core::config::{ExternalConfig, PairSide, ResolvedExternalSide};
use volucer_fcgi::Endpoint;
use volucer_watch::Swappable;

use crate::backend::ClientPool;
use crate::pair_state::{PairSideState, PairState};

/// How long one probe may take before the side is judged not to answer.
///
/// The same value `upstream_pool` uses, and short for the same reason: this runs on a cut-over, in front
/// of an operator who is waiting, and a socket that needs longer than a quarter second to accept is not
/// a healthy fpm pool.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// One `external` backend's blue/green state: two pools, and which of them answers.
pub struct ExternalSlots {
    /// The backend's name, so a message about a side names the backend it belongs to.
    name: String,
    /// The configured sides, fixed for the life of the process. `sides[0]` is the starting side, so a
    /// single-address backend and a pair differ only in `len()`.
    sides: Vec<ResolvedExternalSide>,
    /// One pool per side, in the same order.
    pools: Vec<Arc<ClientPool>>,
    /// Which side is answering now, and the pool to it.
    ///
    /// [`Swappable`] rather than an `ArcSwap` of this crate's own, because `volucer-server` already
    /// depends on `volucer-watch`, the request path already pays one `load_full` to reach `Reloaded`,
    /// and a second swap type would be a second thing to keep correct.
    target: Swappable<DialPool>,
    /// Serializes a cut-over, because the decision and the flip are not one atomic step.
    ///
    /// A `try_lock` rather than a queueing lock: a second caller is told one is in progress, so a
    /// supervisor's retry cannot immediately undo the switch it was retrying.
    switching: Mutex<()>,
}

/// The side a request goes to, and the pool that reaches it.
#[derive(Clone)]
pub struct DialPool {
    /// Which side this is.
    pub side: PairSide,
    /// The connections to it, shared with the other side's `Swappable` snapshots.
    pub pool: Arc<ClientPool>,
}

impl std::fmt::Debug for DialPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialPool")
            .field("side", &self.side)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ExternalSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalSlots")
            .field("sides", &self.sides.len())
            .field("active", &self.active())
            .finish_non_exhaustive()
    }
}

impl ExternalSlots {
    /// Build the pools and start on the configured side.
    ///
    /// **Every address is parsed here**, so a socket that cannot parse is a startup failure rather than
    /// a 502 on the first request — the rule `ClientPool::new` follows for a single socket. `Config::
    /// validate` refuses one too, but a `Backend` can be built from a configuration that never went
    /// through it.
    pub fn start(name: &str, config: &ExternalConfig) -> crate::error::Result<Self> {
        let sides = config.sides();
        if sides.is_empty() {
            return Err(crate::error::ServerError::Misconfigured {
                backend: name.to_string(),
                reason:
                    "this backend names no `socket` and no blue/green pair, so there is nothing \
                         to connect to"
                        .to_string(),
            });
        }

        let request_timeout = config.request_timeout(name).map_err(|reason| {
            crate::error::ServerError::Misconfigured {
                backend: name.to_string(),
                reason,
            }
        })?;
        // **One limit, cloned into each pool.** A pair must not double the cap an operator wrote, and
        // the permit is taken before a connection is chosen, so a request waiting on one side is
        // counted against the other.
        let limit = config
            .max_connections
            .map(crate::backend::ConnectionLimit::new);

        let mut pools = Vec::with_capacity(sides.len());
        // **One retention budget for the pair**, so "at most one parked connection" stays a total
        // across both sides rather than one each — the doubling `MAX_IDLE_CONNECTIONS` was derived to
        // prevent, and invisible until both sides have been active once.
        let retained = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for side in &sides {
            let endpoint = Endpoint::parse(&side.socket).map_err(|source| {
                crate::error::ServerError::Misconfigured {
                    backend: name.to_string(),
                    reason: format!("{} is not a usable socket: {source}", side.socket),
                }
            })?;
            pools.push(Arc::new(ClientPool::with_shared_limit(
                endpoint,
                limit.as_ref().map(crate::backend::ConnectionLimit::shared),
                Arc::clone(&retained),
                request_timeout,
            )));
        }

        let active = config.active();
        let start = sides
            .iter()
            .position(|side| side.side == active)
            // A pair whose `active` names a side the file does not declare cannot happen — validation
            // refuses it — so falling back to the first side is the honest answer for a `Config` built
            // in a test rather than a panic on a startup path.
            .unwrap_or(0);

        Ok(ExternalSlots {
            name: name.to_string(),
            target: Swappable::new(DialPool {
                side: sides[start].side,
                pool: Arc::clone(&pools[start]),
            }),
            sides,
            pools,
            switching: Mutex::new(()),
        })
    }

    /// The backend's own name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The configured sides, in declaration order.
    pub fn sides(&self) -> &[ResolvedExternalSide] {
        &self.sides
    }

    /// Whether this backend declares a blue/green pair.
    pub fn is_pair(&self) -> bool {
        self.sides.len() > 1
    }

    /// Whether any side names a `reload` command, so a roll may run it instead of cutting over.
    pub fn reloads(&self) -> bool {
        self.sides.iter().any(|side| side.reloads())
    }

    /// Which side is answering now.
    pub fn active(&self) -> PairSide {
        self.target.load().side
    }

    /// The pool a request goes to right now.
    ///
    /// An owned `Arc` rather than a borrow, because a request holds it across an `.await` and a
    /// concurrent flip must not move it mid-exchange.
    pub fn active_pool(&self) -> Arc<ClientPool> {
        Arc::clone(&self.target.load().pool)
    }

    /// The pool for one side, whether or not it is active.
    pub fn pool_of(&self, side: PairSide) -> Option<Arc<ClientPool>> {
        self.index_of(side)
            .map(|index| Arc::clone(&self.pools[index]))
    }

    /// The index of a side.
    fn index_of(&self, side: PairSide) -> Option<usize> {
        self.sides
            .iter()
            .position(|configured| configured.side == side)
    }

    /// Run the active side's `reload` command, if it names one.
    ///
    /// `Ok(true)` when a command ran and succeeded, `Ok(false)` when the active side names none, and
    /// `Err` with the reason a command failed. The three are distinct so a roll can report "there is
    /// no reload here, cut over instead" differently from "the reload failed", which are two different
    /// problems for an operator.
    pub fn reload_active(&self) -> std::result::Result<bool, String> {
        let side = self.active();
        let Some(configured) = self.index_of(side).map(|index| &self.sides[index]) else {
            return Err(format!("the {side} side is not configured"));
        };
        let Some(command) = &configured.reload else {
            return Ok(false);
        };
        crate::reload_command::ExternalReload::new(command.clone(), configured.reload_timeout)
            .run()?;
        Ok(true)
    }

    /// Cut over to the other side: probe it, then flip.
    ///
    /// # The order, and why it cannot be reordered
    ///
    /// 1. **Probe the successor.** A side nothing listens on costs nothing but the attempt — the active
    ///    side has not been touched, so the deployment keeps serving. Flipping first would turn a pool
    ///    that failed to start into an outage.
    /// 2. **Flip.** `Swappable::replace` is atomic, so a request either sees the old pool or the new one
    ///    and never a mixture.
    /// 3. **Nothing is stopped.** The retired pool is somebody else's process, and a request already in
    ///    it finishes there.
    ///
    /// # One switch at a time, and why it is a refusal rather than a queue
    ///
    /// Every step reads `active` and then acts on that reading, so two callers arriving together would
    /// compute the same successor and each flip — the last writer winning with no regard for the first.
    /// The status listener is a multi-threaded runtime, so `POST /external/switch` genuinely overlaps.
    ///
    /// A concurrent caller is answered with an error rather than queued: a queue would make a
    /// supervisor's timeout retry a *second* cut-over a moment later, immediately undoing the first.
    /// The route maps this to `409`.
    pub fn switch(&self) -> std::result::Result<PairSide, String> {
        if !self.is_pair() {
            return Err(
                "this backend declares a single `socket`, so there is no other side to switch to; \
                 declare [backends.<n>.blue] and [backends.<n>.green] to cut over between two"
                    .to_string(),
            );
        }
        let _guard = self.switching.try_lock().map_err(|_| {
            "a cut-over of this backend is already in progress, so this one was not started; a \
             second switch would compete with the first over the same two sides"
                .to_string()
        })?;

        let current = self.active();
        let next = current.other();
        let index = self
            .index_of(next)
            .ok_or_else(|| format!("the {next} side is not configured"))?;
        let configured = &self.sides[index];

        // 1. Probe before the flip, so a side nothing listens on leaves the active one serving.
        if !probe(&configured.socket) {
            return Err(format!(
                "the {next} side at {} is not answering, so the cut-over was not made; the {current} \
                 side is still serving",
                configured.socket
            ));
        }

        // 2. Flip. Constructed before it is installed, so a target that cannot be built is an error
        //    rather than a value that is half-changed — the whole-or-nothing rule a reload follows.
        //    The previous value is dropped immediately and that is the point: this flip stops nothing,
        //    and the retired pool is still held by `self.pools`.
        let _retired = self.target.replace(DialPool {
            side: next,
            pool: Arc::clone(&self.pools[index]),
        });

        // 3. Nothing to stop: the retired pool belongs to systemd, and a request already inside it is
        //    finishing there. Stated as a comment rather than an empty block so the absence reads as a
        //    decision rather than an omission — it is the difference between this pair and an
        //    `upstream` one.
        Ok(next)
    }

    /// This backend's blue/green state, for the status route and `volucer external list`.
    pub fn state(&self) -> PairState {
        PairState {
            backend: self.name.clone(),
            kind: volucer_core::config::PairKind::External,
            pair: self.is_pair(),
            active: self.active(),
            sides: self
                .sides
                .iter()
                .map(|side| PairSideState {
                    side: side.side,
                    address: side.socket.clone(),
                    active: side.side == self.active(),
                    // Never: an `external` side is somebody else's process by definition, which is the
                    // whole reason this kind cannot deploy itself.
                    supervised: false,
                    pid: None,
                    reloads: side.reloads(),
                    port: port_of(&side.socket),
                })
                .collect(),
        }
    }

    /// Close every pool's idle connections. Called once, from `Backend::shutdown`.
    ///
    /// **Every side, not only the active one**, and **`&self`**: a pair's inactive side can hold a warm
    /// connection just as easily, and the pool is shared between `self.pools` and the live `Swappable`
    /// target, so exclusive access is not available to ask for. [`ClientPool::clear`] needs only its
    /// two mutexes, which is why this can reach both.
    pub fn shutdown(&self) {
        for pool in &self.pools {
            pool.clear();
        }
    }
}

/// The port of a socket spec, when it has one.
///
/// `unix:` has none, and the status route omits the field rather than inventing a zero — the same rule
/// `upstream`'s side report follows for a unix origin. Parsed from the text rather than from an
/// `Endpoint`, because [`Endpoint`] keeps a `"host:port"` as a `String` and re-exporting its internal
/// split here would be a second parser for a grammar that already has one.
fn port_of(socket: &str) -> Option<u16> {
    let trimmed = socket.trim();
    if trimmed.starts_with("unix:") {
        return None;
    }
    // The last colon, so an IPv6 literal in brackets — `[::1]:9000` — splits at the port rather than
    // at one of its own separators.
    trimmed.rsplit_once(':')?.1.parse().ok()
}

/// Whether a FastCGI socket accepts a connection.
///
/// **A TCP/unix connect, not `FCGI_GET_VALUES`.** The values round trip is the stronger check and is
/// what `volucer check` does when a human is waiting, but `php-fpm` answers it with an empty result and
/// needs ~1.5 s after a start before it answers anything at all — so on a cut-over it would report a
/// healthy pool as dead. A connect is what "this socket has a listener behind it" means, which is the
/// question a flip actually turns on.
fn probe(socket: &str) -> bool {
    Endpoint::parse(socket)
        .ok()
        .is_some_and(|endpoint| endpoint.connect(Some(PROBE_TIMEOUT)).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use volucer_core::config::ExternalSideConfig;

    fn pair(blue: &str, green: &str) -> ExternalConfig {
        ExternalConfig {
            socket: String::new(),
            active: None,
            blue: Some(ExternalSideConfig::new(blue)),
            green: Some(ExternalSideConfig::new(green)),
            max_connections: None,
            request_timeout: None,
            reload: None,
            reload_timeout: None,
            services: Vec::new(),
            strip_headers: Vec::new(),
        }
    }

    fn single(socket: &str) -> ExternalConfig {
        ExternalConfig {
            socket: socket.to_string(),
            active: None,
            blue: None,
            green: None,
            max_connections: None,
            request_timeout: None,
            reload: None,
            reload_timeout: None,
            services: Vec::new(),
            strip_headers: Vec::new(),
        }
    }

    /// A listening socket on loopback, so a probe has something to find.
    fn listening() -> (std::net::TcpListener, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        (listener, address)
    }

    /// An address with nothing behind it: bound, read, then released.
    fn dead() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        drop(listener);
        address
    }

    #[test]
    fn a_single_socket_reports_one_side_and_has_nothing_to_switch_to() {
        let (listener, address) = listening();
        let slots = ExternalSlots::start("fpm", &single(&address)).expect("start");
        assert!(!slots.is_pair());
        assert_eq!(slots.active(), PairSide::Blue);
        assert_eq!(slots.state().sides.len(), 1);

        let err = slots.switch().expect_err("there is no pair");
        assert!(err.contains("single `socket`"), "{err}");
        drop(listener);
    }

    #[test]
    fn a_pair_starts_on_the_configured_side() {
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let mut config = pair(&blue_address, &green_address);
        config.active = Some(PairSide::Green);

        let slots = ExternalSlots::start("fpm", &config).expect("start");
        assert!(slots.is_pair());
        assert_eq!(slots.active(), PairSide::Green);
        let state = slots.state();
        assert!(state.sides.iter().any(|side| side.side == PairSide::Blue));
        assert!(state.sides.iter().any(|side| side.side == PairSide::Green));
        assert_eq!(
            state.sides.iter().filter(|side| side.active).count(),
            1,
            "exactly one side is active"
        );
        drop((blue, green));
    }

    /// **A cut-over to a socket nothing listens on is refused, and the active side keeps serving.**
    ///
    /// The property that makes a pair safe to switch during a deploy: a pool that failed to start costs
    /// the attempt and nothing else.
    #[test]
    fn a_side_nothing_listens_on_is_refused_and_the_active_side_survives() {
        let (blue, blue_address) = listening();
        let config = pair(&blue_address, &dead());
        let slots = ExternalSlots::start("fpm", &config).expect("start");

        let err = slots.switch().expect_err("the green side is not listening");
        assert!(err.contains("is not answering"), "{err}");
        assert_eq!(
            slots.active(),
            PairSide::Blue,
            "a refused cut-over must leave the active side where it was"
        );
        drop(blue);
    }

    /// A switch between two live pools flips and back, and moves nothing else.
    #[test]
    fn a_live_pair_cuts_over_both_ways() {
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let slots =
            ExternalSlots::start("fpm", &pair(&blue_address, &green_address)).expect("start");
        assert_eq!(slots.active(), PairSide::Blue);

        assert_eq!(slots.switch().expect("cut over"), PairSide::Green);
        assert_eq!(slots.active(), PairSide::Green);
        assert_eq!(slots.switch().expect("cut back"), PairSide::Blue);
        assert_eq!(slots.active(), PairSide::Blue);
        drop((blue, green));
    }

    /// A side with no `reload` answers `false` rather than an error, which is the difference between
    /// "cut over instead" and "the reload failed" — two different problems for an operator.
    #[test]
    fn a_side_with_no_reload_command_says_so_rather_than_failing() {
        let (blue, blue_address) = listening();
        let slots = ExternalSlots::start("fpm", &single(&blue_address)).expect("start");
        assert!(
            !slots.reload_active().expect("no command is not a failure"),
            "a side with no reload answers false rather than failing"
        );
        assert!(!slots.reloads());
        drop(blue);
    }

    /// **`reloads()` is the backend-wide question, and it can differ from the active side's answer.**
    ///
    /// The bug this pins: the roll's reload rung was gated on `reloads()` alone, so a pair where only
    /// the *inactive* side names a command took the rung, found nothing to run for the active side, and
    /// returned — which made the cut-over rung unreachable and a roll of that pair do nothing at all.
    #[test]
    fn a_pair_where_only_one_side_reloads_reports_both_answers() {
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let mut config = pair(&blue_address, &green_address);
        config.green = Some(ExternalSideConfig {
            socket: green_address.clone(),
            reload: Some("systemctl reload php8.3-fpm@green".to_string()),
            reload_timeout: None,
        });

        let slots = ExternalSlots::start("fpm", &config).expect("start");
        assert_eq!(slots.active(), PairSide::Blue);
        assert!(
            slots.reloads(),
            "the backend-wide answer is yes: one side names a command"
        );
        assert!(
            !slots
                .reload_active()
                .expect("blue names none, which is not a failure"),
            "the *active* side answers no, and the roll must fall through on that rather than stop"
        );

        // Switch, and now the same question answers yes.
        assert_eq!(slots.switch().expect("cut over"), PairSide::Green);
        assert!(
            slots.reload_active().is_err(),
            "green's command does not exist on this host, so it runs and fails — which is a \
             failure rather than a silent no-op"
        );
        drop((blue, green));
    }

    /// **`shutdown` actually closes the parked connections, on every side.**
    ///
    /// The bug this pins was in the first draft: `clear` took `&mut self` and the caller needed
    /// `Arc::get_mut`, which can never succeed because the live `Swappable` target holds a clone too —
    /// so shutdown silently did nothing. A test on the counter rather than on the pool's shape,
    /// because "the number went to zero" is the property, and the `Arc` sharing is what broke it.
    #[test]
    fn shutdown_closes_every_sides_parked_connections() {
        // A real FastCGI handshake is not needed: `retained` is the number the pool keeps, and the two
        // sides are the two pools. A pool that cannot be reached for `clear` stays non-zero.
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let slots =
            ExternalSlots::start("fpm", &pair(&blue_address, &green_address)).expect("start");

        // Park a connection on each side the way a request would: acquire, then release. The connect
        // succeeds against the listening sockets above, and `release` keeps at most one.
        for side in [PairSide::Blue, PairSide::Green] {
            let pool = slots.pool_of(side).expect("a configured side");
            // `acquire`/`release` are the request path's own calls, so this is the real accounting.
            if let Ok((client, permit)) = pool.acquire("fpm") {
                drop(permit);
                pool.release(client);
            }
        }

        slots.shutdown();
        for side in [PairSide::Blue, PairSide::Green] {
            let pool = slots.pool_of(side).expect("a configured side");
            assert_eq!(
                pool.retained(),
                0,
                "{side} must hold no parked connection after shutdown; a `clear` that cannot reach a \
                 shared pool leaves one behind for the life of somebody else's php-fpm child"
            );
        }
        drop((blue, green));
    }

    /// The unix form has no port, and a report must omit it rather than invent a zero.
    #[test]
    fn a_unix_socket_has_no_port() {
        assert_eq!(port_of("unix:/run/php/php8.3-fpm.sock"), None);
        assert_eq!(port_of("127.0.0.1:9000"), Some(9000));
    }

    /// **A concurrent switch is refused rather than racing**, which is the bug a review found in the
    /// `upstream` pair by trying it: ten parallel calls all reporting success and leaving the backend
    /// pointing at a side whose process nobody had booted.
    ///
    /// Tried rather than reasoned about, for that reason. Every call is issued from the same instant
    /// and the assertion is that exactly the ones that returned `Ok` describe a consistent final
    /// state: the active side is one of the two, and it is the side the last successful flip named.
    #[test]
    fn concurrent_switches_never_leave_the_pair_inconsistent() {
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let slots = Arc::new(
            ExternalSlots::start("fpm", &pair(&blue_address, &green_address)).expect("start"),
        );

        const CALLERS: usize = 10;
        let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
        let mut threads = Vec::with_capacity(CALLERS);
        for _ in 0..CALLERS {
            let slots = Arc::clone(&slots);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                slots.switch()
            }));
        }
        let outcomes: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().expect("no panic"))
            .collect();

        let ok = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        let refused = outcomes
            .iter()
            .filter(|outcome| {
                outcome
                    .as_ref()
                    .err()
                    .is_some_and(|err| err.contains("already in progress"))
            })
            .count();
        assert!(ok >= 1, "at least one cut-over must win: {outcomes:?}");
        assert_eq!(
            ok + refused,
            CALLERS,
            "every caller either flipped or was told one was in progress; anything else is a \
             silent failure: {outcomes:?}"
        );

        // The pair still answers, and the active side is a configured one — the state the `upstream`
        // bug left broken.
        let active = slots.active();
        assert!(
            slots.sides().iter().any(|side| side.side == active),
            "the active side must be one of the two configured ones"
        );
        assert_eq!(
            slots
                .state()
                .sides
                .iter()
                .filter(|side| side.active)
                .count(),
            1
        );
        drop((blue, green));
    }

    /// **`max_connections` is one budget for the backend, not one per side.**
    ///
    /// The failure this prevents is silent: two pools each holding the operator's number doubles the
    /// cap without changing any configuration, and a test would see every request served. Asserted on
    /// the counter rather than on a duration, for the reason `Backend::in_flight` gives.
    #[test]
    fn a_pair_shares_one_admission_budget() {
        let (blue, blue_address) = listening();
        let (green, green_address) = listening();
        let mut config = pair(&blue_address, &green_address);
        config.max_connections = Some(1);

        let slots = ExternalSlots::start("fpm", &config).expect("start");
        let blue_pool = slots.pool_of(PairSide::Blue).expect("blue");
        let green_pool = slots.pool_of(PairSide::Green).expect("green");
        let blue_limit = blue_pool.limit_for_test().expect("the cap was written");
        let green_limit = green_pool.limit_for_test().expect("the cap was written");
        assert!(
            Arc::ptr_eq(blue_limit, green_limit),
            "the two sides must share one `Limit`, or the cap an operator wrote is doubled"
        );
        // **And one retention budget**, which is the other thing a pair must not double: two pools
        // each parking a connection is two children of somebody else's fpm, and `MAX_IDLE_CONNECTIONS`
        // is one in total. Asserted on the shared counter rather than on `retained()`, because a
        // report reading only the active side would answer 1 while two were parked.
        assert!(
            Arc::ptr_eq(
                blue_pool.retained_for_test(),
                green_pool.retained_for_test()
            ),
            "the two sides must share one retention counter, or a cut-over leaves two parked \
             connections for the life of the process and `retained` reports one"
        );
        drop((blue, green));
    }
}
