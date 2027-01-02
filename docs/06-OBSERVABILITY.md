# Observability

Volucer includes request logging and identifiers, rate limiting, worker-control routes,
Prometheus metrics, and distributed trace propagation and export. These features are
independent and opt-in where appropriate. Trace export uses OTLP/JSON without requiring an
OpenTelemetry SDK dependency.

## The access log

The access log is disabled by default. Add `[server.access_log]` to enable it:

```toml
[server.access_log]
path = "logs/access.log"          # relative resolves against the config file's directory
format = "combined"               # "combined", "json" or "custom"
# template = "$remote_addr $status"   # required only for format = "custom"
request_id_header = "X-Request-Id"
```

| Key                 | Type   | Default          | What it does                                              |
| ------------------- | ------ | ---------------- | --------------------------------------------------------- |
| `path`              | path   | **required**     | Where the log is written. `-` means the process's stdout. |
| `format`            | string | `"combined"`     | `"combined"`, `"json"` or `"custom"`.                     |
| `template`          | string | absent           | The format string for `format = "custom"`; required with it and refused otherwise. |
| `request_id_header` | string | `"X-Request-Id"` | The header to adopt a request id from.                    |
| `queue_capacity`    | integer | absent          | Positive: enable batched writes with a queue of this many records. Absent: synchronous writes. |

Volucer does not create the parent directory. If it does not exist or cannot be opened,
startup reports the problem once and the server continues without writing the access log.
Requests continue to be served even if a later write fails. Create the directory and ensure
the service account can write to it before starting Volucer.

### Writing to stdout

`path = "-"` sends records to the process's **stdout**, which is what a container expects:

```toml
[server.access_log]
path = "-"
format = "json"
```

No volume is needed, the container runtime's log driver captures the records, and `docker logs`
or `kubectl logs` shows the access log beside the diagnostics (which go to stderr). Two
consequences worth knowing:

- **There is nothing to rotate.** A stream has no path, so a rotation cannot detach it and
  `SIGHUP` does not reopen it — the runtime's own driver rotates what it captured.
  `volucer check` says so rather than printing the usual `logrotate` instruction.
- **Volucer writes through the handle it already has**, not a second one on `/dev/stdout`. The
  difference matters: a second handle would keep writing into a renamed inode after a rotation,
  which is exactly the failure the reopen exists to prevent.

### The format

The default format follows nginx's `combined` layout, with four fields appended:

```
127.0.0.1 - - [16/Oct/2026:21:35:05 +0000] "GET /x HTTP/1.1" 200 21 "-" "curl/8" 0.012 0.004 4bf92f3577b34da6a3ce929d0e0e4736 3f2504e0-4f89-11d3-9a0c-0305e82c3301
```

The four appended fields, in order, are total request time, time to the origin's first byte,
trace ID, and request ID. Total request time includes receiving the client's request body.
Compare it with the origin time to distinguish time spent waiting for the origin from time
spent receiving or processing the request.

