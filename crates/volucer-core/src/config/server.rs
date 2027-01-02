//! `[server]`: the listeners, and the request-facing tables beneath them.

use super::*;

/// Server-wide settings: the listeners, plus how a request path becomes a script.
///
/// Both listeners are optional, but at least one must be configured.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// HTTP listener, e.g. `127.0.0.1:8080` or `unix:/run/volucer/http.sock`.
    ///
    /// With no `[server.tls]` this listener is plaintext. With `[server.tls]` present and
    /// no `https`, TLS wraps *this* listener, and `[server.tls].plain` decides whether it
    /// also answers cleartext on the same port.
    ///
    /// **A unix socket is a real listener, not a spelling this rejects.** It is the shape a
    /// deployment behind `nginx` uses (`proxy_pass http://unix:/run/volucer/http.sock:/;`), and it
    /// has three consequences worth knowing: there is no port, so `SERVER_PORT` falls back to the
    /// request's `Host` or to `80`; there is no peer address, so `REMOTE_ADDR` is omitted and an
    /// IP-keyed rate limit does not apply; and `redirect_to_https` has nowhere to send a client, so
    /// `validate` refuses that combination rather than emitting a `Location` that cannot work.
    #[serde(default)]
    pub http: Option<String>,

    /// HTTPS listener, e.g. `0.0.0.0:443`.
    ///
    /// A second, independently bound listener that speaks TLS only. Setting it frees
    /// `http` to stay plaintext, which is what an `:80` and `:443` deployment needs — and
    /// what ACME's HTTP-01 challenge and an `:80` → `:443` redirect need, because those
    /// are the only parts of TLS that genuinely require a particular port.
    ///
    /// Requires `[server.tls]`: a TLS listener with no certificate is an error, not a
    /// listener that fails every handshake. Setting it together with `[server.tls].plain`
    /// is also an error — the port is already dedicated, so the same-port sniff would have
    /// nothing to decide.
    ///
    /// **TCP only.** `unix:` is refused here by name, because this listener's job includes naming
    /// the port an `http` redirect points at, and a socket has no port to name.
    #[serde(default)]
    pub https: Option<String>,

    /// FastCGI listener, e.g. `127.0.0.1:9000` or `unix:/run/volucer.sock`.
    ///
    /// **The unix spelling is the one an `nginx` deployment wants**, since its `fastcgi_pass` takes
    /// either form and a socket avoids a loopback round trip. A socket has no peer address, so
    /// `REMOTE_ADDR` is not reported for the connection — but on this front-end the CGI parameter of
    /// that name is nginx's to set and is relayed verbatim, so the request's identity is unaffected.
    #[serde(default)]
    pub fastcgi: Option<String>,

    /// How responses this server produces are compressed.
    ///
    /// Off by default, which is a deliberate inversion of nginx's: compressing a backend's output
    /// costs CPU on the request path of a server designed around one request at a time per worker
    /// slot, so a deployment opts in knowing that rather than discovering it. Precompressed
    /// static variants are a different mechanism and unaffected by this key.
    #[serde(default)]
    pub compression: Option<CompressionSetting>,

    /// The largest request body either front-end will accept, in bytes.
    ///
    /// Defaults to 32 MiB, which is what was hard-coded here before this key existed, so a
    /// deployment that says nothing keeps its behaviour. The **unit is in the name**, following
    /// [`max_multirange_bytes`](StaticConfig::max_multirange) and `memory_limit_mb`: RoadRunner
    /// spells this `http.max_request_size` and counts **megabytes**, and a key with the same name and
    /// a different unit is the one kind of compatibility that costs more than it buys.
    ///
    /// It bounds the **body**, not the headers: a header block is already bounded by the protocol
    /// layer, and the body is the part a client chooses freely. Both front-ends apply it, because
    /// both buffer the body before a backend sees it — the CGI environment has to carry
    /// `CONTENT_LENGTH` before `php-cgi` reads a byte, so there is no stream to pass through. That is
    /// also why it is a *refusal* rather than a back-pressure valve.
    ///
    /// **It deliberately does not bound an `upstream` backend**, whose request body streams to the
    /// origin unread. That is a documented decision rather than an omission — a reverse proxy
    /// silently imposing a limit its own client never set is a bug report waiting — and the limit to
    /// configure for one is the origin's. See the README, *Backends*.
    ///
    /// Zero is refused rather than read as "unlimited": a zero here refuses every request with a
    /// body, which is never what was meant, and the same rule already governs
    /// `static_files.max_multirange_bytes`.
    #[serde(default)]
    pub max_body: Option<ByteSize>,

    /// How many bytes of a backend's response this server is willing to hold before it stops
    /// buffering it and relays it instead.
    ///
    /// **The size past which a response is streamed**, and the one number that decides whether a
    /// 1 GB download costs 1 GB of memory or a few hundred kilobytes. Below it nothing changes: the
    /// response is compressed, `Content-Length` is declared, and a truncated body is caught before a
    /// byte reaches the client. Above it the header block is answered immediately and the body is
    /// relayed in `CHUNKS_IN_FLIGHT` chunks with no declared length — which is the only way a
    /// response larger than memory can be served at all.
    ///
    /// The trade is explicit and it is why this is a threshold rather than a switch. A relayed
    /// response is **not compressed** and **cannot declare its length**, because both need the whole
    /// body; a buffered one can do both. So the default is deliberately far above an ordinary page:
    /// 1 MiB, which is past every HTML response a PHP application produces and well below the point
    /// where a second copy of the body matters.
    ///
    /// `0` disables relaying entirely — every response is buffered, exactly as before this key
    /// existed — which is a legitimate way to say "I would rather have compression and a length than
    /// unbounded downloads".
    ///
    /// **An `upstream` origin reads it as a budget rather than as a relay trigger.** A proxied body
    /// is not in hand when the decision has to be made, so the only shape that can be held is one
    /// where the origin measured itself: a response carrying a `Content-Length` at or under this
    /// number is read and compressed, and one that declared nothing (a chunked export, an SSE feed)
    /// is passed through whatever its size. `0` therefore buffers every *measured* answer, which is
    /// the same statement it makes for a CGI backend. See `volucer-http`'s `compress` module.
    #[serde(default)]
    pub stream_threshold: Option<ByteSize>,

    /// How long a stop signal may spend finishing requests that are already in flight.
    ///
    /// A stop is not an abort: the listener stops accepting immediately, then lets each open
    /// connection complete the request it is serving before closing. This is the budget for that
    /// grace period. When it expires, whatever is still in flight is abandoned and the count is
    /// logged at `warn`, so an operator can tell "everything finished" from "three requests were
    /// dropped" — the distinction the previous behaviour could not make at all, because it dropped
    /// every one of them without saying so.
    ///
    /// **This must be shorter than whatever the process manager waits before killing.** A
    /// `systemd` `TimeoutStopSec` or a container's `stop_grace_period` that expires first means
    /// `SIGKILL` lands mid-drain, which produces exactly the truncated responses this key exists to
    /// prevent. The default is thirty seconds, which is the value `docker stop` and
    /// `systemd`'s `DefaultTimeoutStopSec` both use — so an operator who has not changed either
    /// gets a drain that completes.
    ///
    /// `0` is accepted and means "do not wait at all": a deployment that would rather recycle
    /// instantly than hold a supervisor for thirty seconds. It is a deliberate setting rather than
    /// a mistake, so it is not refused the way `max_body = 0` is.
    #[serde(default)]
    pub shutdown_timeout: Option<TimeSpan>,

    /// Maximum concurrent client connections the HTTP front-end accepts.
    ///
    /// **A key as well as a flag**, so every other limit in this file has one too. It used to be
    /// reachable only as `--max-connections`, which is the single inconsistency of its kind: a
    /// deployment driven by a systemd unit and a configuration file cannot express it, and an
    /// operator reading `[server]` has no way to learn it exists.
    ///
    /// `0` means "no ceiling", which is the honest spelling of unlimited rather than a number large
    /// enough to look like one. The flag still wins, so a unit that overrides it keeps working.
    #[serde(default)]
    pub max_connections: Option<usize>,

    /// Maximum concurrent connections from one client IP address on the HTTP front-end.
    ///
    /// **Off by default (`0`), and that is a deployment decision rather than an oversight.** A limit
    /// keyed on the peer address is what stops one host opening every slot of `max_connections`, but
    /// behind a NAT or a load balancer that does not report the client address every user shares one
    /// peer — so turning it on by default would break those deployments on upgrade. Set it when
    /// clients are addressable directly, or name the proxy in `[server.proxy]`.
    ///
    /// The global `max_connections` ceiling still applies. A connection refused here is not served
    /// at all, and the refusal is logged with the same rate limiting as the global ceiling so a
    /// client holding the limit cannot fill the log. `0` disables the check.
    ///
    /// **Restart-only**, like `max_connections`: the counter is held for the listener's lifetime.
    /// The limit is keyed on the socket peer; PROXY protocol, when configured, supplies that peer.
    #[serde(default)]
    pub max_connections_per_ip: Option<usize>,

    /// How long a client may take to send a request's header section.
    ///
    /// **Applied to every wait for a request head, including the next one on a keep-alive
    /// connection.** A client that opens a connection and sends nothing, or half a request line,
    /// holds a slot for at most this long; the same timeout closes an idle keep-alive connection.
    /// This is the HTTP/1 bound; HTTP/2's is `http2_keepalive_interval` and
    /// `http2_keepalive_timeout` below, because HTTP/2 has no header-section timeout of its own.
    ///
    /// Defaults to 15 seconds, which is the value this server hard-coded before the key existed.
    /// `0` is refused: a zero timeout would close every connection before its first request could
    /// be read, which is never what was meant.
    #[serde(default)]
    pub header_read_timeout: Option<TimeSpan>,

    /// How long an HTTP/2 connection may go without receiving a frame before this server pings it.
    ///
    /// HTTP/2 connections are multiplexed and long-lived, so a vanished peer is otherwise invisible
    /// until something tries to write to it. After this interval with no frame from the client,
    /// `hyper` sends a `PING` and waits `http2_keepalive_timeout` for the acknowledgement.
    ///
    /// Defaults to 60 seconds. **`0` disables the keep-alive pings** (the previous behaviour); a
    /// deployment that does not want the server probing idle connections writes it.
    #[serde(default)]
    pub http2_keepalive_interval: Option<TimeSpan>,

    /// How long an HTTP/2 client may leave a keep-alive `PING` unanswered before the connection is
    /// closed.
    ///
    /// Defaults to 20 seconds, which is `hyper`'s own default and the value it used before this key
    /// existed. Only meaningful beside a non-zero `http2_keepalive_interval`. `0` is refused: a
    /// zero timeout would close every connection on the first ping it sent while healthy.
    #[serde(default)]
    pub http2_keepalive_timeout: Option<TimeSpan>,

    /// The longest gap allowed between two chunks of a request body.
    ///
    /// **A gap, not a total.** A slow client that keeps sending data is never cut off, however long
    /// the upload takes; a client that stops sending mid-body is. This is the bound on a client that
    /// declares a `Content-Length` and then stalls, which until this key could hold a backend slot
    /// (and, on a CGI backend, a request buffer) indefinitely.
    ///
    /// A buffered request (CGI, or a worker that cannot stream) answers `408 Request Timeout`. A
    /// streamed request (a worker or upstream that accepts the body as it arrives) aborts the body
    /// and closes the connection, because the response may already have started. HTTP/3 applies it
    /// to its buffered read as well.
    ///
    /// Defaults to 30 seconds. `0` is refused: a zero gap would refuse every request body whose
    /// bytes did not arrive in a single read.
    #[serde(default)]
    pub body_read_timeout: Option<TimeSpan>,

    /// How long a write to a client may make no progress before the connection is closed.
    ///
    /// **Progress, not total size.** The timer is armed only while a write is waiting for the
    /// socket, and resets on every byte written or flush that completes, so a long download or an
    /// SSE stream that is being read is unaffected no matter how long it lasts. A client that stops
    /// reading — so the kernel send buffer fills and the server's next write blocks — is
    /// disconnected after this long rather than holding a connection slot forever.
    ///
    /// Defaults to 30 seconds. `0` is refused: a zero timeout would close a connection the moment a
    /// write could not complete synchronously. HTTP/2 and HTTP/3 connections write through the same
    /// transport on the TCP listener; the HTTP/3 listener's own send path is not bounded yet.
    #[serde(default)]
    pub send_timeout: Option<TimeSpan>,

    /// Accept the PROXY protocol (v1 and v2) on every TCP `http` / `https` connection.
    ///
    /// **A statement that a proxy is in front and always sends the header.** When enabled, every
    /// connection must begin with a PROXY protocol header; a connection that sends none, or a
    /// malformed one, is closed before any HTTP or TLS byte is read. Enabling it on a listener
    /// that direct clients reach would let any client claim any source address, so it is off by
    /// default and should only be set where the listener is reachable exclusively from the proxy.
    ///
    /// The header's source address becomes the connection's client peer: `REMOTE_ADDR`, the access
    /// log, address rules, rate limits and the per-IP connection limit use it, and
    /// `[server.proxy]`'s trusted headers are still read afterwards (their `trusted_subnets` are
    /// matched against the socket peer — the proxy — and the PROXY source is the fallback when no
    /// header resolves an address).
    ///
    /// **TCP only.** Refused at `check` when neither `http` nor `https` is a TCP listener: a unix
    /// socket has no peer to replace and the FastCGI listener is nginx's business. Has no meaning
    /// on HTTP/3/QUIC, which keeps its own transport peer.
    #[serde(default)]
    pub proxy_protocol: bool,

    /// Worker threads for the HTTP front-end's runtime, or `None` to size it from the machine.
    ///
    /// **The default is half the cores, rounded up** — see [`Self::threads_for`]. `tokio`'s own
    /// default is one thread per core, which oversubscribes a process that also runs backend
    /// processes or interpreter lanes on the same cores and pays for it in scheduler delay rather
    /// than work. A written value is always used as written, and `TOKIO_WORKER_THREADS` is still
    /// honoured when this key is absent.
    ///
    /// **The one thing that discovers "this process may use fewer cores than exist".** `tokio`'s
    /// default for `std::thread::available_parallelism()` is the *machine's* CPU count, not this
    /// process's share of it. A deployment pinned with `taskset`, confined by a cgroup CPU quota, or
    /// sharing a 48-core box with four other services therefore runs more runtime threads than it
    /// has cores, and pays for it: measured on a 12-core host pinned to 9 cores,
    /// `worker_processes 9` cost 44.2 µs/request and `worker_processes 12` 45.7 µs/request —
    /// **+3.4% for twelve workers on nine cores**, which is exactly the shape of mistake this key
    /// prevents here.
    ///
    /// The value is a *ceiling on parallelism*, not a promise that many threads: `tokio` still
    /// starts its blocking pool and the runtime still uses them for `spawn_blocking` work. `0` is
    /// refused rather than read as "no threads", because a runtime with no worker threads cannot
    /// make progress on a future and would accept connections it could never answer.
    #[serde(default)]
    pub threads: Option<usize>,

    /// Responses this server generates for an error status, by status code.
    ///
    /// **A table per code rather than one template**, because the pages an operator writes are not
    /// interchangeable: a `404` wants the site's navigation and a `503` wants "we are restarting,
    /// try in a moment". One template for every error is a page that reads wrong for most of them.
    ///
    /// Keyed by the code, so an unknown key is a typo rather than a page nothing serves. A code the
    /// server never generates is accepted — an operator may write a `418` page for an application
    /// that returns one through an `upstream` — and the table is consulted for *every* error status
    /// this server answers, which is the only way a page for a status the front-end did not itself
    /// produce can ever be reached.
    ///
    /// **The response's status is never changed**, and the page replaces the body of an error this
    /// server generated — never a backend's own error response, which is the application's page. A
    /// `404` a PHP application produces is passed through untouched. The `Content-Type` comes from
    /// the page's own extension, so a `.json` page can answer a JSON API; a page with no recognised
    /// extension keeps the HTML default.
    #[serde(default)]
    pub error_pages: ErrorPages,

    /// Directory that PHP scripts and static files are resolved against.
    ///
    /// A relative path is relative to the process's working directory, not to
    /// this file — the same rule [`WorkerConfig::working_dir`] follows. Prefer
    /// an absolute path: a deployment that sets its working directory elsewhere
    /// would otherwise resolve somewhere else silently. `volucer check` prints
    /// the path it actually resolved.
    ///
    /// Unset means the `serve` command line decides, and failing that `.`.
    #[serde(default)]
    pub document_root: Option<PathBuf>,

    /// Front controller, relative to the document root, e.g. `index.php`.
    ///
    /// This is what makes a front controller work: a path naming no file under
    /// the document root is given to this script with `PATH_INFO` set, instead
    /// of answering 404.
    ///
    /// Set it to the empty string to serve only real `.php` files, matching
    /// nginx's `location ~ \.php$`. Unset means the `serve` command line
    /// decides, and failing that `index.php`.
    #[serde(default)]
    pub front_controller: Option<String>,

    /// Which extensions name a script a backend is asked to execute.
    ///
    /// Defaults to `["php", "php3", "phtml"]`, which is what the server has
    /// always accepted. Widening it is what makes a non-PHP worker reachable at
    /// all: `path_suffix` can *route* `/app.py`, but this list is what decides
    /// that `/app.py` resolves as a script rather than arriving at the front
    /// controller as `PATH_INFO`.
    ///
    /// **It is deliberately one list rather than two.** The same answer is used
    /// by the router (what to hand a backend), by the static layer (what must
    /// never be served from disk, because that discloses source) and by
    /// `skip_stat` (whether a route has already proved its path names a script).
    /// Widening the router alone would turn every newly-routable extension into
    /// a source disclosure, so the three move together by construction.
    ///
    /// A leading dot is accepted (`".php"` and `"php"` are the same entry) and
    /// the comparison is case-insensitive, matching PHP's own behaviour. An
    /// empty list is refused: it would silently send every script path to the
    /// front controller as `PATH_INFO`. See [`crate::script`].
    #[serde(default)]
    pub script_extensions: Option<Vec<String>>,

    /// Serving files from the document root, without a backend.
    ///
    /// A table tunes the layer; `false` turns it off and `true` turns it on with the
    /// defaults. Off by default, so an existing deployment is not changed by
    /// upgrading.
    #[serde(default)]
    pub static_files: StaticsSetting,

    /// Re-run the workers when source files change.
    ///
    /// Present means on, following `[server.tls]` / `[status]` / `[rpc]` rather than RoadRunner's
    /// `reload: {}` sentinel: the table's presence *is* the statement. A `[sites.x.reload]` table
    /// overrides this one key by key, because `[server]` is the unnamed site.
    #[serde(default)]
    pub reload: ReloadOverrides,

    /// What this deployment serves; see [`ServeOnly`]. Defaults to everything.
    #[serde(default)]
    pub serve_only: ServeOnly,

    /// The backend a request that matches no route is answered by.
    ///
    /// It lives here rather than at the top level because `[server]` **is** the unnamed site — see
    /// [`Config::sites`] — and this is a site setting, exactly like `document_root` and
    /// `front_controller`. `[sites.<name>]` overrides it for one host, and the inheritance runs in
    /// the same direction as every other per-site key: the more specific table wins.
    ///
    /// Required once `[backends]` is non-empty, and refused when it names no configured backend:
    /// backends nothing can select are a typo, and a name that matches nothing is a configuration
    /// that parses and then fails every request.
    #[serde(default)]
    pub default_backend: Option<String>,

    /// The route table, in the order written. See [`RouteConfig`] for the precedence rule.
    ///
    /// Here for the reason [`ServerConfig::default_backend`] is: routing is what the unnamed site
    /// does, not what the process does. A site's own `routes` **replaces** this list rather than
    /// merging with it, so a host that states one route does not inherit the other twenty.
    #[serde(default)]
    pub routes: Vec<RouteConfig>,

    /// Environment variables every process this deployment starts inherits.
    ///
    /// **A baseline, not a replacement.** A backend's own `env` is merged *over* this one, so the
    /// common case — one `APP_ENV` and one `DATABASE_URL` shared by a worker pool, a job consumer
    /// and a supervised origin — is written once instead of three times, and the exception is still
    /// expressible per backend. The order is `inherited → this table → the backend's own env`, which
    /// is the resolution every other volucer key already follows: the more specific statement wins.
    ///
    /// **Names are passed exactly as written**, unlike RoadRunner's `server.env`, which uppercases
    /// them. A server that silently changed a variable's name would leave an application reading
    /// `app_env` from a file that says `APP_ENV`, and the per-backend `env` here has never done it.
    ///
    /// **It does not reach `attach`**: volucer starts those processes not at all, and a key that
    /// described a process nobody starts is the shape [`UpstreamConfig::command`] already refuses.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// TLS settings. **Presence of this table is what turns TLS on.**
    ///
    /// No separate `enabled` boolean, deliberately: a flag and a certificate are two
    /// statements about one thing, and they can disagree. A table without both a
    /// certificate and a key is rejected instead.
    #[serde(default)]
    pub tls: Option<TlsConfig>,

    /// Certificate issuance. **Presence of this table is what turns ACME on.**
    ///
    /// Opt-in *in addition* to `[server.tls]`, which stays required: a deployment with no ACME
    /// behaves exactly as it did before this key existed. See [`AcmeConfig`] for why a fallback
    /// certificate is not optional.
    #[serde(default)]
    pub acme: Option<AcmeConfig>,

    /// HTTP/3 over QUIC, on its own UDP listener. **Presence of this table is what turns it on.**
    ///
    /// Absent by default, and absent is the same behaviour as every release before this key
    /// existed: `hyper` has no HTTP/3, so a deployment that says nothing serves HTTP/1.1 and
    /// HTTP/2 exactly as it did.
    ///
    /// **It needs a build with the `http3` feature.** The key parses either way, and a build
    /// without the feature refuses it *by name* rather than reporting an unknown field — see
    /// [`Http3Config`] and `validate_http3` for why that distinction is worth a field.
    #[serde(default)]
    pub http3: Option<Http3Config>,

    /// Answer cleartext requests on `http` with a `301` to the `https://` equivalent.
    ///
    /// Off by default: it changes what an existing cleartext deployment does, and a
    /// redirect is a deployment's decision rather than a server's. Only meaningful when
    /// there is a plaintext listener to redirect *from* — with TLS on `http` and
    /// `plain = false`, that listener only ever answers TLS, so setting this is an error
    /// rather than a silently inert key.
    #[serde(default)]
    pub redirect_to_https: bool,

    /// `Strict-Transport-Security` for every site that does not state its own.
    ///
    /// Absent is the default, and it means **no header**: adding one changes what an existing
    /// deployment's browsers do, and a policy is a deployment's decision rather than a server's —
    /// the same rule `redirect_to_https` follows.
    ///
    /// `max_age_s` is required here because there is nothing to inherit from; a site's table may
    /// leave it out and inherit this one. See [`HstsConfig`] for what the policy cannot reach and
    /// where the header is sent.
    #[serde(default)]
    pub hsts: Option<HstsConfig>,

    /// The access log. **Absent is what turns it off**, which is the default.
    ///
    /// Off by default on the same rule `static_files` follows: an existing deployment must not
    /// be changed by upgrading. A table rather than a boolean because a path is required for it
    /// to mean anything, and a bare `true` with no destination is the kind of two-statements-one-
    /// thing the `[server.tls]` doc already refuses.
    ///
    /// This is deliberately **not** the diagnostic log. See `volucer-observe`'s `access_log`
    /// module: an access log that shared a verbosity filter with diagnostics would be one
    /// setting away from silence, and both directions are wrong — debugging a worker loud
    /// floods it, and quieting the diagnostics erases the record of who requested what.
    #[serde(default)]
    pub access_log: Option<AccessLogConfig>,

    /// Where the client's address comes from when a reverse proxy is in front.
    ///
    /// **Absent is the default and means the peer address**, which is what every existing
    /// deployment already gets. The table exists because turning it on is a *trust* statement —
    /// `X-Forwarded-For` is a request header, so believing it from an arbitrary client is worse
    /// than ignoring it — and a trust statement should have to be written down and named.
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,

    /// Refuse callers over a configured rate. **Absent is what turns it off**, and that is the
    /// default.
    ///
    /// The same convention as [`Config::metrics`] and [`ServerConfig::tls`]: the presence of the
    /// table is the enable switch, because an `enabled` flag beside a `rate` is two statements
    /// about one thing and they can disagree.
    ///
    /// It is keyed on the identity `[server.proxy]` resolves, which is the whole reason that table
    /// was built first: behind nginx a limit keyed on the peer throttles the proxy and cannot tell
    /// two clients apart at all. See [`Self::rate_limiter`].
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,

    /// Which client addresses may reach this server at all. **Absent is what turns it off.**
    ///
    /// The same presence-is-the-switch convention as [`Self::rate_limit`] and [`Self::proxy`]. It is
    /// consulted **first**, above the rate limit, the redirect and the site table, because its job is
    /// to stop a request costing anything — see [`AccessConfig`] for the ordering rule and for why
    /// the default admits rather than refuses.
    #[serde(default)]
    pub access: Option<AccessConfig>,

    /// A password in front of every site, or of some of its paths. **Absent is what turns it off.**
    ///
    /// A site inherits this table unless it states its own or `basic_auth = false`. See
    /// [`BasicAuthConfig`].
    #[serde(default)]
    pub basic_auth: Option<BasicAuthSetting>,

    /// External authentication in front of the sites, or some of their paths. **Absent is off.**
    ///
    /// A site inherits this table unless it states its own or `forward_auth = false`. See
    /// [`ForwardAuthConfig`].
    #[serde(default)]
    pub forward_auth: Option<ForwardAuthSetting>,

    /// Which addresses may reach the sites, or some of their paths. A site's own table replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_access: Option<PathAccessSetting>,

    /// Publish `/.well-known/`: a leading segment of that name is not treated as a dotfile, so the
    /// files under it are served and the application receives the requests for the rest. Off by
    /// default.
    #[serde(default)]
    pub well_known: bool,

    /// Headers added to, replaced on or taken from every response. A site's table is laid over this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HeadersConfig>,

    /// Let a backend serve a file by naming it, instead of by producing its bytes.
    ///
    /// **Absent is what turns it off**, and absent is the default for a reason worth stating: this
    /// header tells the file layer to read a path the application chose, so a table that existed and
    /// defaulted to something would be one bug away from disclosing the application's own sources.
    /// Naming roots is a statement that the files under them are publishable.
    ///
    /// See [`SendfileConfig`] and `volucer_core::sendfile` for what the allow-list does and why it is
    /// not `document_root`.
    #[serde(default)]
    pub sendfile: Option<crate::sendfile::SendfileConfig>,

    /// What happens to the W3C `traceparent` on the way to a backend. Defaults to `extract`.
    ///
    /// # Why this is here rather than in `[telemetry]`
    ///
    /// It decides **what a backend receives**, which is a fact about the request path; `[telemetry]`
    /// is where finished spans *go*, and it requires an `endpoint` because an exporter with nowhere
    /// to send is not a feature. The two are therefore independent, and the shape that needs this
    /// key most is the one that configures no `[telemetry]` at all: nginx in front doing the
    /// exporting, and the application's own collector behind it. A key that existed only inside
    /// `[telemetry]` could not be written in that deployment.
    ///
    /// # The four values, and why `extract` is the default
    ///
    /// `ignore`, `extract`, `inject` and `propagate` are nginx's `otel_trace_context`, spelled the
    /// same and meaning the same — see [`PropagationMode`] for the table. `extract` is the default
    /// because it is what this server has always done: a client's `traceparent` reaches the backend
    /// untouched, and Volucer still continues the trace it was given. `propagate` **changes what a
    /// backend receives** — the client's header is replaced with one naming this server's span —
    /// so it is a deployment's statement rather than an upgrade's, which is the same rule
    /// `redirect_to_https` and `hsts` follow.
    #[serde(default)]
    pub trace_context: PropagationMode,

    /// The HTTP cache: storage, bounds, default policy, ordered rules and the control plane.
    ///
    /// Absent means no cache at all, and **`enabled` inside it has no default** — the one place this
    /// file departs from presence-is-the-switch. See [`CacheConfig`] for why: a cache changes which
    /// responses reach a backend and how old a client's copy may be, so it is a statement a
    /// deployment makes rather than one it discovers.
    ///
    /// This table **is** the default pool: a site that names no `pool` in its own
    /// `[sites.<name>.cache]` keeps its entries here. Additional pools are
    /// `[server.cache.pools.<name>]`, and the policy applies to every pool.
    #[serde(default)]
    pub cache: CacheConfig,
}

