# Changelog

All notable changes to volucer are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.11.0-rc.2] - 2027-01-02

Second release candidate for 0.11.0: request, listener, jobs, KV and lock metrics cover every
backend and the prefork workers merge into the status scrape, the status listener gains a live
dashboard, and access logs can be batched on a bounded queue and exported over OTLP. Per-request
timeout timers are moved off the embedded and body-drain hot paths to recover 0.10.0-rc.8
throughput on the embedded arms.

### Added

- **Request metrics for every backend.** `volucer_backend_request_total{backend,status}` and
  `volucer_backend_request_duration_seconds{backend,status}` now cover every backend kind
  (`worker`, `attach`, `embedded`, `embedded_prefork`, `external`, `spawn_cgi`, `upstream`). The
  previously declared-but-unrecorded `rr_http_request_total`, `rr_http_request_duration_seconds`,
  `rr_http_requests_queue`, `rr_http_uptime_seconds` and `rr_http_no_free_workers_total` are now
  populated from worker pools.
- **Listener, TLS, HTTP/3 and WebSocket metrics.** `volucer_listener_*`, `volucer_listener_tls_*`,
  `volucer_http3_*` and `volucer_websocket_*` publish the counters that previously only appeared in
  the shutdown log, tagged with a closed `listener` label (`http`, `https`, `http3`, `fastcgi`).
- **Jobs metrics.** `volucer_jobs_queue_depth{pipeline}`, `volucer_jobs_in_flight{pipeline}` and
  `volucer_jobs_processed_total{outcome}` (acked/requeued/rejected).
- **KV and lock call metrics.** `volucer_kv_calls_total{storage,operation,outcome}` and
  `volucer_lock_calls_total{operation,outcome}` with outcomes `ok`, `contended`, `refused`,
  `unknown_state`; contention is reported separately from success.
- **Built-in live status page.** `[status.dashboard]` serves a self-contained HTML page on the
  `[status]` listener (default path `/`) that polls the metrics endpoint and shows each area in a
  two-column card grid: counter and gauge families with up to eight series get line charts on a
  fixed five-minute window that fills from right to left (rate for counters, value for gauges), with
  a dot on every sample, axes, a legend whose entries hide and show their series, hover/keyboard
  readout and a table view; families carrying a `backend` label are split per backend, open tables
  stay open across refreshes, and the header has a Pause/Resume button. Wider families stay tables
  with sparklines. No external assets or dependencies; requires `[status.metrics]` and inherits
  `[status.basic_auth]`.
- **Prefork metrics aggregation.** Under `kind = "embedded_prefork"`, workers record request and
  listener metrics and answer a `metrics` control request; the sidecar's `/metrics` (and dashboard)
  now sums the workers' exposition into its own, including worker-scope `volucer_cache_*` series.
  Counters are accumulated as per-worker deltas, so a replaced worker's restarted counters do not
  make the merged total drop.
- **OTLP metric push reads live state.** `[telemetry.metrics]` refreshes the registry before each
  snapshot, and the prefork sidecar and workers each push their own series with their own
  `service.instance.id`.
- **OTLP log export.** `[telemetry.logs]` exports request records as OTLP/JSON to `/v1/logs` with
  `sample_ratio` and `status_min` filters, a per-site `otlp_logs = false` opt-out, and `span_id`
  on the access-log record (JSON and `$span_id`), independent of the file access log.
- **Batched access log writes.** `[server.access_log] queue_capacity` (and the per-site form)
  moves record writes off the request path onto a background thread that coalesces lines into one
  write per batch; unset keeps the synchronous flush-per-record default, a full queue drops and
  counts, and flush, `SIGHUP` reopen and shutdown drain the queue first.

### Fixed

- `rr_http_embedded_refused_total` was re-added on every scrape; it is now set to the absolute total.
- `rr_http_embedded_*` (`lanes`, `lanes_live`, `refused_total`, `module_api`) are now declared in
  the registry, so an embedded backend's series actually render on a scrape instead of being
  refused as undeclared.
- The prefork sidecar now registers the cache metric families and job consumers, and holds the
  exposition merger lock across a worker scrape so out-of-order scrapes cannot double-count merged
  counters; histogram snapshots load buckets before the count, and the dashboard escapes `<` in
  the injected metrics path and prefix.
- Embedded pool timeouts no longer allocate a per-request timer: a pool watchdog fails a waiter
  that no lane answered within `request_timeout`, and the request-body drain creates its timeout
  only when the body is actually pending.

## [0.11.0-rc.1] - 2027-01-01

First release candidate for 0.11.0: embedded workers gain streamed request bodies and responses,
structured WebSocket events, WebSocket routes on `embedded_prefork` and on `embedded_language` in
worker mode, named shared interpreter modules and call-plane `services` on `embedded_language`;
workers answer gRPC calls with server-streaming replies. Proxying gains HTTP/2-only WebSocket
upstreams, OTLP metrics push export and a cache bypass reason metric. It also carries the fixes
from a security and lifecycle audit: WebSocket `Origin` checks, right-to-left `X-Forwarded-For`
resolution, canonical-path checks for static files and cache rules, restricted paths bypassing the
cache, bounded TLS handshakes, FastCGI retries only for idempotent methods, and serialised reloads.

### Added

- **Streamed request bodies and responses in the embedded worker ABI.** Two new capabilities,
  `VM_CAP_STREAM_REQUEST_BODY` and `VM_CAP_STREAM_RESPONSE`, let an embedded worker pull a request
  body in chunks through `vm_execute_streaming` and reply through streamed response callbacks
  (`open`/`write`/`finish`) instead of buffering the whole exchange; `body_streamed` and the
  client-declared content length are trailing fields written only to a module advertising the
  capability. An older module keeps loading and keeps the buffered path.
- **Named shared interpreter modules (`[modules.<name>]`).** An embedded module's engine-level
  settings — `path`, `config`/`config_file`, `expect_version`, `expect_module_api` — can be declared
  once and referenced by several backends with `module = "<name>"` (or written inline on one backend
  as before). One process still loads one engine, but multiple `embedded_language` backends can now
  share it, each with its own lanes, `mode`, `entrypoint`, timeout, services and `strip_headers`;
  this makes per-site `per_request`/`worker` mixing possible over one interpreter with no transport
  hop. `embedded_prefork` may use a named module too but remains a single backend. Inline engine keys
  beside a reference, unused modules, and two distinct engines are refused by name.
- **Structured WebSocket events in the embedded worker ABI.** The worker request now carries the
  event's connection id, kind and binary flag as trailing fields, advertised by a new
  `VM_CAP_WEBSOCKET_EVENT` capability so an older module keeps loading (the host writes only the
  legacy prefix to it, and a new module under an older host leaves the fields zero). The PHP
  shim's envelope exposes it as `$request->websocket()`, returning `event`, `connection` and
  `binary` or `null`; the `WEBSOCKET_*` server parameters remain.
- **WebSocket routes for `embedded_prefork` too.** Each forked worker serves its own endpoint
  with connection ids reserved per worker (`worker_index << 32`), and the sidecar fans
  `websocket.send`/`publish`/`close`/`join`/`leave`/`connections`/`channels` over per-worker
  control sockets, so `services = ["websocket"]` works over `[rpc]` across the fork. A rolling
  restart closes the connections held by the replaced worker.
- **WebSocket routes for `embedded_language` in `mode = "worker"`.** An embedded worker loop can
  now be the backend of a `[sites.<n>.websockets]` endpoint: events reach the interpreter as
  ordinary requests (payload body, `WEBSOCKET_*` server parameters) and the response body becomes
  the reply frame. `per_request` mode stays refused, and `services = ["websocket"]` reaches live
  connections over `[rpc]`.
- **HTTP/2-only upstream origins for WebSocket proxying.** A protocol switch now falls back to
  RFC 8441's extended `CONNECT` over HTTP/2 when a TLS origin refuses `http/1.1` in ALPN, and uses
  it directly for `protocol = "h2c"` origins. The client receives `101` for an HTTP/1.1 upgrade and
  `200` for an HTTP/2 extended `CONNECT`; the h1-preferred path is unchanged.
- **gRPC server-streaming replies from workers.** A worker answering a gRPC call with a streamed
  response (`STREAMED` head) now gets its chunks relayed unchanged and a trailer section carrying
  `grpc-status`/`grpc-message` (taken from the response headers, like unary replies) appended when
  the stream completes; a truncated stream ends as an error rather than a successful call.
- **Cache bypass reasons and browser directives.** `volucer_cache_bypass_total{pool,reason}` counts
  why requests were not served by the cache (`disabled`, `method`, `authorization`, `cookie`,
  `range`, `header`, `path`, `status`); `volucer_cache_lookup_total{result="bypass"}` is unchanged.
  Cache rules gain `browser_ttl` (rewrites `Cache-Control` to `public, max-age=N` on cache-served
  answers, capped at `max_ttl`) and `immutable` (requires `browser_ttl`; refused on status-only
  rules).
- **OTLP metrics push export.** Adding `[telemetry.metrics]` (with `interval`, default `15s`) pushes
  the process's metric registry to the collector's `/v1/metrics` as OTLP/JSON, reusing `[telemetry]`'s
  endpoint, headers and timeout. Counters are cumulative monotonic sums, histograms cumulative with
  per-bucket counts; each process carries `service.instance.id` (pid). Failed exports are dropped and
  reported once per outage, like traces.
- **`services` on `embedded_language`.** An embedded interpreter can now be granted the call-plane
  services (`kv.<storage>`, `lock`, `jobs`, `workers.list`), reached over the `[rpc]` listener like
  `embedded_prefork`: the server injects `VOLUCER_RPC` and `VOLUCER_RPC_TOKEN` into each request's
  server parameters. Requires an `[rpc]` table; `workers.reset` stays refused because embedded lanes
  are not a managed pool.

### Security

- **WebSocket handshakes now check `Origin`.** A browser handshake whose `Origin` is not the
  request's own scheme/host/port is refused with `403` unless the site lists it in the new
  `[sites.<name>.websockets] origins` table (e.g. `origins = ["https://app.example.com"]`).
  Non-browser clients that send no `Origin` are unaffected. This closes cross-site WebSocket
  hijacking; cross-origin browser clients must add their origin to the allowlist.
- **Client IP resolution walks `X-Forwarded-For` right to left** and skips addresses inside
  `trusted_subnets`, so a client-supplied prefix is not believed. The default
  `trusted_headers` is now `X-Forwarded-For` only; deployments relying on `Forwarded`,
  `X-Real-Ip` or a CDN header must name it explicitly.
- **`config.describe` elides basic-auth password hashes** (the `users` map values) as well as
  other credentials.
- **Percent-encoded `?`/`#` no longer split routes and path protection differently**, closing a
  bypass of `basic_auth`/`path_access` on paths like `/admin%3F...`.
- **Restricted paths bypass the response cache** on lookup and store, so one authenticated user's
  response is not served to another.
- **The blocking dispatch path applies `strip_prefix` and `strip_headers`**, matching the awaited
  path for streamed uploads.
- **Package install validates manifest path components and `SUMS` names and refuses symlinks**,
  keeping verification and installation inside the package directory.
- **AMQP settles are bound to the pipeline and link generation** that issued the delivery tag, so
  a late ack cannot settle an unrelated job after a reconnect.
- **Basic-auth attempts are throttled on Unix-socket listeners** through a shared bucket instead
  of being unlimited.
- **The WebSocket call namespace is scoped to the sites whose endpoint names the backend**, so a
  worker cannot reach another site's connections or channels.
- **The static layer's script guard and extension lists check the canonical request path**, closing
  Windows source disclosure through names like `index.php::$DATA` or `index.php.`.
- **Cache bypass paths and rule selectors match the canonical request path**, as routing and access
  control already did, so `/%61dmin/...` cannot evade an `/admin/*` bypass.
- **Cache pool names must be one safe directory name**, so a name containing `/`, `\`, `:` or `..`
  cannot write cache files outside `server.cache.path`.
- **Prefork private temp directories use a random suffix and are created `0700`**, instead of a
  pid-named path chmod-ed afterwards.

### Fixed

- **`HTTPS=on` is set in the CGI environment for TLS connections**, so frameworks build `https://`
  URLs and mark cookies `Secure`.
- **Compression preserves the application's `Vary` headers** instead of dropping them, avoiding
  cache key poisoning.
- **Oversized cache `stale-while-revalidate`/`stale-if-error` directives are clamped**, and
  duration arithmetic guards against overflow panics.
- **WebSocket capability observations no longer overwrite the streaming-body capability record**.
- **TLS handshake and plaintext sniff are bounded by `header_read_timeout`**, closing a slowloris
  exhaustion of `max_connections`.
- **Worker pool hardening:** cancelled queued requests return their waiter count; telemetry
  buffers are bounded and streamed `STDERR` is scoped to its request; a streamed fatal failure
  replaces a worker once; streamed response chunks are bounded by `request_timeout` (async
  exchange) and a stalled blocking stream terminates its worker; `workers.restart` no longer
  blocks on a slot mutex on attach backends.
- **FastCGI retries apply only to idempotent methods**, so a `POST` that already ran is not sent
  again after a dropped connection; the same rule applies to reused-connection retries.
- **WebSocket events are never replayed** when a worker fails, at any stage.
- **Large measured FastCGI responses are relayed above `stream_threshold` with their
  `Content-Length` kept**, and a non-relayable response past the budget is refused rather than
  buffered without limit.
- **Precompressed variants keep the original file's `Content-Type`** and use the variant's own
  length and mtime for validators.
- **WebSocket over HTTP/3 completes:** extended `CONNECT` is recognised on HTTP/3 and the granted
  `200` carries the handshake headers.
- **Unix-socket `spawn_cgi` slots parse their index correctly**, so successor socket paths do not
  collide and a drain checks the right permit counter.
- **The language module ABI version is checked before any other entry point is called.**
- **An upstream blue/green roll stops the old supervised origin before starting its replacement.**
- **A failed prefork reload restarts the previous manager** instead of leaving nothing serving, and
  the spawn_cgi child is stopped when a slot fails to start.
- **The embedded pool honours `request_timeout`** while waiting for queue space and for a lane.
- **Reloads are serialised**, so overlapping watchers and `SIGHUP` cannot install half of one
  configuration.
- **A WebSocket message dispatch no longer blocks registry publishes, pings or close frames.**
- **Redis job headers with control characters are refused** instead of being silently split.

## [0.10.0] - 2026-12-30

Tenth minor release and the first stable one of the 0.10 line: access control (basic
authentication, per-site and per-path address rules with `satisfy = "any"`, forward
authentication, response headers, and TLS/auth on the status listener), mutual TLS in both
directions, PROXY protocol v1 and v2, client timeouts and a per-IP connection limit, upstream
origin pools with passive health checks, and the ACME additions (custom directory, DNS-01 with
wildcards and external account binding). Static files gain operator MIME types, configurable
index files, opt-in directory listing (HTML or JSON) and `/.well-known`, and each site can carry
its own access log with a custom template. Breaking: the never-honoured `dotfiles` setting is
refused on load, and route matching uses the canonical request path. The PHP, Python and Ruby
SDKs expose the authenticated user (`REMOTE_USER`) and the verified client certificate.

### Added