The trace ID uses the same 32 lowercase hexadecimal characters shown by a trace collector
(nginx's `$otel_trace_id`), so you can copy it from a log line directly into a trace query.
It is `-` when the request has no trace, and `null` in JSON format. JSON format also carries
`span_id` — the server span's id, the value that pins a line to this hop's span when one trace
contains several requests through this deployment. The `combined` format keeps nginx's field
positions and does not include it; a custom template can use `$span_id`.

Origin time is `-` when the request has no origin, such as a static-file response. If an
origin responds immediately, its measured duration is still recorded. In JSON format, each
line is an object and `origin_time` is `null` when there was no origin.

### Custom format

`format = "custom"` renders each record through an operator template of literal text and
nginx-style `$variable` tokens:

```toml
[server.access_log]
path = "logs/access.log"
format = "custom"
template = '$remote_addr "$request" $status $body_bytes_sent $request_time'
```

`$$` writes a literal `$`. An unknown variable, a bare `$` not followed by a variable name, and an
empty template are refused at `check`/startup, with the list of known variables in the message.
The template is required for `custom` and refused with `combined` or `json`.

The default `combined` format is expressible as this template (the timings and identifiers are the
last four fields):

```toml
template = '$remote_addr - $remote_user [$time_local] "$request" $status $body_bytes_sent "$http_referer" "$http_user_agent" $request_time $origin_response_time $trace_id $request_id'
```

| Variable | Value |
|---|---|
| `$remote_addr` | Client address (peer or the `[server.proxy]`-resolved address), or `-`. |
| `$remote_user` | Authenticated user from basic auth, forward auth or `REMOTE_USER`, or `-`. |
| `$time_local` | Local time in nginx's `10/Oct/2000:13:55:36 +0200` shape. |
| `$request` | `"METHOD target protocol"`, e.g. `GET /about?x=1 HTTP/1.1`. |
| `$request_method` | Request method, e.g. `GET`. |
| `$request_uri` | Request target (path and query) as it arrived; same as JSON `target`. |
| `$host` | `Host` header (or authority), or `-`. |
| `$status` | Response status code. |
| `$body_bytes_sent` | Response body bytes sent. |
| `$http_referer` | `Referer` header, or `-`. |
| `$http_user_agent` | `User-Agent` header, or `-`. |
| `$request_id` | The request id, adopted or generated. |
| `$request_time` | Whole request duration in seconds, three decimals. |
| `$origin_response_time` | Time to the origin's first byte, or `-` when there was no origin. |
| `$trace_id` | Trace id, or `-` when the request has no trace. |
| `$span_id` | The server span's id, or `-` when the request has no trace. |

Text values are escaped for the line-based format exactly like `combined`: spaces, quotes,
backslashes and newlines become `\x20`, `\x22`, `\x5C` and `\n`, so a request-controlled header
cannot add fields or forge a record. `$time_local` is written raw (it contains a space), and
numeric fields are written unescaped. A custom record ends with a newline.

### Per-site logs

A site can write to its own log with `[sites.<name>.access_log]`, using the same keys as
`[server.access_log]` (`path`, `format`, `template`, `request_id_header`):

```toml
[server.access_log]
path = "logs/server.log"
format = "combined"

[sites.alpha.access_log]
path = "logs/alpha.log"
format = "json"
request_id_header = "X-Alpha-Id"

[sites.quiet]
hosts = ["quiet.test"]
document_root = "/srv/quiet"
access_log = false
```

- **A site table replaces the server log as a whole** for that site: it does not inherit the
  server's `path`, `format`, `template` or `request_id_header`; omitted keys take their table
  defaults (`format = "combined"`, `request_id_header = "X-Request-Id"`, no template).
- **Absent** `[sites.<name>.access_log]` inherits `[server.access_log]`.
- **`access_log = false`** disables logging for that site; its requests are written nowhere (the
  server log is not used as a fallback).
- The site is chosen by the resolved site (host/address/protocol), the same selection routing uses.
  Per-site `request_id_header` applies to requests for that site — adopted from and echoed under
  that header; `""` means always generate for that site.
- `volucer check` reports every site's own log table (resolved path, format, template) and
  `access_log = false`.

All logs are opened at startup and their paths/formats are restart-only; `SIGHUP` closes and reopens
**every** open log after a rotation (the server log and each site log).

### Rotation

On Unix, `SIGHUP` closes and reopens the access-log file. This supports rotation tools such
as `logrotate`, which rename the active file before signaling the server. Reopening ensures
subsequent writes go to the new file rather than the renamed one.

```text
/var/log/volucer/access.log {
    daily
    rotate 14
    compress
    postrotate
        kill -HUP "$(pidof volucer)"    # or: systemctl reload volucer
    endscript
}
```

The signal reopens every access log — the server's and each site's — independently of configuration
reloads. Volucer does not rotate logs by size or age; use a system log-rotation tool to apply the
deployment's retention policy. `SIGHUP` does not change any log's path, format, template or
`request_id_header`; these settings are read at startup (for both `[server.access_log]` and
`[sites.<name>.access_log]`).

### Batched writes

By default every record is rendered and then written **and flushed** before the request that
produced it completes. That is one syscall and one process-wide lock per request, which is what
makes a record survive a crash and makes "it was written" observable in the same call — right for
an audit log, and limiting for a firehose feeding a time database.

Set `queue_capacity` to move writes onto a background thread:

```toml
[server.access_log]
path = "-"
format = "json"
queue_capacity = 8192      # records buffered before new ones are dropped
```

- Records are rendered on the request path as before, then handed to a bounded queue with a
  non-blocking send. A background thread drains the queue, coalesces up to 1024 lines (or 256 KiB)
  into one buffer, and performs **one write and one flush** per batch.
- **A full queue drops and counts** — the request path never blocks on the log. The first drop is
  reported once as a warning; `volucer` does not expose the count outside the process.
- **Semantics change**: a record is no longer durably written when `record` returns, and at most
  one unwritten batch can be lost on a crash. `flush()` (shutdown), `SIGHUP` (rotation) and
  dropping the log drain the queue and flush first, so a rotation never loses records accepted
  before it and never writes post-reopen records into the renamed file.
- `queue_capacity = 0` is refused; omit the key to keep synchronous writes. A disabled or
  unopenable log spawns no thread.
- The setting exists on `[sites.<name>.access_log]` too (same keys; each log gets its own queue
  and writer thread).

### What it is not

The access log is separate from diagnostic logging and is not controlled by the diagnostic
log level. Its behavior has a few important limitations:

- A failed write does not fail the request. For example, a full disk or changed permissions
  can prevent logging while the server continues to serve traffic. Volucer reports a
  persistent write failure once rather than once per request. `volucer check` also reports
  a path that cannot be opened at startup.
- `bytes_sent` is `0` for streamed bodies, including static files and origin responses.
  Buffered text responses from a backend report their actual size.
- In the combined and custom formats, spaces, quotes, backslashes, and newlines in text values are
  escaped as `\x20`, `\x22`, `\x5C`, and `\n`. This prevents request-controlled values from
  adding fields or lines to the log; JSON uses JSON string escaping.

### The client address behind a proxy

When Volucer is behind a proxy, the access log's client-address field reflects the proxy
unless trusted proxy headers are configured with `[server.proxy]`:

```toml
[server.proxy]
trusted_subnets = ["127.0.0.1", "10.0.0.0/8"]   # the networks whose word is believed
trusted_headers = ["X-Real-Ip", "X-Forwarded-For"]   # consulted in this order
```

Volucer trusts a forwarded address only when the TCP peer belongs to a configured
`trusted_subnets` range. Without a trust list, it ignores forwarded-address headers. Invalid
subnet values cause startup to fail rather than silently reducing the configured trust list.

Headers are checked in the order listed in `trusted_headers`; the first one containing a
parsable address is used. The default is `X-Forwarded-For` only. A list value is walked
right to left, skipping addresses in `trusted_subnets`, so a client-supplied prefix is not
believed. Other headers such as `Forwarded` or `X-Real-Ip` are read only when named in
`trusted_headers`.

The FastCGI listener does not use this table. In a typical nginx setup, nginx applies its
own `real_ip` configuration and sets `REMOTE_ADDR` to the resolved client address before
forwarding the request.

## The request id

Volucer assigns every request an ID and returns it in the response, including error
responses. Generated IDs contain 32 hexadecimal characters, matching the shape of nginx's
`$request_id`.

By default, Volucer adopts an inbound `X-Request-Id` when it contains a valid identifier. This
lets clients and upstream services correlate logs across tiers. Adopted values are preserved
verbatim, including UUID hyphens and letter case. Set `request_id_header = ""` to always generate a
new ID instead. A site's own `[sites.<name>.access_log]` may name a different
`request_id_header` for its requests (or `""` to disable adoption there); a site with
`access_log = false` or no table uses the server's header.

Malformed values are replaced with a generated ID rather than causing the request to fail.
This prevents newlines or spaces in a client-supplied value from corrupting log records.

## Rate limiting

Rate limiting is disabled by default. When no policy is configured, requests do not incur
rate-limit bookkeeping.

```toml
[server.rate_limit]
key = "ip"            # "ip" (default), "header", or "global"
rate = 60             # requests allowed per interval
interval = "1m"   # how long `rate` requests take to accrue
# burst = 60          # how many may be spent at once; defaults to `rate`
# max_entries = 10000 # identities tracked before new ones are refused
```

The limiter uses a continuously refilling token bucket. Its capacity is `burst`, and tokens
refill at a rate determined by `rate` and `interval`. Unlike a fixed-window counter, a
token bucket does not allow a client to spend two full windows' allowances on either side
of a window boundary. `burst` defaults to `rate`, so the full configured allowance can be
used at once and then refills over the interval.

With `key = "header"`, configure the header name as well. Header values are not
authenticated identities: clients can choose them, so use a value set by a trusted proxy.
Values are hashed rather than stored, so long values do not increase the size of each entry.

Requests that exceed the limit receive `429` and `Retry-After`, with
`Cache-Control: no-store` to prevent shared caches from reusing the refusal. gRPC requests
instead receive `RESOURCE_EXHAUSTED` in the trailers.

With `key = "ip"`, Volucer uses the address resolved by `[server.proxy]`, not necessarily
the TCP peer. Configure trusted proxy handling when the limiter needs to distinguish
clients connecting through a proxy.

One policy applies process-wide to both front ends; it does not vary by route or site.

## Error pages

By default an error this server generates — a `502` from a dead backend, a `504` from a timeout, a
`429` from the rate limit, a `404` from the router or from a missing static file — is a single line
of plain text. Write a page per status when a deployment should send something better:

```toml
[server.error_pages]
"404" = "pages/404.html"
"502" = "pages/502.html"
"429" = "pages/busy.html"
"4xx" = "pages/client-error.html"   # any 4xx not named above
"default" = "pages/error.html"      # anything else this server generates
```

Paths resolve against the configuration file's directory, like every other path in the file — not
against the document root, and the page does **not** need to be reachable by a request. It only has
to be readable by the process.

Three key spellings, consulted in this order: an exact code, then a class (`"4xx"`, `"5xx"`), then
`"default"`. Only `400`–`599` are accepted: a `2xx` or `3xx` page could never be reached, and
accepting one is how an operator concludes the feature does not work rather than that the code is
wrong. A key is matched regardless of case and surrounding spaces, so `"4XX"`, `"DEFAULT"` and
`" 502 "` name the same pages as `"4xx"`, `"default"` and `"502"`.

**Only the body is replaced, never the status.** A page for `502` is sent with `502` and
`Cache-Control: no-store`, so a client can still tell what happened and a cache will not keep it. The
same header is on the _unconfigured_ `403` and `404` the static layer answers, and on every other
error this server generates — including the ones the FastCGI front end reports behind nginx: a `404`
with no caching directive is heuristically cacheable, so a URL that misses once would keep missing
for a client long after the file is deployed.

**The page's own extension decides its `Content-Type`.** `.html` and `.htm` are
`text/html; charset=utf-8`, `.json` is `application/json`, `.txt` is `text/plain; charset=utf-8` and
`.xml` is `application/xml`. Anything else — including a page with no extension — keeps the HTML
default, so an existing page is unchanged.

If the page cannot be read — deleted after `check` passed, or pointed at a directory — the plain-text
body is sent instead, with the status preserved and the reason logged at `warn`: the status is the
answer and the body is decoration, so a missing page must not turn a `404` into a `500` or into an
empty response. The status's own headers survive that fallback, so a `429` whose page is missing
still carries `Retry-After` and `no-store`.

A page is written byte for byte, whatever it is encoded in: a `.xml` page declaring a single-byte
encoding arrives intact, not re-encoded.

### Per site

A site can state the pages it wants to differ and inherit every other one:

```toml
[server.error_pages]
"404" = "pages/404.html"
"502" = "pages/502.html"

[sites.shop.error_pages]
"404" = "shop/404.html"
```

The overlay is merged per key, and the merge happens before the class and `default` keys expand — so
a deployment's exact `"404"` still wins over a site that only broadened with `"4xx"`. See
[Routing and Sites](03-ROUTING-AND-SITES.md#what-a-site-inherits).

Two things are deliberately **not** affected:

- **A backend's own error response.** A `404` a PHP application produces is the application's page;
  this server does not rewrite it. These pages cover the statuses _this server_ generates.
- **gRPC.** A failed call reports its outcome in the trailer section, so there is no body to replace.

`volucer check` lists every configured table per site with the path it resolved, expands the wildcard
keys to the statuses they answer, and marks a missing file.

The FastCGI front end honours the same tables, so a deployment behind nginx answers a `404` or a
`403` or a `502` with the page it configured rather than with a `volucer:` line. A status nginx
answers itself — a request it refused or a `404` it produced from its own configuration — never
reaches this server, so `error_page` in `nginx.conf` is still the right place for those.

## The worker-control routes

Worker-control routes are absent by default. To expose them, name the methods under `allow` on the
`[status]` table:

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["workers.list", "workers.reset", "workers.restart"]

[status.metrics]
path = "/metrics"          # a sibling table may follow the key in any order
```

```sh
curl -sf http://127.0.0.1:2114/workers | jq        # the list
curl -sf -XPOST http://127.0.0.1:2114/workers/3/reset
curl -sf -XPOST http://127.0.0.1:2114/workers/restart   # roll application code
```

The same list without the tooling: `volucer workers list --config …` prints it as a table and
`--json` prints the route's bytes. See [Rolling application code](11-OPERATIONS.md#rolling-application-code).

**`allow` is a grant of methods, not a switch.** `allow = ["workers.list"]` publishes the list and
answers `404` to a reset, so an operator or a dashboard can see a pool without the file arming a
`POST`. Adding `"workers.reset"` is what makes the recycle exist, and `"workers.restart"` the
rolling deploy.

`GET /workers` returns JSON describing workers across all pools. The `index` is the
process-wide worker index used by the reset route; `slot` is the worker's index within its
pool and corresponds to the number used in that pool's logs.

Reset responses use HTTP status codes: `404` means the index does not exist, `409` means
the worker is currently serving a request, and `500` means the replacement worker failed
to start. A busy worker can be reset after it becomes idle. Worker replacement runs via
`spawn_blocking`, so a slow startup does not block the status listener.

`POST /workers/restart` replaces every worker that is not serving a request and returns the
per-backend report. It answers **`200` when the sweep finished and `202` when it left a busy slot
for the next pass** — a rolling restart is explicitly allowed to be incomplete, because replacing
a slot mid-request would truncate that request. Run it again (or let the next deploy) to finish the
roll. `SIGUSR2` and `volucer workers restart` reach the same sweep.

`[status.basic_auth]` puts a password in front of these routes, and `[status.tls]` serves the
listener over HTTPS; `except = ["/health", "/ready"]` keeps the probes open for an orchestrator
while `/metrics` and the worker routes ask for credentials. A listener without a password should
stay on loopback or a private interface, and `volucer check` warns when a non-loopback one grants
mutating routes unprotected. Volucer refuses `workers.reset` when the status listener is bound to
a wildcard address; `workers.list` alone is legal anywhere, because a list of workers is a fact
about the process rather than a lever on it. See
[Access Control](16-ACCESS-CONTROL.md#basic-authentication) and the `[status]` table in
[Configuration](01-CONFIGURATION.md#status).

## Metrics

The exposition is a route on the status listener, so it needs a `[status]` table. It exists when
`[status.metrics]` does:

```toml
[status]
listen = "127.0.0.1:2112"

[status.metrics]
path = "/metrics"          # the default
prefix = "volucer_"        # optional
collect.app_requests = { type = "counter", help = "Application requests handled" }
```

The same table of metrics written as an inline table, which TOML 1.1 allows to span lines:

```toml
[status]
listen = "127.0.0.1:2112"

[status.metrics]
prefix = "volucer_"

collect = {
    app_requests = {
        type = "counter",
        help = "Application requests handled",
    },
    app_queue_depth = { type = "gauge", help = "Jobs waiting" },
}
```

The two spellings mean the same thing, and one deployment should use one of them. **An inline
table is closed in the text that writes it** — a later `[status.metrics.collect.<name>]` header, or a
dotted key in the same table, is a parse error — so use headers when the file itself has to
add to the table in more than one place. `-o status.metrics.collect.<name>.type=…` works with either,
because it is applied after parsing.

| Key       | Type            | Default      | What it does                   |
| --------- | --------------- | ------------ | ------------------------------ |
| `path`    | string          | `"/metrics"` | The endpoint path.             |
| `prefix`  | string          | absent       | A prefix for the metric names. |
| `collect` | table of tables | empty        | The metrics to collect.        |

`[status.metrics.collect.<name>]`:

| Key       | Type             | Default      | What it does                             |
| --------- | ---------------- | ------------ | ---------------------------------------- |
| `type`    | string           | **required** | `"counter"`, `"gauge"` or `"histogram"`. |
| `help`    | string           | **required** | The description, as Prometheus requires. |
| `buckets` | array of numbers | empty        | The bucket boundaries. Histograms only.  |

`buckets` is valid only for histograms. Volucer rejects it for counters and gauges.

### What the page shows before anything is counted

A declared metric appears in the exposition **as soon as the process starts**, with its
`# HELP` and `# TYPE` lines and no sample:

```text
# HELP app_requests Application requests handled
# TYPE app_requests counter
```

The sample line arrives with the first `emitMetric`, and nothing about the header changes when
it does. This is deliberate: an empty `/metrics` body cannot be told apart from an endpoint
that is not wired up at all, and the operator who just wrote `collect` needs to know their
declaration reached the process. The header is that receipt.

The server's own `rr_http_*` families behave the other way, and the difference is not an
inconsistency. They describe a worker pool, so a deployment with no pool really has no such
series, and rendering a dozen headers about machinery the process does not run would put noise
on every scrape. A name in `collect` is one the deployment asked for; a name in `rr_http_*` is
one this server publishes only when it applies.

### The server's own families

Besides `[status.metrics.collect]` names, Volucer publishes the following families. A family appears
only when the feature it describes is configured (a worker pool, a cache, jobs, KV storages, a TLS
listener, HTTP/3, WebSocket routes). Every counter is published as an absolute process total, so two
scrapes without traffic report the same numbers.

**Requests** — recorded for every request that reached a backend, by final response status, for every
backend kind. `external`, `spawn_cgi` and `upstream` backends have no worker pool; they publish
`volucer_backend_*` only, while `rr_http_*` is the worker-pool aggregate.

| Name | Type | Labels | What it counts |
| --- | --- | --- | --- |
| `volucer_backend_request_total` | counter | `backend`, `status` | Requests served, by configured backend and response status. |
| `volucer_backend_request_duration_seconds` | histogram | `backend`, `status` | Time to serve a request, same labels and buckets as `rr_http_request_duration_seconds`. |
| `rr_http_request_total` | counter | `status` | Worker-pool requests, aggregated across worker pools. |
| `rr_http_request_duration_seconds` | histogram | `status` | Worker-pool request time. |
| `rr_http_requests_queue` | gauge | — | Requests waiting for a free worker slot right now. |
| `rr_http_uptime_seconds` | gauge | — | Seconds since the worker pool started. |
| `rr_http_no_free_workers_total` | counter | — | Requests that found no worker free and had to wait. |

The pool gauges are `rr_http_total_workers`, `rr_http_workers_ready`, `rr_http_workers_working`,
`rr_http_workers_invalid`, `rr_http_workers_memory_bytes`, `rr_http_worker_memory_bytes{pid}` and
`rr_http_worker_state{pid,state}`. Embedded module backends add `rr_http_embedded_lanes{backend}`,
`rr_http_embedded_lanes_live{backend}`, `rr_http_embedded_refused_total{backend}` and
`rr_http_embedded_module_api{backend,language,version}`. `volucer_metrics_dropped_total` counts
worker-emitted samples dropped because the pool's queue was full.

**Listeners** — the `listener` label is one of `http`, `https`, `http3` or `fastcgi`. TLS, HTTP/3,
WebSocket and PROXY protocol series appear only when that feature is configured.

| Name | Type | Labels | What it counts |
| --- | --- | --- | --- |
| `volucer_listener_connections` | gauge | `listener` | Connections open right now. |
| `volucer_listener_requests_total` | counter | `listener` | Requests served. |
| `volucer_listener_rejected_total` | counter | `listener` | Connections refused by `max_connections`. |
| `volucer_listener_failed_total` | counter | `listener` | Requests the listener could not answer. |
| `volucer_listener_tls_handshakes_total` | counter | `listener` | Completed TLS handshakes. |
| `volucer_listener_tls_handshake_failures_total` | counter | `listener` | Failed TLS handshakes. |
| `volucer_listener_tls_plaintext_total` | counter | `listener` | Cleartext connections accepted on a TLS port. |
| `volucer_listener_proxy_protocol_failures_total` | counter | `listener` | Connections closed for a missing, malformed or timed-out PROXY protocol header. |
| `volucer_http3_connections_total` | counter | `listener` | QUIC connections established. |
| `volucer_http3_requests_total` | counter | `listener` | Requests served over HTTP/3. |
| `volucer_http3_handshake_failures_total` | counter | `listener` | Failed QUIC handshakes. |
| `volucer_http3_oversized_headers_total` | counter | `listener` | HTTP/3 requests refused for a header section above `max_field_section_size`. |
| `volucer_websocket_open` | gauge | `listener` | WebSocket connections open right now. |
| `volucer_websocket_upgrades_total` | counter | `listener` | Granted protocol switches. |
| `volucer_websocket_upgrade_failures_total` | counter | `listener` | Protocol switches that failed after the client was promised one. |

**Jobs**

| Name | Type | Labels | What it counts |
| --- | --- | --- | --- |
| `volucer_jobs_queue_depth` | gauge | `pipeline` | Jobs ready to be reserved. A driver that cannot answer omits the series rather than reporting zero. |
| `volucer_jobs_in_flight` | gauge | `pipeline` | Jobs held by a live reservation. |
| `volucer_jobs_processed_total` | counter | `outcome` | Jobs finished by the consumer poller: `acked`, `requeued` or `rejected`. |

**KV and locks** — every call to the `kv` and `lock` namespaces, from a worker or the `[rpc]` call plane.

| Name | Type | Labels | What it counts |
| --- | --- | --- | --- |
| `volucer_kv_calls_total` | counter | `storage`, `operation`, `outcome` | KV calls by configured storage and verb (`get`, `set`, `setIfAbsent`, `has`, `delete`, `clear`, `ttl`, `getMultiple`, `setMultiple`). |
| `volucer_lock_calls_total` | counter | `operation`, `outcome` | Lock calls by verb (`acquire`, `try_acquire`, `release`, `release_all`, `exists`, `holders`, `update_ttl`). |

`outcome` is one of `ok`, `contended`, `refused` or `unknown_state`. A lock acquisition that returns
`acquired: false` is recorded as `contended`, not `ok`. `unknown_state` means the driver could not
determine whether the call took effect. Only non-zero call series are published, and a KV call naming
a storage or verb that is not configured is not counted.

### The cache's families

`volucer_cache_*` appears when a cache is configured, and is omitted entirely otherwise — the
same rule `rr_http_*` follows, for the same reason.

| Name                          | Type    | Labels           | What it counts                                  |
| ----------------------------- | ------- | ---------------- | ----------------------------------------------- |
| `volucer_cache_lookup_total`  | counter | `pool`, `result` | Lookups, `result` being `hit`, `miss`, `stale`, `stale-if-error`, `revalidated` or `bypass`. |
| `volucer_cache_bypass_total`  | counter | `pool`, `reason` | Requests not served by the cache, `reason` being `disabled`, `method`, `authorization`, `cookie`, `range`, `header`, `path` or `status`. |
| `volucer_cache_insert_total`  | counter | `pool`           | Responses stored.                                                       |
| `volucer_cache_refused_total` | counter | `pool`, `reason` | Responses not stored, `too-large` or `eviction-budget`.                   |
| `volucer_cache_eviction_total`| counter | `pool`, `reason` | Entries dropped, `expired`, `lru` or `ttl-first`.                         |
| `volucer_cache_collapse_total`| counter | `pool`, `outcome`| Requests that joined another's fill, `joined` or `timeout`.               |
| `volucer_cache_entries`       | gauge   | `pool`           | Entries held.                                                             |
| `volucer_cache_bytes`         | gauge   | `pool`           | Bytes accounted for.                                                      |
| `volucer_cache_max_bytes`     | gauge   | `pool`           | The bound the pool enforces.                                              |
| `volucer_cache_filling`       | gauge   | `pool`           | Fills in flight right now.                                                |

`pool` is a deployment-chosen name, so it is a **bounded** label: one series per pool, not one per
request. No label here is a path, a host or a query string, and `result`, `reason` and `outcome` are
closed sets — a bypass reason is deliberately *not* a label in this release, because the request path
does not yet record one.

**`stale` and `stale-if-error` are separate series, and that split is the point.** A `stale` serve is a
busy site working as designed; a `stale-if-error` serve means the origin failed and a client was handed
an older page. An alert belongs on the second and not the first, and one merged `stale` total would hide
an outage inside normal traffic.

**The `result` values partition the traffic that reached the cache.** Each request records exactly one
`hit`, `miss`, `stale`, `stale-if-error`, `revalidated` or `bypass`, so a hit ratio is
`hit / (hit + miss + stale + ...)` and the terms cannot overlap. That is why the series does not follow the
store's own hit counter: a `stale-while-revalidate` request *finds* an entry and is *not* answered from it,
so counting it as a hit — which the store's counter does, correctly, for its own purpose — would report a
healthy hit rate for a deployment whose every page is stale. `revalidated` is the honest companion: those
requests reached a backend.

**"Exactly one" is structural, not a discipline.** The outcome is recorded at the single point every
response passes through, from the last thing the request stated about itself, so a path that changes its mind
— a request that was going to be a `revalidated` and then served a stale copy under `stale-if-error` — ends
up counted once, under the label that describes what the client received.

The counters are **absolute process totals**, republished on every scrape rather than incremented by
it: two scrapes in a row without traffic report the same number, so a counter that climbs is traffic
and not the scraper.

`result="miss"` counts every request that reached a producer, **including the one a cold cache cannot even
reach a shard for** — a URL with no stored variants has no field list to build a key from. Without
that, a process that had served a thousand requests against an empty cache would report `miss` 0.

One consequence of counting per **request** rather than per shard lookup: a request that waited on another's
fill and was then answered from the entry the owner stored is a `hit` and not a `miss`, because that is what
it was from the client's side. A request whose joined fill stored nothing — the owner is allowed to: a
`no-store` answer is not storable — finds the store still cold and becomes a `miss`, having asked the origin
itself. The collapse counters below say how often the first happened.

`volucer_cache_collapse_total{outcome="joined"}` is a request that waited and found the fill's result;
`outcome="timeout"` is one that waited `lock_wait` and then asked the origin itself. **A rising timeout share is
the reading that diagnoses a slow backend**: the collapse is working, the origin is simply taking longer than the
deployment said it would tolerate. `volucer_cache_filling` is the same question asked instantaneously — a pool
whose gauge sits above one for long stretches is one whose origin cannot keep up.

Two readings worth knowing:

- **`refused_total{reason="too-large"}` climbing while `insert_total` stays flat** means
  `max_object_bytes` is below the size of the pages the deployment serves. Raise it, or accept that
  those pages are never cached.
- **`refused_total{reason="eviction-budget"}` above zero** means the pool is too small for its working
  set by enough that one insert cannot find room within its eviction budget — and the entry is then
  *not stored*, so the pool does not flush a shard for one object. The fix is a larger `max_bytes` or a
  second pool, not a larger budget.

`volucer_cache_bytes` divided by `volucer_cache_max_bytes` is the ratio that tells an operator whether a
pool is sized for its working set. A pool that sits at 100% and evicts continuously is thrashing, and a
cache that thrashes is slower than none.

### The live dashboard page

`[status.dashboard]` serves a small self-contained page on the status listener that polls the
metrics endpoint every two seconds:

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["workers.list"]

[status.metrics]
path = "/metrics"

[status.dashboard]
path = "/"          # the default
```

The page is embedded in the binary — inline CSS and JavaScript, no external requests, no CDN. It
parses the exposition in the browser, groups families by area (workers and pools, listeners, cache,
jobs, KV and locks, application) and lays them out as cards in a two-column grid. Counter and gauge
families with up to eight series get a full line chart: the per-second rate for counters, the
measured value for gauges, drawn on a fixed five-minute window that fills from right to left (new
polls appear at the right edge, older points scroll left and are dropped once they leave the window),
with a small dot on every captured sample so flat lines still show where data arrived. Charts have
clean y-axis ticks, minute-aligned time labels, a legend showing the latest reading per series, and a
hover or keyboard crosshair and readout; clicking a legend entry hides or shows that series (hidden
series are dimmed and left out of the scale and readout). Counter and gauge families whose samples
carry a `backend` label — such as `volucer_backend_request_total` — are split into one card per
backend. Each chart carries its own table view, collapsed under `Table`, and a table's open or
closed state survives refreshes. The header's Pause button stops polling and Resume continues it.
Families with nine to thirty-two series stay tables with a single-hue sparkline per row, wider
families stay plain tables, and a table with more than eight rows starts collapsed. The history lives
in the page's memory only, starts when the page opens and is lost on reload. It works with any
`metrics.path` and `prefix`; both are injected into the page when it is served.

`[status.dashboard]` requires `[status.metrics]`: validation refuses the table without it, and
refuses a `path` that collides with the listener's own routes (`/health`, `/ready`, `/workers`,
`/cache`, `/upstream`, `/external` or anything under them) or with `status.metrics.path`. The page
sits behind `[status.basic_auth]` like every other route on the listener — keep the listener on
loopback or a private interface, and set a password if it is reachable by others. It answers `GET`
and `HEAD` only, with `Cache-Control: no-store`.

### Under `embedded_prefork`

With `kind = "embedded_prefork"` the `[status]` listener and the workers run in separate
processes: the sidecar serves `/metrics`, while the HTTP/HTTPS/HTTP3 listeners and the request
counters live in each forked worker. On every scrape the sidecar asks each worker for its own
exposition over the worker control socket and sums the series into its own page — request totals
and histograms, listener/TLS/HTTP3/WebSocket counters, the embedded backend's lanes, refused and
module-identity families, and a worker-scope cache's `volucer_cache_*` series (a shared pool is
published once by the sidecar). Series are summed across workers, not labelled by worker index
(the label set stays bounded); the gauges that describe one configured bound or identity
(`volucer_cache_max_bytes`, `rr_http_embedded_module_api`, `rr_http_uptime_seconds`) keep the
largest reading instead of being multiplied by the worker count.

Counters are merged as per-worker deltas: the sidecar remembers what each worker last reported, so
a worker that is replaced and restarts its counters at zero keeps the merged total monotonic — its
new count is added rather than making the total drop, which Prometheus `rate()` would read as a
reset and turn into a spike. A worker that cannot be reached is skipped with a warning: its
accumulated counters keep their last total and its gauges have no reading for that scrape. The
final increments of a draining worker during a roll may be lost if it served requests after the
last scrape before its socket was replaced.

Jobs, KV/lock call counts and shared cache pools are owned by the sidecar and are published there
as usual. With `[telemetry.metrics]` every process pushes its own series: each worker and the
sidecar refresh their registry before the periodic snapshot, and each push carries its own
`service.instance.id`, so the collector sees one instance per process.

## Trace context

Volucer parses and continues the W3C `traceparent` header. When a valid header is present,
the request keeps its trace ID and Volucer creates a span for its own work. If the header is
missing or malformed, Volucer starts a new trace — a **root**, which the default sampler
records.

What a backend is handed is decided by `[server].trace_context`, which has the same four
values as nginx's `otel_trace_context`:

| Value       | Reads the client's `traceparent` | Writes Volucer's for the backend |
| ----------- | -------------------------------- | -------------------------------- |
| `ignore`    | no                               | no                               |
| `extract`   | yes                              | no — **the default**             |
| `inject`    | no                               | yes                              |
| `propagate` | yes                              | yes                              |

```toml
[server]
trace_context = "propagate"
```

Under `extract`, the default, a client's header reaches the backend unchanged. That is what
this server has always done, and it means a backend's spans are **siblings** of Volucer's
span: both name the caller as their parent.

Under `propagate`, the backend is handed _Volucer's_ context instead, so its spans are
**children** of Volucer's span and a trace view shows one request rather than two branches
hanging from it. This is nginx's `otel_trace_context propagate`, and it is the value to set
when the backend produces its own spans.

The replacement applies to every backend kind:

- a worker sees `HTTP_TRACEPARENT` in the CGI environment it rebuilds from the request;
- an `upstream` origin receives the header on the request it is proxied;
- a FastCGI backend — including the FastCGI _listener_, behind nginx — is dispatched with
  the `PARAMS` entry replaced rather than appended to. Replacing matters: two
  `HTTP_TRACEPARENT` entries would leave the parent decided by whichever one the application
  reads first.

`ignore` does not _strip_ the header. A `traceparent` is an ordinary request header, and
Volucer relays the environment it was given; `ignore` only means this server neither reads
the trace nor writes one.

The key works without a `[telemetry]` table. That is deliberate: the shape that needs it most
is nginx in front doing the exporting, with the application's own collector behind it, where
this process exports nothing but still has to hand the backend a context to join.

## Exporting traces

Trace export is disabled by default. Configure `[telemetry]` to send spans to an OTLP
collector:

```toml
[telemetry]
endpoint = "http://127.0.0.1:4318"   # the collector; /v1/traces is appended
service_name = "myapp"               # the `service.name` resource attribute
# sample = "parent_based"            # which traces are exported — see below
# sample_ratio = 0.1                 # only with sample = "ratio"
# timeout = "10s"                 # per export request
# batch_size = 512
# interval = "5s"                 # send a partly-filled batch after this long

[telemetry.headers]                  # for a hosted collector; redacted by `volucer check`
"x-honeycomb-team" = "..."
```

Volucer sends OTLP/JSON requests to the collector's `/v1/traces` endpoint using the pooled
HTTP client shared with the `upstream` backend. This does not add an OpenTelemetry SDK
dependency, and HTTPS endpoints use the server's existing TLS configuration.

For each request, Volucer creates a server span and, with `trace_context = "propagate"` or
`"inject"`, hands the backend the trace and span context of that span. This is what allows
spans produced by a worker or origin to appear as **children** of the Volucer span, without
requiring application changes to establish the parent context. Under the default `extract`,
the client's header is relayed instead and a backend's spans are siblings of this server's.

The server span includes `http.request.method`, `url.path`, `server.address`, and
`http.response.status_code`. The query string is omitted from `url.path` to avoid exporting
unbounded or potentially sensitive values. A 5xx response sets the span status to error;
4xx responses do not.

Trace export runs asynchronously. Requests enqueue spans without waiting for the collector;
collector failures can result in lost spans but do not add request latency. Volucer logs the
first export failure and recovery, and reports exported, lost, and queue-dropped spans at
shutdown. Failed batches are dropped rather than retried, preventing an unbounded retry
queue from consuming process memory during a collector outage.

## Exporting metrics over OTLP

Metrics are pull-only by default (`[status.metrics]`). To push the same registry to an OTLP/HTTP
collector, add `[telemetry.metrics]` beside the endpoint:

```toml
[telemetry]
endpoint = "http://127.0.0.1:4318"
service_name = "myapp"

[telemetry.metrics]
interval = "15s"     # default
```

Every interval the process snapshots its registry and `POST`s OTLP/JSON to `/v1/metrics` on the
same collector, with the same `headers` and `timeout` as traces. The registry is refreshed with the
same live reading `/metrics` takes before each snapshot, so a process nobody scrapes — a prefork
worker or the sidecar — still pushes its current numbers. Counters are cumulative monotonic
sums, gauges are gauges, and histograms use cumulative temporality with per-bucket counts. The
resource carries `service.instance.id` (the process id), so forked workers are distinct series.
Failed exports are logged once per outage and dropped — there is no retry queue — matching the trace
exporter. A deployment that wants metrics only still needs `[telemetry]` with an `endpoint`;
`sample_ratio = 0` turns trace export off while leaving the endpoint and headers in place.

## Exporting logs over OTLP

Request records can be pushed as OTLP log records to `/v1/logs` on the same collector, with no
file access log and no log shipper needed. Add `[telemetry.logs]` beside the endpoint:

```toml
[telemetry]
endpoint = "http://127.0.0.1:4318"
service_name = "myapp"

[telemetry.logs]
# sample_ratio = 0.01    # deterministic fraction; absent = every record
# status_min = 500       # only records whose status is at least this; absent = all statuses
```

This is an **independent sink**: the request record is exported whether or not
`[server.access_log]` is configured, and a site set to `access_log = false` still exports. To
exclude a site from the export, set `otlp_logs = false` in that site's table:

```toml
[sites.health]
hosts = ["health.internal"]
document_root = "/srv/health"
otlp_logs = false
```

`otlp_logs` is ignored while `[telemetry.logs]` is absent, so removing the export temporarily
does not require touching site tables. Each record is exported as one OTLP `LogRecord` with:

- `timeUnixNano` at the completion of the request, `severityText = "INFO"` (severity 9);
- `traceId` and `spanId` when the request has a trace, so a log query and a trace view name the
  same ids;
- `body` as `"METHOD target status"`;
- attributes named after the access log's fields (the JSON `id` is `request_id` here):
  `site` (when resolved), `request_id`,
  `method`, `target`, `protocol`, `host`, `remote_addr`, `remote_user`, `user_agent`, `referer`,
  `status` (int), `bytes_sent` (int), `request_time` (double), and `origin_time` (double, only
  when the request had an origin). Absent optional fields are omitted, never written as `-`.
  This shape is meant for a columnar store: a query like "requests per IP or user agent" is a
  `GROUP BY` over columns there.

Volume is bounded **before** a record is copied or queued:

- `sample_ratio` applies the same W3C consistent-probability arithmetic as `[telemetry].sample`:
  the 56 rightmost bits of the trace id when the request has a trace, otherwise an FNV-1a hash
  of the request id (so an adopted request id decides the same way at every hop). Lowering the
  fraction only ever removes records. `0.0` and `1.0` are exact.
- `status_min` drops records below the given status before sampling is checked; `status_min = 500`
  turns the export into an error feed.

Delivery matches the trace exporter: a bounded in-memory queue (drops and counts when full, never
blocks a request), a background thread that batches and posts with the shared pooled client, the
same `headers` and `timeout`, one warning per collector outage, and failed batches are dropped
rather than retried. At shutdown the queue is drained and one final batch is sent; the shutdown
summary reports exported, lost and dropped record counts. Under prefork every worker has its own
exporter and carries `service.instance.id` (its pid), so worker records remain distinct.

## Sampling

`[telemetry].sample` decides which traces leave the process. It is the cost control that
`trace_context` is not: `trace_context` says what a _backend_ is handed and works with no
`[telemetry]` table at all, while `sample` says what this server sends to its collector.

| Value                              | What is exported                                                                                                                                            |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"parent_based"` — **the default** | The traces an upstream service already decided to record, **and** a request that arrived with no `traceparent` at all. OTel's `ParentBased(root=AlwaysOn)`. |
| `"always"`                         | Every trace, whatever the caller's flag said.                                                                                                               |
| `"ratio"`                          | The fraction given by `sample_ratio`, chosen deterministically from the trace id.                                                                           |

The two halves of the default are worth separating, because only one is obvious:

- **A caller that says `-00` is obeyed.** That is a service declining to spend its tracing
  budget on this request, and a proxy that flipped the bit would make every downstream span
  appear regardless. nginx spells this policy `otel_trace $otel_parent_sampled`.
- **A request with no `traceparent` is recorded.** It has no parent to defer to — it is a
  _root_ — and treating its absent flag as `-00` would leave a standalone deployment, with
  nothing in front of it, exporting nothing at all while `[telemetry]` looked configured.

The decision is applied in one place and read twice: it becomes the `sampled` bit on the
`traceparent` a backend receives, and it decides whether this server's own span is exported.
One answer, so a backend can never be told `-01` by a server that then dropped the span — the
mismatch that makes a trace view show an orphaned parent with children it does not admit to.

### Ratio sampling

```toml
[telemetry]
endpoint = "http://127.0.0.1:4318"
sample = "ratio"
sample_ratio = 0.1          # one trace in ten
```

The decision is a function of the trace id and of nothing else — no clock, no counter, no
process state — so every hop applying the same fraction agrees about the same trace. The
arithmetic follows the W3C consistent-probability rule that OpenTelemetry's `ProbabilitySampler`
uses: the randomness is the seven rightmost bytes of the trace id, and a trace is kept when that
value is at or above a threshold derived from the fraction. Lowering the fraction therefore only
ever _removes_ traces, so a backend may sample more generously than the front-end without
losing anything the front-end kept.

`0.0` and `1.0` are exact — no traces and all traces — and the smallest accepted non-zero value
is `2^-56`, which is the resolution of 56 bits of trace id. Values outside `0.0`–`1.0` are
refused rather than clamped: `1.5` is an arithmetic error, and reading it as "all traces" is how
a tracing bill gets decided by a typo. `sample_ratio` beside any mode other than `"ratio"` is
refused too, for the reason `[status.metrics.collect].buckets` is refused on a counter: a setting read
by nothing is worse than one that is absent.

### What sampling never does

It does not touch the access log, and it does not change the trace id. A dropped trace is still
logged with the same correlation id, so a span that is missing from the collector is still
findable in the log by its trace id. That is why the decision is applied at the recording site
rather than by not minting an id.