/// One rate-limit policy, applied by every front-end.
///
/// The names are RoadRunner's (`http.rate_limiter`) with the same three key modes, because an
/// operator who has written an `rr.yaml` block already knows what they mean. Two things depart from
/// it deliberately, and both are in [`ServerConfig::rate_limiter`]'s documentation: `burst` defaults
/// to `rate` rather than to `1`, and a full table answers a 429 rather than a 503.
///
/// # One policy per process, which is a limitation rather than a design
///
/// Route-level and per-site limits are the obvious next question, and the answer is no for a
/// reason worth recording: a bucket's identity is (who, *which limit*), so two policies over one
/// client are two buckets, and a route table would need the policy's name in the key. RoadRunner
/// has the same restriction and states it. A deployment that needs several limits puts a second
/// proxy in front, or waits for this to grow a route table.
///
/// **A route and a site may each state their own limit**, and each is *additive*: the process limit
/// is consulted before routing, and a matched route's limit is a second gate after it. Two policies
/// over one client are two buckets rather than one shared counter, because a
/// [`RateLimitPolicy`](crate::ratelimit::RateLimitPolicy) owns its own table — which is what made
/// this a configuration key rather than a redesign of the limiter.
///
/// What is still impossible, deliberately, is a route that *loosens* the deployment's limit. That
/// would need the process limit consulted after routing, and it is consulted before routing so that
/// a refused request costs a map lookup rather than the `stat` or the body it meant to spend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    /// Who a bucket belongs to: `"ip"` (the default), `"header"`, or `"global"`.
    #[serde(default)]
    pub key: KeyMode,

    /// The header whose value names the caller, when `key = "header"`.
    ///
    /// Required in that mode and refused in the other two: a header named beside a key that does
    /// not read one is a line that believes it limits that header, and RoadRunner's own schema
    /// makes the same call.
    ///
    /// **Not an authenticated identity.** A client chooses the value, so a client that varies it
    /// gets one bucket per request until the table fills. Its use is a value the *proxy* sets — a
    /// tenant it routed, a key it vouched for.
    #[serde(default)]
    pub header: Option<String>,

    /// Requests allowed per `interval`. Required, because a rate limit with no rate is a table
    /// that appears to protect something and does not.
    pub rate: u32,

    /// How long `rate` requests take to accrue, in milliseconds.
    ///
    /// Named `interval_ms` rather than RoadRunner's `interval` (a Go duration string), following
    /// `[telemetry].interval_ms` and `[backends.pool].ready_timeout_ms`: a number with its unit in
    /// the key cannot be misread, and a duration syntax is a parser this file does not have.
    #[serde(default = "default_rate_interval")]
    pub interval: TimeSpan,

    /// How many requests may be spent at once, and how many a bucket holds.
    ///
    /// **Defaults to `rate`, not to 1.** RoadRunner defaults it to one, which turns
    /// `rate = 60, interval = 60000` into "one request, then one per second" — a limit nobody
    /// writing that line meant. Defaulting to `rate` is the ordinary reading of "60 requests a
    /// minute": the allowance may be spent at once and it returns over the minute.
    #[serde(default)]
    pub burst: Option<u32>,

    /// How many identities one process tracks before it stops admitting new ones.
    ///
    /// Defaults to [`DEFAULT_MAX_ENTRIES`]. A full table that is only full of *depleted* buckets
    /// refuses the newcomer with a 429 rather than evicting somebody's allowance; see
    /// [`volucer_core::ratelimit`](crate::ratelimit) for why that is the lossless direction.
    #[serde(default)]
    pub max_entries: Option<usize>,
}

