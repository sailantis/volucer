# Configuration

This reference lists configuration options, types, and defaults. Other pages explain
individual features.

## The file

Volucer reads TOML configuration from `volucer.toml` by default. Use
`volucer serve --config <path>` to select another file.

Every file is parsed as TOML regardless of its name or extension. For example,
`--config config.yaml` reads TOML, not YAML. Volucer does not read YAML or JSON.

Volucer uses a default filename only if it exists.

### Which file is read

Volucer checks these sources in order, using the first configured one:

1. **`-c` / `--config <path>`.** Always means what it says.
2. **`VOLUCER_HEALTH_CONFIG` or `VOLUCER_STATUS_CONFIG`**, for `volucer health` and
   `volucer workers restart` respectively. A probe can be pointed at a different file from the
   one `serve` reads.
3. **`VOLUCER_CONFIG`**, for every subcommand. This is the one an image with a fixed `CMD` can
   override without rewriting its command line.
4. **`volucer.toml`**, then **`.volucer.toml`**, in the working directory — the first that exists.

```sh
volucer serve                            # reads ./volucer.toml, else ./.volucer.toml
VOLUCER_CONFIG=/etc/volucer/app.toml volucer serve
volucer serve --config /etc/volucer/app.toml   # the flag wins over the variable
```

An empty variable is treated as unset; `VOLUCER_CONFIG=""` is not a path.

`.volucer.toml` can store configuration inside the document root, where the static layer
answers `404` for any dotfile, so it is not served. `volucer.toml` is checked first,
so deployments containing both keep using the existing file.