- **Per-site access logs and a custom log format.** `[sites.<name>.access_log]` accepts the same
  keys as `[server.access_log]` (`path`, `format`, `template`, `request_id_header`) and replaces the
  server log as a whole for that site; absence inherits, and `access_log = false` disables logging
  for the site. Each request records into the log of its resolved site (HTTP and FastCGI), a site's
  own `request_id_header` controls adoption/echo for its requests, and `SIGHUP` reopens every log.
  `format = "custom"` renders an operator `template` of literal text and `$variable` tokens
  (`$remote_addr`, `$remote_user`, `$time_local`, `$request`, `$request_method`, `$request_uri`,
  `$host`, `$status`, `$body_bytes_sent`, `$http_referer`, `$http_user_agent`, `$request_id`,
  `$request_time`, `$origin_response_time`, `$trace_id`), with `$$` for a literal `$`; templates are
  required only for `custom`, refused otherwise, and unknown/malformed variables are refused at
  `check` with the known list. `volucer check` reports site log tables and custom templates. See
  [Observability](docs/06-OBSERVABILITY.md#per-site-logs).
- **Configurable directory index files and opt-in directory listing.**
  `[server.static_files]` and `[sites.<name>.static_files]` gain `index_files` (default
  `["index.html"]`, tried in order; names must be plain single file segments and not script
  extensions of the site, refused empty) and `directory_listing` (default `false`).
  `[[routes]] directory_listing = true|false` overrides the site for that subtree (refused beside
  `redirect` or `policy = "backend"`). With listing on and no index found, `GET`/`HEAD` answer a
  generated `text/html; charset=utf-8` page (`Cache-Control: no-store`, `Content-Length`) with
  entries sorted directories-first, percent-encoded hrefs, HTML-escaped names, a parent `../` link
  except at the document/route root, and only entries the static layer would serve (no dotfiles,
  scripts or `deny`/`skip`/`only`-excluded files); the directory is read in a blocking task and an
  unreadable directory answers `403` with `no-store`. `volucer check` prints the resolved index
  files, listing setting and route override. See
  [Static files](docs/04-STATIC-FILES.md#directory-listing).
- **Detailed directory listings and a JSON listing format.** The generated HTML listing is now a
  lightly styled table (`directory_listing_format = "html"`, the default) showing each entry's
  human-readable size (directories show `—`) and UTC modified time, with the same escaping and
  filtering as before. `directory_listing_format = "json"` answers the same entries as a JSON
  array (`name`, `type`, `size` in bytes or `null` for directories, `modified` in Unix seconds or
  `null`). The format is a `[server.static_files]` / `[sites.<name>.static_files]` setting and is
  printed by `volucer check`. See
  [Static files](docs/04-STATIC-FILES.md#directory-listing).
- **Operator-defined MIME types.** `[server.static_files.mime_types]` and
  `[sites.<name>.static_files.mime_types]` map extensions to `Content-Type` values, checked before
  the built-in table (overriding a built-in or supplying an unknown extension). Keys accept an
  optional leading dot and are normalised to lowercase without it; a site's entries override the
  same extension and inherit the rest; invalid keys, duplicates after normalisation, empty values
  and non-printable values are refused at `check`. `X-Sendfile` uses the same lookup; error pages
  keep their fixed type table. `volucer check` prints the resolved map per site. See
  [Static files](docs/04-STATIC-FILES.md#content-types).
- **ACME DNS-01, wildcard certificates and external account binding.** `[server.acme]` and
  `[sites.<name>.acme]` gain `challenge = "tls-alpn-01" | "dns-01"` (default `tls-alpn-01`).
  `dns-01` requires `dns_hook = { command, timeout = "60s" }` (refused beside `tls-alpn-01`),
  which is run once for `create` and once for `delete` per authorization — always including after
  a failed validation — with `VOLUCER_ACME_ACTION`, `VOLUCER_ACME_DOMAIN` (without `*.`),
  `VOLUCER_ACME_TXT_NAME` (`_acme-challenge.<domain>`) and
  `VOLUCER_ACME_TXT_VALUE` (`base64url(SHA-256(key authorization))`); a non-zero exit or timeout
  fails the order with its output logged. Wildcard `domains` (`*.example.com`, not covering the
  apex) are accepted only with `dns-01`, and a site deriving domains from `hosts` keeps wildcard
  hosts under `dns-01`. `eab = { kid, hmac_key | hmac_key_file }` adds external account binding
  (base64url key decoded at load; redacted from `Debug` and `check`; supported with `dns-01` in
  this release). A new `volucer_acme::Dns01Engine` drives these orders through `instant-acme` on
  the workspace's rustls 0.23 / hyper 1.x stack, sharing the configured cache directory under its
  own `dns01-account-*` / `dns01-cert-*` names and renewing two-thirds through the certificate's
  lifetime; `embedded_prefork` runs it in the sidecar without a challenge relay, and workers read
  its cache. `volucer check` reports the challenge, hook command and timeout, EAB `kid` (never the
  key) and DNS-01 cached certificates. See [TLS and ACME](docs/05-TLS-AND-ACME.md#dns-01-and-the-hook-command).
- **Mutual TLS, inbound and to upstreams.** `[server.tls].client_ca` (a PEM of trusted client
  CAs) and `require_client_cert` make the TLS listener verify — or require — a client
  certificate, on TCP and HTTP/3; a verified certificate reaches CGI as `SSL_CLIENT_VERIFY`,
  `SSL_CLIENT_S_DN` and `SSL_CLIENT_S_DN_CN` and workers as the request head's `client_cert`
  field (`{ subject, cn }`), also on WebSocket events. `[backends.<n>.tls]` and
  `[server.forward_auth.tls]` accept `certificate` and `key` to present a client certificate to
  an origin. The PHP, Python and Ruby SDKs read `client_cert`. See
  [TLS and ACME](docs/05-TLS-AND-ACME.md#mutual-tls-client-certificates).
- **Forward authentication.** `[server.forward_auth]` and `[sites.<name>.forward_auth]` ask an
  external HTTP auth service about covered requests (`GET <path>?<query>` carrying `Cookie`,
  `Authorization`, `Host`, `X-Forwarded-*` and `X-Original-Method`/`-URI`): a `2xx` admits and
  copies the named response headers toward the backend, `401`/`403`/`429` keep their meanings, and
  anything else fails closed with `502`. `user_header` sets `REMOTE_USER` (`AUTH_TYPE = "Forward"`)
  and the worker head's `remote_user`; covered answers are marked `Cache-Control: private`. Works
  on the HTTP and FastCGI front ends; `paths`/`except` scope the check, and a site inherits,
  replaces or turns off the server's table. `volucer check` lists the tables. See
  [Access Control](docs/16-ACCESS-CONTROL.md#external-authentication).
- **A password and TLS for the `[status]` listener.** `[status.basic_auth]` reuses the
  `basic_auth` table (bcrypt/argon2id hashes, `users_file`, `paths`/`except`, `max_attempts`),
  checked before every status route with `except = ["/health", "/ready"]` to keep an orchestrator's
  probes open; `[status.tls]` serves the listener over HTTPS with `certificate` and `key` resolved
  beside the configuration file. `volucer health`, `workers`, `upstream`, `external` and `cache`
  learn `--user`/`--password` (`VOLUCER_STATUS_USER`/`VOLUCER_STATUS_PASSWORD`) and `--ca`, derive
  `https://` and the trust anchor from `[status.tls]` with `--config`, and name the flags on a
  `401`. `volucer check` reports the status TLS/auth settings and warns about a non-loopback
  listener granting mutating routes without a password. See
  [Configuration](docs/01-CONFIGURATION.md#status).
- **Basic authentication.** `[server.basic_auth]` and `[sites.<name>.basic_auth]` put a password in
  front of a site or some of its paths, with bcrypt or argon2id hashes inline or in a `users_file`.
  It applies on the HTTP and FastCGI front ends, sets `REMOTE_USER` and `AUTH_TYPE`, records the
  user in the access log, and marks the answer `Cache-Control: private`. `volucer hash-password`
  writes a hash, and `volucer check` lists who is asked for what. See
  [Access Control](docs/16-ACCESS-CONTROL.md).
- The worker protocol's request head has an optional `remote_user` field, present only on an
  authenticated request.
- **Custom ACME directory.** `[server.acme]` and `[sites.<name>.acme]` accept
  `directory = "https://..."` (mutually exclusive with `authority`; absolute `https://`, with
  `http://` allowed only for a loopback host for local test CAs such as Pebble) and inherit it like
  `authority`. `volucer_acme::Authority` gains a `Directory` variant carrying the URL; the account
  and certificate cache keys include the directory URL, so a custom CA never shares an account
  with Let's Encrypt. `volucer check` prints the directory URL and keeps the production warning
  only for Let's Encrypt production. See [TLS and ACME](docs/05-TLS-AND-ACME.md#acme-provider).
- **Upstream origin pools with passive health checks.** `[backends.<n>]` with `kind = "upstream"`
  accepts `origins = [...]` (two or more addresses; mutually exclusive with `origin`, a blue/green
  pair, `active`, `command` and `reload`) and balances requests across them with
  `strategy = "round_robin"` (default) or `"least_connections"`. `health = { failure_threshold = 3,
  cooldown = "10s" }` (the defaults) passively ejects an origin after that many consecutive
  failures (a 5xx response head, connect error or head timeout) for the cooldown, then allows one
  half-open trial request whose success re-admits it and whose failure ejects it again. A 5xx is
  still returned to the client; when every origin is ejected requests answer `502`. The hop keys
  (`tls`, `protocol`, `preserve_host`, `strip_headers`, deadlines) apply to every member.
  `volucer check` lists the origins, strategy and health settings. See
  [Backends](docs/02-BACKENDS.md#a-pool-of-origins) and
  [Configuration](docs/01-CONFIGURATION.md#an-origin-pool).
- **PROXY protocol v1 and v2.** `[server] proxy_protocol = true` requires a PROXY protocol header
  on every TCP `http`/`https` connection and makes its source address the connection's client
  peer (`REMOTE_ADDR`, access log, `[server.access]`, `path_access`, rate limits and the per-IP
  connection limit). The header is read before the TLS handshake and the `plain` sniff, bounded by
  `header_read_timeout`; a missing, timed-out or malformed header closes the connection and bumps
  `HttpStats::proxy_protocol_failures`. `[server.proxy]` still applies: `trusted_subnets` is
  matched against the socket peer and a trusted forwarded header wins over the PROXY source.
  Refused when neither `http` nor `https` is a TCP listener; HTTP/3/QUIC and the FastCGI listener
  are unaffected. `volucer check` prints the setting and warns when `[server.proxy]` is unset.
  `ClientIpPolicy::resolve` now takes the socket peer and the transport (PROXY) peer. See
  [Configuration](docs/01-CONFIGURATION.md#proxy-protocol).
- **Client timeouts and a per-IP connection limit.** `[server]` gains
  `header_read_timeout` (default `"15s"`, bounding every HTTP/1 request head including an idle
  keep-alive connection), `http2_keepalive_interval` and `http2_keepalive_timeout` (defaults
  `"60s"` / `"20s"`; an interval of `"0s"` disables the HTTP/2 keep-alive pings, which the server
  did not send before), `body_read_timeout` (default `"30s"` — the gap between request-body
  chunks; a buffered request answers `408 Request Timeout` and a streamed body is aborted),
  `send_timeout` (default `"30s"` — a client write that makes no progress, reset on every
  completed write or flush so long downloads and SSE streams are unaffected), and
  `max_connections_per_ip` (default `0`, disabled; opt in because NAT and proxies share one
  peer). The per-IP limit applies to the TCP and HTTP/3 listeners, counts against
  `max_connections`, and is logged with the same rate limiting as the global ceiling.
  `volucer check` reports the resolved values; all are restart-only. See
  [Configuration](docs/01-CONFIGURATION.md#client-timeouts-and-the-per-ip-limit).
- **Address rules per site and path.** `[server.path_access]` and `[sites.<name>.path_access]`
  restrict a site or some of its paths to address ranges, on the HTTP and FastCGI front ends,
  before any password is asked for. `satisfy = "any"` admits either an allowed address or a
  covering `basic_auth`/`forward_auth`, and is refused without one on the resolved site. See
  [Access Control](docs/16-ACCESS-CONTROL.md#restricting-paths-by-address).
- **Response headers.** `[server.headers]` and `[sites.<name>.headers]` set, default or remove
  headers on every response, error pages included, on the HTTP and FastCGI front ends. See
  [Configuration](docs/01-CONFIGURATION.md#serverheaders).
- **`/.well-known`.** `well_known = true`, on `[server]` or a site, serves the files under
  `/.well-known/` and hands the other requests there to the application, where both used to be
  refused as dotfiles. Off by default. See
  [Static Files](docs/04-STATIC-FILES.md#well-known).

### Security

- **Routes match the canonical request path, so another spelling cannot escape a route.** Route
  selection, a route's `rate_limit`, a redirect's `{rest}` and `strip_prefix` now match the
  percent-decoded, dot-resolved, separator-normalised path instead of the raw text. Before, with
  `path_prefix = "/uploads"` and `policy = "static"`, `/%75ploads/shell.php` matched no route, the
  default backend was chosen, and script resolution percent-decoded the path and ran
  `uploads/shell.php`; route rate limits could be sidestepped the same way. Route patterns
  containing `%`, `?`, `#`, `\`, `.` or `..` segments, empty segments or segments ending in a dot or
  space are refused by `volucer check`, redirect `{rest}` and `strip_prefix` re-encode their
  remainder, and the stat-free fast paths are no longer taken for a non-plain path. On Windows and
  macOS a resolved script whose case-folded path another route owns — `/Uploads/shell.php` under a
  `/uploads` static-only route — or a Windows 8.3 short name is refused with `404`. See
  [Routing and Sites](docs/03-ROUTING-AND-SITES.md#how-the-path-is-matched).

### Removed

- **Breaking: `dotfiles` is no longer a setting.** It is removed from `[server.static_files]` and
  `[sites.<name>.static_files]`. It was accepted with `"allow"` but never honoured, so `.env` and
  `.git` were never served, and `"deny"` was already the behaviour. A configuration that still
  names `dotfiles` is refused when it loads, and the error names the key and where it was written:
  delete the line. Dotfiles stay refused. To publish `/.well-known/`, use `well_known = true`.

### Fixed

- **The flat RoadRunner list keys load again.** `forbid`, `allow` and `skip` written directly on
  `[server.static_files]` or a site's `static_files` were refused with a generic error, although the
  docs describe them. They are read as the `extensions` lists they name, `forbid` and `allow` emit
  the startup warning the docs promise, and a list written both flat and under `extensions` is
  refused. See [Static Files](docs/04-STATIC-FILES.md#flat-syntax-and-roadrunner-aliases).
- **A site keeps the server's extension lists it does not state.** `deny`, `skip` and `only` are
  inherited one at a time, as the docs say. Before, a site that stated any one of them replaced the
  server's whole policy, so a site could serve a file the server refused: a site with
  `skip = [".php"]` lost the server's `deny = [".sql"]`. The rule that `deny` and `only` cannot name
  the same extension is still checked on what each table states.
- **A prefork deployment prints its banner once it serves.** `embedded_prefork` printed `press
  Ctrl-C to stop` before any worker listened and before the signal handlers were installed, so a
  client or a supervisor that acted on the banner could be refused, or have a `SIGHUP`, `SIGUSR2` or
  `SIGTERM` reach the process before it could handle one. The line now comes last, after the
  manager reports that its workers are listening.

## [0.10.0-rc.8] - 2026-12-28

Eighth release candidate for 0.10.0: `embedded_prefork` gains a sidecar process (status, RPC,
jobs, ACME relay and a private cache-control socket), `scope = "shared"` works for both the memory
and disk drivers, and cache invalidation and `on_roll` now reach every prefork worker instead of
leaving per-worker caches stale. The defaults are unchanged: `scope = "worker"` and
`driver = "memory"`. Measured on a 10-worker prefork deployment across the four benchmark routes at
c=64–384, a shared disk pool runs at 98–102% of a shared memory pool, and a shared pool at 96–100%
of a per-worker pool in the 85% hit / 15% origin mix.

### Added

- **`embedded_prefork` gains a sidecar process and lifts several startup restrictions.** A prefork
  deployment that configures `[status]`, `[rpc]`/`[kv]`/`[lock]` or `[jobs]` consumers now forks a
  sidecar from the supervisor before the manager: the one process that owns those process-wide
  services, so the single-process `serve` wiring runs unchanged while each worker keeps its single
  NTS thread. A prefork backend may name `services` and reaches the call plane over `[rpc]` with a
  token the supervisor mints once and the worker injects into its request environment.
- **`[reload]` watchers work under `embedded_prefork`.** The supervisor drives the pollers inline
  from its own loop, setting the same reload/roll flags `SIGHUP`/`SIGUSR2` set, so it stays
  thread-free for the next fork.
- **`driver = "disk"` cache pools and a shared cache epoch work under `embedded_prefork`.** Each
  worker gets its own `worker-<index>` subdirectory (so the exclusive directory lock is uncontended)
  and dials the shared epoch after the fork (a connection is not fork-safe).
- **`[server.http3]` works under `embedded_prefork`.** Each worker binds its own `SO_REUSEPORT` UDP
  socket on the reserved address and advertises the port in the TCP listeners' `Alt-Svc`.
- **`[server.cache] scope = "shared"` is implemented for `embedded_prefork` on Linux.** The
  supervisor creates one `memfd` region per shared pool before it forks and every worker maps the
  same pages, so a fill in one worker is a hit in every other, `max_bytes` bounds the deployment and
  a purge, ban or clear reaches every worker at once. Each shard holds a process-shared, robust
  pthread mutex; a worker killed while holding one is recovered by the next locker, which repairs
  the shard's index and arena rather than losing the cache. Refused beside `epoch.driver = "redis"`
  (the region carries its own invalidation counter). `scope = "worker"` stays the default. A shared
  pool is spread over up to 64 shards (a worker pool over 16), capped at
  `max_bytes / max_object_bytes` so an allowed object still fits a shard's share, and each worker
  keeps a bounded memo of decoded entries keyed by the block's region-wide sequence number so a
  repeated hit pays the shard lock rather than a copy and a decode. Measured against per-worker
  pools on a 10-worker prefork deployment: a fresh 300-URL working set goes from a 25% cross-worker
  hit ratio to 100%, and warm throughput is 93–106% of the per-worker arm on the four benchmark
  routes across c=64–384 (96–101% on pure hits, no bypass), with p99 within about 5–12% and the
  same resident memory. `volucer check` and the status listener's cache document report each pool's
  scope.
- **`scope = "shared"` works with `driver = "disk"`.** The shared region is the index — metadata,
  the `Vary` table, purge records and the shard locks — and the bodies stay one
  `xx/yy/<name>.cache` file per variant under the pool's `path`, mapped read-only and sliced
  zero-copy on a hit. The supervisor holds the directory lock, scans the directory and replays the
  invalidation journal into a fresh index before forking, and compacts the journal; `max_bytes`
  counts file bytes and eviction and stale marks unlink the files after the shard lock is released.
  The region header now records its payload kind (memory blob or disk file name), so an attach
  refuses a policy or driver change rather than misreading a block.
- **Cache invalidation reaches every worker under `embedded_prefork`.** The supervisor creates a
  private control socket the sidecar and every worker connect to; `GET /cache` merges shared and
  per-worker reports and `POST /cache/purge`, `/cache/ban` and `/cache/clear` broadcast to every
  worker (summing `matched`, reporting the highest generation; a mutation that reaches no worker
  answers `502`). `[server.cache.purge] on_roll` is now applied after a completed prefork roll — a
  shared pool directly, a worker-scope pool through the same fan-out — so a disk worker pool no
  longer serves pre-roll entries after a reload. A prefork reload with a `scope = "worker"` disk
  pool also stops the old manager before forking the new one: each worker holds `worker-<index>`'s
  exclusive lock for its life, so a replacement worker could not open its directory while the old
  one was still running (a reload used to be refused for that reason).
- **ACME works under `embedded_prefork` through a sidecar challenge relay.** The sidecar forked by
  the supervisor owns the ACME engines (one per table) and binds a challenge-only TLS listener on a
  private unix socket. A worker that receives an `acme-tls/1` validation handshake forwards the
  ClientHello and the rest of the connection there, so the challenge key never leaves the sidecar;
  every other handshake is served locally as before. Each worker loads the cached issued
  certificates from the shared cache before serving and polls it for renewals. The PEM splitter now
  handles the key-first order `rustls-acme` actually stores, which the earlier fixture-based tests
  missed.
- Refused under `embedded_prefork` still, and by name: FastCGI, WebSocket endpoints, and combining
  with another backend or a second prefork backend.

## [0.10.0-rc.7] - 2026-12-25

Seventh release candidate for 0.10.0. It restores `embedded_prefork`'s inline reactor with a
per-mode default and stops a threaded lane's reply from waking an idle condvar.
- **`embedded_prefork`'s inline reactor is back, with a per-mode default.** `mode = "per_request"`
  again executes each request directly on the worker's runtime thread — no lane, no queue, no
  handoff — which measured +13–16% on `/echo`, +10–11% on `/`, +3.8–6.2% on `/items-fast` and
  +1.7–6.1% on `/api/items-fast` against rc.6's lane layout, restoring the pre-rc.6 numbers.
  `mode = "worker"` defaults to the two-thread layout (a current-thread tokio runtime plus an
  interpreter lane), which measured faster than the inline layout once workers are saturated. The
  `reactor` key accepts `"inline"` or `"threaded"` as an undocumented override; it is not printed
  by `volucer check` or preflight, and an unknown value is refused by configuration parsing.
- **A threaded lane's reply no longer notifies a condvar nobody waits on.** A `Completion` is only
  ever awaited (`request_async`) by an `embedded_prefork` worker — the synchronous `Waiter::wait`
  shape serves other callers — yet every reply called `Condvar::notify_all`. Measured on the rig
  that idle call costs 157 ns per request, against 15 ns for a mutex acquisition and ~27 ns for the
  `Arc` allocation this primitive also does. A `parked` flag, published under the same lock `send`
  takes, now gates the notify, and the async poll skips re-cloning the waker when it is already the
  same task. Both wait forms are kept: `Waiter::wait` still parks, and two tests cover the ordering
  `send`-before-park and the dropped-unanswered-job path. A 3M-iteration micro-benchmark of the
  poll/send/take cycle measured 245 ns → 89 ns per completion.

## [0.10.0-rc.6] - 2026-12-25

Sixth release candidate for 0.10.0. It removes `embedded_prefork`'s inline reactor and returns
every forked worker to the two-thread layout (an HTTP runtime thread plus an interpreter lane).
- **`embedded_prefork` no longer has a `reactor` key.** A worker always runs the separate
  runtime thread and interpreter lane, as it did before 0.10.0-rc.4 and as the `0.10.0-rc.3`
  grid measured; the inline layout that 0.10.0-rc.4 made the default is gone together with
  `volucer check`'s reactor line and the `reactor = "threaded"` opt-in. A configuration that
  still writes `reactor` is refused as an unknown field.
- **Why.** Interleaved five-round measurements of the two layouts from one 0.10.0-rc.5 binary,
  on the four published endpoints with `processes = 10` and opcache/JIT on, put the inline
  layout ahead only at `c=64` on `/echo` (+12%) and `/` (+10%), level at `c=128`, and behind
  at `c=256`/`c=384` by 13-18% on `/echo`, 11-15% on `/`, and 14-16% on `/api/items-fast`; on
  `/items-fast` the two-thread layout won at every concurrency (8-10%). Inline also costs the
  overlap of HTTP parsing and response draining with PHP execution, which is worth more than
  the per-request handoff once workers are saturated.

## [0.10.0-rc.5] - 2026-12-24

Fifth release candidate for 0.10.0. It adds the host-owned package installer and the `volucer plugin`
commands, with the checksum, verification and atomic install library in `volucer-module::install`.

### Added

- **`volucer plugin` checksums, verifies and installs language packages.** `volucer plugin sums
  <package-dir>` writes a sorted `SUMS` file in `sha256sum -c` format over every file in the package
  including `plugin.toml`; `volucer plugin verify <package-dir>` checks that every listed file is
  present and matches, refuses a present-but-unlisted file and a `SUMS` that lists itself; and
  `volucer plugin install <package-dir> <root-dir>` verifies the package, refuses an occupied target,
  copies into a sibling staging directory, verifies the staging copy and renames it into
  `<root>/<language>-<runtime>` (for example `php-8.5.14`). The library lives in
  `volucer-module::install`, beside the manifest and package verifier, because the package layout and
  checksum contract are owned by the host; the plugin repository no longer ships its own installer
  binary.
- **The installer library moves into `volucer-module::install`.** The package layout and checksum
  contract belong beside the manifest and package verifier, so the plugin repository no longer ships
  its own installer binary or library copy.

### Changed

- **`embedded_language` and `embedded_prefork` take module-owned `config` text, with `config_file` for a file.** The host no longer names or parses an ini: `config` is opaque text passed to the module unchanged (only a NUL byte is refused), and the PHP module validates its own `key=value` syntax at start. `ini` is accepted as a deprecated alias for `config`; `config_file` is resolved relative to the configuration file. The module ABI's `AbiConfig` fields are renamed to `config`/`config_len` (layout unchanged), and a package manifest's `ini` is now `config_file` with `ini` as an alias.

## [0.10.0-rc.4] - 2026-12-24

Fourth release candidate for 0.10.0. It adds `embedded_prefork`'s inline reactor, delivers an
embedded `per_request` answer before the interpreter tears its request down, and moves the
embedded response off an owned copy.

### Added

- **`embedded_prefork` workers drive HTTP and PHP on one thread by default**, with
  `reactor = "threaded"` as the opt-in two-thread layout; `volucer check` and preflight print the
  resolved choice.
- **An embedded `per_request` answer is delivered before the interpreter tears its request down.** A
  module that advertises `VM_CAP_DEFERRED_FINISH` (the PHP plugin does) is driven through
  `vm_execute_deferred` and `vm_request_finish`: the lane hands the rendered response to the waiting
  front-end task and only then runs `php_request_shutdown()` — destructors, shutdown functions,
  `RSHUTDOWN` and the INI restore overlap the client write instead of delaying it, the shape php-fpm's
  `fastcgi_finish_request()` gives. A module without the capability keeps the eager `vm_execute`
  lifecycle. The embedded response is now rendered straight from the ABI buffers rather than through
  an owned `ResponseView` copy. Together with the binary's jemalloc now exporting the unprefixed
  `malloc`/`free`/… symbols (so the embedded interpreter's C allocations use it too, not only Rust's),
  a matched A/B on `/echo` and `/items-fast` measured +1.3–2.5% on the embedded per-request arms
  (`embedded_language` and `embedded_prefork`) with byte-identical responses.
- **The embedded response is rendered straight from the ABI buffers**, and the binary's jemalloc
  exports the unprefixed `malloc`/`free`/… symbols so the embedded interpreter's C allocations use
  it too.

### Changed

- **Front-controller paths are resolved without a `stat`, and skip the blocking hop.** A script-shaped URL
  (for example `/per_request.php`) always failed the stat-free gate, because any segment matching a script
  extension sent preparation through `tokio::spawn_blocking`. For a site with a front controller that path
  is the common case, and the hop cost ~35-45 us/request on the front end. Two things let a path skip the
  stat: a route whose backend does not interpret the path, or whose `path_suffix` pins a script extension,
  already proves the script; and a request path equal to the configured front controller names its script.
  With either, preparation runs inline and dispatch is awaited. `route_or_dispatch` is now genuinely
  stat-free: it resolves by extension, applies traversal, forbidden-extension and dotfile refusals, and
  leaves existence to the backend. On the benchmark VM, embedded per_request at `/per_request.php` went
  from 0.70-0.78x to 0.96-1.07x ePHPm, matching its own `/text` control arm; embedded_prefork went from
  ~35k to ~44k rps (+28%).
- **The PHP engine is built with `-O3 -fno-plt -fno-semantic-interposition`** in
  `scripts/build-php-sdk.sh`, which together with the deferred finish puts the embedded
  per-request arms ahead of ePHPm on every endpoint of the 20-arm matrix.

### Fixed

- **A refused status-listener request no longer loses its answer to a connection reset on Windows.** When
  `read_json`'s 64 KiB bound refused an oversized cache-operation body, the answer was written and the socket
  closed with the rest of the request still unread; Windows turns that close into an RST that can reach the
  client before the `400`, so the client saw `ConnectionAborted` instead of the refusal. The status connection
  is now taken back with `without_shutdown` and half-closed after draining what the client was still sending
  (bounded to 1 MiB / 500 ms), so the answer is delivered and the close is orderly.

## [0.10.0-rc.3] - 2026-12-21

Third release candidate for 0.10.0. It adds the `embedded_prefork` backend, the `fdtable` widening
fix for the first-burst accept stall, the per-worker `SO_REUSEPORT` accept queue on Linux, the
allocation cuts in routing and on the awaited request path, and `threading` verification on
package manifests plus `volucer-module::probe_raw` for inspecting NTS packages.

### Added

- **The `embedded_prefork` backend: an NTS interpreter started once in a PHP-free manager, forked into
  worker processes that each run the HTTP front-end in the same process.** The Swoole-BASE layout without
  the transport hop `embedded_language` removes. The supervisor loads no PHP, binds the TCP listeners once,
  forks a manager, respawns it with backoff and replaces generations on reload; the manager starts the
  engine once, forks `processes` workers and respawns any that die; each worker adopts the inherited engine
  (`vm_adopt_after_fork`) and serves over the inherited sockets in its own current-thread runtime. Unix-only
  and requires a non-thread-safe module; `processes` is required and `lanes` refused. FastCGI, HTTP/3, ACME,
  status, kv/lock/rpc, job consumers, WebSockets and reload watchers are refused at startup, and cache pools
  must be memory with a local epoch because each worker has its own.
- **`threading` on a package manifest, compared against the module rather than trusted.**
  `threading = "zts"` or `"nts"` states which engine a package contains, and `verify` compares it with
  the `thread_safe` answer from `vm_identity`, reporting `Problem::ThreadingMismatch` when they
  disagree. The field exists because the two are different ABIs and the difference is silent: a
  loadable module **must** be ZTS — it serves several lanes in this server's address space, and an NTS
  engine has one interpreter, one output buffer and one set of SAPI globals for the whole process, so
  lanes would share them and a response would occasionally be another request's body. An isolated host
  process may be either, and NTS is the useful choice there: it is what distributions ship, so it is
  the build that can load their extensions, and a host is single-threaded by construction.

  Absent is "not stated" rather than a guess, so a package written before the field existed keeps
  verifying. This is the manifest half of a rule the loader already enforced from the binary's own
  report, added because a package claiming the wrong model would otherwise install cleanly and fail
  only as intermittent corruption — the shape that survives a green suite.

  `verify` inspects the module through `probe_raw`, which reports an NTS module's identity
  without refusing it, so NTS packages can be checked too.

### Changed

- **Routing and upstream translation allocate fewer values per request.** The route backend name is
  borrowed instead of cloned, IPv4 peer addresses are rendered without a formatter, and header maps are
  filtered in place with `http` 1.6 `retain`.
- **Prefork workers each accept through their own `SO_REUSEPORT` socket on Linux**, so the kernel spreads
  connections across workers instead of all of them pulling from one queue (per-worker request share went
  from 34k–321k to 106k–166k, p99 on `/items-fast` from 18 ms to 13 ms); elsewhere one listening socket is
  still bound once and inherited. The embedded response path no longer parses its own rendered CGI block
  back, and `Handoff::build` packs every request string into one arena, one allocation instead of seven.
  Together with the plugin's borrowed worker path, bare `/echo` on `embedded_prefork` went from
  255k to 320k rps.
- **The awaited request path no longer clones request metadata it already owns.** `prepare` borrows the request's header map, method, path and `Host` from `parts` on the awaited dispatch path (the clone is kept only for the `spawn_blocking` path and the upstream branch's `PathAndQuery`), the static file decision borrows its path, host and `Accept-Encoding` instead of copying three `String`s, the `X-Sendfile` check scans the header block once without allocating a `ParsedHeaders` vector, `from_cgi` locates the header block once instead of twice and writes `Content-Length` from the integer, and the call plane's endpoint and token are borrowed by `rpc_params_ref` instead of cloned into two `String`s per request. No behaviour changes; these are the per-request allocations the `upstream` and `attach` profiles put in the front-end's own `volucer_http` bucket.

### Fixed

- **A freshly started server no longer stalls when the descriptor table grows under a load burst.**
  A multi-threaded process crossing the initial 64-entry fd table grows it with `synchronize_rcu()`, and
  the accept that needed the descriptor waited out a full grace period (p99 78–244 ms in 8 of 8
  fresh-server rounds on `/items-fast` at `c=384` with 8 prefork workers). `volucer-server::fdtable::widen()`
  raises the table with `F_DUPFD` to `next_power_of_two(max_connections + 64)`, clamped to the soft
  `RLIMIT_NOFILE`, while the process is still single-threaded — from `serve()` and from the
  `embedded_prefork` worker right after the fork, since a forked child's table is sized from open
  descriptors. With the table widened first the same tail is 11–18 ms in 8 of 8 rounds.

## [0.10.0-rc.2] - 2026-12-18

Second release candidate for 0.10.0. It adds the disk cache driver and the storage/epoch configuration
split to the cache first shipped in `v0.10.0-rc.1`, together with the runtime and cache-hit changes below.

### Changed

- **On Unix TCP listeners the HTTP front-end runs one single-threaded runtime per thread, each accepting on its own `SO_REUSEPORT` socket.** The client task and its pooled upstream connection task live on the same thread, so the cross-thread futex wake per request is gone, and the front-end shares one `FrontEnd` (stats, connection registry, shutdown, reload state) across the sockets exactly as before. Non-Unix platforms, unix-socket listeners and a single thread keep the multi-threaded runtime. A cached once-a-second `Date` header and a cached-clock, lazy-sleep `hyper::rt::Timer` take the per-request and per-poll clock reads off the header-read timeout and upstream pool timer, and a handful of per-request allocations and formatting work were removed. At `c=128` against the same 12-worker origin, the upstream arm rose from ~95k rps to ~140–145k (best noisy-VM run 169–173k), against nginx's ~146k on the same origin.
- **The cache hit path no longer clones per request.** `with_vary_fields` borrows the stored `Vary` list under the index read lock, `VariantKey::build_bytes` plus `lookup_key` build the variant key bytes straight from the already-held primary key, `peek` gives the collapse path an uncounted lookup, an empty purge list skips the ban-list write lock, `touch` takes no lock when the entry is already stamped, `age_value` clones pre-rendered `Age` headers for 0–255 s, and `answer` builds a pre-sized `HeaderMap` with `Content-Length` from the integer. `refresh_epoch` no longer reads the clock unless a shared-epoch reader exists, and `offer` shares one `SystemTime::now()` with the entry timing and skips `Vary` merging when no `vary_headers` are configured.
- **Cache storage and invalidation sharing are now separate axes.** `[server.cache] driver` selects where
  entries live (`memory` or the new `disk`), and `[server.cache.epoch]` selects whether the invalidation
  counter is local or shared through Redis (`driver = "local" | "redis"`, `refresh`, `url`, `pool_size`,
  `read_timeout`, `key_prefix`). `driver = "redis"`, `[server.cache.purge] epoch/epoch_refresh`, and the flat
  Redis keys on `[server.cache]` and pools are refused with migration errors naming `[server.cache.epoch]`.
- **The HTTP cache gained a disk driver.** `driver = "disk"` writes one file per variant under `path` (a named
  pool without one gets `<path>/<pool name>`), keeps parsed metadata and a read-only mapping in memory, and
  slices the body out of the mapping on a hit with no decode or copy. `max_bytes` bounds stored file bytes and
  `eviction` still chooses LRU or soonest-expiry. A directory is exclusively locked for one process. Entries
  reload lazily in the background after a restart; a policy fingerprint discards files stored under another
  configuration, and hard/soft purges, bans, clears and `on_roll` survive restart through a small journal that
  also resumes the invalidation epoch. Disk fills write through `spawn_blocking` so the runtime thread never
  blocks on filesystem I/O. Disk hits measured the same as memory hits for static files: a 4,976-byte file
  at `c=128` took server CPU 21.1 µs before, 16.9 µs with memory and 17.3 µs with disk per request; a
  100,000-byte file 132.7 µs before, 32.2 µs with memory and 32.5 µs with disk.
- **The listener, dispatcher, call registry, FastCGI pool and worker pool were split into submodules** with
  no behaviour change, and a reload poller test no longer races an in-place write.

### Fixed

- **The archive smoke test falls back to `7z` or `bsdtar` when `unzip` is absent** on Windows.

## [0.10.0-rc.1] - 2026-12-16

Release candidate for 0.10.0: the first tag that carries `[server.cache]` serving traffic, with
the store, read-through path, purge/ban control plane, shared epoch and roll invalidation listed
below. It is a pre-release, so it does not move `latest` or the install one-liner.

It also carries the `[server] threads` default change below — an absent value is now half the
cores, rounded up, for every deployment rather than only one with embedded interpreter lanes.

### Added

- **A cache purge can reach every instance, not only the one that answered.** `[server.cache.purge] epoch = "shared"`
  makes the invalidation counter one key in the pool's Redis, so a purge in one process is seen by the others within
  `epoch_refresh` (default `"1s"`). **Entries stay in memory** — this shares the counter, not the cache — so a hit
  still never touches the network. Two consequences are deliberate rather than gaps: the window is not zero, and a
  purge in another instance over-invalidates, because a process has no record of which URLs a peer purged. Needs the
  `redis` cargo feature; a build without it refuses `epoch = "shared"` by name, and `"0s"` is refused because it
  would put a round trip on every hit. `volucer check` prints which one is in force.
- **A completed roll can invalidate the cache it made stale.** `[server.cache.purge] on_roll` is `none` (default),
  `stale` (mark every entry for revalidation, so a warm cache stays warm at one origin request per URL) or `clear`
  (empty every pool). Applies to `SIGUSR2`, `workers restart` and a `[reload]` watcher set to `roll`. **A partial
  sweep never invalidates** — it has not deployed everything, and the sweep that finishes the roll would invalidate
  again, so the cost would be paid twice. `volucer workers restart --purge-cache[=stale|clear]` does the same for one
  deploy without editing the file, and can only strengthen the configured mode, never weaken it. Before this a
  zero-loss roll left pre-deploy pages served until `max_ttl`, which with the default is a year.
- **`driver = "redis"` for the HTTP cache, so several Volucer instances share one working set and
  one invalidation.** Behind the `redis` cargo feature, like every other driver in this tree: without
  it `driver = "redis"` is a parse error naming the driver it does not have, rather than a table whose
  store cannot be built. Four keys sit flat beside `driver` — `url`, `pool_size` (16), `read_timeout`
  (`"2s"`) and `key_prefix` (`"volucer:cache:"`, with the pool's own name appended so two pools cannot
  share entries whatever a file says) — and each is **refused by name beside `driver = "memory"`**,
  where a `url` would be a client nobody constructs.

  The bound is the part that needed a decision rather than a mapping. `max_bytes` and `eviction`
  describe a heap; on Redis the bound is `maxmemory` and the policy is `maxmemory-policy`, both
  properties of the *server* and shared with every other user of it. So `volucer check` prints the
  owner — `bound: by Redis` — and names the keys the file wrote that change nothing, rather than
  printing a number this process does not enforce. They are reported rather than refused, because one
  file may name either driver. `max_object_bytes` still applies unchanged, because admission checks it
  before the store is asked, and so does `lock_wait`, because request collapse is never distributed.

  `check` also prints the address with the userinfo removed and the resolved key prefix, which is what
  an operator needs to find the keys.
- **Blue/green for an `external` backend, and a `reload` per side.** Two `php-fpm` pools on two
  sockets — `[backends.<n>.blue]` and `[backends.<n>.green]`, each with a `socket` and an optional
  `reload` — for the one deploy a reload cannot do: **a PHP major-version upgrade**, because
  `systemctl reload` hands over to a new master of the same binary. A pair also adds the rollback a
  reload cannot, since both pools keep running. Gated by the new `external.read` and `external.switch`
  methods in `[status] allow`, with `GET /external`, `POST /external/switch?target=fpm`,
  `volucer external list` and `volucer external switch` beside the `upstream` ones.

  Two properties are deliberately different from an `upstream` pair, and both follow from volucer
  starting neither server: **a flip truncates nothing** (the retired pool is not stopped, so a request
  already in it finishes there), and **a flip cannot deploy** — a roll's cut-over puts traffic on
  whatever systemd started. A roll of such a pair is therefore reported as **`stale` rather than
  `replaced`**: `POST /workers/restart` answers `202` and `volucer workers restart` exits non-zero
  with the reason, because the alternative is a pipeline reading "1 replaced" and exiting `0` for a
  release that never landed — the same lie `RespawnReport::stale` already refuses for `attach`.
  `max_connections` and the parked-connection budget are each **one across both sides**, and a pair
  whose two sides name the same socket is refused: a switch between an address and itself reports
  success and moves nothing.
- **One pair surface for two kinds, rather than two copies.** `PairSide`, `PairKind` and `PairState`
  live in `volucer-core`/`volucer-server` instead of being `Upstream*`, and one `pair_route` serves
  both paths — so `/upstream` and `/external` cannot answer two subtly different documents, and
  `/upstream` cannot answer for an `external` backend. **No wire change for `upstream`**: it still
  publishes under the `upstreams` key.
- **`reload` on a plain `upstream`, with no blue/green pair.** The key was per-side, so an origin
  could only hand over in place if you paid for a second address and a second process — which
  conflated two things: blue/green is what makes a deploy *reversible*, and a reload is what makes it
  lose nothing. `[backends.<n>]` now takes `reload` and `reload_timeout` directly, refused without a
  `command` (there would be no pid to name) and refused beside a pair (whose two sides are two
  processes and state it per side). A backend-level `reload` beside a pair used to be a parse error
  and is now a refusal that names the per-side spelling.
- **Blue/green for an `upstream` backend, and a `reload` command for each side.** One backend can now
  own two addresses — `[backends.<n>.blue]` and `[backends.<n>.green]`, each with its own `origin` and
  optional `command` — so a deploy moves traffic between two live processes instead of restarting one.
  `active` names the side a *restart* starts on, and it is deliberately **not** reloadable: the live
  answer belongs to the running process and moves only when a switch asks for it, so an unrelated
  `SIGHUP` cannot flip traffic back mid-deploy.

  Moving traffic is a route, because `SIGHUP` cannot move a dial target — the client is built once:
  `POST /upstream/switch?target=app` and `GET /upstream`, gated by the new `upstream.switch` and
  `upstream.read` methods in `[status] allow`, with `volucer upstream list` and `volucer upstream
  switch` beside them. A `409` means the cut-over did not happen and is not retryable; it is also the
  answer to a **concurrent** switch on the same backend, because the decision and the flip are not one
  atomic step and two callers racing would each stop the side the other had just started.

  **A switch flips; a roll redeploys.** `POST /upstream/switch` moves traffic to the successor as it is,
  which is what a rollback wants. `volucer workers restart` (and `SIGUSR2`) restarts the inactive side
  from the file *before* flipping, because a roll's purpose is to put new code live and a successor
  that has been running since startup is still serving the old code — without that, a documented
  `workers restart` on a pair deployed nothing.

  A roll now takes the cheapest mechanism the file allows and logs which: a side's `reload` command
  (with `{pid}` substituted, so `gunicorn`'s `SIGHUP` and Puma's `USR2` are expressible) → a cut-over →
  a restart → unmanaged. A successor that cannot boot leaves the active side serving, and both sides
  are started at `serve`, so a bad successor command is a startup failure rather than a mid-deploy one.
  `reload` is written inline in the side's own table (there is no `[backends.<n>.blue.reload]`
  sub-table), and `ready_timeout`, `restart`, `restart_limit` and `restart_backoff` stay backend-wide
  and are inherited by both sides.

  A side's `command` may use `{port}` (from its own `origin`) and `{address}`, and the address is also
  exported to the child as `VOLUCER_UPSTREAM_ADDRESS`. `[server.env]` reaches both sides, which matters
  because a side states only its own additions and the deployment's credentials live in the
  server-wide table. What a side *may not* state is the hop: `tls`, `protocol`,
  `preserve_host`, the deadlines and the grants stay on the backend, because two sides verifying
  certificates differently is a cut-over that can fail for a reason unrelated to the deploy. Half a
  pair, `origin` beside a pair, two sides on one address, `active` with no pair, `reload` without a
  `command`, and `{port}` on a `unix:` origin are all refused at startup, each naming the key.

  **The in-flight contract is stated rather than implied, and it is weaker than an earlier draft
  claimed.** A flip does not drain: a request already sent to the old origin is inside that origin's
  connection, and Volucer has no counter to wait on — and because the retired side is stopped after the
  flip, a body already streaming is *truncated* rather than finished. What the flip guarantees is that
  nothing new reaches the old side. A deployment where a single lost request matters uses `reload`,
  which hands the overlap to the origin that can see its own children.

  **`active` is startup-only, and the answer for a bare-metal deployment is the service definition.**
  `active = "${UPSTREAM_SIDE:-blue}"` plus a systemd `Environment=` or drop-in keeps one source of
  truth that survives a restart; Volucer keeps no runtime state on disk and will not rewrite your
  configuration file, so a restart after a switch comes back on the side the file or the environment
  names. That is documented rather than solved with a state file, because one instance's state file
  cannot answer for a second instance while a unit definition answers for every process it starts.
- **`ExternalReload` moved to `reload_command`, shared by `external` and `upstream`.** Both kinds now
  run an operator-written hand-over command, and two copies of the drain-both-pipes, bound-it,
  kill-it-by-group discipline would be two places for the drain to be forgotten — the failure it
  prevents is a reload that hangs because nobody read its stderr.
- **An HTTP cache, configured under `[server.cache]` and independent of the route table.** A bounded,
  sharded, in-memory store answers `GET` and `HEAD` without reaching the origin, with cache keys built
  from the URL and the response's own `Vary`, freshness from `s-maxage`/`max-age`/`Expires` or from an
  ordered rule list, validators answered with `304`, and `stale-while-revalidate` and `stale-if-error`
  windows. It is **off unless `enabled = true`**, and the disabled path is measured rather than
  asserted: `crates/volucer-http/tests/cache_disabled_cost.rs` fails the build if a request on a
  deployment that never wrote the table allocates anything at all, and an unoptimised build measures it
  at 42 ns.

  The surface is `[server.cache]` as the default pool, `.pools.<name>` for more, `.bypass` for the hard
  denials, ordered `[[server.cache.rules]]`, `.key` and `.purge`; a site names a pool with
  `[sites.<name>.cache]`. Cache policy does not live in the route table and may overlap it, so a route
  and a rule can match the same path and answer different questions.
- **Purge and ban, on a private listener that a grant has to open.** `POST /cache/purge` invalidates
  one URL across every pool and variant, `POST /cache/ban` invalidates by cache tag (`Surrogate-Key` /
  `Cache-Tag`, accepted only when `[server.cache.purge] enable_tags` is on) or by literal path prefix,
  `POST /cache/clear` empties the namespace under a required confirmation, and `GET /cache` reports
  occupancy, eviction and refusal detail. Each needs `cache.read`, `cache.purge` or `cache.ban` in
  `[status] allow`; an ungranted route answers **404 rather than 403**, because a route the file never
  opened does not exist. A mutating grant beside a wildcard `[status] listen` is refused at startup,
  including the IPv4-mapped spelling `::ffff:0.0.0.0`, as that would be an unauthenticated purge
  endpoint on every interface.

  **A purge cannot be undone by a fill already in flight.** A fill re-checks the invalidation generation
  *after* taking its shard lock, so it either sees the new generation and refuses or wrote before the
  purge reached that shard. The window is exercised deterministically by a `cfg(test)` barrier rather
  than by racing threads.
- **`volucer cache` convenience commands**, following the HTTP contract above rather than inventing a
  second one.
- **The benchmark gate the plan asked for, measured in two places.** `volucer-competition`'s hop
  harness gained `attach-cache` and `upstream-cache` — the arm each one is a variant of, with a cache in
  front of it — so origin offload is measured against a real application on a real rig. In-repo,
  `a_hit_is_measurably_cheaper_than_a_miss_and_neither_is_slow` asserts a hit is at most two-thirds of
  a miss and, in a release build, under 500 µs, which is what makes a regression fail a build instead
  of waiting for someone to run the rig.
- **`volucer check` reports the cache as resolved**, not as written: each pool's byte bound, shard
  count and assigned sites, any pool no site selects, each rule's effective lifetime (naming the
  parent when inherited), its `respect_origin_headers` override, the collapse wait and the purge mode,
  and any rule an earlier one makes unreachable.
- **The hop's cost is per *request*, not per *process* — a control measured on Swoole's server, and
  it refuted a claim this page was about to make.** Every other arm in `02-BACKENDS.md` is this
  project's code, so the tables could show that *these* multi-process designs are slower but could not
  separate "multi-process is slow" from "volucer's transport is slow". Three Swoole arms settle it,
  measured in the same run and on the same application: `SWOOLE_BASE` (each worker `accept()`s and
  serves in-process) **151,140 rps at 32.6 µs/req and 4.92 cores**, `SWOOLE_PROCESS` (reactors
  `accept()`, hand the connection to a worker) **158,932 at 50.6 µs/req**, and `SWOOLE_BASE` behind
  volucer `kind = "upstream"` **110,001 at 84.3 µs/req**. At `c=384` with `ephpm-direct` at 155,236
  and `embedded_language` at 157,271.

  **A warm multi-process PHP server reaches `embedded_language`'s throughput without an in-process
  interpreter**, so "the interpreter must live inside the server" was never what made this backend
  fast. And `SWOOLE_PROCESS` is not a per-request hop, which had been predicted at 90–110k before it
  was measured: with a diagnostic entrypoint reporting `getmypid()`, **20 requests on one kept-alive
  connection were answered 20 times by the same worker**, in both modes. The master passes the
  connection's **file descriptor** once (`SCM_RIGHTS`); the worker then serves the connection
  directly. `worker` relays *every request* over a pipe or socket. That is the whole difference:
  ~0 boundary crossings per request against exactly one.

  The handover is not free — `PROCESS` spends 7.7–8.1 cores where `BASE` spends 4.7–5.1 for the same
  rate — it is just not per request. So the ordering this page already had is right and its stated
  cause was too narrow: `attach` at 105.1 µs/req and `worker` at 117.3 are the most expensive
  per-request paths measured here, and a proxied origin loses ~27% to volucer's front end on a server
  that otherwise does 151k. Swoole is a control, not a candidate backend: its server owns the
  listening socket, so the volucer shape is `kind = "upstream"` and pays the hop. Method, raw TSV and
  `meta.txt` in `volucer-competition/benchmarks/languages/hop/RESULTS-swoole.md`.
- **`SWOOLE_COROUTINE=1` in the hop harness: turning Swoole's coroutines on breaks this
  application, and the benchmark's own gate cannot see it.** The follow-up question to the Swoole
  arms was whether coroutines buy anything. They do not, but the reason is correctness rather than
  speed. `AppContext::instance()` is a process-scoped singleton; `App::dispatch()` writes the current
  request into it and `App::cleanup()` unsets that entry and calls `resetState()` on every
  request-scoped service. With one request per worker those cannot interleave, and a coroutine only
  switches at a yield point — so `GET /text`, which does no I/O, is safe by accident. Measured on the
  dispatch loop's own object, 2 workers, 400 requests, 100 in flight: **no yield → 0 crossed, 400/400
  correct; a 2 ms yield → 0 correct out of 25 that returned, the rest fatal**, each having read a
  different request's container entry. Both settings serve the correct 59 bytes, which is why the byte
  gate reports success either way. Throughput for completeness, 48 workers at `c=384`: 161,214 rps off
  against 145,957 on; at 8 workers the ordering reverses, because coroutines only pay when the worker
  count is below the concurrency and 48 workers already cover 384 connections. This is the general
  constraint the backend choice sits inside: **a warm container is process-scoped state, and
  process-scoped state is only safe while nothing yields inside a request** — so "runs on a persistent
  server" and "is safe on a coroutine runtime" are different claims. The flag exists to reproduce the
  failure, not as a tuning knob.
- **`--serve` now has a `resident` mode, and it is the default: one PHP request per child instead of
  one per HTTP request.** The per-request mode ran `php_request_startup()` → script →
  `php_request_shutdown()` for every request, so an application's bootstrap — autoload, framework
  kernel, container — ran every time. Measured on the reference rig at `c=384`: **54,147 rps
  per-request against 90,793 resident**, a 68% improvement that puts it within 1.3% of the CLI
  supervisor (`attach`, 89,604) it had been 40% behind. The resident mode is the one
  `embedded_language`'s worker mode already used — `vphp_worker_run` holds a single resident request
  and the entrypoint loops on `\Volucer\Worker\take_request()` — so this wires `--serve`'s child onto
  machinery that already existed rather than adding a new mechanism. `--serve-mode per-request`
  remains available for a one-shot script; the two cannot be confused, because `resident` needs an
  entrypoint that loops and is refused at startup without one rather than starting a pool that
  accepts connections and answers nothing. `tests/serve.rs` pins both halves: that the entrypoint is
  entered **once** for four requests on one connection, and that a resident master with no `--script`
  refuses to start.

  The engine was never the variable, and that is now measured twice: the per-request arm's null-script
  ceiling (90,140 rps) is within 2.2% of `attach`, and `resident` lands in the same place. What decides
  a fork-per-connection model is **where the application boot sits relative to the fork** — prefork's
  whole value — not which engine does the forking. That is also why `resident` is the smallest process
  arm as well as the fastest: 82 MB against `attach`'s 111 MB, because its master holds only the embed
  engine while its children are COW forks sharing the pages they booted.

  This **corrects the entry below**, which recorded per-request `--serve` as a property of the design.
  It was a property of the mode.
- **`benchmarks/languages/hop/` in `volucer-competition`: the missing arms and the measurement.**
  The language grid had `php-attach` and `php-upstream` but no `worker` backend arm and no
  `embedded_language` arm at all, which is why the numbers above could not be re-derived from this
  repository. The new harness serves one application over every shape — ePHPm direct, `worker`,
  `attach`, both `--serve` modes, `embedded_language` and three Swoole controls — gates every arm on
  the response **bytes**
  rather than a 200, puts
  `wrk` on a sibling VM, rotates the arm order per round, and prints each arm's own core count so an
  unsaturated cell is visible. Two independent harnesses agree on the shared arm to the request
  (90,433 rps both), and three settings are argued in the README rather than defaulted: `lanes` is not
  `workers`, the `worker` transport is host-specific so it is parameterised and printed, and the
  null-entrypoint isolation that separates an arm's application cost from its transport cost.
- **A fifth arm, `serve`, answers the question `attach`'s own documentation kept deferring: does an
  embedded NTS engine that forks beat a plain CLI PHP that forks?** The first measurement said no —
  **54,147 rps at `c=384` against `attach`'s 89,604** — and locating the cause produced the fix in the
  entry above. The engine was not the cause: pointed at a null script the arm reached **90,140 rps**,
  within 2.2% of `attach`, so the transport and the engine's own dispatch were identical. The gap was
  the **framework boot**, because that mode forked from a master that had never run the application
  script — and the embed SAPI gives a script no state that outlives one request, so a global, a
  `function_exists` definition and a class static all reset per request in the same child, measured
  directly. **Forking the interpreter is not forking the application**, which is also the strongest
  measured argument against forking Volucer itself; with the mode fixed, the same code with only the
  boot placement changed moves 68%. Reproducing any of it needs an NTS SDK
  (`build-php-sdk.sh … shared nts`) and `--features host,serve`; the arm is opt-in via `SERVE_HOST` so
  a missing prerequisite cannot silently become a missing row.
- **Memory was added to the same harness, as summed PSS rather than RSS, and it settles the ordering
  question that throughput alone gets backwards.** At `c=384`: `worker` 934 MB, `attach` 111 MB
  (**8.4× less**), `serve` per-request 81 MB, `serve` resident 82 MB, `embedded_language` 66 MB.
  `attach`'s advantage is exactly what its documentation claims and is now independently measured
  rather than quoted; against `embedded_language` it is 1.7× more, which is the price of crash
  isolation and a real SAPI. RSS would have inverted the first two rows, because summing resident
  pages over a tree of forks counts the interpreter and the OPcache segment once per child.
- **An `attach` backend can serve a booted PHP engine from a `fork()`ed child per connection, with no
  new backend kind.** `volucer-php-host --serve` (in `volucer-php-plugin`) boots the engine once, binds
  the relay and forks a child per accepted connection, speaking the **worker protocol** so that this
  project's existing supervisor — the one that already spawns a `command`, gates on `HELLO_ACK`, dials
  `workers` slots and rolls a successor — drives it unchanged. Against `worker` it keeps a real SAPI, so
  uploads and `$_FILES` work; against `embedded_language` it trades the removed hop for crash isolation
  and one boot shared by every child. Memory is the reason to choose it (89% less resident memory for
  the same worker count, this project's own `attach` figure); throughput is **not**, and is measured
  identical. `tests/attach_host.rs` configures a real `AttachConfig`, lets the pool start the master and
  asserts that each connection is its own child, that an idle pool keeps its slots, and that a recycled
  child is replaced without restarting the master. Unix only, because it needs `fork()`.

  **One claim in the paragraph above is now qualified rather than repeated.** "One boot shared by every
  child" holds for the boot the *master* performed before forking; it does not hold for application
  state a `--serve` host never created, and the fifth arm above measures what that costs. The mode is
  still the right choice for crash isolation and a real SAPI — that ordering is unchanged — but a
  deployment that assumes it inherits an application boot will find it paying one per request.

### Changed

- **An absent `[server] threads` is now half the cores for every deployment, not only one with
  embedded interpreter lanes.** The half-cores rule was introduced for `embedded_language` lanes
  (p99 2.06 ms at twelve threads against 1.44 ms at six). Re-measured on the sibling-VM rig with
  12-core `attach`, the same rule wins there too, and for the same reason: a backend process is as
  much an extra runnable thread as an interpreted lane is, and `tokio`'s one-per-core default
  oversubscribes the box. With 12 attach workers and `/echo`, 6 threads answered 71–74k rps
  against 58k at the default, and at 8, 16, 24, 32, 48 and 64 workers `cores / 2` was best or
  within noise (w=64: 90.1k against 88.6k; w=48: 89.4k against 85.5k; w=32: 89.2k against 82.2k).
  Two threads collapses `attach` (~45k), so the rule stays a midpoint on the plateau rather than
  a fitted formula. A written `threads` is still used as written, `TOKIO_WORKER_THREADS` is still
  honoured when the key is absent, and `volucer check` now prints the resolved number and where
  it came from. `volucer-core`'s `ServerSettings::threads_for()` no longer takes a lane count;
  `volucer-server`'s `Dispatcher::lane_threads()` remains for status readers and tests but no
  longer sizes the runtime.

### Fixed

- **`epoch = "shared"` could not start a server at all.** `serve` dialled the shared epoch with
  `futures::executor::block_on`, and an `EpochReader` owns a `redis::aio::ConnectionManager` whose connect calls
  `tokio::spawn` — which panics with *"there is no reactor running, must be called from the context of a Tokio 1.x
  runtime"* under a future executor with no reactor. The panic happened before any listener bound, so every
  deployment that asked for a shared epoch died at startup. It is now dialled on a current-thread runtime of its
  own, on a thread that stays parked for the life of the process: the reader spawns its disconnection listener on
  whichever runtime was current when it connected, and a task only advances while its runtime is driven, so a
  runtime that were merely kept alive would have left reconnection lazy. **No unit test could have caught this** —
  the store suite drives a store, and `tests/epoch.rs` builds its readers inside `#[tokio::test]`, which supplies
  the reactor the real server did not. It was found by running two real `volucer serve` processes.
- **A purge and a clear never told the fleet, so a shared epoch only ever propagated bans.**
  `POST /cache/purge` returned `200 {"matched":1,"generation":1}` and `POST /cache/clear` returned its count, but
  neither called `CacheControl::publish` — only the ban route did. So with `epoch = "shared"` the counter never
  moved on a purge: the instance that answered removed the entry, every other instance kept serving it, and the
  answer was indistinguishable from success. `publish`'s default is a *no-op*, which is right for a local epoch and
  is why nothing noticed: a route that forgets the call and a deployment with nothing to publish look identical.
  Both routes now publish before answering, and a publish that fails is a `502` saying the invalidation reached
  *this process only* rather than a `200` implying the fleet is consistent.
- **A shared cache epoch could be published *downwards*, so a fleet forgot a purge.** `EpochReader::publish`
  wrote with a plain `SET`, which is last-write-wins, while every epoch is produced from its own process's
  `AtomicU64` — and those counters are per-process and unrelated. Two instances that have each purged once
  both produce `1`, a third that has been running produces `7`, and whichever publishes last decides. So a
  *slower* instance could overwrite a *higher* value: the shared counter moved from `7` to `1`, every entry
  stamped `2..=6` compared as fresh against it, and a process that started afterwards read the lower number
  and stamped its entries with it, so the next purge could not catch them. `observe_epoch` being monotonic
  did not help — it stops a *reader* walking back, never a *writer* publishing a smaller number. Publishing
  is now a compare-and-set, so the counter can only rise. `SET ... GT` is the one-command form and is
  unavailable on Redis 7.0.15 (`HELP SET` lists neither `GT` nor `LT`; `SET k v GT` is a syntax error), so it
  is a four-line script — the only Lua in the cache, and on the invalidate path rather than the hit path.
  The regression test fails with the old `SET` and passes with the script.
- **The `redis` cargo feature has not compiled since the unit-value migration.** `52f8d7b` turned
  every `read_timeout` from a millisecond integer into a `TimeSpan` and updated the default and the
  accessor, but left five `#[cfg(feature = "redis")]` sites comparing it to `0`
  (`config/validate.rs` twice, `volucer-server/src/dispatch.rs` twice) and two test assertions
  comparing it to `5000`. Because the feature is off by default, `cargo test` never saw it — so
  `cargo build --features redis`, which is what `cargo install volucer --features redis` runs, was
  broken while the default build stayed green. Fixed, and the same four `&Request` calls in
  `worker_pool.rs`'s Redis-lock test were corrected to the by-value signature `dispatch` has had.
  `cargo clippy --workspace --all-targets --features redis -D warnings` is now part of what this
  change was verified against, which is the check that would have caught it.
- **A `url-prefix` ban of `""` or `"/"` emptied every pool while skipping the confirmation
  `/cache/clear` requires for the same effect.** Both are prefixes of every path, so the route whose
  example bodies all look harmless was the cheapest way to trigger the thundering herd the clear rail
  exists to prevent. It is not a privilege escalation — both routes need `cache.ban` — but it now costs
  the same word.
- **`Surrogate-Key` and `Cache-Tag` were stripped from the stored copy and the cache's own answers but
  not from a bypassed response**, so a logged-in user's page still carried an origin's invalidation
  handles. The strip moved to where every response is settled, which is the one point a bypass, a `304`
  and an error page all pass through.
- **`volucer check` printed `waits up to 30s ms`** for a supervised origin, because `ready_timeout`
  became a duration carrying its own unit while the format string kept the old suffix.
- **The hop's cost was misquoted in `02-BACKENDS.md`, and the corrected figure is roughly half the
  throughput rather than 2.4%.** The section compared 151,735 against 155,468 and labelled them
  "`worker` mode (the hop, over a pipe)" against "`embedded_language` (no hop)". Both are real, and
  neither is either thing: `394b7e6` introduced 151,735 as **ePHPm's** `worker` arm beside this
  project's at 150,882, and `b3f3556` introduced 155,468 as this project's `worker` arm after the lane
  queue became a lock-free ring. The conflation is between `mode = "worker"` — an
  `embedded_language` memory model with no transport — and `kind = "worker"` — a separate process per
  slot reached over a pipe or socket, which *is* the hop. Re-measured on the rig with one client VM,
  medians of three rotated rounds, 48 slots for the process arms and 8 lanes for
  `embedded_language`: at `c=192`/`c=384` — ePHPm direct 149,085/155,278, `kind = "worker"` (pipe)
  83,888/87,913, `kind = "attach"` 94,525/93,249, `embedded_language` **156,518/152,710**. The hop is
  **about half the throughput** — 0.536/0.576 of the same server without a transport — where the
  earlier figure claimed 2.4%. The `embedded_language` result now supports the claim the section was
  making (level with ePHPm, 1.050×/0.983×) instead of asserting it from two numbers that both stayed
  inside one process. A null entrypoint isolates the rest: 50,661 rps against 47,525 for the real
  application, so the `worker` arm is capped by its frame round trip and not by its application.
- **The recommended `worker` transport was host-specific, and this rig reverses it.** `arms.sh`
  records the socket winning on front-end CPU (45.6 µs against a pipe's 56.4 µs, at 96 workers) on
  the strength of a pipe slot parking an exchange thread. At 48 workers and `c=384` here, two
  interleaved pairs each: `pipe` 82,160/82,128 rps at 5.51/5.52 front-end cores against `socket`
  75,221/75,835 at 4.49/4.47. The socket does deliver its promised core saving and still loses 9%,
  so the advice is "measure both at your own slot count" rather than a default in either direction.
- **`02-BACKENDS.md` said prefork was "not worth building" and described `volucer-php-host` as "the
  planned version of it".** It is built and measured now, so that section states what the mode buys
  (memory, crash isolation, a real SAPI) and what it costs (the hop this backend exists to remove)
  instead of predicting. The recommendation for `embedded_language` is unchanged — still ZTS — but it
  now rests on measurements rather than on an estimate, and it points at `attach` with `--serve` for
  anyone who wants process isolation *and* a real SAPI.

## [0.9.0] - 2026-12-13

`volucer-module` is published at a tagged version for the first time, so a host outside this
repository can depend on the ABI instead of a path inside it. The crate moved here earlier because a
manifest and an ABI are promises the **host** enforces, but no tag followed the move and the plugin
could only pin it by path — a pin that resolved from a stale lock and failed on a clean checkout.
`v0.9.0` is that tag.

This release carries the `embedded_language`, package-manifest and identity-metric work listed below,
plus the thread-default correction under `Changed`. Nothing in it changes the wire protocol or the
configuration format.

### Added

- **`expect_version` and `expect_module_api` on an `embedded_language` backend, so a deployment says
  which interpreter it meant.** `module` is a path, so by itself it accepts any build placed there: a
  plugin directory replaced by another version loads cleanly and serves traffic with an engine nobody
  chose, and the right engine beside extensions built against a different Zend module API fails to
  load them or resolves their symbols against the wrong engine. Both are checked against the module's
  own `vm_identity` report **before the engine starts** (`load_expecting`, not `load` then a check),
  because one engine per process means a wrong one that started cannot be replaced without restarting
  the listener. `expect_version` is an exact match — `"8.5"` is refused, since it would accept `8.5.1`
  and `8.5.13` alike. `volucer check` reports whether either is armed, and warns when neither is.
  Verified end to end: a mismatched module exits 1 with
  `reports version "1.0.0", and the configuration expects "9.9.9"`, and a matching one starts.
- **A test for the crash this backend trades away.** A native extension that crashes takes the
  listener with it — documented in the config module, in `volucer check` and in the backend docs, and
  until now asserted by nothing, so a `catch_unwind` added at the ABI boundary would have made every
  one of those warnings false with the suite still green. `tests/serve/embedded_crash.rs` spawns
  `volucer serve`, proves a normal request answers first, then drives a fixture script that calls
  `process::abort()` and requires the process to exit by signal. Verified by sabotage both ways:
  disabling the crash fails it, and containing it as a bailout fails it too.
- **The module's identity is exported as a metric.** `rr_http_embedded_module_api`, labelled with the
  language and version the module itself reports, so a swapped package is visible in a scrape rather
  than only in the startup log line.
- **A package manifest, owned by the host, and a check that a package matches it.** `Manifest`,
  `Package`/`discover` and `SUPPORTED_ABI` now live in `volucer-module` beside the ABI, because a
  manifest is a promise the **host** enforces — the numbers in it are compared against what the module
  reports, and the host is the side that refuses the mismatch. The plugin repository's `volucer-plugin`
  crate re-exports them rather than defining a second copy, which it had, with **no dependents at all**:
  the `php_api`/`zend_module_api`/`target` triple was validated by a crate nothing imported.

  Two shape changes came with the move, both of them bugs the old type had:

  - **`host` was required and `module` did not exist.** The type was written when the isolated host was
    the architecture, so a `mod_php`-shaped package had to name an executable that does not exist and
    was refused for the absence. Both artifacts are optional now, and which are mandatory follows from
    the capability: claiming `embedded` obliges a `module`, claiming `isolated_host` obliges a `host`,
    and declaring an artifact no capability would select is refused.
  - **`validate` never compared a claim to an artifact**, so a package that promised an interpreter and
    shipped nothing passed.

  `volucer_module::verify` then checks what `validate` cannot: it **loads** the module and compares
  `runtime`, `zend_module_api` and `language` against `vm_identity`'s answer, requires the shared
  engine beside the module (the rpath is `$ORIGIN`), and requires the file at `module` to be a shared
  object rather than a text file with the right name. `volucer check` runs it and **fails** on a
  finding rather than warning, because every other preflight finding is a legitimate intermediate
  state and a package that disagrees with its own binary is not. Verified against a real PHP 8.5.13
  build: a package missing its engine, and one whose manifest claimed `8.4.24`/`20240924`, were both
  refused by name; the matching one reported `php 8.5.13 (module API 20250925)`.

### Changed

- **The `embedded_language` lane pool's queue needs no lock, and `[server] threads` now accounts for
  the lanes.** Both address the same measurement: this backend's p99 in worker mode was worse than
  ePHPm's (2.07 against 1.70 ms) while its p50 was better. The queue was a mutex around the job list
  that every submit and every lane took, measured waiting 534 µs at p99 on submission — a convoy.
  It is now a bounded lock-free ring (Vyukov MPMC), which took throughput from 154,281 to 155,468 rps
  (+6%) and left p99 unchanged, so the lock was real but was not the tail.

  The tail was the thread count, and **the mechanism was measured rather than assumed**: per-request CPU
  is constant at every thread count (57.6 µs), while the time a request spends *waiting for a CPU* is
  14.4 µs at seven threads against 30.7 µs at twelve. A request needs a runtime thread and a lane
  resident at once, so a woken thread queued behind an unrelated runnable thread lengthens the request
  without occupying a core. It is **not** a runnable-thread total that should match the core count — at
  four threads there is exactly one thread per core and it is the worst configuration measured.

  An absent `[server] threads` in a process that has embedded lanes is now **half the cores** instead of
  one per core, a position inside a plateau that spans six to eight threads at four, eight and twelve
  lanes alike; a front-end with no lanes keeps `tokio`'s own sizing, and a written `threads` is never
  adjusted. Measured with the new default, rotated, three rounds: **164,905 rps, p50 0.72 ms, p99
  1.40–1.59 ms** against ePHPm's 149,425 / 0.79 ms / 1.69–1.92 — ahead on every measure.

  The queue is also **bounded** now (4 queued jobs per lane, at least 256), so memory is a function of
  configuration rather than of load; a full queue applies backpressure at submission instead of
  failing or dropping the request.

### Fixed

- **A module loaded from a package outside `PATH` failed on Windows with `ERROR_MOD_NOT_FOUND`.**
  `LoadLibraryExW(path, NULL, 0)` resolves a module's dependencies against the **process** search
  order, not against the module's own directory, so the engine beside the module was only found on the
  machine that built it — where the SDK also put it on `PATH`. The loader now passes
  `LOAD_WITH_ALTERED_SEARCH_PATH`. Measured both ways: the engine loaded fine from the same directory
  and the module did not, and with the flag the module loads on its own. The suite now passes with
  **no PHP directory on `PATH`**, which was impossible before. This crate's own comment asserted the
  opposite ("no flag is required here") and is corrected.
- **`verify` called a package "consistent" when its module could not be loaded at all.** The load
  failure returned early with only the engine-presence check, so a module that failed for any other
  reason — a missing transitive dependency, a wrong architecture, a truncated file — produced an empty
  problem list. Found by verifying a real package. A failed load is now its own finding.

## [0.8.0] - 2026-12-02

Install from the release archive or with the published container image. This **minor**
release adds the reload watcher, static-file extension controls, server-owned
WebSockets and upstream compression, and turns rolling restarts into a first-class
operation for every backend kind.

**One configuration change is required.** `[status.workers] allow` is now
`[status] allow`, and the old table is rejected by name. Move the key before the first
`[status.*]` table; permission names and route behaviour are unchanged.

Two behaviour changes are worth reading before upgrading. Route `path_prefix` matching
now respects segment boundaries, so `/private` no longer matches `/privatex` — define
separate routes if you relied on the prefix matching. And static-file extension
serving is now explicit: `[server.static_files.extensions]` decides what `deny`,
`skip` and `only` mean, and the `.php` guard still takes precedence.

### Added

- **`[server.static_files.extensions]`** controls which extensions the static layer serves:
  `deny` returns `403` with `Cache-Control: no-store` without contacting the backend; `skip`
  passes requests to the backend; `only` serves listed extensions and passes others through
  rather than returning `404`. Unlisted extensions retain existing behavior. `deny` and `only`
  cannot overlap; `skip` combines with either. The `.php` guard takes precedence. RoadRunner's
  `forbid` and `allow` names are accepted as warned aliases; lists may also be placed directly
  on `[server.static_files]`. `php` and `.php` normalize to the same entry. See the
  [static-file guide](docs/04-STATIC-FILES.md#which-extensions-may-be-served).
- **`[server.reload]` / `[sites.<name>.reload]`** poll for file changes; `on_change` selects
  `"roll"` (default, `SIGUSR2`), `"reload"` (`SIGHUP`), `"both"`, or `"log"`.
  No table means no watcher. Site watchers roll only their selected backends; `backends`
  uses `RespawnSelector` syntax and replaces the derived set. Directories resolve relative to
  the config file; missing directories are warned about but still watched. `ignore` matches
  path components. Polling needs no filesystem-event dependencies and works on network
  filesystems. `volucer check` reports each site's watcher and selected backends. See the
  [operations guide](docs/11-OPERATIONS.md#reloading-on-file-changes).
- **Server-owned WebSockets.** The `volucer-websocket` crate adds endpoints for `worker`
  and `attach` backends without reserving a worker slot per idle connection. `open`,
  `message`, and `close` events are delivered as worker requests; handler replies become
  frames, with status lines and headers removed. Applications can publish, close, join
  channels, and inspect connections through `websocket.*` over worker channels or `[rpc]`.
  The handshake validates endpoint settings and advertises capability. Supports HTTP/1.1,
  RFC 8441 over HTTP/2, and extended CONNECT over HTTP/3. Volucer handles protocol pings
  and close handshakes; queues default to 32 frames, and slow clients close with `1011`. See the
  [backend guide](docs/02-BACKENDS.md#server-owned-websockets) and
  [operations guide](docs/11-OPERATIONS.md#websocket-connection-and-file-descriptor-limits).
- **WebSocket proxying to `upstream` origins.** Volucer forwards the handshake and relays
  frames without parsing them. Each tunnel uses one `max_connections` slot and two file
  descriptors for its lifetime; the listener records duration and transferred bytes.
  HTTP/2 clients are supported, but origins use a separate HTTP/1.1 connection. HTTP/2-only
  origins are rejected; set `[backends.<n>.tls] http2 = false` to disable negotiation.
  RFC 8441 to origins is not supported.
- **Compression for eligible `upstream` responses.** Responses with `Content-Length` at or
  below `stream_threshold_bytes` can be buffered and compressed. Chunked, encoded, ranged,
  non-2xx, already-compressed, or length-mismatched responses pass through unchanged.
- **Route `strip_prefix`.** Removes a matched `path_prefix` before forwarding, preserves
  the query, and maps an exact match to `/`. It matches segment boundaries and is
  refused on static, redirect, `spawn_cgi`, and `external` routes.
- **`[server.proxy] forwarded_for = "append" | "replace"`.** `append` remains the default;
  `replace` discards client-supplied `X-Forwarded-*` values and writes the resolved address.
  `volucer check` reports the mode, and preflight warns when an upstream may trust a
  client-supplied address.
- **Per-backend `strip_headers`.** Removes configured client headers before forwarding,
  for either front end and any backend kind. Blank, repeated, and server-required names
  are rejected. Stripping `X-Forwarded-For` occurs before Volucer writes its resolved value.
- **`[backends.<n>.tls] http2`.** HTTP/2 is enabled by default for HTTPS origins; set it to
  `false` to offer only HTTP/1.1.
- **Consistent FastCGI client-address resolution.** One resolved address is used by logs,
  IP rate limits, access rules, `REMOTE_ADDR`, and `X-Forwarded-For`. A supplied
  `REMOTE_ADDR` takes precedence; otherwise `[server.proxy]` determines the address.
- **`upstream` timeouts.** `request_timeout_ms` limits response-head time (504 on expiry);
  optional `stream_idle_timeout_ms` limits gaps between body frames, not total duration.
  Both default to no timeout; zero is invalid.

### Changed

- **Route `path_prefix` matching now respects segment boundaries.** `/private` no longer
  matches `/privatex`, consistent with `strip_prefix`. To retain the old behavior, define
  separate routes or specify the longer prefix.
- **Large integration suites are split into selectable modules.** The serve suite retains
  its 55 tests and the HTTP front-end suite its 93, with test names and bodies unchanged.
  Select tests with filters such as `--test serve -- reloads` or `--test frontend -- worker`.
- **Per-site and per-route rate limits.** `[sites.<n>.rate_limit]` and route `rate_limit`
  add independent buckets alongside the process limit. They can narrow, not loosen, the
  allowance; route limits replace site limits. Tracked tokens survive `SIGHUP`.
- **`volucer workers list`.** Displays `GET /workers` status; `--wide` includes global
  indexes and `--json` returns the response. Requires `[status] allow = ["workers.list"]`.
- **Graceful `spawn_cgi` rolls.** A successor starts on a versioned address before the pool
  switches over; the old master drains accepted requests before stopping.
  `overlap_slots` (default `1`) limits extra processes, and `drain_timeout_ms` defaults
  to `request_timeout_ms`. A failed successor leaves the current generation running.
- **Rolls cover every backend kind.** `SIGUSR2` and service-control rolls now use the
  dispatcher, including `spawn_cgi`, `external`, and supervised `upstream` backends.
- **Targeted rolls.** `volucer workers restart` accepts backend or slot selectors
  (`app`, `app.3`, `app.*`, `fpm,app`) and repeated `target` query parameters. Unknown
  targets are rejected; unselected slots are not counted as skipped.
- **`spawn_cgi` pools support listing and reset.** `GET /workers` reports their slots, and
  `workers.reset` can target them.
- **`external` backends support `reload` and `reload_timeout_ms`** to run a configured
  service reload command during a roll.
- **Worker grants use `[status] allow`.** The old `[status.workers] allow` is rejected;
  see the upgrade note below.
- **Roll and status reporting is more precise.** Requests skip `spawn_cgi` slots while
  they have no listener; supervised `upstream` rolls warn that in-flight requests may be
  lost. `RespawnReport` adds `skipped_replacing` for completion checks.
- **Windows service support.** `volucer service run`, `install`, `uninstall`, and `control`
  manage the service. SCM stop and preshutdown stop it; parameter changes reload it, and
  user control 128 rolls it. `STOP_PENDING` checkpoints let SCM wait through the drain period.
- **Supervised `attach` deployments.** `[backends.<n>].command` lets Volucer start and roll
  an attached pool's master, configured with `working_dir`, `env`, `ready_timeout_ms`,
  `restart_limit`, and `restart_backoff_ms`. See
  [Deploying an attached pool](docs/14-DEPLOYING.md#deploying-an-attached-pool).
- **Worker boot IDs.** Workers report the master's Unix-millisecond `boot_id` in the
  handshake and `GET /workers`; older SDKs use `0` (unknown).
- **`request_timeout_ms` is configurable for `attach` backends.**

### Upgrade notes

- **Move `[status.workers] allow` to `[status] allow`.** Place the key before the first
  `[status.*]` table:

  ```toml
  [status]
  listen = "127.0.0.1:2114"
  allow = ["workers.list", "workers.restart"]
  ```

  The old table is rejected by name; permission names and route behavior are unchanged.

### Fixed

- **WebSocket upgrades to HTTPS origins use a dedicated HTTP/1.1 connection.** HTTP/2-only
  origins return a clear 502; `h2c` negotiation is also handled correctly.
- **The HTTP front-end origin fixture sends `Connection: close`** after its response,
  preventing reuse of a closed socket.
- **Failed successor startup is reflected in roll completion and exit status;** retry
  advice is omitted when retry cannot help.
- **Attached-pool hand-over documentation specifies platform-specific relay forms.**
- **Rolls report stale slots still connected to a predecessor.** Completion is false and
  `volucer workers restart` exits with status 1.
- **Attached-pool shutdown closes worker connections directly,** without per-slot waits
  for liveness signals.
- **Rolls wait up to 30 seconds for busy slots** before reporting them, allowing more
  slots to migrate during hand-over.
- **Preflight recognizes attached pools** granted through `[status] allow`.
- **Hand-over state resets when a predecessor retires.** Later rolls reuse the successor,
  preserving connections for slots that have not migrated.

## [0.7.0] - 2026-11-19

Read _Changed_ before upgrading: error pages became a site-level table, and a page is now
typed by its own extension.

### Added

- **`[server.error_pages]` works per site, per class, and behind nginx.** A site states only the
  pages it wants to differ, and inherits every other key from the deployment's table — the merge
  happens before wildcards expand, so a server `"404"` still wins over a site that only broadened
  with `"4xx"`. Keys accept a class (`"4xx"`, `"5xx"`) and `"default"`, so one page can answer a
  family instead of five near-identical files. A configured page is typed by its own extension
  (`.html`, `.json`, `.txt`, `.xml`), which is what makes this usable for an API site. The FastCGI
  front end honours the same tables, so a deployment behind nginx no longer answers a `404`, a `403`
  or a `502` with a `volucer:` line, and the HTTP/3 body-too-large refusal goes through the same
  renderer as every other error. See [Error pages](docs/06-OBSERVABILITY.md#error-pages).
- **`examples/docker/`: two complete, CI-verified image recipes.** `Dockerfile.ubuntu` (294 MB)
  and `Dockerfile.alpine` (98 MB) build a `worker`-ready image with PHP 8.5, Composer and the
  published binary. `verify.sh` starts the image, waits for its health check, and serves a real
  request, so a package renamed upstream or a `COPY` whose source moved fails a pull request
  rather than a user's first `docker run`. A new `Examples` job in `ci.yml` runs it against both.

### Fixed

- **A site's relative `document_root` is absolutised.** It never was, despite the field's own
  documentation: the command line absolutised the default site's root and stopped there. A site
  writing `document_root = "shop"` therefore handed a relative path to `SCRIPT_FILENAME`, and
  because `php-cgi` `chdir()`s into the directory of the script it executed, the second request
  onwards answered `No input file specified` — the exact failure the default site's rule exists to
  prevent.
- **The static layer's `403` and `404` carry `Cache-Control: no-store`.** They carried no caching
  directive at all, so a refusal was _heuristically cacheable_: a URL that missed once could keep
  missing for a client long after the file was deployed.
- **A configured error page that cannot be read answers with plain text rather than an empty
  body.** The static layer's substitution sent a bare status with no body, which a client cannot
  tell from a truncated response; it now falls back to the same page the other error path sends,
  with the status preserved.
- **Error-page keys are normalised on load.** Validation accepted variants such as `"4XX"`,
  `"DEFAULT"` and `" 502 "`, but lookup used canonical keys, so these entries never matched.
  Normalisation now applies to both `[server.error_pages]` and site overlays.
- **Plain-text error fallbacks preserve status headers.** When a configured `429` page is missing,
  the fallback now keeps `Retry-After` and `Cache-Control: no-store`, preventing premature retries
  against an empty bucket.
- **The FastCGI front end sends `Cache-Control: no-store` for every error it generates.** It was
  set only for the `413` and the `429`, so a `403` or a `502` behind nginx was heuristically
  cacheable while the same status over HTTP was not.
- **A configured page is written byte for byte over FastCGI.** Formatting the body into a `String`
  replaced every non-UTF-8 byte with `U+FFFD`, corrupting an XML page in a single-byte encoding —
  which the HTTP path served intact.
- **An error page comes from the generation its site was resolved from.** The site name was taken
  from the request's snapshot but the page from whatever `SIGHUP` had installed since, so a reload
  in between could pair one generation's site with another's table, or lose the page entirely if
  the site had been removed.

### Changed

- **Windows static-file requests now open the file once**, avoiding a separate `stat` handle.
  At c=100, `/index.html` throughput rose from 10,107 to 14,550 rps; twelve distinct URLs rose
  from 22,177 to 27,583. A `304` still uses only `stat`. Unix retains `stat` first: the change
  was within noise there, and opening before `fstat` could block on a FIFO. See
  [Cost](docs/04-STATIC-FILES.md#cost).
- **The documented PHP image recipe is Ubuntu, not the official `php` image.** The official
  `php:8.5-cli-bookworm` keeps a 330 MB compiler toolchain so that `docker-php-ext-install`
  works, and leaves a PHP compiled with its headers in place; a `worker` image built on it is
  819 MB. The same image on `ubuntu:26.04` + `php8.5-cli` is 229 MB, and the full recipe with
  `mbstring`, `curl`, `xml`, `sqlite3`, Composer and the application is 294 MB — about a third,
  and 71 MB instead of 189 MB to pull. Ubuntu 26.04 carries PHP 8.5 in its own repositories, so
  the change needs no third-party repository. See
  [Adding PHP to the image](docs/11-OPERATIONS.md#adding-php-to-the-image).
- **`pcntl` needs no install on Ubuntu, and the docs now say so.** Ubuntu compiles `pcntl`,
  `posix`, `sockets`, `shmop` and the SysV IPC extensions into `php8.5-cli`, so the `attach`
  backend works out of the box; the official image needs `docker-php-ext-install pcntl`. The
  reverse is also recorded: the official image bakes in `mbstring`, `curl`, `dom`/`xml*`,
  `sqlite3` and `mysqlnd`, which are separate `php8.5-*` packages on Ubuntu, so neither
  extension list is a superset of the other.

### Fixed

- **The operations guide described the runtime wrongly, and its sizing advice was scoped to one
  backend shape.** "Volucer runs one multi-threaded Tokio runtime" is not true: there is one per
  async listener (HTTP, HTTPS, HTTP/3, and the status listener's own two-thread pool) plus one per
  `attach`/socket pool, so `TOKIO_WORKER_THREADS` is multiplicative and the documented "pick 4–8"
  range could over- or under-size a deployment by a factor of two. The section now says so, adds
  the thread count a real process holds (18 at the default and 10 with `TOKIO_WORKER_THREADS=4` on
  a 12-core host with one listener), and reports a second sweep on an `upstream` front-end where
  the opposite conclusion holds — shrinking the runtime there costs throughput rather than buying
  it. That is also the stated reason the default is unchanged: no single clamp is right for both
  a front-end waiting on a process pool and one that is CPU-bound itself.
- **The old recipe could not run `composer install`.** Composer unpacks `dist` archives with
  `ext-zip` or an `unzip` binary, and the documented Dockerfile installed neither, so it failed
  with "The zip extension and unzip/7z commands are both missing" on any real application. Both
  example recipes now install `unzip`, and Alpine also needs `php85-phar` — Composer is a
  `.phar` and refuses to start without it, which Ubuntu's `php8.5-cli` provides but Alpine's
  `php85` does not.

## [0.6.0] - 2026-11-08

This is the release the published benchmark pins: the numbers in
`volucer-competition` are produced by this tag, so the table describes the artifact
`cargo install` gives you rather than a working tree near it.

Read _Changed_ before upgrading. Two defaults flipped and one public field is gone.

### Added

- **`measure_wait`, opt-in slot-contention reporting.** A `worker` or `attach` backend now collects how long each request waited for a slot only when asked to, and the shutdown summary says `wait not measured` when it did not. See _Changed_ below for why the default flipped.

### Performance

- **A worker frame never reaches the peer half-written.** `send_frame` wrote the header and the payload with two `write_all` calls. Under a `BufWriter` the second does not append to the first — `tokio` hands a write larger than the space left straight to the socket while still holding the first in its buffer — so the peer could see the payload before the header. The two slices now go out as one `IoSlice` pair, which fixes the ordering. The short-write tail is handled explicitly: a payload larger than the socket send buffer returns a partial count, and ignoring it would desynchronise the frame stream instead of failing.
- **A response body is read into the body, not into a temporary.** `read_frame` allocated a `vec![0u8; len]` per frame and every response loop then copied the bytes a second time with `extend_from_slice`. The read is now split into `read_header` (which validates everything refusable — checksum policy, length — before the payload is touched) and `read_payload`, so a body frame's bytes are read straight into the `Vec` the response keeps. One allocation and one copy of the whole body removed per request, with the destination truncated back on any error so a rejected frame leaves no trace. Measured on `/items` at 32 workers: **+1.7%**; on `/echo` (a 5-byte body, nothing to copy) it is neutral, which is what the mechanism predicts.
- **`spawn_cgi` awaits its exchange instead of parking a runtime thread.** It was the last backend on the blocking path because its exchange is owned by a supervised slot admitted through a `Condvar` — on the HTTP front-end that thread is a runtime thread, so twelve concurrent requests parked all twelve and nothing was left running to release one. The slot now keeps its admission count and gains a `Notify` beside the `Condvar`, so an awaited request waits on the count rather than on a thread.
- **Every awaited read is bounded.** `prepare_for_async` clears `SO_RCVTIMEO` (a pending `epoll` operation against a receive timeout is documented to panic), so on the awaited path the deadline has to be a `tokio::time::timeout`. Without one, a backend that accepts a request and never answers held the future, the permit and the connection for ever.
- **Static files no longer take two blocking-pool hops per request.** `decide()` sent one `statx` to `spawn_blocking` because `plan()` is synchronous; the hop cost far more than the work (a dispatch, two thread wakeups and a `Mutex` handoff). Sampling `GET /<file>` at 1,512 B and c=96 put 31% of that layer's own CPU in `_raw_spin_unlock_irqrestore`, reached through `futex_wake` — the hop, not the syscall. A slice of 256 KiB or less is now read with a single `pread` on the calling thread and handed to `hyper` as one in-memory frame, which is also the shape a small response wants. `STREAM_CHUNK` rose from 64 KiB to 512 KiB, because a large file paid 16 reads per MiB.
- **No request identity is minted when nothing consumes it.** A deployment with no `[server.access_log]` and no `[telemetry]` — the default — paid for a full request identity per request and discarded all of it: 16 random bytes for the id, 16 for a trace id, 8 for a span id through one `getrandom` per 64 ids, plus six `String` copies of `method`, `target`, `protocol`, `host`, `user_agent` and `referer`.
- **The compression header view is not built when nothing compresses.** `from_cgi` assembled a temporary `HeaderMap` — a new map plus a clone of every response header — purely to decide whether to compress, then built a second one for the response. `compress` returns `Unchanged` immediately when the feature is off or the body is under `min_length`, so with `[server.compression] enabled = false` that map was allocated and dropped on every request.

### Changed

- **Slot waiting is no longer measured unless configured to be.** The pool timed every request twice — on acquisition and on completion — to fill counters whose only reader is the exit summary, so a deployment that never looked paid two clock reads per request for nothing. On a host whose clocksource is not TSC (`xen` on a virtual machine, which is the ordinary case) `clock_gettime` is a **syscall at ~245 ns** rather than a vDSO call, which put a real cost on the request path. Set `measure_wait = true` on a `worker` or `attach` backend to get the mean and p50/p99 back; the report distinguishes "not measured" from "measured, and it was zero".
- **`Response::duration` is gone.** Both the worker pool and the FastCGI clients timed every backend exchange and stored the result in a public field that nothing in this workspace read. The timing went with the field. `ResponseStream::head_duration()` remains.

## [0.5.0] - 2026-11-04

### Added

- **Idle worker keepalives.** Set `idle_ping_ms` to keep idle worker connections alive. It is off by default and only applies to workers that advertise `answers_ping`; the PHP SDK supports it.
- **Upstream connection pooling.** Connections to `upstream` origins are now reused. Set `idle_timeout_ms` to control how long idle connections remain open (90 seconds by default); use `0` to disable pooling.

### Changed

- **FastCGI backend exchanges are awaited asynchronously.** `external` backends no longer hold a blocking-pool thread while waiting for a response, including when streaming. `spawn_cgi` continues to use the blocking path.
- **Connection limit.** `[server] max_connections` defaults to `512`; excess connections are closed immediately without an HTTP response. Set it to `0` for no limit, and ensure the process file-descriptor limit is high enough.
- **More efficient request handling.** Attached and socket-transport workers are awaited asynchronously; script checks avoid blocking when unnecessary. Unix builds use jemalloc, and request/trace IDs use a per-thread random stream. The pipe transport is unchanged.

### Fixed

- **Connection-limit handling.** Refused connections no longer leak capacity; `max_connections = 0` correctly disables the limit. Refusal warnings are rate-limited during bursts while exact rejection counts remain available in stats, metrics and shutdown logs.
- **Worker calls on awaited connections.** Calls to server services such as `kv`, `lock` and `jobs` now work for awaited workers.
- **Request streaming on awaited connections.** Fix a runtime panic that caused requests to streamed-body workers, including `attach` workers, to fail with `502`.
- **Worker-pool throughput.** Cache streamed-request capability per pool and refresh it when workers are replaced, avoiding repeated slot locks on each request.

### Documentation

- **Runtime sizing and single-process scaling.** The [operations guide](docs/11-OPERATIONS.md#sizing-the-runtime) covers `TOKIO_WORKER_THREADS`; its [scaling section](docs/11-OPERATIONS.md#scaling-a-single-process) documents core scaling and the `max_connections` and child-count limits.

### Upgrade notes

- **Upstream connections are pooled by default.** Set `idle_timeout_ms = 0` to disable reuse and restore one connection per request.
- **No configuration migration is required.** No keys were removed or renamed. `idle_ping_ms` defaults to `0` and only affects workers that advertise `answers_ping`; `idle_timeout_ms` applies only to `upstream` backends.
- **Review custom `max_connections` values.** The default remains `512`; lower limits close excess connections without an HTTP response, while limits raised to compensate for the fixed slot leak can be reduced. See [Scaling a single process](docs/11-OPERATIONS.md#scaling-a-single-process).

## [0.4.0] - 2026-11-02

### Added

- **Access controls and custom error pages.** Client-address allow/deny rules and status-specific pages for server-generated errors.
- **AMQP job queues.** The optional `amqp` feature adds RabbitMQ as a job driver and passes queue arguments to the broker.
- **Backend response streaming and file offload.** Responses larger than `stream_threshold_bytes` are relayed as a stream. Backends can serve files through `X-Sendfile` or `X-Accel-Redirect`.
- **Configuration file names.** `.volucer.toml` is accepted and answered with `404` by the static layer, so it can sit inside the document root. `VOLUCER_CONFIG` selects a file without `--config`. `volucer.toml` takes precedence when both names exist. Resolution order: `-c`, the subcommand variable (`VOLUCER_HEALTH_CONFIG`, `VOLUCER_STATUS_CONFIG`), `VOLUCER_CONFIG`, then the default names.
- **Configuration includes and CLI overrides.** `include` splits configuration across files. `-o` updates array-of-table entries.
- **Deployment guidance.** Container PHP setup and end-to-end rolling deployments are documented.
- **HTTP/3 and gRPC over QUIC.** The optional `http3` feature adds an HTTP/3 listener with gRPC requests and trailers.
- **Live tests against real origins.** The opt-in suite (`VOLUCER_LIVE=1`) covers public certificate chains, ALPN-negotiated HTTP/2, and real response shapes. It runs daily in CI, where a skipped test counts as a failure.
- **Rolling worker restarts.** `volucer workers restart` replaces idle workers one at a time, so a deploy does not drop a request. It reports why a sweep is incomplete.
- **Graceful shutdown.** A stop drains in-flight requests for `shutdown_timeout_ms` before exiting, instead of dropping them.
- **Route redirects and roots.** Redirects can use `{path}`, `{rest}` and `{query}`. Routes can mount a directory with `root`.
- **RPC clients for non-worker backends.** FastCGI and HTTP applications can use worker services. The Python and Ruby SDKs include RPC clients.
- **Server operations settings.** Backend `request_timeout_ms`, `[server] max_connections` and `shutdown_timeout_ms`. `access_log.path = "-"` writes logs to stdout.
- **TLS documentation.** States that client-certificate authentication is unsupported and lists the available service-to-service authentication options.
- **Tracing controls.** Trace sampling and backend `traceparent` propagation. Access-log entries include the trace ID.
- **Unix-socket listeners.** HTTP and FastCGI front ends can listen on Unix sockets.
- **Virtual hosting to HTTP/2 origins.** `preserve_host = true` on a backend sends the client's name in `:authority`. See [02-BACKENDS.md](docs/02-BACKENDS.md).
- **Worker request and response streaming.** Request bodies stream to capable workers and uploads spool to disk. PHP worker mode populates `$_POST` and `$_FILES` and keeps `$request->body`. Workers can send unknown-length responses incrementally using the `STREAMED` flag. PHP's `StreamedResponse` supports downloads and server-sent events.
- **Worker restart diagnostics.** `volucer workers restart` reports why a restart sweep is incomplete.

### Changed

- **Backend selection.** A single configured backend no longer requires `default_backend`.
- **Configuration format.** Configuration is parsed as TOML 1.1, so an inline table may span lines and end with a trailing comma.
- **Configuration reload.** `SIGHUP` reloads configuration only. `SIGUSR2` restarts workers to load updated application code.
- **One status listener.** `[metrics]` and `[status]` are replaced by `[status]` with a single `listen`, and the exposition lives at `[status.metrics]`. The Prometheus endpoint used to name an `address` of its own for the same socket; two settings for one fact could only be reconciled by refusing a file where they disagreed.
- **Worker control is granted per method.** `allow_worker_reset` becomes `[status.workers] allow = ["workers.list", "workers.restart"]`, so a deployment can expose the list without the lever.
- **Service grants can target individual methods**, including worker-control methods. `attach` backends validate their service lists, and `volucer check` displays them.
- **Worker gate.** A missing gate now fails closed.
- **Worker reset.** `workers.reset` is refused for backends without a worker pool.
- **Validation.** `[status].listen` rejects Unix sockets. The metrics path cannot shadow a built-in listener route.
- **RPC errors.** Refused gRPC calls return `PERMISSION_DENIED` instead of HTTP `403`.

### Upgrade notes

- **`[metrics]` and `[status] address` move under one listener.** A file carrying either the old
  `[metrics]` table or `[status] address` is refused at startup with a message naming the
  replacement, rather than `unknown field 'metrics'`. Write `[status] listen` and, if you exposed
  Prometheus, `[status.metrics]`.
- **`allow_worker_reset` becomes a method list.** `[status] allow_worker_reset = true` is refused;
  write `[status.workers] allow = ["workers.list", "workers.restart"]`. A method left out of the
  list has no route at all, so an upgrade does not gain a mutation surface it was not given.

### Fixed

- **HTTP/2 virtual hosts.** Origins reached over HTTP/2 received the dialed address instead of the client's name, because the name travels in `:authority`. HTTP/1.1 was not affected. Use `preserve_host = true` on the backend to send the client's name. It is opt-in because origins that validate their own name answer foreign names with `421 Misdirected Request`.
- **HTTP/2 site selection.** The request host is resolved from either `Host` or the URI authority, including for redirects and CGI variables.
- **HTTP/3 upstream requests.** Inbound HTTP/2 and HTTP/3 versions are mapped to a version the upstream client supports.
- **AMQP publishing.** Unroutable mandatory publishes are treated as failures. The default virtual host in AMQP URLs is parsed correctly.
- **Worker startup diagnostics.** A worker that exits during startup has its `stderr` logged at `warn` instead of `debug`, so the error is visible at the default log level.
- **Worker stream truncation.** A response that ends without `LAST` is reported as truncated, and its worker is not reused.
- **Worker reset routing.** `workers.reset` reaches its registered service.
- **Skipped tests.** `VOLUCER_E2E=1` is honored by every suite that can skip, via the shared `volucer-testkit` crate. A skip for a missing capability fails under this setting. A skip for port contention does not.
- **Graceful-stop tests on macOS.** The tests now run on all Unix platforms, not only Linux.
- **Stale SDK checkouts.** `volucer-testkit::require_example_routes` checks the routes a test drives and names the checkout when one is missing.
- **Cache TTL.** File-backed cache entries keep sub-second TTLs.
- **Concurrency tests.** The prefork test measures request overlap instead of machine-dependent timings.
- **KV batch keys.** `kv.getMultiple` and `kv.setMultiple` decode keys the same way as single-key methods.
- **Metrics exposition.** Declared metrics render their HELP and TYPE metadata before they have samples.
- **Route precedence.** Ties select the earlier configured route.
- **Trace sampling.** Unsampled flags are preserved on export. Requests without a parent `traceparent` are handled correctly.
- **Documentation.** The route-loop explanation and CLI override guidance for arrays of tables and maps are corrected.

### Security

- **Dependency advisories.** Adds `cargo-deny` and resolves three vulnerabilities in the dependency graph.
- **RUSTSEC-2026-0592 (`url`).** `url` 2.5.8 reached through `redis` overflowed the stack in
  `Url::origin()` on a `blob:` URL nested deeply enough, which aborts rather than unwinds. Raised
  to 2.5.9, where a `blob:` origin is opaque unless its inner scheme is `http`, `https` or `file`,
  and the recursion is gone.
- **HTTP/3 header limits.** Header-section size is bounded to mitigate the unpatched `h3` amplification issue (hyperium/h3#379).
- **PEM parser advisory.** RUSTSEC-2025-0134 (unmaintained PEM parser) is recorded in `deny.toml`. Migration to `rustls-pki-types` is tracked separately.

## [0.3.0] - 2026-10-26

### Added

- **Container images are published to `ghcr.io/<repository>`.** Every `v*` tag pushes a
  multi-architecture manifest list (`linux/amd64` and `linux/arm64`) of both the `scratch`-based
  musl image and the Debian-based glibc image, so `docker pull ghcr.io/sailantis/volucer:latest`
  works without a checkout or a Rust toolchain. `musl` is the recommended image and takes the
  unsuffixed tags (`0.3.0`, `0.3`, `latest`); `glibc` always carries a suffix (`0.3.0-glibc`,
  `latest-glibc`), so a bare pull cannot resolve to the base image by accident. `latest`
  deliberately does not move for a pre-release tag. The images are pushed by digest during the
  build and tagged only in a final job that depends on the release being published, so a
  half-built multi-architecture tag is impossible. The package is created private and has to be
  made public once after the first release. See
  [Docker operations](docs/11-OPERATIONS.md#pulling-a-published-image).
- **The `musl` Docker stage builds for `arm64` as well as `amd64`.** The Rust target is derived
  from `TARGETARCH`, so `docker build --platform linux/arm64 --target musl` produces an
  `aarch64` binary; an unsupported architecture is a build failure rather than a mislabelled
  image. `docker build --target musl` is unchanged on both architectures. Two corrections to
  what the docs used to say came out of building both: the Dockerfile has to be named with
  `-f packaging/docker/Dockerfile` (it is not at the context root), and a `scratch` image is
  23 MB on amd64 and 21 MB on arm64.
- **`packaging/docker/smoke-test.sh`** runs an image and checks both halves of what it claims:
  that the binary runs, and that the `HEALTHCHECK` answers `healthy` for a serving container and
  fails against a closed port. It takes a tag or a digest, so the release runs it against exactly
  what it published. A new `docker` job in `ci.yml` runs it on both images for every push, so a
  broken `HEALTHCHECK` no longer waits for release day to be discovered. It also works from Git
  Bash on Windows, where `mktemp -d` and `docker exec /path` need translating - the script
  converts the bind-mount path with `cygpath`, and refuses to let a path-mangled `exec` count as
  the negative case passing.
- **`--root`, `--worker`, `--fcgi` and `--concurrency` in the same quick-start shape.** `--root`
  aliases `--document-root`, and `--php-cgi`, `--worker` and `--fcgi` each declare a default
  backend in one flag: `--php-cgi [PATH]` a `spawn_cgi` pool driven by `php-cgi`, `--worker
COMMAND` a resident worker, and `--fcgi COMMAND` any FastCGI server with `{address}`. `--workers
<N>` sizes whichever was chosen and requires one of them; `--concurrency <N>` is how many
  requests one `--fcgi` slot serves at once, and is refused for the other two. Two backend flags
  at once is a usage error. `--fcgi` also implies "only real files", because a WSGI or Rack
  program is not `index.php`. `volucer check` accepts the same flags, and its preflight now takes
  the resolved front controller rather than reading the table alone, so neither command warns
  about an `index.php` the deployment is not using. Nothing is detected without a flag.
- **A bare `spawn_cgi.binary` is resolved like a `command` program.** A value containing no path
  separator is looked up in the PHP search directories — `PATH` first, then the conventional
  install locations, with `PATHEXT` on Windows — so `binary = "php-cgi"` and
  `command = "php-cgi -b {address}"` find the same file, and `check` no longer lists a binary it
  found directly above a warning that it does not exist. A value with a separator is still used
  as a path, so every existing configuration is unchanged. `check` and the pool share one
  resolver, and `check` prints the path that will actually run.
- **`redirect_to_https` is configurable per site** and inherits `[server]` by default. Internal
  HTTP-only sites can disable redirects; enabling the setting when the site's protocols exclude
  `http` or `https` is rejected.
- **HTTP Strict Transport Security (HSTS)** is configurable in `[server.hsts]` and
  `[sites.<name>.hsts]` with `max_age_s`, `include_subdomains`, `preload` and `enabled`; sites
  inherit each unset key. The header is sent on every TLS response, including errors, never on
  cleartext or FastCGI. Invalid or unusable policies are rejected (including missing TLS/host,
  unsupported HTTPS, zero max-age, or preload without subdomains and a one-year max-age).
  `volucer check` shows resolved policies and warns when one site's subdomain policy covers another.
- **Sites can be restricted by local address and protocol.** `[sites.<name>].addresses` accepts
  addresses or CIDRs, and `.protocols` accepts `http`, `https` or `fastcgi`; both are matched
  before `Host`. Sites without `hosts` can serve as defaults for their addresses.
  `volucer check` reports these settings. See
  [Routing and Sites](docs/03-ROUTING-AND-SITES.md#binding-a-site-to-addresses-and-protocols).
- **`serve` and `check` can configure the server from CLI overrides.** Repeat `-o`/`--override
KEY=VALUE`, or use `--listen` and `--fastcgi`; `-c`/`--config` is optional when the default file
  is absent. Without a file, settings come from the overrides. They are applied to the TOML table
  and parsed once, preserving TOML types, environment expansion and unknown-key validation.
  Shorthand options apply before overrides, so overrides take precedence. An explicitly named
  missing config remains an error. Without a config, relative paths resolve from the working
  directory (shown by `check`), and `SIGHUP` reapplies the overrides. Arrays of tables and maps
  remain file-only.
- **`volucer health`** checks a configured status or metrics endpoint, with `--url`, `--ready`,
  `VOLUCER_HEALTH_URL` and `VOLUCER_HEALTH_CONFIG` support. Wildcard listeners use loopback;
  missing endpoints, HTTPS URLs and non-2xx responses fail with diagnostic output.
- **Docker health checks** run `volucer health` in both images. The release workflow tests healthy
  and failing probes.
- **`.dockerignore`** excludes `.git/` and `target/` from Docker build contexts.
- **Generic `spawn_cgi` commands** support an address placeholder or `VOLUCER_FCGI_ADDRESS`,
  `concurrency`, and TCP. They are mutually exclusive with `binary`; invalid commands fail at
  startup. Process supervision and recycling work with either driver.
- **`spawn_cgi.working_dir`** sets the working directory for non-PHP applications.
- **Changelog** documents releases; the operations guide links to it.
- **Configuration environment expansion** supports `${NAME}`, `${NAME:-default}` and `$$`.
  Unset variables without defaults and values containing newlines or NUL bytes fail at load time.
- **`[server.env]`** provides environment variables to spawned processes; backend values override
  it. Names are preserved, `attach` processes are unaffected, and invalid names fail at startup.
- **Worker gRPC services can be discovered from `.proto` files or directories** with
  `grpc_proto`; the resolved services are shown by `volucer check` and refreshed on `SIGHUP`.
- **`spawn_cgi.env`** configures process variables without overriding pool-managed FastCGI values.
- **`VOLUCER_VERSION`** is set for every process volucer starts and cannot be overridden.
- **Installer provenance verification** supports `auto`, `require` and `off` through
  `VOLUCER_VERIFY` (`install.ps1 -Verify`). Failed verification is fatal; checksum-only
  verification is reported when attestation cannot be checked.
- **`install.sh` adds its install directory to `PATH`** by default. The update is idempotent and
  symlink-safe; `VOLUCER_MODIFY_PATH=0` opts out.
- **`install.ps1 -ModifyPath 0`** (or `VOLUCER_MODIFY_PATH=0`) opts out of PATH changes. Its
  self-tests verify default behavior and the opt-out without leaving stale entries.
- **`spawn_cgi` commands can use `{concurrency}`.** A `command` is started once per slot with its
  own `{address}`, so the worker count its program is told to fork belongs to one address — which
  is exactly what `concurrency` means. Substituting it removes the second copy of that number:
  `command = "gunicorn app.wsgi --workers {concurrency} --bind {address}"` beside
  `concurrency = 4` cannot drift, where `--workers 4` beside `concurrency = 4` is two statements
  with nothing checking that they agree — the case where raising `concurrency` leaves the surplus
  waiting in the socket backlog, uncounted. The substitution is the **resolved** value, so
  `concurrency = 0` gives the program `1` rather than a `0` it would read as "start no workers";
  `volucer check` prints the resulting command line as `command resolves:`. `{workers}` is
  deliberately not a placeholder and is refused by name, because a slot is started once per slot
  with its own address and so has no sibling count to be told. Any other brace is left as written,
  so `--define={a:1}` still works.

### Changed

- **`volucer check` prints a `spawn_cgi` backend's process total.** `processes: 16 (workers 4 ×
concurrency 4)` for a `command` driver, `processes: 20 (workers 4 × (children 4+1))` for
  `php-cgi`, with `workers = 0` resolved to the core count first. The multiplication used to live
  only in prose, which made a `concurrency` misread as a backend-wide total invisible until the
  host ran out of memory. The line replaces the `php-cgi`-only `prefork:` line, which stated the
  same arithmetic for one driver.
- **`spawn_cgi`'s `capacity` key is now `concurrency`.** The old name read like a total for the
  backend, while the number is per slot: a `command` slot's width. The backend's total is
  `workers × concurrency`. The CLI flag follows (`--concurrency`), with `--capacity` kept as an
  alias. An existing file that still sets `capacity` fails at startup naming the key rather than
  being silently ignored.
- **The redirect is decided by the site, not by the listener.** `ListenerSettings::redirect_to_https`
  is gone: a listener now supplies only the port a redirect should name, and _whether_ a request is
  redirected comes from the resolved site. A cleartext listener that no site redirects on no longer
  logs that it will.
- **`default_backend` and `routes` now belong in `[server]`.** A file that still has the top-level
  key fails at startup with a message naming the new location, instead of the `unknown field` the
  parser would otherwise produce. The key is not read at all, so an old file cannot half-work: it
  is rejected until the table is moved.
- **`config.describe` redacts `env` and `headers` values and URL userinfo.**
- **`spawn_cgi` starts slots concurrently.** Port allocation remains serial; at 32 workers,
  startup fell from 10–14 seconds to about 2.1 seconds.
- **`docs/` is organized as a step-by-step guide.**

### Fixed

- **FastCGI children no longer die after startup on Linux.** Forking uses a long-lived thread so
  `PR_SET_PDEATHSIG` does not kill children when temporary startup threads exit.
- **Clippy and MSRV builds compile again.** Stale frontend and Windows-only test calls were fixed.
- **CGI variables now work for non-PHP applications:** root requests receive `PATH_INFO`, bare
  `Location` responses default to 302, and the unsafe `Proxy` request header is dropped.
- **`spawn_cgi` logs child output and reports the configured backend name** on transport errors.
- **Fallback script paths are checked against traversal**, including Windows drive-prefixed paths.
- **ACME cache keys are private:** directories are set to `0700` and files to `0600` on every
  start; a cache path that is not a directory fails at startup.
- **Installer downloads use HTTPS where supported**, and provenance verification closes the
  gap in relying only on a checksum served alongside the archive.
- **FastCGI startup detects port conflicts** by confirming the child remains alive after a
  successful connection.
- **`serve` accepts HTTPS-only configurations**, matching `check`.
- **End-to-end test failures include server stderr** for easier diagnosis.
- **Recycled `spawn_cgi` slots stop and reap the previous process before restarting.** This
  prevents the replacement from binding an address still held by its predecessor. On platforms
  that allow both processes to bind, the old process could otherwise continue serving connections
  while the pool treated the replacement as the active worker.
- **`volucer-server` tests avoid reusing recently released ports.** The shared test helper now
  scans a bounded port range, avoiding collisions caused by the operating system returning a
  just-released port to another concurrently running test.
- **The worker-pool slot-wait test establishes a real queue before measuring wait time.** A gate
  keeps the initial requests in flight while queued requests are submitted, and the test no longer
  depends on the production request timeout or on threads happening to overlap under load.

## [0.2.0] - 2026-10-22

### Added

- **`attach` backend** connects to externally supervised worker pools without spawning processes.
- **`spawn_cgi.children`** runs multiple PHP children per slot, reducing measured memory use by
  4.5x at 16 processes and 9.5x at 64.
- **Worker transport sockets** support the same configuration as other socket backends.
- **`max_connections`** adds opt-in back-pressure for external backends.

### Fixed

- **FastCGI port races** retry only when a child exits during startup.
- **Prefork supervisors** reap exited children and avoid zombies.
- **Unix shutdown** terminates PHP and worker processes through process groups and
  `PR_SET_PDEATHSIG`.

### Changed

- **Static serving disables itself for front-controller apps** unless explicitly enabled,
  avoiding unnecessary filesystem checks (measured throughput gains: 18–26% on `/` and 7–14%
  on `/items`).

## [0.1.0] - 2026-10-18

The first release: one binary that serves PHP without embedding it.

### Added

- **Worker and `php-cgi` request handling** with per-route backend selection.
- **Backends:** spawned workers, external `php-fpm`, supervised `php-cgi` pools and HTTP origins;
  FastCGI supports TCP, Unix sockets and Windows named pipes.
- **HTTP and FastCGI front ends** with routing, multiple sites, static files and compression.
- **TLS and ACME** with SNI, ALPN, per-site certificates, automatic renewal and HTTP redirects.
- **Whole-process configuration reloads** on `SIGHUP`; restart-only changes are reported.
- **Observability** with access logs, request IDs, tracing, rate limits, metrics, status and
  proxy-aware client IPs.
- **Worker services** for key-value storage, locks, jobs and gRPC, with PHP, Python and Ruby SDKs.
- **`volucer check`** reports listeners, backends, PHP binaries and selection reasons.
- **Release archives for six targets**, platform installers and a systemd unit.

[Unreleased]: https://github.com/sailantis/volucer/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.8...v0.10.0
[0.10.0-rc.7]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.6...v0.10.0-rc.7
[0.10.0-rc.6]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.5...v0.10.0-rc.6
[0.10.0-rc.5]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.4...v0.10.0-rc.5
[0.10.0-rc.4]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.3...v0.10.0-rc.4
[0.10.0-rc.3]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.2...v0.10.0-rc.3
[0.10.0-rc.2]: https://github.com/sailantis/volucer/compare/v0.10.0-rc.1...v0.10.0-rc.2
[0.10.0-rc.1]: https://github.com/sailantis/volucer/compare/v0.9.0...v0.10.0-rc.1
[0.9.0]: https://github.com/sailantis/volucer/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/sailantis/volucer/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/sailantis/volucer/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/sailantis/volucer/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/sailantis/volucer/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/sailantis/volucer/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/sailantis/volucer/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/sailantis/volucer/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/sailantis/volucer/releases/tag/v0.1.0