fn default_rate_interval() -> TimeSpan {
    TimeSpan::from_secs(1)
}

impl RateLimitConfig {
    /// Build the policy this table describes, or say why it is not usable.
    ///
    /// `where_` is the configuration path the table was written at — `server.rate_limit`,
    /// `sites.blog.rate_limit`, a route's — and it is a parameter because the refusal has to name
    /// the line the operator can go and fix. A message that named only the value would be one an
    /// operator with three limits has to guess about.
    ///
    /// One builder for all three places a limit may appear, so the rule (what `burst` defaults to,
    /// which keys are refused together, what a blank header means) cannot be written twice and
    /// disagree. [`ServerConfig::rate_limiter`] is the same function, reached through the deployment's
    /// own table.
    pub fn policy(
        &self,
        where_: &str,
    ) -> std::result::Result<crate::ratelimit::RateLimitPolicy, String> {
        crate::ratelimit::RateLimitPolicy::new(
            self.key,
            self.header.as_deref(),
            self.rate,
            self.interval.as_duration(),
            self.burst,
            self.max_entries,
        )
        .map_err(|reason| format!("{where_}: {reason}"))
    }
}

/// Which addresses may reach this server, as an ordered rule list.
///
/// ```toml
/// [server.access]
/// default = "allow"          # what an address no rule matched gets; the default
/// rules = [
///   { action = "allow", range = "192.0.2.7" },      # except one host...
///   { action = "deny",  range = "192.0.2.0/24" },   # ...from this scraped range
/// ]
/// ```
///
/// # Why one ordered list and not `allow` / `deny`
///
/// Two lists cannot express an order *between* them, and **the order is the security property**:
/// the first matching rule decides. See [`volucer_core::access`](crate::access) for why
/// most-specific-wins — the rule the host table uses — is the wrong answer here, and for why an
/// address that matches nothing is admitted by default.
///
/// **An exception goes above the rule it excepts from.** A broad range listed first claims every
/// address inside it, so a narrower rule written after it is never reached — `check` prints the list
/// in the order it will be evaluated so this can be read rather than discovered.
///
/// # Why this is keyed on the resolved client, not the socket peer
///
/// The address tested is the one `[server.proxy]` resolves, which is the same identity the rate
/// limiter and the access log use. Behind nginx the socket peer is nginx, so a list applied to it
/// would either block the proxy or block nobody — the list has to see what the proxy saw.
///
/// **That makes a trusted `X-Forwarded-For` an admission decision**, which is why it is
/// `trusted_subnets` that has to name the proxy and not this table: a client that can set the header
/// itself can claim any address, including an allowed one. The two tables are a pair and neither is
/// safe alone; the documentation says so rather than leaving it to be worked out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessConfig {
    /// What an address that matches no rule gets: `"allow"` (the default) or `"deny"`.
    ///
    /// Defaults to `"allow"` so a half-written list cannot take a deployment offline — the same
    /// rule nginx applies with its implicit `allow all`. A closed door is written
    /// `default = "deny"` plus the ranges to admit, and it is then impossible to arrive at by
    /// accident.
    ///
    /// **`"deny"` beside a listener with no peer address is refused by `validate`.** A unix socket
    /// has no address, so no rule can ever match it and every request would be refused — the
    /// deployment would have closed a door that has no lock on it, and the failure would look like
    /// a misconfigured rule rather than a listener that cannot be filtered at all.
    #[serde(default)]
    pub default: crate::access::Action,

    /// The rules, evaluated top to bottom; the first match decides.
    ///
    /// Each entry is `{ action = "allow" | "deny", range = "10.0.0.0/8" }`. The range forms follow
    /// `[server.proxy].trusted_subnets` exactly — one parser, one set of rules, so `10.0.0.0/8`
    /// means the same thing in both places. A bare address is a range of one.
    ///
    /// An empty list is allowed and means "no rule can match, so `default` decides everything";
    /// `check` reports it as such rather than as an active policy.
    #[serde(default)]
    pub rules: Vec<AccessRuleConfig>,
}