Configuration files are optional. If no file is selected or found, configure the server with
command-line overrides such as `-o key=value`, `--listen`, and `--fastcgi`. See
[Getting Started](00-GETTING-STARTED.md#run-without-a-configuration-file) for syntax and
limitations.

No file and an unreadable named file have different outcomes:

- No file is selected or found: command-line options provide the configuration.
- A file explicitly named by a flag or variable cannot be read: startup fails rather than
  silently falling back.

Unknown keys are errors; a typo prevents startup.

Exceptions are noted below.

Volucer accepts TOML 1.1, including multiline inline tables with trailing commas:

```toml
[status]
listen = "127.0.0.1:2114"

[status.metrics]
path = "/metrics"

collect = {
    app_orders_total = {
        type = "counter",
        help = "Orders the application counted",
    },
    app_queue_depth = { type = "gauge", help = "Jobs waiting" },
}
```

This is equivalent to using a `[status.metrics.collect.<name>]` header for each metric; the
forms can be mixed across files.

An inline table cannot be extended later in the same file with a table header or dotted key;
the TOML parser reports `cannot extend value of type inline table`. Command-line `-o`
overrides are applied after parsing, so they can add entries to either form. Use table headers
if the file needs to define a table in multiple places.

Some TOML editors and tools support only 1.0. Tombi supports 1.1 when configured in
`tombi.toml` at the repository root:

```toml
# tombi.toml at the repository root
toml-version = "v1.1.0"
```

Volucer does not read `tombi.toml`; use `volucer check` to validate configuration.

## The command line as a source

Each `-o section.key=value` adds or replaces a value before deserialization, whether the
configuration came from a file or started empty:

| Rule | Why |
|---|---|
| Values use TOML literal syntax. | `-o workers=8` sets a number. `127.0.0.1:8080` is read as a string. Quote values that could be interpreted as numbers or booleans. |
| A value that is not TOML is a string, and a size or span parses from that string. | `-o cache.max_bytes=128MiB` works, and so does the quoted `="128MiB"`: both reach the same parser and produce the same number. A mistyped or wrong-family unit is refused by name with the spelling that would work. |
| Unknown keys are rejected. | Overrides use the same strict validation as files, so `-o server.htpp=…` fails at startup and identifies the invalid key. |
| Environment variables are expanded first. | Overrides use the same expansion as the file, so `-o 'server.http=${HOST:-127.0.0.1}:8080'` works. |

`--listen` and `--fastcgi` abbreviate `-o server.http=…` and `-o server.fastcgi=…`.
They are applied before `-o` pairs, so an explicit override takes precedence.

Use dotted keys to override table values, such as `-o backends.app.workers=8`. Quote a key
that contains a dot:
`-o 'server.env."APP.NAME"=x'`.

Use zero-based indexes to address array-of-table entries:

| Form | Effect |
|---|---|
| `-o server.routes[0].backend=app` | Sets a field on the first element. |
| `-o server.routes[2].path_prefix=/x` | Appends an element if the array currently has two entries. Indices beyond the next available position are rejected, not padded. |
| `-o 'server.routes=[{ path_prefix = "/api" }]'` | Replaces the entire array with the supplied inline TOML value. |

Values must use TOML syntax, not PHP array syntax or JSON. Inline table keys use `=`.

`server.front_controller` cannot be set with `-o` to the empty value: its empty string means
"serve only real files," but is treated as a missing value for this key. Setting it to a
script path, e.g. `-o server.front_controller=app.php`, works. Use
`volucer serve --front-controller ''` to serve only real files.

`include` paths are relative to the file that names them. Paths for
`server.tls.certificate`, `server.tls.key`, `server.tls.client_ca`, `server.acme.cache`, file KV storage, and
`server.access_log.path` are relative to the main configuration file, even when specified in
a drop-in. Without a file, these paths are relative to the working directory.

`document_root` is always relative to the process's working directory. Start Volucer from the
intended directory or use an absolute path.

`volucer check` displays resolved paths.

### Paths on Windows

Forward slashes work as path separators on Windows, so Linux-style paths usually need only a
drive letter added.

Four things are Windows-specific and worth knowing:

| Written | Resolves to | Why |
|---|---|---|
| `"public"` | `<working directory>\public` | Relative — the working directory, never the config file's directory. |
| `"/srv/app"` | `C:\srv\app` on drive `C:` | **Drive-relative**: a root with no drive joins the *current drive*. Not the working directory. |
| `"C:/srv/app"` | `C:\srv\app` | Absolute. Forward slashes are fine. |
| `"C:\srv\app"` | **a parse error** | In a TOML basic string `\s` is an escape and `\U` starts a Unicode escape. |

On Windows, use forward slashes (`"C:/srv/app/public"`) or a TOML literal string
(`'C:\srv\app\public'`). Backslashes in double-quoted TOML strings may be parsed as escapes.

`volucer check` identifies drive-relative paths and shows how relative paths resolve.

## Splitting the file with `include`

Use `include` to split configuration across shared defaults, site-specific drop-ins, and
environment-specific settings.

```toml
# /etc/volucer/volucer.toml
include = ["base.toml", "conf.d", "sites/example.toml"]

[server]
http = "0.0.0.0:8080"
```

An included file is ordinary TOML — the same keys, the same strict validation, and the same
`${...}` expansion.

**Each entry is a file or a directory, decided by what the name resolves to**, and the list is read
**in the order written**. `["base.toml", "conf.d", "late.toml"]` reads `base.toml`, then every
`*.toml` of `conf.d` in byte order, then `late.toml`. MariaDB needs two directives —
`!include` and `!includedir` — because a line in an option file has nowhere to say "this one is a
directory"; a list does, so one key says everything and there is no precedence rule between two
kinds for a reader to learn.

**A directory contributes its `*.toml` files only**, so a `conf.d` shared with another program can
hold a README or a drop-in for something else. An entry named as a *file* is read whatever it is
called — `["extra.yaml"]` is read, because the name is not what decides the format. The two rules
differ because a file name is a deliberate statement about one file, while a directory is a folder
somebody else may add to.

An entry that is neither a file nor a directory is refused, and so is `include_dir`, named in the
message with the list that replaces it — an operator arriving from `my.cnf` should be told where the
key went, not that a key they have used for years is unknown.

**Position does not matter.** `include` is read from wherever it is written — the top of the file,
after the last table, or inside `[server]` — because it is removed from the parsed table before it is
merged. This matches MariaDB, whose option files splice `!include` as a *line*: their documentation
writes it inside `[mariadb]`, and a group header on either side of it changes nothing. In TOML a
`[table]` header *is* a scope, so a bare key written under one becomes `server.include` — the key is
extracted before that can happen, and no table in the model has an `include` field, so the name
cannot be a real setting.

```toml
[server]
http = "0.0.0.0:8080"

[backends.app]
kind = "worker"
command = "php worker.php"

include = ["conf.d"]     # read here, merged as if it were at the top
```

| Key | Type | What it does |
|---|---|---|
| `include` | list of paths | Files and directories to read, **in the order written**. |

`include` is written **once per file**, in one place. A second list is refused rather than ordered,
naming both places — any order would be the parser's alphabetical one, which no operator wrote.

**Precedence: the naming file wins.** Everything it includes is a *base* it amends. Within the
includes, later entries win over earlier ones, so `50-server.toml` overrides `10-base.toml` — which
is why the numeric prefixes MariaDB's packaged files carry work here unchanged. `-o` overrides still
beat all of them, and the command line remains the last word.

```text
include = [...]  ->  this file  ->  -o overrides
```

Two rules follow from TOML rather than from inheritance:

- **A table is merged key by key**, so a drop-in can add `[server.tls]` without restating
  `[server] http`. A key that is set twice is taken from the file read later.
- **An array is replaced, never concatenated.** Two files that both list `[[server.routes]]`
  cannot be merged element-wise — there is no key to match them on — so the later list is the
  list.

Behaviour worth knowing:

- **A directory entry is one level deep**, and reads `*.toml` only. A `README`, an editor backup,
  and a subdirectory are ignored. `.TOML` is matched case-insensitively.
- **An entry that resolves to neither a file nor a directory is an error.** A typo must not quietly
  produce a deployment missing every drop-in; the message says which include named it.
- **A cycle is an error**, named by the chain that closes it. The same file reached by two
  spellings counts as one file.
- **A chain may be ten files deep**, the same limit MySQL's option files enforce. Beyond that the
  effective values exist in no file a reader can open.
- **Runtime paths inside an included file are not re-based.** The merge produces one configuration
  and one configuration has one directory, so `[server.access_log] path` in a drop-in resolves
  against the *main* configuration file's directory, not the drop-in's. Only `include` is relative
  to the file that writes it — see [Relative paths](#the-command-line-as-a-source).
- **The directive may be written anywhere**, including after the last table or inside one — see
  [position does not matter](#splitting-the-file-with-include). It may be given only once per file,
  and the second place is refused by name.
- **`volucer check` lists every file it merged**, in merge order, with the last marked as the one
  named on the command line. With more than one file that list is the fastest answer to "why is my
  edit being overridden".

## Environment variables in the file

Volucer expands `${NAME}` and `${NAME:-default}` from its environment **before parsing the
file**. Expansion works in strings, numbers, ports, and listener addresses:

```toml
[server]
http = "127.0.0.1:${PORT:-8080}"

[backends.app]
kind = "worker"
command = "php worker.php"
workers = ${WORKERS:-0}
```

| Form | Meaning |
|---|---|
| `${NAME}` | The variable's value. **Unset is an error**, naming the variable and the line. |
| `${NAME:-default}` | The value, or `default` when the variable is unset **or empty** — bash's `:-`. |
| `$$` | One literal `$`, so `$${NAME}` is the text `${NAME}`. |

Only braced variables are expanded; bare `$NAME` remains unchanged. This avoids
substituting dollar signs in passwords, DSNs, and log settings.

Note:

- Variables in comments are expanded because expansion is textual.
- An unset variable without a default is an error, not an empty string.
- Newline and NUL values are rejected to prevent injected TOML or invalid configuration.

`volucer check` uses the same loading and expansion as `serve`.

## Sizes and durations

Every size and every span states its unit **in the value**, not in the key. A byte bound is
`max_body = "32MiB"`, and a lifetime is `request_timeout = "30s"`. This replaces the older
convention of writing the unit into the key (`max_body_bytes`, `request_timeout_ms`) for one
reason: the ranges a cache and a server actually use are unreadable as bare integers. A lifetime
spans `0s` to `365d`, and `max_ttl_s = 31536000` is a number nobody reads correctly at a glance.

### Byte sizes

| Spelling | Meaning | Example |
|---|---|---|
| `KiB`, `MiB`, `GiB`, `TiB` | powers of 1024, and the documented form | `"256MiB"` |
| `K`, `M`, `G`, `T` | the same numbers, in the form nginx and Varnish use | `"256M"` |
| a plain integer | bytes, and the canonical spelling `check` prints | `268435456` |
| `KB`, `MB`, `GB`, `TB` | **refused by name** | — |

`"256MiB"`, `"256M"` and `268435456` are one number. The decimal SI forms are refused rather than
guessed at, because `"100MB"` in a byte field almost always means 100 MiB, and reading it as
100,000,000 bytes is a 4.8% shortfall no test would notice. The refusal names the correct spelling
and the exact conversion.

### Durations

A duration is one or more `<number><unit>` components, summed. **A bare integer is refused**,
because it has no single correct reading: the keys this replaced spelled their unit `_ms` in some
places and `_s` in others, so guessing would silently change a value by a factor of a thousand.

| Unit | Meaning |
|---|---|
| `ns`, `us`, `ms`, `s`, `m`, `h`, `d` | nanoseconds to days |

Compound forms are sums: `"1m15s"` is 75 seconds, `"2d12h"` is two and a half days. A fractional
value (`"1.5s"`) is refused; write `"1500ms"`.

**Case is significant.** `"1m"` is one minute and `"1M"` is one mebibyte, and each is refused in the
other's field by the name of what it means there. This is why `MiB` is the documented spelling: a
bare `m` and a bare `M` differ only in case.

### The resolved value is what `check` prints

`volucer check` and `config.describe` always print the canonical form — an integer of bytes, or the
largest unit that divides a span — so a log line, a metric and a report cannot disagree about what a
bound is.

### Migrating from the unit-in-key spelling

Every old key is refused by name, with the spelling that reproduces the number that was written. A
file written for the previous release does not start until it is updated, and the message says how:

```
server.max_body_bytes carries its unit in the value now rather than in the key:
write `max_body = "32MiB"` (the old spelling is no longer read, and `max_body_bytes` is the replacement)
```

The conversions are mechanical. A `_ms` key becomes the same number of milliseconds as a span; a
`_s` or `_seconds` key becomes the same number of seconds; a `_mb` key becomes that number of
**mebibytes** (`memory_limit_mb = 256` is `memory_limit = "256MiB"`); a `_bytes` key becomes a byte
size. `volucer check` reads the refusal before any other rule, so a file with one old key reports
that key rather than a consequence of not having set the new one.

| Old key | New key | Unit |
|---|---|---|
| `max_body_bytes` | `max_body` | bytes |
| `stream_threshold_bytes` | `stream_threshold` | bytes |
| `shutdown_timeout_ms` | `shutdown_timeout` | duration |
| `interval_ms` | `interval` | duration |
| `request_timeout_ms` | `request_timeout` | duration |
| `reload_timeout_ms` | `reload_timeout` | duration |
| `ready_timeout_ms` | `ready_timeout` | duration |
| `restart_backoff_ms` | `restart_backoff` | duration |
| `drain_timeout_ms` | `drain_timeout` | duration |
| `idle_timeout_ms` | `idle_timeout` | duration |
| `stream_idle_timeout_ms` | `stream_idle_timeout` | duration |
| `read_timeout_ms` | `read_timeout` | duration |
| `timeout_ms` | `timeout` | duration |
| `idle_ping_ms` | `idle_ping` | duration |
| `memory_limit_mb` | `memory_limit` | bytes (from megabytes) |
| `max_multirange_bytes` | `max_multirange` | bytes |
| `max_frame_bytes` | `max_frame` | bytes |
| `max_message_bytes` | `max_message` | bytes |
| `min_length` | `min` | bytes |
| `job_lease_seconds` | `job_lease` | duration (from seconds) |
| `idle_timeout_seconds` | `idle_timeout` | duration (from seconds) |
| `call_timeout_seconds` | `call_timeout` | duration (from seconds) |
| `max_age_s` | `max_age` | duration (from seconds) |
| `alt_svc_ma_seconds` | `alt_svc_max_age` | duration (from seconds) |

## Top level

| Key | Type | Default | What it does |
|---|---|---|---|
| `include` | list of paths | empty | Files and directories to read first, in the order written. See [Splitting the file](#splitting-the-file-with-include). |
| `backends` | table of tables | empty | The named backends. See [Backends](02-BACKENDS.md). |
| `sites` | table of tables | empty | Per-host applications. See [Routing and Sites](03-ROUTING-AND-SITES.md). |
| `server` | table | all defaults | Listeners, paths and HTTP behaviour. |
| `status` | table | absent | The status listener: readiness, metrics and worker routes. Absent means no endpoint. |
| `telemetry` | table | absent | OTLP trace export. Absent means no export. |
| `kv` | table of tables | empty | Named key-value storages. |
| `lock` | table | absent | The lock backend. |
| `jobs` | table | absent | The queue configuration. |

## Sections enabled by their presence

Some features are enabled by declaring their table, even when it is empty:

| Section | What its presence turns on |
|---|---|
| `[server.tls]` | TLS |
| `[server.http3]` | HTTP/3 over QUIC, on its own UDP listener (needs a build with the `http3` feature) |
| `[server.acme]` | Automatic certificates (`enabled` inside it defaults to `true`) |
| `[server.access_log]` | Access logging |
| `[server.rate_limit]` | Rate limiting |
| `[server.access]` | IP allow/deny lists |
| `[server.basic_auth]` | A password prompt (it must name users) |
| `[server.forward_auth]` | An external authentication service (it must name `origin` and `path`) |
| `[server.path_access]` | Address rules for a site or some of its paths (it must refuse somebody) |
| `[server.sendfile]` | `X-Sendfile` / `X-Accel-Redirect` |
| `[status]` | The status listener, and therefore `/health` and `/ready` |
| `[status.metrics]` | The Prometheus exposition (`/health` and `/ready` stay as they were) |
| `[status.workers]` | The worker-control routes |
| `[telemetry]` | OTLP trace export |
| `[lock]` | The lock backend |
| `[jobs]` | Queues |
| `[kv.<name>]` | That key-value storage |

For TLS and ACME, table presence enables the feature without a separate, potentially
conflicting flag.

**`[server.cache]` is the exception.** Its presence turns nothing on: `enabled` has no
default and must be written. A cache changes which responses reach a backend and how
old a client's copy may be, so it is a statement a deployment makes rather than one it
discovers — a table whose other keys were written while an operator was still deciding
must not begin storing responses because it parses. See [The HTTP
cache](#servercache).

## `[server]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `http` | string | absent | The cleartext listener endpoint: `host:port`, e.g. `127.0.0.1:8080`, or `unix:/run/volucer/http.sock`. |
| `https` | string | absent | The TLS listener address — **TCP only**. Separate from `http`, so you can serve both. |
| `fastcgi` | string | absent | The FastCGI listener, for nginx or another web server to forward to. `host:port` or `unix:/run/volucer/fcgi.sock`. |
| `document_root` | path | `.` | Where PHP scripts and static files are resolved from. |
| `front_controller` | string | `index.php` | The script a path that names no file is handed to. |
| `script_extensions` | array of strings | `["php", "php3", "phtml"]` | Which extensions are executed as PHP. |
| `max_body` | integer | `33554432` (32 MiB) | The largest request body either front-end accepts. |
| `shutdown_timeout` | integer | `30000` | How long a stop may spend finishing in-flight requests. `0` means do not wait. See [Operations](11-OPERATIONS.md#systemd). |
| `stream_threshold` | integer | `1048576` (1 MiB) | The response size past which a backend's answer is relayed rather than buffered. `0` disables relaying. See [Streamed responses](#stream_threshold). |
| `max_connections` | integer | `512` | The most concurrent client connections the HTTP front-end accepts. `0` means no ceiling; `--max-connections` overrides it. |
| `max_connections_per_ip` | integer | `0` (disabled) | The most concurrent HTTP connections from one client IP address. `0` disables the limit. Applies to the TCP and HTTP/3 listeners; see [Client timeouts and the per-IP limit](#client-timeouts-and-the-per-ip-limit). |
| `header_read_timeout` | duration | `"15s"` | How long a client may take to send a request head, including between keep-alive requests. `0` is refused. |
| `http2_keepalive_interval` | duration | `"60s"` | How long an idle HTTP/2 connection waits before the server sends a `PING`. `"0s"` disables the pings. |
| `http2_keepalive_timeout` | duration | `"20s"` | How long an unanswered HTTP/2 keep-alive `PING` is waited for before the connection is closed. `0` is refused. |
| `body_read_timeout` | duration | `"30s"` | The longest gap allowed between two chunks of a request body. A buffered request answers `408`; a streamed body is aborted. `0` is refused. |
| `send_timeout` | duration | `"30s"` | How long a write to a client may make no progress before the connection is closed. `0` is refused. |
| `proxy_protocol` | bool | `false` | Require a PROXY protocol v1/v2 header on every TCP `http`/`https` connection and use its source address as the client peer. See [PROXY protocol](#proxy-protocol). |
| `threads` | integer | half the cores, rounded up | Worker threads for the HTTP front-end's runtime. An absent value becomes **half the cores** of `std::thread::available_parallelism()` — the process's share, not the machine's — because a Volucer process also runs backend processes or interpreter lanes on the same cores and one runtime thread per core oversubscribes them (measured on 12 cores with 12 `attach` workers: 6 threads answered 71–74k rps against 58k at 12, and 90k against 88k at 64 workers). On Unix TCP listeners with more than one resolved thread the front-end runs one single-threaded runtime per thread over its own `SO_REUSEPORT` socket; other platforms, unix-socket listeners and a single thread use `tokio`'s multi-threaded runtime. `TOKIO_WORKER_THREADS` is still honoured when the key is absent. A written number is always used as written. `0` is refused. See [Operations](11-OPERATIONS.md#sizing-the-runtime). |
| `error_pages` | table | absent | A page per error status: `"502" = "pages/502.html"`, or a class such as `"4xx"`, or `"default"`. Only 400–599 are accepted. |
| `static_files` | table or bool | enabled | The static file layer. See [Static Files](04-STATIC-FILES.md). |
| `compression` | table | absent | Response compression. Off unless the table is there. |
| `serve_only` | string | `"all"` | `"all"`, `"backend"` or `"static"`. |
| `well_known` | bool | `false` | Publish `/.well-known/`. Per site too. See [Static Files](04-STATIC-FILES.md#well-known). |
| `default_backend` | string | — | The backend used when a request matches no route. Optional when there is exactly one backend, which is then used; required once there are several. |
| `routes` | array of tables | empty | The routing rules for the unnamed site. See [Routing and Sites](03-ROUTING-AND-SITES.md). |
| `env` | table | empty | Environment variables every started process inherits. |
| `tls` | table | absent | TLS configuration. Presence enables it. |
| `acme` | table | absent | Automatic certificates. Presence enables it. |
| `redirect_to_https` | bool | `false` | Answer cleartext requests with a 301 to the `https://` equivalent. Per site too. See [TLS and ACME](05-TLS-AND-ACME.md). |
| `hsts` | table | absent | `Strict-Transport-Security` for every site that does not state its own. See [TLS and ACME](05-TLS-AND-ACME.md). |
| `access_log` | table | absent | The access log. Presence enables it. |
| `proxy` | table | absent | Which peers may assert a client address. |
| `rate_limit` | table | absent | The rate limiter. Presence enables it. |
| `access` | table | absent | IP allow/deny rules. Presence enables them. See [`[server.access]`](#serveraccess). |
| `basic_auth` | table or `false` | absent | A password in front of the site or some of its paths. Per site too. See [Access Control](16-ACCESS-CONTROL.md#basic-authentication). |
| `forward_auth` | table or `false` | absent | Ask an external authentication service about the site or some of its paths. Per site too. See [Access Control](16-ACCESS-CONTROL.md#external-authentication). |
| `path_access` | table or `false` | absent | Which addresses may reach the site or some of its paths; `satisfy = "any"` combines the rules with `basic_auth`/`forward_auth` as OR. Per site too. See [Access Control](16-ACCESS-CONTROL.md#restricting-paths-by-address). |
| `headers` | table | absent | Headers added to, replaced on or taken from every response. Per site too. See [`[server.headers]`](#serverheaders). |
| `sendfile` | table | absent | Directories a backend may serve a file from. Presence enables `X-Sendfile`. |
| `trace_context` | string | `"extract"` | How the client's trace context is handled when setting a backend's `traceparent`: `"ignore"`, `"extract"`, `"inject"` or `"propagate"`. See [Observability](06-OBSERVABILITY.md#trace-context). |

### `trace_context`

These values correspond to nginx's `otel_trace_context` setting:

| Value | Reads the client's `traceparent` | Sends Volucer's context to the backend |
|---|---|---|
| `"ignore"` | no | no |
| `"extract"` | yes | no — the default |
| `"inject"` | no | yes |
| `"propagate"` | yes | yes |

### Unix-socket listeners

`http` and `fastcgi` accept Unix sockets as well as `host:port`. For example:

```toml
[server]
http = "unix:/run/volucer/http.sock"
fastcgi = "unix:/run/volucer/fcgi.sock"
```

A Unix socket differs from TCP in these ways:

| | On a TCP listener | On a unix socket |
|---|---|---|
| The bound endpoint in the startup banner | `127.0.0.1:8080` | the socket path |
| `SERVER_PORT` when the request sends no `Host` | the bound port | `80` (the CGI default) |
| `REMOTE_ADDR` | the client's address | **absent** — there is no peer address to report |
| A rate limit keyed on `key = "ip"` | one bucket per client | no bucket: nothing to key on |
| `redirect_to_https` | works | **refused at `check`**, because there is no port to name |
| `sites.*.protocols` / `addresses` binding | matched against the local IP | an address binding cannot match |

Notes:

- Volucer removes stale socket paths before binding and removes them after a clean stop.
- `https` and `[server.http3].listen` do not accept `unix:`. `volucer check` reports this.

To preserve client addresses, put the socket behind nginx. For FastCGI, nginx sets
`REMOTE_ADDR`; for HTTP, use `X-Forwarded-For` with a `[server.proxy]` trust list.

`"extract"` (default) reads and forwards the client's context unchanged. `"inject"` sends
Volucer's context without reading the client's. `"propagate"` reads the client context and
replaces it with Volucer's context, making backend spans children of Volucer's span.
`"propagate"` is opt-in because it changes the forwarded context.

This setting controls context sent to backends and does not require `[telemetry]`.

### `max_body`

A byte size with the unit in the value — see [Sizes and durations](#sizes-and-durations). The
default is `"32MiB"`.

The limit applies to HTTP and FastCGI, not `upstream` requests, whose bodies stream to the
origin. Set that limit on the origin.

Zero is rejected because it would reject every request with a body.

### `stream_threshold`

Below the threshold, the backend response is buffered whole and can be compressed. Above it,
Volucer sends the headers immediately and relays the body in chunks, reducing memory use for
large downloads.

Relaying has these effects:

- Responses are not compressed; compression requires the full body.
- A response that declared `Content-Length` keeps it; one without a length uses
  `Transfer-Encoding: chunked`.
- If the backend stops before `END_REQUEST`, Volucer closes the connection before the body is
  complete — without the terminating chunk, or short of the declared length — so clients can
  detect truncation.

These responses are not relayed:

| Not relayed | Why |
|---|---|
| A non-2xx response | Error pages require the full body, and a sent status cannot be changed. |
| An `X-Sendfile` / `X-Accel-Redirect` answer | The static layer handles this instruction, including ranges and validators. See [Static Files](04-STATIC-FILES.md#x-sendfile). |

A response that is not relayed and grows past the threshold is refused rather than buffered
without limit.

`0` disables relaying for CGI responses, which are then buffered. For `upstream`, it means
buffer all responses with a declared length; responses without one still stream.

Volucer cannot make an application stream its output. PHP must flush incrementally; an
application that builds a large string before echoing it has already used that memory.

This applies to `spawn_cgi`, `external`, and `[server.http]`. For `upstream`, it applies only
to responses with a declared `Content-Length`; chunked responses are passed through. See
[Backends](02-BACKENDS.md#compression-of-an-origins-answer).

### Client timeouts and the per-IP limit

These bound how long a client that has stopped talking or stopped reading can hold a connection
slot. All are restart-only, like `max_connections`: each connection reads them when it is
accepted.

| Key | Default | What it bounds | Zero |
|---|---|---|---|
| `header_read_timeout` | `"15s"` | A request head, including the wait for the next head on an idle keep-alive connection (HTTP/1). | Refused |
| `http2_keepalive_interval` | `"60s"` | How long an HTTP/2 connection may go without a client frame before the server pings it. | Disables the pings |
| `http2_keepalive_timeout` | `"20s"` | How long an HTTP/2 keep-alive ping may go unanswered before the connection is closed. | Refused |
| `body_read_timeout` | `"30s"` | The **gap** between two chunks of a request body, not the upload's total duration. A buffered request (CGI, or a worker that cannot stream) answers `408 Request Timeout`; a streamed body (worker or `upstream`) is aborted and the connection closed. HTTP/3 applies it to its buffered body read too. | Refused |
| `send_timeout` | `"30s"` | A client write that makes **no progress**. The timer arms only while a write is waiting for the socket and resets on every completed write or flush, so a long download or an SSE feed that is being read is unaffected; a client that stops reading is disconnected once the kernel send buffer fills. | Refused |
| `max_connections_per_ip` | `0` | Concurrent HTTP connections from one client IP address. `0` disables the check — the default, because behind a NAT or a proxy that does not report client addresses every user shares one peer. | Disables the limit |

The per-IP limit counts connections against `max_connections` as well: both ceilings apply. It is
keyed on the connection's socket peer, on the TCP listener and on HTTP/3 — a request's
`[server.proxy]`-resolved address is a per-request identity and does not change the connection
count. A unix-socket listener has no peer IP and is exempt. Refusals use the same rate-limited
logging as the global connection ceiling, so one client at its limit cannot fill the log.

```toml
[server]
header_read_timeout = "10s"
http2_keepalive_interval = "30s"
http2_keepalive_timeout = "10s"
body_read_timeout = "20s"
send_timeout = "20s"
max_connections_per_ip = 32
```

### PROXY protocol

`proxy_protocol = true` makes every TCP connection to the `http` / `https` listeners begin with a
[PROXY protocol](https://www.haproxy.org/download/2.9/doc/proxy-protocol.txt) v1 or v2 header:

```toml
[server]
http = "127.0.0.1:8080"
proxy_protocol = true
```

The source address in the header becomes the connection's client peer, so `REMOTE_ADDR`, the
access log, `[server.access]`, `path_access`, rate limits and `max_connections_per_ip` all see the
client the proxy saw instead of the proxy. A missing, timed-out or malformed header closes the
connection before any request or TLS handshake is read (the `header_read_timeout` bounds the read).

- **Only enable it behind a proxy that always sends the header.** A direct client could otherwise
  claim any source address. Refused at `check` when neither `http` nor `https` is a TCP listener:
  there is no client peer to replace on a unix socket, and the FastCGI listener is nginx's business.
- **`[server.proxy]` still layers on top.** `trusted_subnets` is matched against the *socket* peer
  (the proxy), and a trusted forwarded header (`X-Forwarded-For` by default, or any header named in `trusted_headers`) wins when present;
  otherwise the PROXY source is the client. `volucer check` warns when `proxy_protocol` is on and no
  `[server.proxy]` table is configured, because the proxy's forwarded headers will not be read.
- **HTTP/3/QUIC is unaffected**: QUIC keeps its own transport peer and has no PROXY header.
- **TLS and `plain = true` work unchanged**: the header is consumed first, then the next byte is
  handed to the TLS acceptor or the plaintext sniff. ACME's `acme-tls/1` relay sees only the
  ClientHello that follows the header.
- **Restart-only**, like `max_connections_per_ip`: the header reader is chosen when a connection
  is accepted.

### `serve_only`

| Value | Behaviour |
|---|---|
| `all` | Static files first, then the backend. The default. |
| `backend` | The backend only. A path naming a file is dispatched like any other. |
| `static` | Files only. A path naming no file is a 404, and no backend is consulted. |

### `[server.env]`

These variables are inherited by every process Volucer starts, including workers, job
consumers, `php-cgi` slots, and supervised `upstream` origins.

```toml
[server.env]
APP_ENV = "production"
DATABASE_URL = "postgres://app@db/app"
```

Values are applied in this order:
`inherited environment → [server.env] → backend-specific env`. A backend's `env` takes
precedence over `[server.env]`.

`attach` workers do not receive these settings because Volucer does not start them.

Variable names retain their spelling and case. Names containing `=` or NUL are rejected
because they cannot be passed to the process environment.

`config.describe` lists variable names but omits values, including expanded values.

### The server's own variables

Volucer sets these variables after configured values, so they cannot be overridden:

| Variable | Value |
|---|---|
| `VOLUCER_VERSION` | The version of the volucer that started the process. |
| `VOLUCER_WORKER_SOCKET` | Where a `socket`-transport worker connects back — see [Worker Applications](07-WORKER-APPLICATIONS.md). |
| `VOLUCER_FCGI_ADDRESS` | The address a `spawn_cgi` slot must bind. Only read by a `command` deployment; `php-cgi` takes it as `-b`. |

`VOLUCER_VERSION` identifies the Volucer version that started a `php-cgi` process or
supervised origin. Worker SDKs report their version during the handshake.

`VOLUCER_FCGI_ADDRESS` matches the `{address}` placeholder and tells `spawn_cgi` where to
bind. It is set after backend-specific environment values.

### `front_controller`

Paths that do not name a file are passed to this script with `PATH_INFO` set. For example,
`index.php` can handle `/users/42`.

Use `--front-controller ''` to disable it and serve only existing files. An empty TOML value
is refused by validation rather than treated as an absent key: TOML cannot tell `""` from the
key being absent, so the meaning is reserved for the flag. A site states `front_controller = false`
instead (see [Routing and Sites](03-ROUTING-AND-SITES.md#front_controller--false)).

## `[server.static_files]`

This section can also be set to a plain `true` or `false`, as shorthand for `enabled`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `true` | Serve files from the document root. |
| `precompressed` | bool | `false` | Serve `file.gz` or `file.br` when the client accepts that encoding. |
| `directory_index` | bool | `true` | Serve an index file for a directory. |
| `index_files` | array of strings | `["index.html"]` | Index file names tried in order; each must be a plain single file name and not a script extension of the site. Refused when empty. See [Directory indexes](04-STATIC-FILES.md#directory-indexes). |
| `directory_listing` | bool | `false` | Answer a directory with no index file with a generated listing (opt-in). See [Directory listing](04-STATIC-FILES.md#directory-listing). |
| `directory_listing_format` | string | `"html"` | Generated listing output: `"html"` (styled table with name, size and modified time) or `"json"` (array of entries). |
| `cache_control` | string | `"public, max-age=3600"` | The `Cache-Control` header on served files. |
| `max_multirange` | integer | `1048576` (1 MiB) | The largest total a multi-range request may ask for. |
| `extensions` | table | *(none)* | `deny`, `skip` and `only` lists. See [Static files](04-STATIC-FILES.md#which-extensions-may-be-served). |
| `mime_types` | table of strings | *(empty)* | Extension-to-`Content-Type` entries (`"webmanifest"` or `".webmanifest"`, lowercased without the dot) that override the built-in table and unknown extensions; a site's entries overlay the server's by extension. See [Content types](04-STATIC-FILES.md#content-types). |

**Static-file serving is enabled by default.** You do not need to add this section to
serve files.

**A table only overrides the settings it contains.** If `enabled` is omitted, its
inherited value remains unchanged. For example, this explicitly disables static files:

```toml
[server.static_files]
enabled = false
```

This changes the cache header without changing whether static-file serving is enabled:

```toml
[server.static_files]
cache_control = "public, max-age=60"
```

Use `static_files = false` as a one-key opt-out, or `static_files = true` to enable
serving while retaining the other inherited settings. A site's
`[sites.<name>.static_files.mime_types]` table inherits the server's entries and overrides the
extensions it names.

Requests for hidden files (dotfiles such as `/.env`) always return **404**, not 403. This
avoids revealing whether a hidden file exists. There is no setting that serves them; see
[`.well-known`](04-STATIC-FILES.md#well-known) for the one published exception.

## `[server.cache]`

An HTTP cache for cacheable responses, so a hit reaches neither a backend nor the disk.
Caching is **off unless `enabled = true`**; every other key has a default, so an
upgrading deployment is unchanged. The chapter [The HTTP cache](15-HTTP-CACHE.md) covers
the policy, the TTL guidance and the single-process limitation; this is the reference.

**Cache policy is independent of the route table.** A route answers "which layer or
backend serves this request"; a rule below answers "may this response be stored, and for
how long". The two overlap on paths constantly and that is expected: a rule may match a
path no route mentions, a route may be changed without touching a TTL, and a TTL may
change without touching routing.

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | **required** | Whether this deployment caches at all. |
| `driver` | string | `"memory"` | Where entries live: `memory` (this process's heap) or `disk` (one file per variant). |
| `scope` | string | `"worker"` | Which lifetime the pools have: `worker` (one cache per worker under `embedded_prefork`) or `shared` (one shared-memory region every worker maps, so a fill anywhere is a hit everywhere and a purge reaches everyone; with `driver = "disk"` the region is one index over one directory of cache files, locked and scanned by the supervisor at startup). A shared pool is spread over up to 64 shards (a worker pool over 16), capped so an allowed object still fits a shard. `shared` needs Linux and a local epoch, and is refused beside `epoch.driver = "redis"`. Only meaningful beside an `embedded_prefork` backend; refused elsewhere. |
| `path` | path | *(required for `disk`)* | The directory a `disk` pool stores its files in, relative to the configuration file. A named pool with no `path` gets `<base>/<pool name>`. Refused beside `driver = "memory"`. |
| `max_bytes` | size | `"256MiB"` | The bound on held bytes: disk file bytes for a `disk` pool, body plus a metadata estimate for a `memory` pool. |
| `max_object_bytes` | size | `"2MiB"` | The largest single response stored; a larger one is streamed and never committed. |
| `eviction` | string | `"lru"` | `"lru"` or `"ttl-first"`: what to evict when an entry does not fit. |
| `lock_wait` | duration | `"1s"` | How long a request waits for an identical in-flight fill. `0s` disables collapse. |
| `respect_origin_headers` | bool | `true` | Whether the origin's `s-maxage`/`max-age` may set the lifetime. |
| `max_ttl` | duration | `"365d"` | A ceiling over every rule and every origin. |
| `default_ttl` | duration | `"0s"` | The lifetime of a response whose origin states none and no rule states one. |
| `negative_ttl` | duration | *(none)* | The lifetime of a cached `404`/`410`. |
| `stale_while_revalidate` | duration | `"30s"` | How long a stale entry may be served while one request refreshes it. |
| `stale_if_error` | duration | `"60s"` | How long a stale entry may be served when the origin fails. |
| `allow_static` | bool | `false` | Whether a rule may store a file the static layer served. |
| `bypass` | table | *(none)* | The hard deny-list. See below. |
| `key` | table | *(none)* | The primary and variant key. See below. |
| `purge` | table | *(none)* | Tag ingestion and purge behaviour. |
| `epoch` | table | *(local)* | Where the invalidation counter lives; see [`[server.cache.epoch]`](#servercacheepoch). |
| `rules` | array of tables | *(empty)* | The ordered cache rules. |
| `pools` | table of tables | *(empty)* | Additional pools, with the same storage keys. |

`default_ttl = "0s"` means **"the application must state freshness"**, not "cache
forever": heuristic freshness is never applied. `max_bytes = 0` and `max_object_bytes = 0`
are refused, and so is an object bound larger than the pool bound.

`max_bytes` counts body bytes plus an estimate for the metadata beside them. The map's
own overhead is roughly two to three times the counted bytes, so `"256MiB"` is a process
that may hold substantially more heap.

### `[server.cache.bypass]`

Consulted **before any rule**, and impossible to loosen from a site: a site's lists are
added to these. `Authorization`, any `Cookie` and `Range` are refused whatever the table
says.

| Key | Type | What it does |
|---|---|---|
| `methods` | list | Request methods never stored. Only `GET`/`HEAD` are stored at all, so this documents rather than decides. |
| `status_codes` | list of ints | Response statuses never stored. **A deny-list**, unlike a rule's key of the same name. |
| `headers_present` | list | Request headers whose presence bypasses. |
| `cookies_present` | list | The only legal value is `["*"]`, which is already the default. A name list is refused: it fails open the day an application adds a cookie. |
| `paths` | list | Request paths. A trailing `*` is a prefix on a segment boundary; no `*` is an exact match. |

### `[server.cache.key]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `include_scheme` | bool | `true` | Distinguish `http` from `https`. |
| `include_host` | bool | `true` | Distinguish `Host` names. |
| `query_sort` | bool | `false` | Sort query parameters before keying. |
| `query_ignore` | list | *(empty)* | Parameters dropped before keying, e.g. `utm_source`. |
| `vary_headers` | list | *(empty)* | Request headers that separate variants, in addition to the response's `Vary`. |

### `[server.cache.purge]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `enable_tags` | bool | `false` | Accept `Surrogate-Key`/`Cache-Tag` from a backend as a tag source; the header is stripped before a client sees it. |
| `soft_purge` | bool | `false` | Mark an entry stale rather than removing it, so one request revalidates. |
| `on_roll` | string | `"none"` | What a **completed** roll (`SIGUSR2`, `workers restart`, or a `[reload]` watcher set to `roll`) does to the cache. `stale` marks every entry for revalidation, so a warm cache stays warm at one origin request per URL; `clear` empties every pool, which is the most correct answer and the most expensive one. **A partial sweep never invalidates** — it has not deployed everything yet, and the sweep that finishes it would invalidate again. `volucer check` prints the setting when it is not `none`. |

### `[server.cache.epoch]`

Whether an invalidation reaches only this process or every instance, and how a shared counter is reached.
**Storage is a separate axis**: a pool's `driver` says where entries live (`memory` or `disk`), and this
table says where the invalidation counter lives. A disk pool can share its epoch, and a memory pool can too.

| Key | Type | Default | What it does |
|---|---|---|---|
| `driver` | string | `"local"` | `local` keeps this process's own counter. `redis` reads and publishes one counter for the fleet; it needs the `redis` cargo feature and a `url`. |
| `refresh` | duration | `"1s"` | **The visibility window** for a shared epoch. A purge in another instance is noticed when this process next reads the counter, so up to this much of a peer serving what was just invalidated. `"0s"` is refused — it would put a network round trip on every hit. |
| `url` | string | *(required for `redis`)* | `redis://host:port/db` or `rediss://…`. A password over plaintext `redis://` is refused — the same rule every other Redis table in this book follows. `check` prints the address with the userinfo removed. |
| `pool_size` | int | `16` | Connections the epoch reader keeps. |
| `read_timeout` | duration | `"2s"` | How long one epoch command may take before the read falls back to the last value this process saw. |
| `key_prefix` | string | `"volucer:cache:"` | The prefix the epoch key carries; both ends of a fleet must state the same value to share a counter. |

`driver = "redis"` used to sit directly on `[server.cache]` and mean a shared epoch rather than a storage
driver; that spelling, `[server.cache.purge] epoch/epoch_refresh`, and the flat `url`/`pool_size`/`read_timeout`/
`key_prefix` keys are refused with a message naming `[server.cache.epoch]`.

### `[[server.cache.rules]]`

Scanned in order; **the first rule whose selectors all match wins**. Every selector that
is written must match.

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | string | **required** | The rule's identity. Part of the cache key, so a changed rule cannot serve an entry stored under the old one. |
| `description` | string | *(none)* | Printed by `volucer check`. |
| `paths` | list | *(empty)* | Path patterns, as in `bypass.paths`. |
| `extensions` | list | *(none)* | File extensions, case-insensitively and with the leading dot optional. |
| `hosts` | list | *(empty)* | Host patterns, in a site's `hosts` spelling. |
| `methods` | list | `["GET", "HEAD"]` | Methods this rule matches. |
| `status_codes` | list of ints | the default set | Which statuses this rule may store. **An allow-list**, unlike the bypass key. |
| `ttl` | duration | inheritance | The lifetime for a response whose origin states none. |
| `stale_while_revalidate` | duration | inheritance | This rule's window. |
| `stale_if_error` | duration | inheritance | This rule's window. |
| `require_public` | bool | `false` | Store only a response that says `public` or carries `s-maxage`. |
| `respect_origin_headers` | bool | inheritance | Whether the origin may state a longer lifetime. |
| `allow_static` | bool | inheritance | Whether this rule may store a static file. |
| `browser_ttl` | duration | absent | `Cache-Control: public, max-age=<seconds>` written on answers served from this cache. Must not exceed `max_ttl`. Refused on a status-only rule. |
| `immutable` | bool | `false` | Adds `, immutable` to the browser directive. Requires `browser_ttl`. |

The storability set is `200, 203, 204, 301, 308, 404, 410`. `206` is deliberately absent:
a partial response is a fragment of a representation, and storing one under the URL that
denotes the whole is a correctness bug with no visible cause.

**A rule that names only `status_codes` selects by response, not by request,** so it is
an *overlay*: it decides the lifetime of the statuses it names and leaves every other
request to the rule that matched. That is what makes its position in the file irrelevant
instead of load-bearing, and `volucer check` prints it as "by response status".

**A rule serving static files must state `respect_origin_headers = false`.**
`[server.static_files]` emits `public, max-age=3600` by default, which with the default
`true` would cache a `.html` rule's 15 s pages for an hour.

### `[server.cache.pools.<name>]`

A second pool, stating **storage only** and inheriting whatever it omits: `driver`,
`path`, `max_bytes`, `max_object_bytes`, `eviction`, `lock_wait`. A site selects one with
`[sites.<name>.cache] pool = "<name>"`; a pool no site names is reported by `volucer
check` as memory or disk space nothing will fill. The shard budget is divided across
pools, so ten pools do not multiply the lock count; a `scope = "shared"` pool divides a
larger budget (64 shards rather than 16) because its locks are shared by every worker.

`[server.cache]` **is** the default pool. A deployment cannot declare a pool called
`default`, because then one name would be two tables.

#### `driver` and `path`

`driver = "memory"` (the default) keeps entries in this process's heap. `driver = "disk"`
writes one file per variant under `path` and keeps only the parsed metadata and a mapping
in memory, so a hit slices the mapped body without decoding or copying it. A disk pool
still enforces its own `max_bytes` (counted in file bytes) and `eviction` (`lru` or
`ttl-first`).

A named pool that states no `path` gets `<server.cache.path>/<pool name>`, so two pools
can never share one directory. A `path` beside `driver = "memory"` is refused by name, and
`driver = "disk"` with no path is refused at validation.

**One Volucer process per disk directory.** The directory's `.lock` is held exclusively
for the life of the process; a second process fails startup naming the directory. A
restart reloads entries in the background, and hard/soft purges, bans, clears and
`on_roll` survive the restart through a small journal. A change to the cache policy
fingerprint discards files stored under the previous policy. See
[`15-HTTP-CACHE.md`](15-HTTP-CACHE.md#the-disk-driver) for the file layout and the
restart guarantees.

#### What the Redis epoch user has to be allowed to run

Volucer connects as whatever user `[server.cache.epoch] url` names, and the cache's epoch
needs only `~<key_prefix>*` (read and publish one key) plus `+get`, `+set`, `+eval`,
`+evalsha`, `+script` and `+ping`. `redis-rs` opens a `MULTI`/`EXEC` around several call
sites, so `+multi`, `+exec`, `+discard`, `+watch`, `+unwatch`, `+select`, `+echo` and
`+client` are also required; a user missing `+multi` can see `redis-rs` 1.7 panic with
*attempt to subtract with overflow* rather than a clean `NOPERM`. `+ping` is required at
connect.

### `[sites.<name>.cache]`

This site's own policy. The keys that describe *this process* stay server-only, and a
site that states one is refused by name with a sentence saying where it belongs —
`driver`, `path`, `max_bytes`, `max_object_bytes`, `eviction`, `lock_wait`, `pools`,
`purge` and `epoch`.

| Key | What it does |
|---|---|
| `pool` | Which pool holds this site's entries. |
| `enabled` | Whether this site caches at all. |
| `default_ttl`, `negative_ttl`, `max_ttl` | This site's content lifetimes. |
| `stale_while_revalidate`, `stale_if_error` | This site's tolerance for staleness. |
| `respect_origin_headers` | Whether this site's origin may state a lifetime. |
| `allow_static` | Whether this site's rules may store files. |
| `bypass` | **Added to** the server's conditions, never subtracted from them. |
| `key` | **Inherited key by key** from the server's. |
| `rules` | **Replaces** the server's list for this site only. |

The three table-valued blocks differ deliberately, and the difference is the point: a
bypass is a safety statement, so a site can tighten it and cannot loosen it; a rule list
is a site's order, so it replaces; and a key is a set of independent answers, so it
inherits each.

The one consequence worth knowing before it surprises you: **a site that writes any rule
loses the server's whole list.** A server rule for `/assets/*` no longer applies there,
and that site's `/assets/logo.png` falls to its own `default_ttl`. `volucer check` prints
each site's resolved rule list so it is visible before traffic finds it.

## `[server.reload]`

Re-runs the workers when source files change. **Present means on**: a deployment with no
table starts no watcher and no thread.

```toml
[server.reload]
dirs     = ["app", "config", "views"]
on_change = "roll"            # = SIGUSR2; "reload" = SIGHUP, "both", or "log"
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `dirs` | array of paths | *(required)* | Directories to watch, relative to the configuration file's directory. |
| `interval` | integer | `1000` | How often the tree is walked. Zero is refused. |
| `patterns` | array of strings | `[".php"]` | Extensions a file must have to count. |
| `recursive` | bool | `true` | Descend into subdirectories. |
| `ignore` | array of strings | *(none)* | Directory names to skip, matched on a path component. |
| `on_change` | string | `"roll"` | `"roll"`, `"reload"`, `"both"` or `"log"`. |
| `backends` | array of strings | *(derived)* | Which backends a roll reaches; the `RespawnSelector` grammar. |

**`[server]` is the unnamed site**, so a named site overrides this table key by key:

```toml
[sites.api.reload]
dirs     = ["apps/api/src"]
backends = ["api"]
```

A site's roll reaches only the backends it names, so one application's watcher leaves a
co-tenant's pool alone. Omitting `backends` uses the backends that site's own routes name.
See [Reloading on file changes](11-OPERATIONS.md#reloading-on-file-changes) for how changes
are detected, what it costs, and the opcache caveat.

## `[server.compression]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `false` | Compress responses. |
| `encodings` | array of strings | `["gzip", "zstd"]` | The encodings offered, in preference order. |
| `min` | integer | `1024` | Responses shorter than this are not compressed. |
| `level` | integer | `6` | The compression level. |

## `[server.tls]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `certificate` | path | absent | The PEM certificate chain, leaf first. |
| `key` | path | absent | The PEM private key. |
| `min_version` | string | `"1.2"` | `"1.2"` or `"1.3"`. A floor, not a cap. |
| `alpn` | array of strings | `["h2", "http/1.1"]` | The protocols offered. |
| `plain` | bool | `false` | Also accept cleartext on the TLS port. |
| `client_ca` | path | absent | PEM file of the CAs a client certificate must chain to. Absent means no certificate is requested. |
| `require_client_cert` | bool | `false` | Require a verified client certificate (mutual TLS). Refused without `client_ca`. |

Relative `certificate`, `key` and `client_ca` paths are resolved from the configuration
file's directory, not the process's working directory. `volucer check` prints the resolved
paths and the client-certificate settings. See
[TLS and ACME](05-TLS-AND-ACME.md#mutual-tls-client-certificates) for the handshake rules and
what the application receives.

See [TLS and ACME](05-TLS-AND-ACME.md) for deployment examples and details about `plain`.

## `[server.http3]`

HTTP/3 over QUIC, on its own UDP listener. It requires `[server.tls]`: QUIC is TLS 1.3 with
no cleartext mode, so there is no equivalent of `plain`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | `host:port` | required | The UDP address to bind. |
| `max_connections` | integer | `512` | Concurrent QUIC connections. |
| `idle_timeout` | duration | `"30s"` | Idle timeout (RFC 9308). |
| `alt_svc_max_age` | duration | `"1d"` | The `ma=` in `Alt-Svc`. |
| `max_field_section_size` | integer | `16384` | Largest request header section, in bytes. A security setting. |

`h3` must **not** appear in `[server.tls].alpn`: that list describes the TCP socket, which
cannot speak HTTP/3, and writing it there is refused rather than ignored.

Requires a build with the `http3` feature. A build without it refuses this table by name.

See [TLS and ACME](05-TLS-AND-ACME.md#http3) for `Alt-Svc`, the header section cap, and what
differs from the TCP path.

## `[server.acme]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `true` | Issue certificates. |
| `authority` | string | `"staging"` | `"staging"` or `"production"`. Mutually exclusive with `directory`. |
| `directory` | string | absent | A custom ACME directory URL instead of a Let's Encrypt endpoint. Absolute `https://`, or `http://` only for a loopback host. Mutually exclusive with `authority`; inherited by site tables. See [TLS and ACME](05-TLS-AND-ACME.md#acme-provider). |
| `challenge` | string | `"tls-alpn-01"` | `"tls-alpn-01"` or `"dns-01"`. DNS-01 is required for wildcards and needs `dns_hook`; inherited by site tables. |
| `dns_hook` | table | absent | DNS-01 hook: `command` (required, split without a shell) and `timeout` (default `"60s"`; `0` refused). Required with `challenge = "dns-01"`, refused with `tls-alpn-01`; inherited by site tables. The hook receives `VOLUCER_ACME_ACTION`, `VOLUCER_ACME_DOMAIN`, `VOLUCER_ACME_TXT_NAME` and `VOLUCER_ACME_TXT_VALUE`, as described in [DNS-01 and the hook command](05-TLS-AND-ACME.md#dns-01-and-the-hook-command). |
| `eab` | table | absent | External account binding, supported with `challenge = "dns-01"` in this release: `kid`, plus exactly one of `hmac_key` (inline base64url) or `hmac_key_file` (base64url key file relative to the configuration file). The key is never printed. Inherited by site tables. See [External account binding](05-TLS-AND-ACME.md#external-account-binding). |
| `domains` | array of strings | derived from the site's hosts | The names to issue for. A wildcard `*.example.com` is allowed only with `challenge = "dns-01"` and does not cover the apex. |
| `contact` | array of strings | absent | Addresses the CA warns about failing renewals. |
| `cache` | path | `"acme-cache"` | Where issued certificates are kept, relative to the configuration file. TLS-ALPN-01 and DNS-01 each use their own file names inside it. |

The default authority is `staging`. Production certificate authorities enforce rate
limits, so validate the configuration with staging before switching to `production`.

Setting `enabled = false` retains the ACME settings but disables certificate issuance.
Use this to prepare contact details or pause an order without removing the configuration.

A site's `[sites.<name>.acme]` table accepts the same keys (except `enabled` defaults and
`domains` may be derived from the site's `hosts`); omitted `authority`/`directory`, `contact`,
`cache`, `challenge`, `dns_hook` and `eab` inherit from `[server.acme]`.

## `[server.access_log]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `path` | path | **required** | Where the log is written. `-` means the process's stdout. |
| `format` | string | `"combined"` | `"combined"`, `"json"` or `"custom"`. |
| `template` | string | absent | The format string for `format = "custom"` (literal text, `$variable` tokens, `$$` for a literal `$`); required only for `custom` and refused otherwise. Unknown or malformed variables are refused at `check`. See [Custom format](06-OBSERVABILITY.md#custom-format). |
| `request_id_header` | string | `"X-Request-Id"` | The header to adopt a request id from. |

The `combined` format follows nginx's log format and appends request and origin timings.
The `json` format writes one JSON object per line. The `custom` format renders `template`; see
[the variable table](06-OBSERVABILITY.md#custom-format).

A site may override the server's access log as a whole with `[sites.<name>.access_log]` (same keys;
omitted keys take table defaults), or turn logging off for that site with `access_log = false`.
Absence inherits `[server.access_log]`. See [Per-site logs](06-OBSERVABILITY.md#per-site-logs).

**`path = "-"` writes to the process's stdout**, which is what a container expects: the
runtime's log driver captures it, no volume is needed, and `docker logs` shows the access
log beside the diagnostics. Volucer does not open a second handle on the stream — it writes
through the one it already has — so a rotation can never detach it, and `SIGHUP` has nothing
to do for it (with a file, `SIGHUP` closes and reopens it). A file genuinely named `-` is
written as `./-`.

Set `request_id_header` to an empty string to always generate a new request ID instead of
adopting one from a request header.

## `[server.proxy]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `trusted_subnets` | array of strings | empty | The peers whose forwarded headers are believed. |
| `trusted_headers` | array of strings | `["X-Forwarded-For"]` | The headers to read, in order. |
| `forwarded_for` | string | `"append"` | `"append"` or `"replace"` — whether a client's address headers survive. |

Configure trusted proxies when Volucer is behind a reverse proxy. Otherwise, requests appear
to come from the proxy, so per-client rate limits cannot distinguish clients.

Headers are consulted in the listed order. A list value such as `X-Forwarded-For` is walked
right to left, skipping addresses inside `trusted_subnets`; the first address outside them is
the client. The default is `X-Forwarded-For` only — other headers (`Forwarded`, `X-Real-Ip`, a
CDN's own) are read only when named in `trusted_headers`, because a proxy that does not
overwrite a header lets the client set it.

### One address, on both front-ends

The resolved client address is used consistently for:

- the access log's peer field,
- a `key = "ip"` rate-limit bucket,
- `[server.access]`,
- the `REMOTE_ADDR` and `X-Forwarded-For` a backend receives.

On HTTP, the socket peer is the initial address. On FastCGI, an existing `REMOTE_ADDR`
parameter takes precedence; nginx sets it from `$remote_addr`, and HTTP clients cannot set
the parameter. If it is absent, `[server.proxy]` resolves the address.

`volucer check` reports the resolved proxy settings.

### `forwarded_for = "append"` (the default)

The client's `X-Forwarded-For` is retained, with the resolved address appended. The true
client is therefore the last element; trusted-proxy-aware origins should scan from right to
left, skipping known proxies.

### `forwarded_for = "replace"`

The client's value is replaced by the resolved address. Use this when the origin trusts the
first element but has no trusted-proxy configuration. Otherwise, a client could supply a
forged first value and affect address-based decisions.

`replace` also removes the client's other `X-Forwarded-*` headers, including `X-Forwarded-Host`
and `X-Forwarded-Proto`.

This protects origins that read the first element, but does not validate unrelated headers.
Headers such as `CF-Connecting-IP` are trustworthy only behind the proxy that sets them; use
each backend's `strip_headers` to remove untrusted values.

### Restart required

`[server.proxy]` and `forwarded_for` require a restart. Trusted peers define deployment
topology and cannot be changed with `SIGHUP`.

## `[server.rate_limit]`
| Key | Type | Default | What it does |
|---|---|---|---|
| `rate` | integer | **required** | Requests allowed per interval. |
| `interval` | integer | `1000` | The window the rate applies to. |
| `key` | string | `"ip"` | `"ip"`, `"global"` or `"header"`. |
| `header` | string | absent | The header to key on, when `key = "header"`. |
| `burst` | integer | `rate` | How many may be spent at once. |
| `max_entries` | integer | `10000` | Identities tracked before new ones are refused. |

With `key = "ip"`, buckets use the address resolved by `[server.proxy]`, preserving
per-client limits behind trusted proxies.

`key = "header"` does not authenticate clients; they can change the header to evade limits.
Use a value set by a trusted proxy, such as a verified API key or tenant identifier.

On `SIGHUP`, Volucer replaces the policy. It preserves buckets when `key` and `header` are
unchanged, so a changed `rate` applies to existing usage rather than granting a new burst.

Changing `key` or `header`, or adding or removing the table, starts new buckets and is
reported in the log.

### Per-site and per-route limits

`[sites.<name>.rate_limit]` and a route's `rate_limit` are **additive** to the one above, not a
replacement for it:

```toml
[server.rate_limit]
rate = 600                  # generous: a dashboard needs it
interval = "1m"

[[server.routes]]
path_prefix = "/api/send"   # one expensive endpoint
backend = "app"
rate_limit = { rate = 20, interval = "1m" }
```

Each policy has a separate bucket table. A route or site limit can therefore narrow, but
not increase, the allowance. `[server.rate_limit]` runs before site resolution, static-file
checks, and body reads, so rejected requests avoid that work.

A route-level limit replaces the site's limit for matching requests. Neither policy uses the
other's bucket.

Both are reloadable and preserve buckets across reloads. Invalid settings, such as `rate = 0`,
`burst = 0`, or `key = "header"` without a header name, are rejected at startup.

### Serving a service from a subpath

A route can remove its own `path_prefix` from the path a backend receives:

```toml
[[server.routes]]
path_prefix = "/analytics"
backend = "umami"
strip_prefix = true
```

`/analytics/api/send` reaches the backend as `/api/send`. If the request is exactly the
prefix, the rewritten path is `/`, not an empty string.

`strip_prefix` removes the matched prefix; it does not rewrite one path to another. To map
`/a` to `/b`, strip `/a` and mount `/b` in the backend.

**The query is preserved** (`/analytics/x?y=1` becomes `/x?y=1`) and the match is on a segment
boundary, so `/analyticsX` is untouched rather than becoming `X`. The prefix is removed from the
canonical path the route matched — `/%61nalytics/api` reaches the backend as `/api` — and the
remainder is percent-encoded so it is a valid request target.

The following combinations are rejected at startup:

| Refused because | Why |
|---|---|
| no `path_prefix` | there is nothing to strip |
| `policy = "static"` | the static layer serves a file before any backend is consulted |
| a `redirect` | it answers the request and forwards no path |
| a script-resolving backend (`spawn_cgi`, `external`) | The stripped path would resolve to a different `SCRIPT_FILENAME`. |

On FastCGI, both `REQUEST_URI` and `PATH_INFO` are rewritten. The static layer, redirect
`{path}`, and the `key = "header"` rate-limit bucket continue to use the original request path;
route matching and the route's own limit use the canonical path. `volucer check` shows the rewrite.

## `[server.access]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `default` | string | `"allow"` | What an address matching no rule gets: `"allow"` or `"deny"`. |
| `rules` | array of tables | empty | `{ action = "allow" \| "deny", range = "10.0.0.0/8" }`, evaluated top to bottom. |

This list decides whether a request is allowed before rate limiting, redirects, site selection,
static-file checks, or body reads.

### The order is the security property

The first matching rule decides, so put exceptions before broader ranges:

```toml
[server.access]
rules = [
  { action = "allow", range = "192.0.2.7" },      # this host is mine
  { action = "deny",  range = "192.0.2.0/24" },   # the range around it is scraped
]
```

Reversing the rules also blocks `192.0.2.7`. First-match ordering allows a range to be
denied except for explicitly allowed addresses. `volucer check` displays the numbered
evaluation order.

### The default admits

`default = "allow"` prevents an incomplete rules list from blocking all traffic. To deny by
default, set `default = "deny"` and list allowed ranges.

`default = "deny"` is rejected with a `unix:` listener because a socket has no client
address to match against the rules.

### Which address is tested

Rules use the same resolved address as the rate limiter and access log. Behind nginx, add
nginx to `[server.proxy].trusted_subnets`; otherwise rules see nginx's address. Trust only
proxies you control, since trusted proxies can supply the client address. Without
`[server.proxy]`, the rules see the socket peer.

### Reloadable

`SIGHUP` replaces the list; subsequent requests use the new rules.

### gRPC

A refused gRPC call returns `PERMISSION_DENIED` (code 7) in the trailers with HTTP `200`.
The code is non-retryable, unlike the rate limiter's `RESOURCE_EXHAUSTED`.

## `[server.headers]`

Headers added to, replaced on or taken from every response: a backend's, a static file's, a
redirect, and the server's own error pages, on both front ends.

```toml
[server.headers]
set     = { "X-Frame-Options" = "DENY" }          # replaces whatever the response said
default = { "Referrer-Policy" = "same-origin" }   # only if the response has none
remove  = ["X-Powered-By"]
```

| Key | Default | Meaning |
|---|---|---|
| `set` | empty | The response carries this value, whatever it said before. |
| `default` | empty | The response carries this value unless it already has the header. |
| `remove` | empty | The response does not carry the header. |

Names are compared without regard to case, and one table names a header at most once. Values are
printable ASCII. `Content-Length`, `Content-Encoding`, `Content-Range`, `Transfer-Encoding`,
`Connection`, `Keep-Alive`, `Upgrade`, `TE`, `Trailer`, the `Proxy-*` connection headers and `Status`
frame the response and cannot be configured.

`set` and `remove` act on error pages too, so setting `Cache-Control` there also replaces their
`no-store`; use `default` to fill only what nobody set. On a path that `basic_auth` or `path_access`
restricts, no rule lets a shared cache keep the answer: `private` is applied afterwards. The `101`
that opens a WebSocket is left alone.

A site's `[sites.<name>.headers]` is laid over this table header by header:

```toml
[sites.embed.headers]
set = { "X-Frame-Options" = "SAMEORIGIN" }
```

This adds headers; it does not answer a CORS preflight. An `OPTIONS` request reaches the backend as
it always did.

## `[server.sendfile]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `roots` | array of paths | **required** | Directories a backend may serve a file from. A relative path is resolved against the configuration file's directory. |

A backend that has a large file — a report, a media asset, a backup — can answer with a path instead
of a body:

```php
header('X-Sendfile: /srv/app/storage/exports/report.zip');
exit;
```

Volucer also accepts `X-Accel-Redirect` and serves the file like a static asset, with 64 KiB
reads, ranges, validators, `304`, and `HEAD` support. This limits memory use for large files.
It applies to `worker`, `spawn_cgi`, and `external`; `upstream` already streams responses.

A file named by `X-Sendfile` or `X-Accel-Redirect` is not relayed, even above
[`stream_threshold`](#stream_threshold). It is an instruction handled by the
static layer. Relaying applies to response bodies generated by the application.

### Allow-listed roots

The feature is off unless `roots` is configured. Since the header names a filesystem path,
allowing arbitrary paths could expose files readable by the Volucer process.

`roots` is separate from `document_root`, which may contain application source or secrets.
Configure only directories intended to be served.

Volucer resolves symlinks before checking paths. A path must equal an allowed root or be
inside it, with a path separator after the root; this prevents `/srv/exported` matching
`/srv/export`.

Failures return the same `403` response; the specific reason is logged. This avoids revealing
whether a path exists or why it was rejected.

Missing or non-directory roots cause a startup error.

### Header handling

Volucer strips these headers from every backend response, even when the feature is disabled.

## `[[server.routes]]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `path_prefix` | string | absent | Match paths starting with this, in decoded canonical form. |
| `path_suffix` | string | absent | Match paths ending with this, in decoded canonical form. |
| `host` | string | absent | Match this `Host` header. |
| `policy` | string | `"all"` | `"all"`, `"backend"` or `"static"`. |
| `backend` | string | absent | The backend for matched requests. Required unless `policy = "static"` or `redirect` is set. |
| `redirect` | table | absent | Answer the matched requests with a redirect: `{ status = 301, to = "/new{path}" }`. |
| `root` | path | absent | Serve this route's files from an absolute directory instead of the site's `document_root`. See [`root`](#root). |
| `directory_listing` | bool | inherited | Override the site's `static_files.directory_listing` for this subtree. Refused beside `redirect` or `policy = "backend"`. See [Directory listing](04-STATIC-FILES.md#directory-listing). |

`[[server.routes]]` defines routes for the unnamed site. A named site's `routes` list
replaces, rather than extends, this list.

Routes match the **canonical request path** — percent-decoded once, separators normalised, `.`
segments dropped, `..` resolved, trailing dots and spaces trimmed — not the raw text. Matching is
case-sensitive. A pattern must therefore be written decoded: `%`, `?`, `#`, `\`, `.` or `..`
segments, empty segments and segments ending in a dot or space are refused by `volucer check`. See
[Routing and Sites](03-ROUTING-AND-SITES.md#how-the-path-is-matched).

### `redirect`

| Key | Type | Default | What it does |
|---|---|---|---|
| `status` | integer | **required** | `301`, `302`, `303`, `307` or `308`. |
| `to` | string | **required** | A path, an absolute `http(s)` URL, or one containing a token. |

A redirect answers the request without a backend, so omit `backend` and leave `policy` at
its default. Redirects run before static-file handling and request-body reads.

#### The three tokens

`to` may contain these tokens. `{path}` and `{query}` expand to the request as sent, without
decoding or re-encoding; `{rest}` is taken from the canonical path the route matched, with the
prefix removed, and is percent-encoded for the `Location` header:

| Token | Expands to |
|---|---|
| `{path}` | The request's whole path **and query**, as sent. |
| `{rest}` | The canonical path after the route's own `path_prefix`, percent-encoded, plus the query. |
| `{query}` | The request's query string, without the `?`. |

```toml
# Move a blog to a new prefix, keeping the rest of every URL.
[[server.routes]]
path_prefix = "/blog"
redirect = { status = 308, to = "/news{rest}" }
```

`/blog/a/b?x=1` becomes `/news/a/b?x=1`. `{rest}` includes its leading `/`, so
`"/news/{rest}"` would produce `/news//a/b`.

`{path}` includes the prefix; use `{rest}` when removing it.

`{query}` is for a form moved to a new path: `to = "/find?{query}"` sends
`/search?q=rust&page=2` to `/find?q=rust&page=2`.

**There is no fourth token, and this is deliberate.** `{query.id}` would have to answer
questions with no startup answer — what to do when `id` is missing, repeated, or
percent-encoded as `%2F%2Fevil.com` — and each answer is a policy per request. That is the
point at which a table of answers becomes a program. If an application needs to read into
the request, its front controller is the layer for it.

Substitution is **one left-to-right pass**, so a token inside a client-supplied value is
never re-expanded.

The status decides what a cache may keep: `301`/`308` are sent with `Cache-Control: public`
because being cached is what permanent means, and `302`/`303`/`307` with `no-store`
because a cached temporary redirect outlives the condition it described. The method is
preserved by `307`/`308` and turned into `GET` by `302`/`303`, which is why an API
redirect wants the first pair and a "moved page" wants the second.

Misconfigurations are refused at startup rather than at request time, because a client
cannot recover from any of them:

- a `to` that is neither an absolute URL nor starts with `/` — a client reads
  `example.com/x` as a *relative* path, so it would resolve to `/example.com/x` on the
  deploying host;
- a `to` that sends a request back into the route's own `path_prefix`, which is a loop —
  whether the prefix is re-added by `{path}` or put back by hand beside `{rest}`;
- a `{rest}` on a route that states no `path_prefix`, which has nothing to subtract.

### `root`

| Key | Type | Default | What it does |
|---|---|---|---|
| `root` | path | absent | An **absolute** directory this route's static files resolve from, instead of the site's `document_root`. |

This is a mount point: the route's `path_prefix` is stripped before the path is joined, so
the directory is *replaced*, not nested inside.

```toml
[[server.routes]]
path_prefix = "/downloads"
root = "/srv/files"
policy = "static"
```

`/downloads/report.pdf` is served from `/srv/files/report.pdf`. This is nginx's `alias`,
with one root per route rather than a path suffix to concatenate — the concatenation is
where `alias` surprises people.

A route root answers **files only**. Script resolution still uses the site's
`document_root`, so a `.php` under a route root is refused rather than executed; the source
guard and the `..` refusal are the site root's, unchanged.

A root must be absolute — a relative one would have to resolve against the configuration
file's directory, which the site table has no access to. A root that does not exist, or is
not a directory, is **refused at startup** rather than skipped, and `root` beside
`redirect` or `policy = "backend"` is refused because neither consults the static layer.

A root is a mount *at* a prefix, so it is refused without a `path_prefix`: the prefix is
what is stripped before the path is joined, and a root with no mount point would silently
fall back to the site's `document_root`.

### `directory_listing`

A route may set `directory_listing = true|false` to override the site's
`static_files.directory_listing` for its subtree, including for a route with `root`. It is refused
beside `redirect` and `policy = "backend"`, where the static layer is never consulted; see
[Directory listing](04-STATIC-FILES.md#directory-listing).


**Configuration changed in 0.3.0:** `[[routes]]` and the top-level `default_backend`
moved under `[server]`. The old forms are rejected at startup, with an error that names
the replacement setting.

**Configuration changed in 0.4.0:** the `[metrics]` table is gone and `[status]` names one
listener. Write `[status] listen` where you wrote `[status] address`, and `[status.metrics]`
where you wrote `[metrics]`. `[status] allow_worker_reset = true` becomes
`[status] allow = ["workers.list", "workers.restart"]`. Both old spellings are
rejected by name at startup, so a file cannot half-work.

**Configuration changed in 0.8.0:** the worker grant moved from `[status.workers] allow` onto the
listener, as `[status] allow`, because the grant was the only key that table had. A file still
carrying `[status.workers]` is rejected with a message naming `[status] allow`, so an upgrade
cannot silently leave the routes ungranted.

## `[sites.<name>]`

A site represents an application selected by the `Host` header. It normally requires
`hosts` and `document_root`. Other settings inherit from `[server]` unless overridden.
If you specify `addresses`, `hosts` becomes optional.

| Key | Type | Default | What it does |
|---|---|---|---|
| `hosts` | array of strings | **required** unless `addresses` is set | The host names this site answers to. |
| `addresses` | array of strings | any address | The **local** addresses this site answers on, e.g. `["192.168.9.123"]` or `["192.168.9.0/24"]`. |
| `protocols` | array of strings | all | `"http"`, `"https"` and/or `"fastcgi"` — the front-ends this site answers on. |
| `document_root` | path | **required** | Where this site's files live. |
| `front_controller` | string | inherited | This site's front controller. |
| `script_extensions` | array of strings | inherited | This site's executed extensions. |
| `default_backend` | string | inherited | This site's default backend. |
| `routes` | array of tables | inherited | This site's routes. **Replaces** the global list; it is not merged. |
| `static_files` | table | inherited | This site's static file settings. |
| `compression` | table | inherited | This site's compression settings. |
| `serve_only` | string | inherited | This site's serving policy. |
| `tls` | table | inherited | This site's certificate and key. |
| `acme` | table | inherited | This site's ACME settings. |
| `access_log` | table or false | inherited | This site's own access log (replaces `[server.access_log]` as a whole), or `false` to disable logging for this site. See [Per-site logs](06-OBSERVABILITY.md#per-site-logs). |

### `addresses` and `protocols`

Both settings restrict which connections a site can serve. Volucer checks them
**before** consulting the `Host` header. See
[Routing and Sites](03-ROUTING-AND-SITES.md#binding-a-site-to-addresses-and-protocols)
for the matching order and rationale.

`addresses` refers to the **local address** that accepted the connection, not the
client's address. Because a caller controls the `Host` header, it should not be the only
way to select an internal site. Values can be addresses or CIDR ranges, using the same
syntax as `[server.proxy].trusted_subnets`:

```toml
[sites.internal]
hosts     = ["internal.corp"]
addresses = ["192.168.9.123", "10.0.0.0/8"]
document_root = "/srv/internal"
```

A site with `addresses` but no `hosts` acts as the default site for those addresses,
similar to nginx's `default_server`. It handles all requests received on them, including
requests with an otherwise unclaimed host name. `[server]` is the fallback for
unmatched sites and cannot itself be bound to an address.

## `[backends.<name>]`

A backend is one of seven types, selected with `kind`. See
[Backends](02-BACKENDS.md) for what each one does.

```toml
[backends.app]
kind = "worker"
command = "php worker.php"
```

### `kind = "worker"`

| Key | Type | Default | What it does |
|---|---|---|---|
| `command` | string | **required** | The command that starts a worker, e.g. `php worker.php`. |
| `workers` | integer | `0` | How many workers to run. `0` means one per logical CPU. |
| `memory_limit` | integer | absent | Recycle a worker whose peak RSS exceeds this. |
| `max_requests` | integer | absent | Recycle a worker after this many requests. |
| `request_timeout` | integer | `30000` | How long one request may take before the slot is replaced. `0` is refused: a request with no deadline holds its slot for ever. |
| `idle_ping` | integer | absent | How often to `PING` an idle worker, or `0`/absent for never. Off by default because it is only correct for a worker that advertises `answers_ping`; nothing is sent until one does. See [a worker whose read has a deadline](02-BACKENDS.md#a-worker-whose-read-has-a-deadline). |
| `working_dir` | path | absent | The working directory for the worker. |
| `env` | table | empty | Extra environment variables for the worker, merged over `[server.env]`. |
| `services` | array of strings | empty | What this backend's workers may call: a namespace (`"kv.cache"`, `"workers"`), a method (`"workers.list"`, `"kv.cache.get"`) or a verb across storages (`"kv.get"`). See [Services](08-SERVICES.md). |
| `grpc_services` | array of strings | empty | The gRPC services this backend may serve. |
| `grpc_serve_any` | boolean | `false` | Serve any gRPC service instead of naming them. Refused beside a non-empty `grpc_services`. |
| `grpc_proto` | array of paths | empty | Read the gRPC services from `.proto` files or directories. Refused beside both `grpc_services` and `grpc_serve_any`; re-read on reload. |
| `measure_wait` | boolean | `false` | Report mean and p50/p99 slot wait at shutdown. Disabled by default to avoid a clock read per request; when off, the report says `wait not measured`. |
| `checksum` | string | `"required"` | `"required"` or `"optional"`. |
| `transport` | string | platform default | `"pipe"` or `"socket"`. |
| `socket` | string | absent | Where the socket transport listens. |

`workers = 0` starts one worker per logical CPU.

The default transport is `"socket"` on Windows and `"pipe"` elsewhere, reflecting PHP's
platform-specific stream behavior. On Windows, blocking pipe reads can take about 8 ms,
compared with 0.09 ms for sockets. Volucer logs the selected transport at startup.

`socket` is a prefix beginning with `unix:`; each worker listens on
`<prefix>.<slot>.sock`. Bare paths are relative. Volucer rejects `socket` with
`transport = "pipe"`.

### `[modules.<name>]` (shared embedded interpreter)

An embedded interpreter's engine-level settings, declared once and referenced by one or more
embedded backends with `module = "<name>"`. This is how several backends — for example a
`per_request` one and a `worker` one — share the one interpreter a process can load.

| Key | Type | Default | What it does |
|---|---|---|---|
| `path` | path | **required** | The module: `volucer_php.so`, `.dll` or `.dylib`. Absolute, or relative to this configuration file. **Not a search** — nothing else is looked in. |
| `config` | string | empty | Module-specific configuration text applied before the engine starts. As for `embedded_language`. |
| `config_file` | path | absent | A file holding the same text; mutually exclusive with `config`. |
| `expect_version` | string | absent | Exact interpreter version checked against the module before the engine starts. |
| `expect_module_api` | integer | absent | Zend module API checked against the module before the engine starts. |

```toml
[modules.php85]
path = "plugins/php-8.5.13/volucer_php.so"
expect_version = "8.5.13"
expect_module_api = 20250925
config = '''
opcache.enable=1
'''

[backends.app]
kind = "embedded_language"
module = "php85"          # references [modules.php85]
mode = "worker"
entrypoint = "public/worker.php"
lanes = 4
request_timeout = "30s"

[backends.api]
kind = "embedded_language"
module = "php85"          # same engine, own lane pool and per_request mode
lanes = 8
request_timeout = "30s"
```

On a referencing backend, `config`, `config_file`, `expect_version` and `expect_module_api` are
refused: they belong to the module table. A backend may reference a module by name or keep its own
inline `module` path; a module declared but referenced by no backend is refused.

`embedded_prefork` may reference a `[modules.<name>]` entry too, but remains one prefork backend per
deployment. A module cannot be shared between `embedded_language` (ZTS) and `embedded_prefork` (NTS).

### `kind = "embedded_language"`

An interpreter loaded into this process as a native module — the `mod_php` shape, with no socket or
pipe between the front end and PHP. See [Backends](02-BACKENDS.md#embedded_language) for what it costs
and when not to use it.

| Key | Type | Default | What it does |
|---|---|---|---|
| `module` | path or module name | **required** | The module: `volucer_php.so`, `.dll` or `.dylib` (absolute, or relative to this configuration file — **not a search**), or a `[modules.<name>]` key. |
| `config` | string | empty | Module-specific configuration text, passed to the module unchanged before the engine starts (for PHP, newline-separated `key=value` lines; `PHP_INI_SYSTEM` directives can only be set there). A NUL byte is refused; syntax is validated by the module. `ini` is accepted as a deprecated alias. |
| `config_file` | path | absent | A file holding the same text, resolved against this configuration file (absolute paths are used as written). Mutually exclusive with `config`. |
| `lanes` | integer | one per logical CPU | How many requests this interpreter runs at once. Each lane is a thread registered with the engine, so this is the concurrency ceiling: a request beyond it waits rather than opening another interpreter, which cannot be opened. `0` is refused. |
| `request_timeout` | integer | **required** | Handed to the interpreter as its own `max_execution_time`, so the deadline unwinds *inside* PHP. `0` is refused: a wedged request would hold a lane for ever. |
| `mode` | string | `"per_request"` | `"per_request"` runs PHP's whole request lifecycle per HTTP request; `"worker"` boots `entrypoint` once per lane and loops. |
| `entrypoint` | path | required by `worker` | The script that boots the application and loops. Refused in `per_request` mode rather than ignored. |
| `expect_version` | string | absent | The exact interpreter version this module must report — `"8.5.13"`. Checked against the module before the engine starts; a minor such as `"8.5"` is refused because it would accept `8.5.1` and `8.5.13` alike. |
| `expect_module_api` | integer | absent | The Zend module API the extensions were built against, e.g. `20250925`. See [Saying which interpreter you meant](02-BACKENDS.md#saying-which-interpreter-you-meant). |
| `env` | table | empty | Environment variables for the interpreter's own view, reaching PHP as `$_ENV`/`getenv()`. Merged under `[server] env`. |
| `strip_headers` | array of strings | empty | Request headers this backend must never receive. |
| `services` | array of strings | empty | Call-plane services this backend's application may reach over `[rpc]`: `kv.<storage>`, `lock`, `jobs`, `workers.list`. Requires an `[rpc]` table; `workers.reset` is refused because embedded lanes are not a managed pool. |

```toml
[backends.app]
kind = "embedded_language"
module = "plugins/php-8.5.13/volucer_php.so"
expect_version = "8.5.13"
expect_module_api = 20250925
request_timeout = "30s"
lanes = 6
config = """
opcache.enable=1
opcache.validate_timestamps=0
opcache.jit=function
opcache.jit_buffer_size=64M
"""
```

**One interpreter version per process.** The engine owns process-global state, so a process loads
only one engine: several `embedded_language` backends may share one `[modules.<name>]` entry, but
two distinct engines (two modules, or two inline module paths) are refused by name. A deployment
that needs two versions runs two listeners, or uses `worker`/`attach`/`upstream`. Backends sharing
one module keep separate lane pools, so one can run `per_request` and another `worker` over the
same engine.

### `kind = "embedded_prefork"`

An **NTS** interpreter forked into worker processes that each run the front end themselves — the
Swoole-BASE shape, with no transport between HTTP and PHP. See
[Backends](02-BACKENDS.md#embedded_prefork) for the process tree, cache semantics and what it does
not do yet.

| Key | Type | Default | What it does |
|---|---|---|---|
| `module` | path or module name | **required** | The **non-thread-safe** module: a path as above, or a `[modules.<name>]` key. A thread-safe module is refused at load, with that reason. |
| `processes` | integer | **required** | How many worker processes to fork. There is no default: concurrency is a deployment decision here. `0` is refused. |
| `config`, `config_file` | string / path | empty | As for `embedded_language`; `ini` is a deprecated alias |
| `request_timeout` | integer | **required** | As for `embedded_language`; `0` is refused |
| `mode` | string | `"per_request"` | As for `embedded_language` |
| `entrypoint` | path | required by `worker` | As for `embedded_language` |
| `expect_version`, `expect_module_api` | string / integer | absent | Checked against the module before the engine starts |
| `env`, `strip_headers` | table / array | empty | As for `embedded_language` |
| `services` | array of strings | empty | As for `embedded_language`: reached over `[rpc]` from the worker, which requires an `[rpc]` table |

`lanes` does not exist on this kind — concurrency is `processes` — and writing it is refused rather
than ignored.

```toml
[backends.app]
kind = "embedded_prefork"
module = "plugins/php-8.5.13/nts/volucer_php.so"
expect_version = "8.5.13"
expect_module_api = 20250925
processes = 8
request_timeout = "30s"
config = """
opcache.enable=1
opcache.validate_timestamps=0
opcache.jit=tracing
opcache.jit_buffer_size=64M
"""
```

**Cache is per worker by default.** Each worker has its own cache. A `driver = "disk"` pool gives
each worker its own `worker-<index>` subdirectory under `path` (so the exclusive directory lock is
uncontended), and a shared cache epoch is dialled per worker after the fork. `[server.cache]
scope = "shared"` replaces that with **one** cache: the supervisor creates a `memfd` region before
it forks and every worker maps the same pages, so a fill in one worker is a hit in every other,
`max_bytes` bounds the deployment and a purge reaches every worker at once. Both drivers work: with
`driver = "disk"` the region is a shared index and the bodies stay one cache file per variant under
`path` (the supervisor locks the directory and rebuilds the index from it at startup). It needs
Linux and a local epoch; outside prefork the key is refused.

### `kind = "attach"`

This backend uses the `worker` protocol but connects to a relay in a process you supervise
instead of starting workers.

| Key | Type | Default | What it does |
|---|---|---|---|
| `workers` | integer | **required** | How many connections to hold open. |
| `relay` | string | absent | The relay address. Falls back to `VOLUCER_RELAY_SOCKET`. `unix:/path` where unix sockets exist, `host:port` everywhere — including Windows, where a `unix:` relay is refused at connect and a named pipe is not parsed at all. See [the relay](02-BACKENDS.md#the-relay). |
| `max_requests` | integer | absent | Recycle a slot after this many requests. |
| `request_timeout` | integer | `30000` | How long one request may take before the slot's connection is abandoned and re-dialled. `0` is refused. |
| `command` | string | absent | The command that starts the master. Absent means the master is somebody else's process. |
| `working_dir` | path | absent | Working directory for the started master. Refused without `command`. |
| `env` | table | empty | Environment for the started master. Refused without `command`. |
| `ready_timeout` | integer | `15000` | How long a started master has to answer a handshake. Refused without `command`. `0` is refused. |
| `restart_limit` | integer | absent | Consecutive failed starts tolerated before the master is given up on. Refused without `command`. |
| `restart_backoff` | integer | absent | Delay before restarting the master after a failed start. Refused without `command`. |
| `idle_ping` | integer | absent | How often to `PING` an idle slot, or `0`/absent for never. The same key and the same gate as a `worker` backend's: nothing is sent to a worker that did not advertise `answers_ping`. An attached pool is the case that needs it most, because its children hold the connection for the life of a slot. See [a worker whose read has a deadline](02-BACKENDS.md#a-worker-whose-read-has-a-deadline). |
| `checksum` | string | `"required"` | `"required"` or `"optional"`. |
| `services` | array of strings | empty | What this backend's workers may call: a namespace (`"kv.cache"`, `"workers"`), a method (`"workers.list"`, `"kv.cache.get"`) or a verb across storages (`"kv.get"`). See [Services](08-SERVICES.md). |
| `grpc_services` | array of strings | empty | The gRPC services this backend may serve. |
| `grpc_serve_any` | boolean | `false` | Serve any gRPC service instead of naming them. Refused beside a non-empty `grpc_services`. |
| `grpc_proto` | array of paths | empty | Read the gRPC services from `.proto` files or directories. Refused beside both `grpc_services` and `grpc_serve_any`; re-read on reload. |
| `measure_wait` | boolean | `false` | The same key and the same default as a `worker` backend's `measure_wait`: report slot waiting at shutdown, or pay nothing per request. |

On Unix, `command` lets Volucer supervise and roll the attached pool. Without it, child
processes inherit their master's loaded code and OPcache, so replacing them does not deploy
new code. With `command`, a sweep starts a successor master, moves the pool to it, then stops
the predecessor. See
[Deploying an attached pool](14-DEPLOYING.md#deploying-an-attached-pool).

This handover requires renaming a relay socket and is Unix-only. On Windows, leave `command`
unset and deploy by restarting the master; sweeps report the pool as `unmanaged`.

Without `command`, the master is managed externally and Volucer reports the pool as
`unmanaged`. This is appropriate when systemd or a container supervisor handles deployment.

### `kind = "external"`

Connect to an already-running FastCGI server, such as `php-fpm`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `socket` | string | one of this or a pair | The FastCGI address, e.g. `unix:/run/php/php8.3-fpm.sock` or `127.0.0.1:9000`. Empty exactly when the backend declares a pair. |
| `active` | `"blue"` \| `"green"` | `blue` | Which side of a pair a *restart* starts on. Refused without a pair. |
| `blue` / `green` | table | absent | A side of a blue/green pair — see [a blue/green pair](#an-external-bluegreen-pair). |
| `max_connections` | integer | absent | How many requests may be in flight at once. **One budget across both sides of a pair.** |
| `request_timeout` | integer | `30000` | How long one request may take before Volucer abandons it. `0` is refused. |
| `reload` | string | absent | A command that makes the server hand over in place, for a roll. Refused beside a pair; name it per side instead. |
| `reload_timeout` | duration | `30s` | How long `reload` may take before it is killed and reported as failed. `0` is refused. |
| `services` | array of strings | empty | What this backend's application may reach over `[rpc]`, by namespace or by method. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

`request_timeout` is important because Volucer does not own an external backend's
processes and can only abandon a stalled request. The deadline bounds one exchange, not the
entire streamed body; for streaming, it applies to each read.

There is no `workers` setting for `external`; configure pool size in the backend, such as
`pm.max_children` or `PHP_FCGI_CHILDREN`.

**`reload` has no `{pid}` placeholder here**, and one is refused by name: Volucer never starts a
FastCGI server, so it has no process id to substitute. Write the service-level command instead —
`systemctl reload php8.3-fpm`, or `kill -USR2 /run/php/php8.3-fpm.pid`.

This backend supports any FastCGI server, not only PHP.

#### An `external` blue/green pair

Two FastCGI addresses, so the code moves and the listener does not. Volucer starts neither server;
the deployment runs both.

```toml
[backends.fpm]
kind   = "external"
active = "blue"

[backends.fpm.blue]
socket = "unix:/run/php/php8.3-fpm-blue.sock"
reload = "systemctl reload php8.3-fpm@blue"

[backends.fpm.green]
socket = "unix:/run/php/php8.3-fpm-green.sock"
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `socket` | string | **required** | This side's FastCGI address. The two sides must differ — a pair on one address is refused, because a switch would move traffic from an address to itself. |
| `reload` | string | absent | A command that makes *this* server hand over in place. |

Everything that describes the hop — `max_connections`, `request_timeout`, `services`,
`strip_headers` — stays on the backend, because it is a statement about the application rather than
about which of two sockets is answering.

The case this exists for is a **PHP major-version upgrade**: `systemctl reload` hands over to a new
master of the *same binary*, so the only way to run two interpreter versions at once is two pools on
two sockets. A pair also adds the one thing a reload cannot — **rollback** — because both sides keep
running and `volucer external switch` moves traffic back.

`volucer check` prints both sockets, which is active, and each side's reload.


### `kind = "spawn_cgi"`

Use `spawn_cgi` to start and supervise FastCGI processes, including `php-cgi`. On Windows,
it provides per-request state reset.

Exactly one of `binary` and `command`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `binary` | path | — | The `php-cgi` executable. The `PHP_FCGI_*` driver. A bare name is looked up in the PHP search directories (`PATH` first); a value containing a separator is used as a path. |
| `command` | string | — | A command that starts **one slot**, with `{address}` where it must bind and optionally `{concurrency}` where its worker count belongs. |
| `workers` | integer | `0` | How many slots. `0` means one per logical CPU. |
| `children` | integer | `0` | `php-cgi` children behind each slot (`binary` only). `0` means no prefork. |
| `concurrency` | integer | `0` | Requests one slot serves at once (`command` only). `0` means one. |
| `working_dir` | path | absent | Working directory for each started process. |
| `bind_host` | string | `"127.0.0.1"` | Where the slots listen. Loopback only. |
| `base_port` | integer | `19001` | The first port, when not using a socket. |
| `socket` | string | absent | A socket prefix instead of TCP ports. |
| `max_requests` | integer | absent | Recycle a slot after this many requests. |
| `request_timeout` | integer | `30000` | How long one request may take before the slot's process is treated as gone. `0` is refused. |
| `env` | table | empty | Extra environment variables for every slot. |
| `services` | array of strings | empty | What this backend's application may reach over `[rpc]`, by namespace or by method. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

`children > 0` enables prefork. Prefork used about 4.5× the memory for the same concurrency
in testing; children share the listening socket and OPcache. `children` excludes the
`php-cgi` master, so total processes are `workers × (children + 1)`. A value of `1` is
normalized to `0` (no prefork).

Use `command` for non-PHP FastCGI servers. Volucer substitutes `{address}` and sets
`VOLUCER_FCGI_ADDRESS`; startup fails if neither is used. `concurrency` is the request
capacity per slot, so total capacity is `workers × concurrency`.

Volucer starts the command once per slot with a distinct address. Set `concurrency` to the
processes' per-slot request capacity. For Gunicorn, four workers need `concurrency = 4`;
with four threads per worker, use `16`. `volucer check` reports the total process count.

Do not set both `children` and `concurrency`. The obsolete `capacity` setting is also rejected.

Use `{concurrency}` to keep the command's worker count aligned with the configuration:

```toml
[backends.py]
kind = "spawn_cgi"
command = "gunicorn myapp.wsgi --workers {concurrency} --bind {address}"
workers = 4       # four slots: the command is started four times, four addresses
concurrency = 4   # substituted above: each address serves four requests at once
working_dir = "/srv/app"
```

Volucer substitutes the resolved concurrency. The default `0` resolves to `1`.
`volucer check` displays the resolved command and total process count.

`{workers}` is not supported because `workers` controls how many command instances start.
Other brace expressions, such as `--define={a:1}`, are unchanged.

You can specify the worker count directly in the command, but keep it consistent with
`concurrency`.

Here, `socket` is also a prefix. It creates Unix sockets on Linux and macOS and **named
pipes** on Windows, which is what `php-cgi -b` binds there. For example,
`\\.\pipe\volucer-cgi` gives slot 0 the pipe `\\.\pipe\volucer-cgi.0`. A `command` slot
receives a `unix:` address and cannot use a named pipe.

### `kind = "upstream"`

Route to an HTTP origin that runs its own HTTP server, such as Node, ASGI, Go, Python,
or Ruby.

| Key | Type | Default | What it does |
|---|---|---|---|
| `origin` | string | **required unless a pair or `origins`** | The origin's address. |
| `origins` | array of strings | absent | Two or more origins to load-balance across. Mutually exclusive with `origin`, `blue`/`green`, `active`, `command` and `reload`. See [An origin pool](#an-origin-pool). |
| `strategy` | string | `"round_robin"` | How a pool selects an origin: `"round_robin"` or `"least_connections"`. Refused without `origins`. |
| `health` | table | absent | Passive health checks for a pool: `{ failure_threshold = 3, cooldown = "10s" }` by default. Refused without `origins`. See [An origin pool](#an-origin-pool). |
| `active` | string | `"blue"` | Which side of a pair a **restart** starts on. Not reloadable. |
| `blue` | table | absent | The first side of a blue/green pair. See below. |
| `green` | table | absent | The second side. Both are required if either is. |
| `command` | string | absent | A command to start the origin with. |
| `working_dir` | path | absent | The origin's working directory. |
| `env` | table | empty | Extra environment variables for the origin, merged over `[server.env]`. |
| `reload` | string | absent | A command that makes the origin hand over in place on a roll. `{pid}` is substituted. Refused without `command`. Use `[backends.<n>.blue]`/`green` instead if this backend is a pair. |
| `reload_timeout` | duration | `30s` | How long `reload` may take before it is killed and reported as failed. Refused without `reload`. |
| `protocol` | string | absent | `"h2c"` for HTTP/2 over cleartext, with prior knowledge. |
| `tls` | table | absent | How to reach an HTTPS origin. |
| `restart` | string | `"on_failure"` | `"never"`, `"on_failure"` or `"always"`. |
| `restart_limit` | integer | `3` | How many times to restart the origin. |
| `restart_backoff` | integer | `1000` | The delay between restarts. |
| `ready_timeout` | integer | `30000` | How long to wait for the origin to answer. |
| `request_timeout` | integer | absent — no deadline | How long the origin has to produce a response head. `0` is refused. |
| `stream_idle_timeout` | integer | absent — never | The longest gap allowed between response body frames. `0` is refused. |
| `services` | array of strings | empty | What this origin's application may reach over `[rpc]`, as headers. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

By default, `restart = "on_failure"` restarts processes that exit with an error. A
successful `SIGTERM` exit is treated as intentional and is not restarted.

`reload` is the cheapest rung of a roll and does **not** need a pair: on a single origin it means
the origin hands over in place, so nothing in flight is lost. See
[Deploying](14-DEPLOYING.md#deploying-an-upstream-with-a-reload) for the command for each runtime.

`request_timeout` limits the wait for the response head. `stream_idle_timeout` optionally
limits the gap between body frames, allowing long-lived streams such as server-sent events.
See [Backends](02-BACKENDS.md#request-deadlines).

`[backends.app.upstream.tls]`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `ca` | path | absent | A CA bundle. Public roots are used when absent. |
| `sni` | string | absent | The server name to send. |
| `http2` | boolean | `true` | Whether ALPN may negotiate HTTP/2. `false` offers `http/1.1` alone. |
| `certificate` | path | absent | PEM client certificate chain presented to an origin that requires one. |
| `key` | path | absent | PEM private key for `certificate`; the two are a pair. |

`http2 = false` offers only HTTP/1.1 for this TLS connection. WebSocket proxying prefers HTTP/1.1
when the origin accepts it, and falls back to RFC 8441's extended `CONNECT` over HTTP/2 for an
origin that speaks only HTTP/2. See [Backends](02-BACKENDS.md#backends).

#### An origin pool

An `origins` list puts two or more addresses behind one backend and balances requests across them.
The backend's hop keys (`tls`, `protocol`, `preserve_host`, `strip_headers`, the deadlines,
`idle_timeout`, `services`) apply to every member; the pool itself has no `command`, `reload`,
`active` or blue/green sides.

```toml
[backends.app]
kind = "upstream"
origins = ["http://127.0.0.1:3001", "http://127.0.0.1:3002", "http://127.0.0.1:3003"]
strategy = "least_connections"       # default: "round_robin"
health = { failure_threshold = 3, cooldown = "10s" }  # the defaults, shown
```

- **`round_robin`** rotates through the healthy members in order. **`least_connections`** picks the
  healthy member with the fewest requests currently waiting for a response head; ties go to the
  lowest-numbered member.
- **Health checks are passive** — no probe traffic. A 5xx response head, a connect error or a
  timeout waiting for the head is a failure; a non-5xx head resets the streak. After
  `failure_threshold` consecutive failures the member is ejected for `cooldown`. Once the cooldown
  elapses one half-open trial request may reach it: success re-admits it, failure ejects it again.
  A 5xx answer is still returned to the client that asked.
- When every member is ejected and no trial is allowed, requests answer `502` naming the pool.
- **Mutually exclusive with `origin`, `blue`/`green`, `active`, `command` and `reload`**; each
  member is parsed like a single `origin` and duplicate addresses are refused. Fewer than two
  origins is refused (`origin` is the spelling for one).
- **Restart-only**, like every backend: changing the pool is a new process, not a reload.

#### A blue/green pair

A backend owns **one address or two**. A pair replaces `origin`, so a file stating both is
refused: it gives two answers to one question.

```toml
[backends.app]
kind = "upstream"
active = "blue"                          # optional; `blue` when absent

[backends.app.blue]
origin  = "http://127.0.0.1:3000"
command = 'node server.js --port {port}'

[backends.app.green]
origin  = "http://127.0.0.1:3001"
command = 'node server.js --port {port}'
```

**What a side may state, and what it may not.** A side carries the address and the process —
`origin`, `command`, `working_dir`, `env`, `reload`, `reload_timeout`. Everything that describes
the *hop* stays on the backend: `tls`, `protocol`, `preserve_host`, `request_timeout`,
`stream_idle_timeout`, `restart*`, `ready_timeout`, `idle_timeout`, `services`, `strip_headers`.
Two sides wanting different TLS are two backends, because a cut-over that failed for a reason
unrelated to the deploy is the thing the split exists to prevent.

| Key | Type | Default | What it does |
|---|---|---|---|
| `origin` | string | **required** | This side's address. |
| `command` | string | absent | Start this side with. `{port}` and `{address}` are substituted. |
| `working_dir` | path | absent | This side's working directory. |
| `env` | table | empty | This side's environment, merged over `[server.env]`. |
| `reload` | string | absent | A command that makes this side hand over in place. `{pid}` is substituted. Refused without `command`. |
| `reload_timeout` | duration | `30s` | How long `reload` may take before it is killed and reported as failed. |

**`{port}`** is the port from that side's own `origin`, so the address is written once.
**`{address}`** is `host:port`, or a socket's path. `{port}` is refused on a `unix:` origin,
where there is no port to substitute. Both values are also exported as
`VOLUCER_UPSTREAM_ADDRESS`, so a program that reads its address from the environment needs no
placeholder at all.

**`{pid}`** in `reload` is the process Volucer started, which is how `gunicorn`'s own `SIGHUP`
(`reload = "kill -HUP {pid}"`) and Puma's `USR2` are named.

Refused at startup, each naming the key:

- `origin` beside a pair, or neither `origin` nor a pair.
- Half a pair — `active` would name a side that does not exist.
- Both sides resolving to one address (including `http://h:80` against `http://h`).
- `active` with no pair.
- A backend-level `command`/`working_dir`/`env`/`reload`/`reload_timeout` inside a pair, which
  states them per side.
- `reload` with no `command`, or `reload_timeout` with no `reload` — on a single-origin backend
  and on a side alike.

**Moving traffic** is a route, not a signal — a reload cannot do it, because a side is a process
and a client and both are built once:

```bash
curl -XPOST http://127.0.0.1:2114/upstream/switch            # every pair
curl -XPOST 'http://127.0.0.1:2114/upstream/switch?target=app'
volucer upstream list; volucer upstream switch app
```

Both need `[status] allow = ["upstream.read", "upstream.switch"]`. See
[Operations](11-OPERATIONS.md#cutting-an-upstream-pair-over). `volucer check` prints both sides
with their substituted commands, so a successor that will not start is visible before a deploy.

An `external` backend declares a pair the same way — `[backends.<n>.blue]` and `.green`, each with a
`socket` — and answers `/external` under `external.read` / `external.switch`. Its refusals are the
same list with `socket` for `origin`, plus one it does not need: there is no `command`, no
`{pid}` and no `ready_timeout`, because Volucer starts neither FastCGI server.

## `[status]`

One listener serves health, metrics, and worker-control routes. Metrics and worker routes are
enabled by their respective tables.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | string | **required** | Where the listener binds. TCP only: `127.0.0.1:2114`. |
| `tls` | table | absent | `[status.tls]`: serve this listener over HTTPS (`certificate`, `key`). |
| `basic_auth` | table | absent | `[status.basic_auth]`: a password in front of the status routes, with `paths`/`except`. |

`[status.health]` — `GET /health` and `GET /ready`. Always served.

| Key | Type | Default | What it does |
|---|---|---|---|
| `unavailable_status` | integer | `503` | The code `/ready` returns when the server is not ready. |

`[status.metrics]` — the Prometheus exposition, at `path`. Absent means no metrics endpoint at all.

| Key | Type | Default | What it does |
|---|---|---|---|
| `path` | string | `"/metrics"` | The endpoint path. |
| `prefix` | string | absent | A prefix for the metric names. |
| `collect` | table of tables | empty | The metrics to collect. |

`[status.metrics.collect.<name>]`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `type` | string | **required** | `"counter"`, `"gauge"` or `"histogram"`. |
| `help` | string | **required** | The description, as Prometheus requires. |
| `buckets` | array of numbers | empty | The bucket boundaries. Histograms only. |

`buckets` is valid only for histograms. Volucer rejects it on counters and gauges rather
than accepting an unused setting.

`collect` may use table headers or an inline table. An inline table cannot be extended later
in the same file, but `-o status.metrics.collect.<name>.type=…` can add entries after parsing.

`[status.dashboard]` — a self-contained live page over the metrics endpoint. Absent means no page.

| Key | Type | Default | What it does |
|---|---|---|---|
| `path` | string | `"/"` | The path the page is served at. |

The table requires `[status.metrics]`: the page reads the exposition on the same listener. `path`
may not be `/health`, `/ready`, `/workers`, `/cache`, `/upstream`, `/external` (or anything under
those) or `status.metrics.path`. See [Observability](06-OBSERVABILITY.md#the-live-dashboard-page).

`allow` — `GET /workers`, `POST /workers/{index}/reset` and `POST /workers/restart`.
Absent means none of the three exists.

| Key | Type | Default | What it does |
|---|---|---|---|
| `allow` | array of strings | absent | The worker-control methods the routes may serve. |

The available grants are `"workers.list"` (`GET /workers`), `"workers.reset"`
(`POST /workers/{index}/reset`), and `"workers.restart"` (`POST /workers/restart`):

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["workers.list"]     # read the pool, and nothing that mutates it
```

`workers.list` enables read-only listing; reset and restart require separate grants. An empty
`allow` is rejected.

`allow` belongs directly on `[status]`. Define it before the first `[status.*]` header;
otherwise TOML places it inside that subtable. Sibling tables have no ordering requirement.

`workers.reset` targets one worker and may return `409` if it is busy. `workers.restart` sweeps
all slots, replacing idle ones; it returns `200` when complete and `202` when busy slots remain.
The grants are independent. See
[Operations](11-OPERATIONS.md#rolling-application-code).

Backend `services` uses the same names to grant applications access to these operations.

Volucer rejects `workers.reset` and `workers.restart` on wildcard addresses; `workers.list`
may be exposed on any address. `volucer check` warns when a non-loopback listener grants
mutating routes without `[status.basic_auth]`.

`[status.tls]` — HTTPS on the status listener. Absent means plain HTTP.

| Key | Type | Default | What it does |
|---|---|---|---|
| `certificate` | path | **required** | PEM certificate chain, leaf first; relative to the configuration file's directory. |
| `key` | path | **required** | PEM private key; relative to the configuration file's directory. |

`[status.basic_auth]` — a password in front of the status routes. The same keys as
[`[server.basic_auth]`](16-ACCESS-CONTROL.md#basic-authentication): `realm`, `users`,
`users_file`, `paths`, `except`, `max_attempts`. It is checked before every route, the probes
included, unless `except` names them — the usual shape is `except = ["/health", "/ready"]` so an
orchestrator keeps probing while `/metrics` and the worker routes ask for a password. A refusal is
`401` with `WWW-Authenticate`, or `429` after `max_attempts`.

`allow` is reloadable with `SIGHUP`; removed routes return `404` on subsequent requests.
Adding mutation grants is subject to the same wildcard-address restriction as startup.
`[status] listen`, `[status.tls]` and `[status.basic_auth]` require restart because the socket,
its TLS configuration and its password table are bound with it.

`volucer health` reads the address from `listen` — and `https://` plus the certificate from
`[status.tls]` — and probes wildcard listeners through loopback. The status-client commands
(`health`, `workers`, `upstream`, `external`, `cache`) accept `--user` and `--password` (or
`VOLUCER_STATUS_USER` / `VOLUCER_STATUS_PASSWORD`) for `[status.basic_auth]`, and `--ca` (a PEM
certificate or bundle) for an `https://` listener; with `--config` the trust anchor defaults to
`[status.tls].certificate`. See
[Health checks](11-OPERATIONS.md#health-checks).

## `[telemetry]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `endpoint` | string | **required** | The collector. `/v1/traces` is appended. |
| `service_name` | string | `"volucer"` | The `service.name` resource attribute. |
| `headers` | table | empty | Extra headers, e.g. for a hosted collector. |
| `timeout` | integer | `10000` | Per export request. |
| `batch_size` | integer | `512` | Spans per batch. |
| `interval` | integer | `5000` | How long a partly-filled batch waits. |
| `sample` | string | `"parent_based"` | Which traces are exported: `"parent_based"`, `"always"` or `"ratio"`. See [Sampling](06-OBSERVABILITY.md#sampling). |
| `sample_ratio` | number | absent | The fraction for `sample = "ratio"`, from `2^-56` to `1`. Refused for the other two modes. |
| `metrics` | table | absent | Writing `[telemetry.metrics]` pushes the process's metric registry to `/v1/metrics` on the same endpoint. |
| `metrics.interval` | duration | `15s` | How often the registry is snapshotted and posted. `0` is refused. |

`[server].trace_context` configures context sent to backends. See
[Observability](06-OBSERVABILITY.md#trace-context).

`sample` controls which traces Volucer exports. A trace may be propagated to a backend
without being exported. See
[Sampling](06-OBSERVABILITY.md#sampling).

## `[rpc]`

This listener lets FastCGI and HTTP applications call the services granted to their backend.
If absent, no RPC listener is started.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | string | **required** | `unix:/run/volucer/rpc.sock` or `127.0.0.1:6001`. A wildcard address is refused. |
| `max_connections` | integer | absent | Refuse a connection beyond this many. `0` is refused. |
| `idle_timeout` | integer | `300` | Close a connection this long after its last call. `0` is refused. |
| `call_timeout` | integer | `10` | A per-call deadline. `0` is refused. |

At least one backend must grant services in its `services` list; otherwise the listener has
nothing to serve. Volucer rejects incomplete configuration and identifies the missing key.

```toml
[backends.app]
kind     = "external"
socket   = "unix:/run/php/php8.3-fpm.sock"
services = ["kv.cache"]

[kv.cache]
driver = "memory"

[rpc]
listen = "unix:/run/volucer/rpc.sock"
```

Applications receive the address and per-backend token as CGI parameters
`VOLUCER_RPC` and `VOLUCER_RPC_TOKEN`; `upstream` origins receive them as
`X-Volucer-Rpc` and `X-Volucer-Rpc-Token`. Backends with no grants receive neither. See
[Services](08-SERVICES.md#an-application-that-is-not-a-worker).

## `[kv.<name>]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `driver` | string | **required** | `"memory"`, `"file"` or `"redis"`. |

`driver = "memory"`:

| Key | Type | Default |
|---|---|---|
| `max_bytes` | integer | `67108864` (64 MiB) |

`driver = "file"`:

| Key | Type | Default |
|---|---|---|
| `path` | path | **required** |
| `max_bytes` | integer | `67108864` (64 MiB) |

`driver = "redis"`:

| Key | Type | Default |
|---|---|---|
| `url` | string | **required** |
| `pool_size` | integer | `16` |

Redis support is available only when Volucer is built with the `redis` feature. Without
that feature, Volucer rejects Redis configuration at startup.

## `[lock]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `driver` | string | **required** | `"memory"` or `"redis"`. |

With `driver = "redis"`, configure `url` (required), `pool_size` (default `16`), and
`read_timeout` (default `5000`).

## `[jobs]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `consume` | array of strings | empty | The pipelines this server consumes from. |
| `pipelines` | table of tables | empty | The named pipelines. |
| `pool` | table | absent | The consumer pool. Required when `consume` is not empty. |

Each `[jobs.pipelines.<name>]` uses the same `driver` options as `[kv.<name>]`:
`"memory"` or `"redis"`. Redis pipelines also accept `url`, `pool_size`, and
`read_timeout`.

`[jobs.pool]`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `command` | string | **required** | The command that starts a consumer. |
| `workers` | integer | `0` | How many consumers. `0` means one per logical CPU. |
| `max_jobs` | integer | absent | How many jobs one consumer takes before exiting. |
| `job_lease` | integer | `300` | How long a reserved job is held before it returns to the queue. |
| `prefetch` | integer | `1` | How many jobs a consumer reserves in advance. |
| `memory_limit` | integer | absent | Recycle a consumer above this RSS. |
| `checksum` | string | `"required"` | `"required"` or `"optional"`. |
| `transport` | string | platform default | `"pipe"` or `"socket"`. |
| `socket` | string | absent | Where the socket transport listens. |
| `working_dir` | path | absent | The working directory. |
| `env` | table | empty | Extra environment variables, merged over `[server.env]`. |

## A complete example

```toml
[server]
http = "127.0.0.1:8080"
document_root = "./public"
front_controller = "index.php"
default_backend = "app"
max_body = "32MiB"
redirect_to_https = false

[server.static_files]
enabled = true
cache_control = "public, max-age=3600"

[server.compression]
enabled = true
encodings = ["gzip", "zstd"]

[server.tls]
certificate = "certs/site.crt"
key = "certs/site.key"

[server.access_log]
path = "/var/log/volucer/access.log"
format = "json"

[server.proxy]
trusted_subnets = ["127.0.0.1/32", "10.0.0.0/8"]
trusted_headers = ["x-forwarded-for"]

[server.rate_limit]
rate = 100
interval = "1s"
key = "ip"
burst = 20

[backends.app]
kind = "worker"
command = "php worker.php"
workers = 8
memory_limit = "256MiB"
max_requests = 1000
services = ["kv", "lock", "jobs"]
grpc_services = ["greeter.Greeter"]

[backends.api]
kind = "worker"
command = "php api-worker.php"

[[server.routes]]
path_prefix = "/api"
backend = "api"

[sites.shop]
hosts = ["shop.example.com"]
document_root = "./shop/public"

[status]
listen = "127.0.0.1:2114"

[status.metrics]
path = "/metrics"

[telemetry]
endpoint = "http://127.0.0.1:4318"
service_name = "shop"

[kv.cache]
driver = "memory"
max_bytes = 67108864

[lock]
driver = "memory"
```

A larger, annotated example covering every key lives in
[`volucer.example.toml`](https://github.com/sailantis/volucer/blob/main/volucer.example.toml).