/// One line of [`AccessConfig::rules`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRuleConfig {
    /// What this rule does with a matching request.
    pub action: crate::access::Action,

    /// The address or CIDR range this rule matches, e.g. `"10.0.0.0/8"` or `"127.0.0.1"`.
    pub range: String,
}

/// Which peers may assert a client address, and through which headers.
///
/// The defect this answers is invisible: behind nginx every request arrives from nginx, so the
/// access log records the proxy and anything keyed on the address — a rate limiter, an IP
/// allow-list — keys on the proxy rather than the client. Both look like correct behaviour until
/// two clients have to be told apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfig {
    /// Networks whose forwarded headers are believed, e.g. `["127.0.0.1", "10.0.0.0/8"]`.
    ///
    /// **An empty list means the feature is off, and an absent `[server.proxy]` is the same thing.**
    /// A bare address is a network of one, which is how a single local proxy is named. Every entry
    /// is parsed at load time: a range that does not parse is a startup failure rather than a
    /// silently dropped entry, because a trust list is one of the few settings where a typo is a
    /// security decision and a shortened list is not visible afterwards.
    ///
    /// The names are RoadRunner's, and deliberately so: `http.trusted_subnets` is what an operator
    /// migrating from RoadRunner — or an nginx config they are copying from — already has in mind.
    #[serde(default)]
    pub trusted_subnets: Vec<String>,

    /// The headers to consult, in order, when the peer is trusted.
    ///
    /// **The order is the security-relevant part**, not a preference: the first header that yields
    /// a parsable address wins. Defaults to `X-Forwarded-For` only; other headers such as
    /// `Forwarded` or `X-Real-Ip` are read only when named here, because a proxy that does not
    /// overwrite them lets the client set them. `X-Forwarded-For` is walked right to left, skipping
    /// `trusted_subnets`, so a client-supplied prefix is not believed.
    ///
    /// A name that is blank or repeated is dropped rather than refused, and any name other than the
    /// two structured headers is read as a single address, which is what makes a CDN's own header
    /// usable without a code change.
    #[serde(default)]
    pub trusted_headers: Vec<String>,

    /// Whether the address headers are **appended to** or **replaced** on the way to a backend.
    ///
    /// `"append"` (the default) keeps whatever the client sent and adds this server's own address
    /// after it, so the true client is the *last* element. That is the rule a correct origin
    /// follows — walk right to left, skip the hops you know, take the first you do not — and it is
    /// the safe default because it never destroys information.
    ///
    /// The cost of the default is that it only works if the origin knows the rule. An origin that
    /// reads the *first* element — which is what an application does when it has no
    /// trusted-proxy setting at all, Umami's `X-Forwarded-For` handling and PHP's
    /// `$_SERVER['HTTP_X_FORWARDED_FOR'][0]` being two — reads the client's own claim, so a client
    /// that sends `X-Forwarded-For: 1.2.3.4` is believed. `"replace"` is the answer for that
    /// deployment: the client's value is discarded and only the resolved address is written, so
    /// first-element and last-element readers agree because there is one element.
    ///
    /// # What `"replace"` discards, exactly
    ///
    /// Every header this table would *read* — `trusted_headers`, plus the family's standard names
    /// (`X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `Forwarded`) — not only
    /// `X-Forwarded-For`. Leaving `X-Forwarded-Proto` or a CDN's `Cf-Connecting-Ip` in place would
    /// leave the client able to assert an address through the header an origin happens to prefer,
    /// which is the same defect one name over.
    ///
    /// # It is not a substitute for trusting the right things
    ///
    /// Replacing makes an origin that reads left-most correct. It does **not** make a header this
    /// server never resolved safe, and it says nothing about an origin that prefers a name this
    /// table does not resolve at all. Where those are a problem, name them in the backend's
    /// `strip_headers`.
    #[serde(default)]
    pub forwarded_for: ForwardedFor,
}

/// Whether the address headers are appended to or replaced. See [`ProxyConfig::forwarded_for`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardedFor {
    /// Keep the client's value and add ours after it. The safe default.
    #[default]
    Append,
    /// Discard the client's value and write only the resolved address.
    Replace,
}

impl ForwardedFor {
    /// The mode, as `volucer check` prints it.
    pub fn describe(self) -> &'static str {
        match self {
            ForwardedFor::Append => "append (the client's value is kept, ours follows)",
            ForwardedFor::Replace => "replace (only the resolved address is written)",
        }
    }

    /// Whether a client-supplied address header survives this mode.
    pub fn keeps_the_clients_value(self) -> bool {
        matches!(self, ForwardedFor::Append)
    }
}

/// The header names an address chain arrives in, and the ones [`ForwardedFor::Replace`] discards.
///
/// One list for both front-ends and for every backend kind, because it is one statement: these are
/// the names by which a client can try to say where it came from. A name that only the HTTP path
/// dropped would leave a `worker` deployment asserting an address the `upstream` next to it does
/// not, which is the divergence this whole phase exists to remove.
///
/// `X-Forwarded-Host` and `-Proto` are here even though they name no address: `"replace"` means the
/// client's *claim about the hop* is discarded, and a client that could keep claiming `proto=https`
/// while its address was normalised would only have moved the problem one header sideways.
pub const ADDRESS_HEADERS: &[&str] = &[
    "Forwarded",
    "X-Forwarded-For",
    "X-Forwarded-Host",
    "X-Forwarded-Proto",
];

/// The access log's destination and shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessLogConfig {
    /// Where records are appended. Created if it does not exist.
    ///
    /// A relative path resolves against **the directory holding the config file**, the same rule
    /// `[server.tls]`'s `certificate` follows and for the same reason: a log beside `volucer.toml`
    /// is the case an operator means, and resolving it against wherever the process happened to
    /// start is a footgun. `volucer check` prints the path it resolved.
    pub path: PathBuf,

    /// `"combined"` (nginx's shape plus two timings, the default), `"json"` or `"custom"`.
    ///
    /// Parsed strictly rather than defaulted on a typo: quietly choosing a format the operator did
    /// not ask for produces a log their queries do not match, which is worse than refusing to
    /// start.
    #[serde(default)]
    pub format: AccessLogFormat,

    /// The template for `format = "custom"`: nginx-style `$variable` tokens and literal text.
    ///
    /// Required only with `format = "custom"` and refused with the other formats. `$$` writes a
    /// literal `$`; unknown variables are refused at `check` with the list of known names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,

    /// The header an inbound request id is adopted from, and echoed back on.
    ///
    /// Defaults to `X-Request-Id`, and **adopting is the default** because "one id across the
    /// tiers" is the feature: a request id that changes at every hop cannot correlate a client's
    /// log with ours. Set it to the empty string to always mint a fresh one, which is what nginx
    /// does — `$request_id` is always its own. The value is validated as an identifier, and a
    /// client's malformed one is replaced rather than refused; see `volucer-observe`.
    #[serde(default = "default_request_id_header")]
    pub request_id_header: String,

    /// How many records the background writer may hold before it starts dropping them.
    ///
    /// **Absent means synchronous**, which is the existing promise: every record is written and
    /// flushed before the request that produced it finishes, so the log is on disk the moment the
    /// request completes and a crash loses nothing that was logged. That per-record flush is one
    /// syscall under one process-wide lock, which is the right trade for an audit log and the
    /// wrong one for a firehose feeding a time database.
    ///
    /// Setting a positive capacity enables batched writes: records are queued without blocking the
    /// request path and a background thread writes and flushes them in batches. When the queue is
    /// full a record is dropped and counted rather than stalling a request. The trade is explicit —
    /// at most one unwritten batch can be lost on a crash, and `SIGHUP` (rotation) and shutdown
    /// flush what is queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_capacity: Option<usize>,
}

/// A site's own access log: a table replacing `[server.access_log]` as a whole, or `false` to
/// disable logging for that site.
pub type AccessLogSetting = TableOrOff<AccessLogConfig>;

/// The header a request id is adopted from, unless a deployment says otherwise.
fn default_request_id_header() -> String {
    "X-Request-Id".to_string()
}

/// How an access-log record is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AccessLogFormat {
    /// nginx's `combined` shape, with the request and origin timings appended.
    #[default]
    #[serde(rename = "combined")]
    Combined,
    /// One JSON object per line.
    #[serde(rename = "json")]
    Json,
    /// An operator template of literal text and `$variable` tokens, in `template`.
    #[serde(rename = "custom")]
    Custom,
}

/// The variables a custom access-log template may name, in documentation order.
pub const ACCESS_LOG_TEMPLATE_VARIABLES: [&str; 16] = [
    "$remote_addr",
    "$remote_user",
    "$time_local",
    "$request",
    "$request_method",
    "$request_uri",
    "$host",
    "$status",
    "$body_bytes_sent",
    "$http_referer",
    "$http_user_agent",
    "$request_id",
    "$request_time",
    "$origin_response_time",
    "$trace_id",
    "$span_id",
];

/// Validate an access-log table, wherever it was written.
impl AccessLogConfig {
    pub fn validate(&self, where_: &str) -> std::result::Result<(), String> {
        if !self.request_id_header.is_empty()
            && !super::rules::is_header_name(&self.request_id_header)
        {
            return Err(format!(
                "{where_}.request_id_header {:?} is not a valid header name; leave it empty to always generate a request id instead of adopting one",
                self.request_id_header
            ));
        }
        if self.path.as_os_str().is_empty() {
            return Err(format!(
                "{where_} has an empty `path`, so there is no destination; write a file path, or \"-\" for the process's stdout"
            ));
        }
        if self.queue_capacity == Some(0) {
            return Err(format!(
                "{where_}.queue_capacity is 0, so no record could ever be queued; leave the key \
                 out for synchronous writes, or give the number of records the writer may hold"
            ));
        }
        match (self.format, self.template.as_deref()) {
            (AccessLogFormat::Custom, None) => {
                return Err(format!(
                    "{where_}.format is \"custom\" but `template` is missing; give the template of literal text and $variables"
                ));
            }
            (AccessLogFormat::Custom, Some(template)) => {
                validate_access_log_template(template)
                    .map_err(|reason| format!("{where_}.template {reason}"))?;
            }
            (format, Some(_)) => {
                let name = match format {
                    AccessLogFormat::Combined => "combined",
                    AccessLogFormat::Json => "json",
                    AccessLogFormat::Custom => unreachable!(),
                };
                return Err(format!(
                    "{where_}.template is set but format is {name:?}; `template` is only used with format = \"custom\""
                ));
            }
            (_, None) => {}
        }
        Ok(())
    }
}

/// Validate a custom access-log template: balanced `$$` escapes and known `$variables`.
///
/// Mirrors `volucer_observe::access_log::CompiledTemplate::parse`, which compiles the same grammar
/// at runtime; the core crate is a leaf and cannot depend on `volucer-observe`, so the variable
/// list is stated in both and pinned by tests.
pub(crate) fn validate_access_log_template(template: &str) -> std::result::Result<(), String> {
    if template.is_empty() {
        return Err("is empty; give at least one variable or literal character".to_string());
    }
    let unknown = |name: &str| {
        format!(
            "names unknown variable ${name}; known variables are {}",
            ACCESS_LOG_TEMPLATE_VARIABLES.join(", ")
        )
    };
    let mut chars = template.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '$' {
            continue;
        }
        match chars.next() {
            Some('$') => {}
            Some(next) if next.is_ascii_alphanumeric() || next == '_' => {
                let mut name = String::new();
                name.push(next);
                while let Some(&following) = chars.peek() {
                    if following.is_ascii_alphanumeric() || following == '_' {
                        name.push(following);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let variable = format!("${name}");
                if !ACCESS_LOG_TEMPLATE_VARIABLES.contains(&variable.as_str()) {
                    return Err(unknown(&name));
                }
            }
            Some(other) => {
                return Err(format!(
                    "has `$` followed by {other:?}, which is not a variable; write `$$` for a literal dollar sign"
                ));
            }
            None => {
                return Err(
                    "ends with a bare `$`; write `$$` for a literal dollar sign".to_string()
                );
            }
        }
    }
    Ok(())
}

impl Switchable for AccessLogConfig {
    const KEY: &'static str = "access_log";
    const INSTEAD_OF_TRUE: &'static str = "write a table naming the log `path` and format";
}

/// The front controller used when neither the config nor the command line says.
pub const DEFAULT_FRONT_CONTROLLER: &str = "index.php";

/// The largest request body a backend will be handed, when configuration says nothing.
///
/// One key in an error-page table.
///
/// Three spellings, and the order they are consulted in is the whole rule: an **exact** code, then
/// the **class** it falls in (`"4xx"`, `"5xx"`), then `"default"`. A class exists because the pages
/// an operator writes are usually one shape per family, and writing five near-identical entries to
/// say "every client error looks like this" is how a table drifts out of date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageKey {
    /// One status, e.g. `"404"`.
    Exact(u16),
    /// A family, e.g. `"4xx"`.
    Class(u8),
    /// Every error status with no better answer.
    Default,
}

impl PageKey {
    /// The key a written string names, or a message saying why it names none.
    ///
    /// Case-insensitive in the class and `default` spellings so `"4XX"` is the same key as `"4xx"`,
    /// which matters because a TOML key is written by hand and neither spelling looks wrong.
    pub fn parse(key: &str) -> std::result::Result<Self, String> {
        let trimmed = key.trim();
        if trimmed.eq_ignore_ascii_case("default") {
            return Ok(PageKey::Default);
        }
        // `4xx`, `5xx`: one digit that is an error class, then the wildcard suffix.
        if let Some(class) = trimmed
            .strip_suffix("xx")
            .or_else(|| trimmed.strip_suffix("XX"))
            .or_else(|| trimmed.strip_suffix("Xx"))
            .or_else(|| trimmed.strip_suffix("xX"))
        {
            let parsed = class
                .parse::<u8>()
                .ok()
                .filter(|class| (4..=5).contains(class));
            return match (parsed, trimmed.len()) {
                (Some(class), 3) => Ok(PageKey::Class(class)),
                (Some(_), _) => Err(format!(
                    "{key:?} is a class of more than one digit; write \"4xx\" or \"5xx\""
                )),
                (None, _) => Err(format!(
                    "{key:?} is not an error class; only \"4xx\" and \"5xx\" name a family of error \
                     statuses"
                )),
            };
        }
        match trimmed.parse::<u16>() {
            // A 2xx or 3xx page would be a page nothing could ever reach, and accepting one is how
            // an operator concludes the feature does not work rather than that the code is wrong.
            Ok(status) if (400..=599).contains(&status) => Ok(PageKey::Exact(status)),
            Ok(status) => Err(format!(
                "{key:?} names {status}, which is not an error status; only 400 to 599 are ever \
                 generated as an error"
            )),
            Err(_) => Err(format!(
                "{key:?} is not a status code; write it quoted, e.g. \"502\" = \"pages/502.html\", \
                 or a class such as \"4xx\""
            )),
        }
    }

    /// The key as it is written in configuration, for `check` and for diagnostics.
    #[must_use]
    pub fn as_str(self) -> String {
        match self {
            PageKey::Exact(status) => status.to_string(),
            PageKey::Class(class) => format!("{class}xx"),
            PageKey::Default => "default".to_string(),
        }
    }
}

/// The bodies this server sends for an error status, by key.
///
/// A newtype over a `BTreeMap<String, PathBuf>` rather than a bare map, so the three rules that make
/// a page safe — the key names an error, the path is resolved against the configuration's directory,
/// and the lookup order is exact-then-class-then-default — live with the type rather than at each
/// lookup.
///
/// # Inheritance
///
/// A site's table is an *overlay*, not a replacement: it states the keys it changes and inherits
/// every other key from `[server.error_pages]`. Merging happens on keys, before the wildcard
/// expansion, so a server `"404"` still wins over a site that only broadened with `"4xx"` — the more
/// specific answer an operator would predict from the two files they wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorPages {
    /// The page per key, e.g. `"502" = "pages/502.html"` or `"4xx" = "pages/not-found.html"`.
    ///
    /// A TOML key must be a string, so the codes are written as strings: `"502" = "…"`. Parsed
    /// strictly, because `[server.error_pages.502]` is not a table and a file that wrote a table
    /// would otherwise be read as no pages at all.
    ///
    /// Every key that names an error is stored in the **canonical** spelling [`PageKey::as_str`]
    /// produces, which is what makes the hand-written spellings [`PageKey::parse`] accepts —
    /// `"4XX"`, `"DEFAULT"`, `" 404 "` — pages that are actually served rather than keys that
    /// validate and then never match. See [`canonicalize_keys`].
    pages: std::collections::BTreeMap<String, PathBuf>,
}

/// Deserialised through the canonical spelling, so a key that validates is a key that is found.
///
/// Written by hand rather than derived because the normalisation has to happen *between* the TOML
/// and the map: a `#[serde(transparent)]` newtype would keep whatever spelling the operator typed,
/// and [`ErrorPages::page`] probes for the canonical one.
impl<'de> Deserialize<'de> for ErrorPages {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let pages = std::collections::BTreeMap::<String, PathBuf>::deserialize(deserializer)?;
        Ok(ErrorPages {
            pages: canonicalize_keys(pages),
        })
    }
}

impl Serialize for ErrorPages {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.pages.serialize(serializer)
    }
}

/// Every key that names an error rewritten to the spelling the lookup uses.
///
/// [`PageKey::parse`] deliberately accepts `"4XX"`, `"DEFAULT"` and `" 404 "` — a hand-written key
/// whose only mistake is case or spacing still names one unambiguous page — but [`ErrorPages::page`]
/// is a map probe for the *canonical* spelling. Rewriting on the way in is what keeps those two
/// halves agreeing; without it an accepted spelling validates and then silently serves nothing.
///
/// A key that names no error is left **exactly as written**, so [`ErrorPages::validate`] can quote
/// the operator's own string back to them rather than a normalised one they never typed.
fn canonicalize_keys(
    pages: std::collections::BTreeMap<String, PathBuf>,
) -> std::collections::BTreeMap<String, PathBuf> {
    pages
        .into_iter()
        .map(|(key, page)| match PageKey::parse(&key) {
            Ok(parsed) => (parsed.as_str(), page),
            Err(_) => (key, page),
        })
        .collect()
}

impl ErrorPages {
    /// The page for a status, following exact → class → default.
    ///
    /// `resolve` is applied here rather than at load time because the path is relative to the
    /// configuration's directory, which only the caller knows — the same rule every other path in
    /// the file follows.
    #[must_use]
    pub fn page(&self, status: u16) -> Option<&Path> {
        let class = (status / 100) as u8;
        for key in [
            PageKey::Exact(status),
            PageKey::Class(class),
            PageKey::Default,
        ] {
            if let Some(page) = self.pages.get(&key.as_str()) {
                return Some(page.as_path());
            }
        }
        None
    }

    /// Every key the table states, in the order a report reads best: exact codes first, then classes,
    /// then `default`.
    #[must_use]
    pub fn keys(&self) -> Vec<PageKey> {
        let mut parsed: Vec<PageKey> = self
            .pages
            .keys()
            .filter_map(|key| PageKey::parse(key).ok())
            .collect();
        parsed.sort();
        parsed
    }

    /// The exact status codes the table names, for the diagnostics that print a code per line.
    #[must_use]
    pub fn codes(&self) -> Vec<u16> {
        self.keys()
            .into_iter()
            .filter_map(|key| match key {
                PageKey::Exact(status) => Some(status),
                _ => None,
            })
            .collect()
    }

    /// Whether the table is empty, which is the case an operator did not configure it at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// This table with another's keys laid over it, per key.
    ///
    /// The shape every per-site setting in this file follows (`static_files`, `compression`,
    /// `hsts`): a site states what it changes, and a key it does not name keeps the deployment's.
    #[must_use]
    pub fn overlaid_with(&self, overrides: &ErrorPageOverrides) -> ErrorPages {
        let mut merged = self.clone();
        for (key, page) in &overrides.pages {
            merged.pages.insert(key.clone(), page.clone());
        }
        merged
    }

    /// Refuse a key that does not name an error, naming the table the key was written in.
    pub fn validate(&self, where_: &str) -> std::result::Result<(), String> {
        for key in self.pages.keys() {
            PageKey::parse(key).map_err(|reason| format!("{where_} has the key {reason}"))?;
            if self.pages[key].as_os_str().is_empty() {
                return Err(format!(
                    "{where_} names an empty path for {key:?}; give a file, or remove the key"
                ));
            }
        }
        Ok(())
    }

    /// This table with every key expanded to the statuses it answers, and each path resolved.
    ///
    /// The request path's shape: one `BTreeMap<u16, _>` lookup with no wildcard arithmetic, which is
    /// what lets `Reloaded` answer "which page" without re-deriving a class or a default per
    /// request. Expanding walks 400–599, and only when something was configured at all.
    ///
    /// `base` is the directory a relative page resolves against — the configuration file's, the same
    /// rule every other path in the file follows.
    #[must_use]
    pub fn expanded(&self, base: &Path) -> std::collections::BTreeMap<u16, PathBuf> {
        if self.pages.is_empty() {
            return std::collections::BTreeMap::new();
        }
        let mut resolved = std::collections::BTreeMap::new();
        for status in 400..=599u16 {
            if let Some(page) = self.page(status) {
                resolved.insert(status, base.join(page));
            }
        }
        resolved
    }
}

/// A site's overrides for `[server.error_pages]`.
///
/// The same keys as the deployment's table, merged per key rather than replacing it — see
/// [`ErrorPages::overlaid_with`]. Absent inherits the whole table, so the ordinary one-site
/// deployment never writes this at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorPageOverrides {
    /// Canonicalised on the way in, for the reason [`ErrorPages`]'s map is: a site writing `"4XX"`
    /// has to land on the key its own overlay merge and the request-path lookup probe for.
    pages: std::collections::BTreeMap<String, PathBuf>,
}

impl<'de> Deserialize<'de> for ErrorPageOverrides {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let pages = std::collections::BTreeMap::<String, PathBuf>::deserialize(deserializer)?;
        Ok(ErrorPageOverrides {
            pages: canonicalize_keys(pages),
        })
    }
}

impl Serialize for ErrorPageOverrides {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.pages.serialize(serializer)
    }
}

impl ErrorPageOverrides {
    /// This table laid over the deployment's.
    #[must_use]
    pub fn apply(&self, base: &ErrorPages) -> ErrorPages {
        base.overlaid_with(self)
    }

    /// Refuse a key that does not name an error, naming the site it was written in.
    pub fn validate(&self, where_: &str) -> std::result::Result<(), String> {
        ErrorPages {
            pages: self.pages.clone(),
        }
        .validate(where_)
    }
}

/// The `Content-Type` a configured error page's own extension implies.
///
/// A page is chosen by *status*, not by media type, so the extension is the only signal there is —
/// and it is a better one than a second configuration key would be, because the file an operator
/// wrote already says what it is. An extension with no entry keeps the HTML default, which is what
/// every page written before this was typed by extension got.
///
/// Shared by both front ends: the HTTP path and nginx's `Status:` line must not type the same page
/// differently, and a second table would drift.
#[must_use]
pub fn error_page_content_type(page: &std::path::Path) -> &'static str {
    match page
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        // A page with no extension — `pages/404` rather than `pages/404.html` — keeps the HTML
        // default, so nothing that worked before this existed changes meaning.
        _ => "text/html; charset=utf-8",
    }
}

/// The value `HttpLimits::default()` used before [`ServerConfig::max_body_bytes`] existed, kept
/// deliberately: an unconfigured deployment must not change behaviour because the key was added.
pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// The response size past which a backend's answer is relayed rather than buffered.
///
/// One mebibyte, and the figure is a boundary rather than a measurement. Every HTML response a
/// request-scoped application produces is far below it — a 1 MiB page is 200,000 words — so an
/// ordinary deployment never takes the streaming path and therefore keeps compression and a declared
/// length for every answer it does produce. Files and generated exports are far above it, and they are
/// exactly the responses that cannot afford to be buffered twice.
///
/// It is *one* number for both front-ends, so `[server.http]` and a deployment behind nginx cannot
/// disagree about when a response stops being buffered.
pub const DEFAULT_STREAM_THRESHOLD_BYTES: usize = 1024 * 1024;

/// How long a stop may spend finishing in-flight requests, when configuration says nothing.
///
/// Thirty seconds, which is the value `docker stop` sends and `systemd`'s
/// `DefaultTimeoutStopSec` allows. That coincidence is the point: an operator who has changed
/// neither gets a drain that completes before the supervisor escalates to `SIGKILL`, so the default
/// cannot cause the truncation the setting exists to prevent.
pub const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 30_000;

/// How many concurrent client connections the HTTP front-end accepts, when configuration says
/// nothing.
///
/// The value the `--max-connections` flag has always defaulted to, so promoting the limit into
/// `[server]` changes nothing for a deployment that does not write the key.
pub const DEFAULT_MAX_CONNECTIONS: usize = 512;

/// How long a client may take to send a request head, when configuration says nothing.
///
/// The fifteen seconds `volucer-http` hard-coded as `KEEPALIVE_TIMEOUT` before this key existed, so
/// an unconfigured deployment keeps the timeout it had.
pub const DEFAULT_HEADER_READ_TIMEOUT_MS: u64 = 15_000;

/// How long an idle HTTP/2 connection waits before the server pings it, when configuration says
/// nothing.
pub const DEFAULT_HTTP2_KEEPALIVE_INTERVAL_MS: u64 = 60_000;

/// How long an HTTP/2 keep-alive ping may go unanswered, when configuration says nothing.
///
/// `hyper`'s own default for `keep_alive_timeout`, so the key changes nothing unless written.
pub const DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_MS: u64 = 20_000;

/// The longest gap between request-body chunks, when configuration says nothing.
pub const DEFAULT_BODY_READ_TIMEOUT_MS: u64 = 30_000;

/// How long a client write may make no progress, when configuration says nothing.
pub const DEFAULT_SEND_TIMEOUT_MS: u64 = 30_000;

/// ALPN protocol names this server understands.
///
/// Checked by name rather than passed through, because an unknown identifier is accepted by
/// rustls and then never selected by anyone: the listener would look configured and answer
/// only whatever a client happened to offer. `h2` and `http/1.1` are the two it can actually
/// serve.
pub const KNOWN_ALPN: [&str; 2] = ["h2", "http/1.1"];

impl ServerConfig {
    /// The environment one started process receives: this server's baseline, overlaid by the
    /// process's own table.
    ///
    /// One function rather than a merge at each spawn site, because there are four of them —
    /// a worker pool, a consumer pool, `php-cgi` and a supervised origin — and a merge written
    /// four times is a merge that will be right in three of them. The precedence is the one
    /// [`ServerConfig::env`] documents: the process's own value wins.
    #[must_use]
    pub fn env_for(&self, own: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut merged = self.env.clone();
        merged.extend(own.clone());
        merged
    }

    /// The effective front controller, or `None` for "serve only real files".
    ///
    /// The command line wins over this file, because a flag is the more specific
    /// statement, and an empty value on either side means "no front controller".
    pub fn resolve_front_controller(&self, from_command_line: Option<&str>) -> Option<String> {
        let value = from_command_line
            .or(self.front_controller.as_deref())
            .unwrap_or(DEFAULT_FRONT_CONTROLLER);
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }

    /// The static layer's settings, with any bare boolean resolved.
    ///
    /// The layer is **on** unless a deployment says otherwise, so an absent key resolves to
    /// `enabled = true`. Only a path that names a real, non-script file changes behaviour:
    /// a front-controller application answers every unmatched path exactly as it did when the
    /// default was off.
    pub fn statics(&self) -> StaticConfig {
        self.static_files.applied_to(&StaticConfig {
            enabled: true,
            ..StaticConfig::default()
        })
    }

    /// The script extensions in effect, with the default resolved.
    ///
    /// Unset means [`crate::script::DEFAULT_SCRIPT_EXTENSIONS`], which is what every release
    /// before this key accepted. [`Config::validate`] refuses a list this cannot parse — an empty
    /// one, or an entry naming a path — so falling back to the default here is only the shape a
    /// caller sees if it skipped validation, never a configuration being silently reinterpreted.
    /// The server's compression settings, defaulted when absent.
    ///
    /// A key that is unset means "off", not "on with defaults": the difference is the whole
    /// decision, so it is made here once rather than at each reader.
    pub fn compression(&self) -> CompressionSetting {
        self.compression.clone().unwrap_or_default()
    }

    pub fn script_extensions(&self) -> crate::script::ScriptExtensions {
        self.script_extensions
            .as_deref()
            .and_then(|list| {
                crate::script::ScriptExtensions::from_config(list, "server.script_extensions").ok()
            })
            .unwrap_or_default()
    }

    /// The largest body either front-end will accept, with the default resolved.
    ///
    /// Reads through to the one constant rather than repeating it, so the HTTP and FastCGI
    /// front-ends cannot disagree about the answer — the defect this key was added to fix was
    /// that only one of them had an answer at all.
    pub fn max_body_bytes(&self) -> usize {
        self.max_body
            .map_or(DEFAULT_MAX_BODY_BYTES, ByteSize::as_usize)
    }

    /// The response size past which a backend's answer is relayed instead of buffered.
    ///
    /// Reads through to [`DEFAULT_STREAM_THRESHOLD_BYTES`] so the two front-ends cannot disagree
    /// about the threshold — the same rule [`Self::max_body_bytes`] and
    /// [`Self::shutdown_timeout`] follow, and for the same reason.
    pub fn stream_threshold_bytes(&self) -> usize {
        self.stream_threshold
            .map_or(DEFAULT_STREAM_THRESHOLD_BYTES, ByteSize::as_usize)
    }

    /// How long a stop may spend draining in-flight requests.
    ///
    /// Reads through to [`DEFAULT_SHUTDOWN_TIMEOUT_MS`], so the HTTP and FastCGI front-ends cannot
    /// disagree — the same rule [`Self::max_body_bytes`] follows, and for the same reason.
    pub fn shutdown_timeout(&self) -> std::time::Duration {
        self.shutdown_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_SHUTDOWN_TIMEOUT_MS),
            TimeSpan::as_duration,
        )
    }

    /// How many concurrent client connections to accept, with the default resolved.
    ///
    /// `0` reads through as `0`, which the front-end treats as no ceiling. Resolving the default
    /// here rather than at the flag is what lets the file be the only source: a flag carrying a
    /// `default_value` is indistinguishable from one an operator typed.
    pub fn max_connections(&self) -> usize {
        self.max_connections.unwrap_or(DEFAULT_MAX_CONNECTIONS)
    }

    /// Maximum concurrent connections per client IP, with the default resolved.
    ///
    /// `0` means no per-IP check, which is the default.
    pub fn max_connections_per_ip(&self) -> usize {
        self.max_connections_per_ip.unwrap_or(0)
    }

    /// How long a client may take to send a request head.
    ///
    /// Reads through to [`DEFAULT_HEADER_READ_TIMEOUT_MS`], the value that was hard-coded before
    /// the key existed.
    pub fn header_read_timeout(&self) -> std::time::Duration {
        self.header_read_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_HEADER_READ_TIMEOUT_MS),
            TimeSpan::as_duration,
        )
    }

    /// How long an idle HTTP/2 connection waits before this server pings it.
    ///
    /// A zero value is returned as zero, which means "do not ping" — `0` is how the configuration
    /// turns the keep-alive pings off.
    pub fn http2_keepalive_interval(&self) -> std::time::Duration {
        self.http2_keepalive_interval.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_HTTP2_KEEPALIVE_INTERVAL_MS),
            TimeSpan::as_duration,
        )
    }

    /// How long an unanswered HTTP/2 keep-alive ping is waited for.
    pub fn http2_keepalive_timeout(&self) -> std::time::Duration {
        self.http2_keepalive_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_MS),
            TimeSpan::as_duration,
        )
    }

    /// The longest gap allowed between request-body chunks.
    pub fn body_read_timeout(&self) -> std::time::Duration {
        self.body_read_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_BODY_READ_TIMEOUT_MS),
            TimeSpan::as_duration,
        )
    }

    /// How long a write to a client may make no progress.
    pub fn send_timeout(&self) -> std::time::Duration {
        self.send_timeout.map_or_else(
            || std::time::Duration::from_millis(DEFAULT_SEND_TIMEOUT_MS),
            TimeSpan::as_duration,
        )
    }

    /// Worker threads for the HTTP runtime, as the deployment wrote it.
    ///
    /// `None` when absent. [`Self::threads_for`] is the resolved answer; this accessor is what
    /// `volucer check` uses to say whether the number was written or defaulted.
    ///
    /// `Some(0)` is unrepresentable on purpose: [`Config::validate`] refuses it, so a caller that
    /// gets a `Some(n)` can assume `n >= 1` and hand it to `worker_threads` without a second check.
    pub fn threads(&self) -> Option<usize> {
        self.threads
    }

    /// Worker threads for the HTTP runtime, with the default resolved.
    ///
    /// **An absent `[server] threads` becomes half the cores, rounded up.** Tokio's own default is
    /// one thread per core, and a Volucer process is never only a runtime: it also runs backend
    /// processes (`worker`, `attach`, `spawn_cgi`, `external`, `upstream`) or embedded interpreter
    /// lanes on the same cores. Oversubscribing them costs scheduler delay, not work: per-request
    /// CPU is constant at every thread count measured while the time each request spends *waiting
    /// for a CPU* doubles, so throughput tracks how many cores the process keeps busy.
    ///
    /// **The rule is half the cores, and it is a plateau rather than a point.** Measured on a
    /// 12-core host with an `attach` backend at 12 workers on the sibling-VM rig (remote `wrk`,
    /// rotated rounds, `/echo`):
    ///
    /// | threads | w=12 | w=16 | w=24 |
    /// |---:|---:|---:|---:|
    /// | 4 | **73.7k** | 78.0k | 75.4k |
    /// | 6 (`cores / 2`) | 71.2k | **84.7k** | **91.6k** |
    /// | 8 | 65.8k | 77.1k | 86.1k |
    /// | 12 (tokio default) | 58.0k | 67.8k | 78.0k |
    ///
    /// and at 32/48/64 workers, `threads = 6` was best or within noise of it at both c=128 and
    /// c=256 (w=64: 90.1k against the default's 88.6k; w=48: 89.4k against 85.5k; w=32: 89.2k
    /// against 82.2k). At 2 threads this backend collapses (~45k), so the floor matters: the rule is
    /// a midpoint on a plateau from about 4 to 8 on 12 cores, not a fitted formula.
    ///
    /// For `embedded_language` the same rule was measured first, with lanes on the same host:
    /// p99 2.06 ms at twelve threads against 1.44 ms at six, and 154k rps against 165k. A second,
    /// 6-core machine confirmed it: 118k rps at 3 threads against 112k at 6, with p99 rising
    /// monotonically with thread count on both. Subtracting lanes or processes one for one was
    /// measured and is wrong at both ends — it starves the front-end.
    ///
    /// **Precedence.** A written `threads` is used as written and is never adjusted. With no
    /// key, `TOKIO_WORKER_THREADS` is still honoured: returning `None` hands the decision back to
    /// tokio, which reads that variable (and panics on an unusable value, as it always has). Only
    /// when neither is set does this return the half-cores default.
    ///
    /// # What is still extrapolated
    ///
    /// Two machines establish 6 and 12 cores and nothing above 16. On a very large host the rule
    /// predicts a number — 32 on 64 cores — that no measurement covers; a deployment that large
    /// should set `threads` explicitly, which is what the key is for.
    #[must_use]
    pub fn threads_for(&self) -> Option<usize> {
        if let Some(explicit) = self.threads {
            return Some(explicit);
        }
        if std::env::var_os("TOKIO_WORKER_THREADS").is_some() {
            // Let tokio read the variable itself: it parses and validates it, and this keeps the
            // established way of sizing the runtime working when the key is absent.
            return None;
        }
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        // Ceiling, so an odd core count leaves the front-end the larger half rather than
        // rounding a one-thread runtime into existence on a two-core host.
        Some(cores.div_ceil(2).max(1))
    }

    /// Whether a plaintext listener exists to redirect *from*.
    ///
    /// Two shapes have one: `http` + `https`, and TLS on `http` with `plain = true`. With
    /// TLS on `http` alone, that socket never answers cleartext, so `redirect_to_https` has
    /// nothing to act on.
    pub fn has_plaintext_listener(&self) -> bool {
        let Some(tls) = &self.tls else {
            return false;
        };
        if self.https.is_some() {
            return self.http.is_some();
        }
        tls.plain
    }

    /// The client-address policy this deployment asks for, or the reason it is not usable.
    ///
    /// Returns a policy that is **off** when there is no `[server.proxy]` table or no
    /// `trusted_subnets`, which is the same answer either way: no header is consulted and every
    /// request resolves to its own peer.
    ///
    /// An error means a range did not parse, and it names the offending entry. That is the one
    /// setting here where the failure has a direction: a dropped range is a proxy whose headers are
    /// suddenly disbelieved, so a rate limit keyed on the address throttles every user at once and
    /// the reason is not in the logs.
    pub fn client_ip(&self) -> std::result::Result<crate::clientip::ClientIpPolicy, String> {
        let Some(proxy) = &self.proxy else {
            return Ok(crate::clientip::ClientIpPolicy::off());
        };
        crate::clientip::ClientIpPolicy::new(&proxy.trusted_subnets, &proxy.trusted_headers)
            .map_err(|reason| format!("server.proxy.trusted_subnets: {reason}"))
    }

    /// Whether the address headers are appended to or replaced on their way to a backend.
    ///
    /// `Append` when there is no `[server.proxy]` table, which is the mode that changes nothing:
    /// a deployment that never mentioned the table keeps writing the client's value followed by
    /// its own.
    pub fn forwarded_for(&self) -> crate::config::ForwardedFor {
        self.proxy
            .as_ref()
            .map_or(crate::config::ForwardedFor::Append, |proxy| {
                proxy.forwarded_for
            })
    }

    /// The header names a client's own value must be dropped from before a backend sees it.
    ///
    /// `[server.proxy].forwarded_for = "replace"` contributes the standard four, and each backend
    /// contributes its own `strip_headers` — because the two answer different questions. `replace`
    /// is about the *address* this server resolved; `strip_headers` is about a name this server
    /// cannot resolve at all, such as a CDN's `CF-Connecting-IP`, which is correct behind that CDN
    /// and forged without one. Only the operator knows which they have.
    ///
    /// Returned as a set of names that are compared **case-insensitively**, which is what a header
    /// name is. The order is irrelevant: this is a removal list.
    pub fn stripped_headers(&self, backend: &BackendConfig) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if !self.forwarded_for().keeps_the_clients_value() {
            names.extend(
                crate::config::ADDRESS_HEADERS
                    .iter()
                    .map(|name| (*name).to_string()),
            );
        }
        names.extend(backend.strip_headers().iter().cloned());
        names
    }

    /// The rate-limit policy this deployment asks for, or the reason it is not usable.
    ///
    /// `Ok(None)` when there is no `[server.rate_limit]` table, which is the default and means no
    /// limiter is consulted at all — not a limiter configured to allow everything.
    ///
    /// **Built once and shared by both front-ends.** Two policies would give a client twice the
    /// configured allowance depending on which protocol received the request, which is the same
    /// one-front-end-only failure the shared site table exists to prevent.
    pub fn rate_limiter(
        &self,
    ) -> std::result::Result<Option<crate::ratelimit::RateLimitPolicy>, String> {
        let Some(limit) = &self.rate_limit else {
            return Ok(None);
        };
        limit.policy("server.rate_limit").map(Some)
    }

    /// The access policy this deployment asks for, or the reason it is not usable.
    ///
    /// `Ok(None)` when there is no `[server.access]` table, which is the default and means no list
    /// is consulted at all — not a list configured to allow everything. The caller skips the scan
    /// entirely in that case, which is what keeps an unconfigured deployment's request path free.
    ///
    /// The ranges are parsed here, once. A range that does not parse is an error rather than a rule
    /// that matches nobody: this is the one setting whose typo has a direction, and a dropped
    /// `deny` line is a range that is served.
    pub fn access_policy(
        &self,
    ) -> std::result::Result<Option<crate::access::AccessPolicy>, String> {
        let Some(access) = &self.access else {
            return Ok(None);
        };
        crate::access::AccessPolicy::new(
            access.rules.iter().map(|rule| (rule.action, &rule.range)),
            access.default,
        )
        .map(Some)
        .map_err(|reason| format!("server.access: {reason}"))
    }
}
