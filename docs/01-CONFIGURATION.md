# Configuration

**Configuration options, types, and defaults for Volucer.**

Use this page as a reference for configuration keys and their defaults. The other
documentation pages explain how the features work.

## The file

Volucer reads TOML configuration from `volucer.toml` by default. Use
`volucer serve --config <path>` to select another file.

**The name and extension are not inspected.** Every file is parsed as TOML, so a file called
`config.yaml` or `volucer.conf` works when it is named with `--config` — the extension is a
convention, not a format switch. What is written inside has to be TOML either way; there is no
YAML or JSON reader.

**Nothing is read when nothing is named.** A default name is used only when that file exists.

### Which file is read

Four sources, in this order — the first one that answers wins:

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

An **empty** variable is the same as an unset one, so `VOLUCER_CONFIG=""` does not become the path
`""`.

**`.volucer.toml` exists so a configuration can live inside the document root.** With
`document_root = "."`, a `volucer.toml` beside the application is a file the static layer would
answer for; `.volucer.toml` is a dotfile, and `dotfiles = "deny"` — the default — answers `404` for
it. The dotted name is the fallback, not the first choice: a directory holding both reads
`volucer.toml`, so an existing deployment is not switched to a different file.

**A configuration file is optional.** If you do not pass `--config`, neither variable is set, and
neither default name exists in the working directory, configure the server with command-line
overrides (`-o key=value`, `--listen`, and `--fastcgi`). These options produce the same configuration
table as a file. See [Getting Started](00-GETTING-STARTED.md#run-without-a-configuration-file)
for syntax and limitations.

The two are different statements, and the difference is deliberate:

- **No file anywhere** — the command line is the whole configuration.
- **A file named by `--config` or by a variable that cannot be read** — an error. An operator who
  named a file has said "read this one", so falling back to the defaults would hide a typo behind a
  server that started anyway.

**Unknown keys are errors.** Volucer validates configuration strictly, so a typo stops
startup instead of being silently ignored.

Any exceptions to this rule are called out in the relevant sections below.

**The file is TOML 1.1.** The one 1.1 feature this matters for is that an inline table may
span several lines and end with a trailing comma, so a table of application metrics reads as
one block:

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

rather than one `[status.metrics.collect.<name>]` header per metric. Both spellings mean the same
thing, and are freely mixed across files.

**An inline table is closed in the text that writes it.** A `collect = { … }` cannot be
continued in the same file — neither by a later `[status.metrics.collect.x]` header nor by a dotted
key — and the parser says so: "cannot extend value of type inline table". An `-o` override is
*not* affected: it is laid onto the parsed table, where nothing is inline any more, so
`-o status.metrics.collect.x.type=counter` adds an entry either way. Use headers when the file
itself has to grow the table in more than one place.

**Editor tooling has to be told the version.** Taplo — which backs the *Even Better TOML*
extension, `taplo lint` and `taplo fmt` — implements TOML 1.0 and reports a multi-line inline
table as three errors (`newline is not allowed in an inline table`, twice, plus the trailing
comma). It has no plan to add 1.1: the request is [taplo#839](https://github.com/tamasfe/taplo/issues/839),
closed pointing at the maintainer's [handover issue](https://github.com/tamasfe/taplo/issues/715).
Tombi (`tombi-toml.github.io`, and its own VS Code extension) is maintained, tests against
`toml-test`, and understands 1.1 once its configuration file says so:

```toml
# tombi.toml at the repository root
toml-version = "v1.1.0"
```

That file is for the editor — Volucer does not read it. `volucer check` remains the authority
on whether a configuration is valid.

## The command line as a source

Each `-o section.key=value` override adds a value to the configuration table, whether it
came from a file or started empty. Overrides are applied **before** deserialization. This
determines how their values are interpreted:

| Rule | Why |
|---|---|
| Values use TOML literal syntax. | `-o workers=8` sets a number. `127.0.0.1:8080` is not a valid TOML literal, so it is read as a string. Quote a value when it might otherwise be read as a number or boolean. |
| Unknown keys are rejected. | Overrides use the same strict validation as files, so `-o server.htpp=…` fails at startup and identifies the invalid key. |
| Environment variables are expanded first. | Overrides use the same expansion as the file, so `-o 'server.http=${HOST:-127.0.0.1}:8080'` works. |

`--listen` and `--fastcgi` are shorthand for `-o server.http=…` and
`-o server.fastcgi=…`. Volucer applies them **before** all `-o` pairs, so an explicit
override such as `-o server.http=…` takes precedence over `--listen …`.

Use dotted keys to override values in maps, which are ordinary TOML tables. For example,
`-o backends.app.workers=8` sets a worker count. If a key itself contains a dot, quote it:
`-o 'server.env."APP.NAME"=x'`.

Address entries in an **array of tables** by their zero-based index:

| Form | Effect |
|---|---|
| `-o server.routes[0].backend=app` | Sets a field on the first element. |
| `-o server.routes[2].path_prefix=/x` | Appends an element if the array currently has two entries. Indices beyond the next available position are rejected, not padded. |
| `-o 'server.routes=[{ path_prefix = "/api" }]'` | Replaces the entire array with the supplied inline TOML value. |

Override values use TOML syntax. PHP array syntax (`['k' => 'v']`) and JSON are not accepted;
in an inline array of tables, separate each key from its value with `=`.

**`server.front_controller` cannot be set with `-o`.** Its empty string means “serve only
real files,” but TOML treats an empty string as a missing value for this key. Use
`volucer serve --front-controller ''` instead.

**Relative paths.** `include` resolves relative to the directory of the file that names it.
`server.tls.certificate`, `server.tls.key`, `[server.acme].cache`, a file KV store's `path`, and
`[server.access_log].path` resolve relative to the **main** configuration file's directory — the one
named on the command line, even when the key itself was written in a drop-in. Without a file, all of
them resolve relative to the working directory.

`document_root` follows neither rule: it is relative to the process's **working directory**, always.
That is deliberate — `SCRIPT_FILENAME` is built from it, and a persistent `php-cgi` pool `chdir`s
between requests, so a root that moved with a config file would break on the second request. Start
the server from the directory you mean, or write an absolute path.

`volucer check` prints each resolved path.

### Paths on Windows

**Forward slashes work everywhere** — `document_root = "C:/srv/app/public"`,
`include = ["conf.d"]`, `include = ["conf.d/base.toml"]`, `access_log.path = "logs/access.log"`.
Every path is split by the standard library, which accepts `/` as a separator on Windows, so a
configuration written for Linux usually needs no change beyond the drive.

Four things are Windows-specific and worth knowing:

| Written | Resolves to | Why |
|---|---|---|
| `"public"` | `<working directory>\public` | Relative — the working directory, never the config file's directory. |
| `"/srv/app"` | `C:\srv\app` on drive `C:` | **Drive-relative**: a root with no drive joins the *current drive*. Not the working directory. |
| `"C:/srv/app"` | `C:\srv\app` | Absolute. Forward slashes are fine. |
| `"C:\srv\app"` | **a parse error** | In a TOML basic string `\s` is an escape and `\U` starts a Unicode escape. |

So on Windows, **write forward slashes** — `document_root = "C:/srv/app/public"` — or use a TOML
*literal* string, which has no escapes: `document_root = 'C:\srv\app\public'`. A backslash path in
double quotes fails at parse with a message about a Unicode escape, which says nothing about the
path.

`volucer check` reports which of these happened: a missing root written without a drive is reported
as *drive-relative*, and a missing root written relatively is reported as resolved against the
working directory.

## Splitting the file with `include`

One deployment's configuration is often several files: a base everybody shares, a drop-in per
site, a TLS block that only the production image has. One top-level key reads the rest of it.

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

**Only braced variables are expanded.** A bare `$NAME` is left unchanged. This allows
values such as passwords, DSNs, and log settings to contain `$` without accidental
substitution.

Important behavior to keep in mind:

- **Variables in comments are expanded too.** Expansion is textual and does not distinguish
  comments from values.
- **An unset variable without a default is an error.** It does not become an empty string.
- **Values cannot contain a newline or NUL byte.** Expansion produces TOML text, so a
  newline could add configuration that is not present in the file. Volucer rejects these
  values and identifies the variable.

`volucer check` uses the same configuration-loading path as `serve`, including variable
expansion, so it reports the configuration Volucer would actually use.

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

Some features are enabled by the presence of their table. They do not need an
`enabled = true` setting, and an empty table still enables the feature:

| Section | What its presence turns on |
|---|---|
| `[server.tls]` | TLS |
| `[server.http3]` | HTTP/3 over QUIC, on its own UDP listener (needs a build with the `http3` feature) |
| `[server.acme]` | Automatic certificates (`enabled` inside it defaults to `true`) |
| `[server.access_log]` | Access logging |
| `[server.rate_limit]` | Rate limiting |
| `[server.access]` | IP allow/deny lists |
| `[server.sendfile]` | `X-Sendfile` / `X-Accel-Redirect` |
| `[status]` | The status listener, and therefore `/health` and `/ready` |
| `[status.metrics]` | The Prometheus exposition (`/health` and `/ready` stay as they were) |
| `[status.workers]` | The worker-control routes |
| `[telemetry]` | OTLP trace export |
| `[lock]` | The lock backend |
| `[jobs]` | Queues |
| `[kv.<name>]` | That key-value storage |

This is especially important for TLS and ACME: the configuration table itself expresses
that the feature is intended to be active, avoiding a separate flag that could contradict
its certificate or ACME settings.

## `[server]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `http` | string | absent | The cleartext listener endpoint: `host:port`, e.g. `127.0.0.1:8080`, or `unix:/run/volucer/http.sock`. |
| `https` | string | absent | The TLS listener address — **TCP only**. Separate from `http`, so you can serve both. |
| `fastcgi` | string | absent | The FastCGI listener, for nginx or another web server to forward to. `host:port` or `unix:/run/volucer/fcgi.sock`. |
| `document_root` | path | `.` | Where PHP scripts and static files are resolved from. |
| `front_controller` | string | `index.php` | The script a path that names no file is handed to. |
| `script_extensions` | array of strings | `["php", "php3", "phtml"]` | Which extensions are executed as PHP. |
| `max_body_bytes` | integer | `33554432` (32 MiB) | The largest request body either front-end accepts. |
| `shutdown_timeout_ms` | integer | `30000` | How long a stop may spend finishing in-flight requests. `0` means do not wait. See [Operations](11-OPERATIONS.md#systemd). |
| `stream_threshold_bytes` | integer | `1048576` (1 MiB) | The response size past which a backend's answer is relayed rather than buffered. `0` disables relaying. See [Streamed responses](#stream_threshold_bytes). |
| `max_connections` | integer | `512` | The most concurrent client connections the HTTP front-end accepts. `0` means no ceiling; `--max-connections` overrides it. |
| `error_pages` | table | absent | A page per error status: `"502" = "pages/502.html"`, or a class such as `"4xx"`, or `"default"`. Only 400–599 are accepted. |
| `static_files` | table or bool | enabled | The static file layer. See [Static Files](04-STATIC-FILES.md). |
| `compression` | table | absent | Response compression. Off unless the table is there. |
| `serve_only` | string | `"all"` | `"all"`, `"backend"` or `"static"`. |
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

`http` and `fastcgi` accept `unix:/path/to.sock` as well as `host:port`. This is the shape a
deployment behind nginx wants — `proxy_pass http://unix:/run/volucer/http.sock:/;` and
`fastcgi_pass unix:/run/volucer/fcgi.sock;` — and it avoids a loopback round trip.

```toml
[server]
http = "unix:/run/volucer/http.sock"
fastcgi = "unix:/run/volucer/fcgi.sock"
```

A socket is a listener like any other, but it has three properties a TCP port does not, and each is
a consequence rather than a limitation to work around:

| | On a TCP listener | On a unix socket |
|---|---|---|
| The bound endpoint in the startup banner | `127.0.0.1:8080` | the socket path |
| `SERVER_PORT` when the request sends no `Host` | the bound port | `80` (the CGI default) |
| `REMOTE_ADDR` | the client's address | **absent** — there is no peer address to report |
| A rate limit keyed on `key = "ip"` | one bucket per client | no bucket: nothing to key on |
| `redirect_to_https` | works | **refused at `check`**, because there is no port to name |
| `sites.*.protocols` / `addresses` binding | matched against the local IP | an address binding cannot match |

Two operational notes:

- **A stale path is replaced, not fatal.** A socket path is a file, and one left by a `SIGKILL`ed
  process would make the next `bind` fail with `EADDRINUSE`. Volucer unlinks the path before binding
  and removes it again once the listener has stopped and its connections are drained — so a restart
  after a crash comes up, and a clean stop leaves nothing behind.
- **`https` and `[server.http3].listen` refuse `unix:` by name.** A TLS listener exists partly to
  name the port an `http` redirect points at, and QUIC is UDP with no socket path at all. Both are
  reported by `volucer check` rather than failing at bind.

Because a socket has no client address, a deployment that needs per-client identity on one should
put the socket behind nginx and let nginx set `REMOTE_ADDR` (FastCGI) or `X-Forwarded-For` with a
`[server.proxy]` trust list (HTTP). That is the same rule a TCP listener behind a proxy follows.

With `"extract"`, the client header reaches the backend unchanged; this is the default and
matches the server's previous behavior. `"inject"` sends Volucer's context without reading
the client's header. `"propagate"` reads the client context, then replaces the header sent
to the backend with Volucer's own context. The backend's spans are therefore children of
Volucer's span, rather than siblings. Because it changes the context the backend receives,
`"propagate"` is opt-in.

This key does not need a `[telemetry]` table. It is about what a *backend* is told, which
matters most in the deployment that exports nothing from here.

### `max_body_bytes`

**The value is in bytes.** This differs from RoadRunner's `http.max_request_size`, which
uses megabytes; do not copy that setting's unit.

The limit applies to both HTTP and FastCGI front-ends. It does not apply to an
`upstream` backend, where the request body streams to the origin. Set the body limit on
the origin instead.

Zero is rejected rather than treated as “unlimited”; it would reject every request with a
body.

### `stream_threshold_bytes`

**The number that decides whether a large response is possible at all.** Below the threshold a
backend's answer is buffered whole, which is what makes it compressible and length-declaring.
Above it the header block is answered immediately and the body is relayed in chunks as the
backend produces them, so a 1 GB download costs a few kilobytes of memory here rather than two
gigabytes.

Three things follow from relaying, and they are consequences rather than omissions:

- **A relayed response is not compressed.** `Content-Encoding` has to be chosen before the first
  byte, and compression needs the whole body to be smaller.
- **A relayed response declares no `Content-Length`.** It does not exist yet, so `hyper` frames
  it with `Transfer-Encoding: chunked`. That is the same trade every other server makes for a
  streamed response.
- **A truncation is a protocol error, not an end.** If the backend stops before `END_REQUEST` the
  connection is closed without the terminating chunk, so a client can tell a complete download
  from a short one.

The three things that never take this path, each because the alternative is worse:

| Not relayed | Why |
|---|---|
| A response stating `Content-Length` | The backend measured it. Re-framing a measured response throws that measurement away. |
| A non-2xx response | An error page has to be answered whole: `error_pages` reads its body, and a status already on the wire cannot be rewritten. |
| An `X-Sendfile` / `X-Accel-Redirect` answer | It is an *instruction*. The static layer answers it, with ranges, `ETag` and `Last-Modified`. See [Static Files](04-STATIC-FILES.md#x-sendfile). |

`0` disables relaying: every CGI response is buffered, exactly as before this key existed. That is
the honest spelling of "I would rather have compression and a declared length than unbounded
downloads". On an `upstream` it is a budget rather than a relay trigger — an origin's answer with no
declared length still streams, because it has no length to stop at — so `0` means every *measured*
origin answer is buffered however large it is.

**PHP buffers by default.** Volucer stops holding bytes, but it cannot make an application emit
them early: a response only arrives incrementally if the application calls `flush()` (and its
output buffers are configured to allow it). A `.php` that builds a 200 MB string and echoes it once
has already paid for the memory, in PHP, before volucer sees a byte.

This applies to both FastCGI backends — `spawn_cgi` and `external` — and to `[server.http]`. On an
`upstream` it applies to the *answer only*, and only when the origin declared a `Content-Length`:
an origin's body has no length to stop at, so a chunked response of any size is passed through
rather than read. See [Backends](02-BACKENDS.md#compression-of-an-origins-answer).

### `serve_only`

| Value | Behaviour |
|---|---|
| `all` | Static files first, then the backend. The default. |
| `backend` | The backend only. A path naming a file is dispatched like any other. |
| `static` | Files only. A path naming no file is a 404, and no backend is consulted. |

### `[server.env]`

These variables are inherited by **every process started by this deployment**, including
workers, job consumers, `php-cgi` slots, and supervised `upstream` origins.

```toml
[server.env]
APP_ENV = "production"
DATABASE_URL = "postgres://app@db/app"
```

Environment values are applied in this order:
`inherited environment → [server.env] → backend-specific env`. A backend's `env` takes
precedence, so shared settings can live in one place while a particular backend can
override them.

`attach` workers do not receive these settings because Volucer does not start their
processes.

Variable names are passed **exactly as written**; Volucer does not change their case.
Names containing `=` or a NUL byte are rejected at startup because they cannot be passed
to the process environment.

**Values are treated as secrets by `config.describe`.** It reports variable names but
omits values, including values supplied through expansion such as `${DATABASE_PASSWORD}`.

### The server's own variables

Volucer sets these variables **after** applying configured environment values, so they
cannot be overridden:

| Variable | Value |
|---|---|
| `VOLUCER_VERSION` | The version of the volucer that started the process. |
| `VOLUCER_WORKER_SOCKET` | Where a `socket`-transport worker connects back — see [Worker Applications](07-WORKER-APPLICATIONS.md). |
| `VOLUCER_FCGI_ADDRESS` | The address a `spawn_cgi` slot must bind. Only read by a `command` deployment; `php-cgi` takes it as `-b`. |

`VOLUCER_VERSION` lets a `php-cgi` process or supervised origin identify the Volucer
version that started it. Worker SDKs do not need this variable because the worker
handshake reports the worker's version.

`VOLUCER_FCGI_ADDRESS` contains the same address as the `{address}` placeholder. A
`spawn_cgi` command can use either the command-line argument or the environment variable
to learn where to bind. Volucer sets this variable after backend-specific `env` values so
the process cannot be directed to an address the pool does not use.

### `front_controller`

Requests for paths that do not name a file are passed to this script with `PATH_INFO` set.
For example, `/users/42` can be handled by `index.php` instead of returning 404.

Set it to an empty string with `--front-controller ''` to disable the front controller
and serve only existing files. An empty value cannot be set in the TOML file because it
is treated as though the key were absent.

## `[server.static_files]`

This section can also be set to a plain `true` or `false`, as shorthand for `enabled`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `true` | Serve files from the document root. |
| `precompressed` | bool | `false` | Serve `file.gz` or `file.br` when the client accepts that encoding. |
| `directory_index` | bool | `true` | Serve `index.html` for a directory. |
| `dotfiles` | string | `"deny"` | `"deny"` or `"allow"`. |
| `cache_control` | string | `"public, max-age=3600"` | The `Cache-Control` header on served files. |
| `max_multirange_bytes` | integer | `1048576` (1 MiB) | The largest total a multi-range request may ask for. |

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
serving while retaining the other inherited settings.

With `dotfiles = "deny"`, requests for hidden files return **404**, not 403. This avoids
revealing whether a hidden file exists.

## `[server.compression]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `false` | Compress responses. |
| `encodings` | array of strings | `["gzip", "zstd"]` | The encodings offered, in preference order. |
| `min_length` | integer | `1024` | Responses shorter than this are not compressed. |
| `level` | integer | `6` | The compression level. |

## `[server.tls]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `certificate` | path | absent | The PEM certificate chain, leaf first. |
| `key` | path | absent | The PEM private key. |
| `min_version` | string | `"1.2"` | `"1.2"` or `"1.3"`. A floor, not a cap. |
| `alpn` | array of strings | `["h2", "http/1.1"]` | The protocols offered. |
| `plain` | bool | `false` | Also accept cleartext on the TLS port. |

Relative certificate and key paths are resolved from the configuration file's directory,
not the process's working directory. `volucer check` prints the resolved paths.

**There is no key for a client certificate.** The listener never requests one, so mTLS is
not available here; `client_ca` and `require_client_cert` are refused as unknown fields
rather than ignored. See [TLS and ACME](05-TLS-AND-ACME.md#a-client-certificate-is-never-requested)
for what to use instead.

See [TLS and ACME](05-TLS-AND-ACME.md) for deployment examples and details about `plain`.

## `[server.http3]`

HTTP/3 over QUIC, on its own UDP listener. It requires `[server.tls]`: QUIC is TLS 1.3 with
no cleartext mode, so there is no equivalent of `plain`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | `host:port` | required | The UDP address to bind. |
| `max_connections` | integer | `512` | Concurrent QUIC connections. |
| `idle_timeout_ms` | integer | `30000` | Idle timeout (RFC 9308). |
| `alt_svc_ma_seconds` | integer | `86400` | The `ma=` in `Alt-Svc`. |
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
| `authority` | string | `"staging"` | `"staging"` or `"production"`. |
| `domains` | array of strings | derived from the site's hosts | The names to issue for. |
| `contact` | array of strings | absent | Addresses the CA warns about failing renewals. |
| `cache` | path | `"acme-cache"` | Where issued certificates are kept, relative to the configuration file. |

The default authority is `staging`. Production certificate authorities enforce rate
limits, so validate the configuration with staging before switching to `production`.

Setting `enabled = false` retains the ACME settings but disables certificate issuance.
Use this to prepare contact details or pause an order without removing the configuration.

## `[server.access_log]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `path` | path | **required** | Where the log is written. `-` means the process's stdout. |
| `format` | string | `"combined"` | `"combined"` or `"json"`. |
| `request_id_header` | string | `"X-Request-Id"` | The header to adopt a request id from. |

The `combined` format follows nginx's log format and appends request and origin timings.
The `json` format writes one JSON object per line.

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
| `trusted_headers` | array of strings | empty | The headers to read, in order. |
| `forwarded_for` | string | `"append"` | `"append"` or `"replace"` — whether a client's address headers survive. |

Configure trusted proxies when Volucer runs behind a reverse proxy. Otherwise, requests
appear to come from the proxy itself, so a per-client rate limit would apply to the proxy
rather than to individual clients.

### One address, on both front-ends

The resolved address is **one value**, read by four things that must not disagree:

- the access log's peer field,
- a `key = "ip"` rate-limit bucket,
- `[server.access]`,
- the `REMOTE_ADDR` and `X-Forwarded-For` a backend receives.

On the HTTP front-end the peer is the socket's. On the **FastCGI** front-end the
`REMOTE_ADDR` param wins whenever the front-end set one: nginx fills it from
`$remote_addr`, so it is already the client as nginx resolved it, and an HTTP client cannot
set that param at all. `[server.proxy]` is consulted when the param is absent — a front-end
forwarding raw FastCGI without it — and then the rules below apply.

Before 0.9 the FastCGI path resolved nothing, which had two consequences: a `worker` backend
behind nginx was told a different client than an `upstream` behind the same nginx, and
`[server.proxy]` was inert there. Both are fixed; `volucer check` reports the resolved table.

### `forwarded_for = "append"` (the default)

The client's `X-Forwarded-For` is kept and this server's own address is added after it, so the
true client is the **last** element. That is the rule a correct origin follows — walk right to
left, skip known hops, take the first you do not — and it never destroys information.

### `forwarded_for = "replace"`

The client's value is discarded and only the resolved address is written. Use it when the
origin reads the **first** element, which is what an application with no trusted-proxy setting
does — PHP's `$_SERVER['HTTP_X_FORWARDED_FOR'][0]` and Umami's collector are two. Under the
default such an origin believes whatever a client sends, so
`curl -H 'X-Forwarded-For: 1.2.3.4'` chooses its own geolocation and evades an IP allow-list.

`replace` drops the whole `X-Forwarded-*` family a client sent, not only `X-Forwarded-For`:
`-Host` and `-Proto` are claims about the hop in the same way, and keeping one would move the
problem to another header name.

It makes an origin that reads left-most correct. It does **not** make a header Volucer never
resolved safe: `CF-Connecting-IP` and its siblings are correct behind the CDN that sets them
and forged from anywhere else, so each backend states which it has with `strip_headers`.

### Restart-only

`[server.proxy]` is not reloadable. A `SIGHUP` re-reads sites, routes, rate limits, error pages
and the access list; which peer may assert an address is a statement about this deployment's
topology, so changing it needs a restart. `forwarded_for` inherits that.

## `[server.rate_limit]`
| Key | Type | Default | What it does |
|---|---|---|---|
| `rate` | integer | **required** | Requests allowed per interval. |
| `interval_ms` | integer | `1000` | The window the rate applies to. |
| `key` | string | `"ip"` | `"ip"`, `"global"` or `"header"`. |
| `header` | string | absent | The header to key on, when `key = "header"`. |
| `burst` | integer | `rate` | How many may be spent at once. |
| `max_entries` | integer | `10000` | Identities tracked before new ones are refused. |

With `key = "ip"`, rate-limit buckets use the client address resolved by
`[server.proxy]`. This preserves per-client limits behind nginx or another trusted proxy.

`key = "header"` does **not** authenticate a client. Clients can choose their own header
values and evade limits by changing them. Use a value set by a trusted proxy, such as a
verified API key or tenant identifier.

**Reloadable.** On `SIGHUP`, Volucer replaces the policy in place. It preserves each
caller's bucket when the identity definition is unchanged—that is, when `key` and
`header` stay the same. Tightening `rate` therefore applies to callers' existing usage
rather than granting each a fresh burst.

Changing `key` or `header` changes the identity definition, so Volucer starts new buckets
and reports this in the log. Adding or removing the entire table also starts with empty
buckets.

### Per-site and per-route limits

`[sites.<name>.rate_limit]` and a route's `rate_limit` are **additive** to the one above, not a
replacement for it:

```toml
[server.rate_limit]
rate = 600                  # generous: a dashboard needs it
interval_ms = 60000

[[server.routes]]
path_prefix = "/api/send"   # one expensive endpoint
backend = "app"
rate_limit = { rate = 20, interval_ms = 60000 }
```

Each policy owns its own bucket table, so two limits over one client are two buckets rather
than one shared counter. The consequence worth knowing: **a route or site limit can narrow the
allowance but never loosen it.** `[server.rate_limit]` is consulted before the site is resolved —
before the static `stat` and before the body is read — so a refused request costs a map lookup
rather than the work it meant to spend. Moving it after routing to let a route *replace* it would
give every request a `stat` it did not need.

A request matching a route that states a limit is judged by **that** limit rather than by its
site's, which is the route table's own rule that the more specific answer applies. Neither spends
the other's tokens.

Both are **reloadable** and carry buckets across a reload exactly as the process limit does. A
limit that cannot be built — `rate = 0`, `burst = 0`, a `header` key with no name — is refused at
startup by name, so a typo cannot become a limit that silently throttles nobody.

### Serving a service from a subpath

A route can remove its own `path_prefix` from the path a backend receives:

```toml
[[server.routes]]
path_prefix = "/analytics"
backend = "umami"
strip_prefix = true
```

`/analytics/api/send` reaches the backend as `/api/send`. That is the whole feature: a service
that owns its own paths at the root is served from a subpath without the application knowing.
The prefix alone becomes `/`, never the empty string.

It is a boolean rather than a `from`/`to` pair for the same reason `redirect` is not a rewrite
engine — a deployment that needs to map `/a` onto `/b` names `path_prefix = "/a"` with
`strip_prefix = true` and has the backend mount `/b`, which is where routing belongs.

**The query is preserved** (`/analytics/x?y=1` becomes `/x?y=1`) and the match is on a segment
boundary, so `/analyticsX` is untouched rather than becoming `X`.

Refused at startup in four cases, each of which would otherwise be a line that looks like it
works:

| Refused because | Why |
|---|---|
| no `path_prefix` | there is nothing to strip |
| `policy = "static"` | the static layer serves a file before any backend is consulted |
| a `redirect` | it answers the request and forwards no path |
| a backend that resolves scripts (`spawn_cgi`, `external`) | the path becomes a `SCRIPT_FILENAME` through the document root, so a stripped prefix would look for a file the client never named |

It applies on both front-ends: on FastCGI it rewrites `REQUEST_URI` and `PATH_INFO` together, so
an application that builds a link from one and routes on the other cannot disagree. Everything
else keeps seeing the client's path — the static layer, a redirect's `{path}`, the route match and
a `key = "header"` rate limit's bucket. `volucer check` prints the rewrite as a worked example.

## `[server.access]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `default` | string | `"allow"` | What an address matching no rule gets: `"allow"` or `"deny"`. |
| `rules` | array of tables | empty | `{ action = "allow" \| "deny", range = "10.0.0.0/8" }`, evaluated top to bottom. |

This list decides whether a request may be served **before anything else happens** — above
the rate limit, the HTTPS redirect, the site table, the static `stat` and the body read. It
is therefore not a filter on the remaining work; it is the boundary.

### The order is the security property

**The first matching rule decides**, and the list is evaluated exactly as written. An
exception must go *above* the range it excepts from:

```toml
[server.access]
rules = [
  { action = "allow", range = "192.0.2.7" },      # this host is mine
  { action = "deny",  range = "192.0.2.0/24" },   # the range around it is scraped
]
```

Reversing those two lines blocks `192.0.2.7` as well, because a broad rule listed first
claims every address inside it. Volucer uses first-match rather than most-specific-wins
for that reason: most-specific-wins cannot express "block this range except that host".
`volucer check` prints the list in evaluation order with its numbers, so the order is
readable rather than discoverable.

### The default admits

`default = "allow"` is the default so that a half-written list cannot take a deployment
offline — the same choice nginx makes with its implicit `allow all`. A closed door is
written as `default = "deny"` plus the ranges to admit, which cannot happen by accident.

`default = "deny"` is **refused beside a `unix:` listener**. A socket has no client
address, so no rule can ever match one and every request would be refused; that reads as a
broken rule rather than as a listener that cannot be filtered, so `check` names it instead.

### Which address is tested

The address `[server.proxy]` resolves, which is the same one the rate limiter keys on and
the access log records. **That makes a trusted `X-Forwarded-For` an admission decision**:
the two tables are a pair. Behind nginx you need `[server.proxy].trusted_subnets` naming
nginx, or every request is judged by nginx's own address. Conversely, trusting a subnet you
do not control lets a client claim an allowed address. With no `[server.proxy]` table the
list sees the socket peer, which behind a proxy is the proxy.

### Reloadable

`SIGHUP` replaces the list in place; the next request is judged by the new one. Unlike the
rate limit there is nothing to carry across a replacement, because an address list is not a
running total.

### gRPC

A refused gRPC call is answered `PERMISSION_DENIED` (code 7) in the trailers with an HTTP
`200`, not a `403`. A gRPC client reads its outcome from the trailer section, so an HTTP
error status reaches it as "unexpected HTTP status" and the refusal is invisible. Code 7 is
explicitly non-retryable, which is what distinguishes it from the rate limit's
`RESOURCE_EXHAUSTED` beside it.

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

`X-Accel-Redirect` is accepted too, because both spellings are already in use and an application
should not have to know which server it is running behind. Volucer then serves the file itself,
through the same path a static file takes: **64 KiB reads, ranges, `ETag`, `Last-Modified`,
`If-Range`, `304` and `HEAD` all work**, so a 1 GB download costs 64 KiB of memory instead of the
whole file twice. `upstream` is unaffected (it already streams); this is for the `worker`,
`spawn_cgi` and `external` backends.

A `spawn_cgi`/`external` answer that names a file is **never relayed** even above
[`stream_threshold_bytes`](#stream_threshold_bytes): it is an instruction rather than a body, and the
static layer answers it with validators a relayed stream could not carry. The relayed path is for a
body the *application generates* — an export, a media file it reads itself — not for one it delegates.

### The allow-list is the security boundary

**Absent is the default and means the feature is off.** The header names a filesystem path, so
honouring it means the application can ask this server to read any file the process can read —
`/etc/passwd`, another site's `.env`, a TLS key. A backend is trusted code, but a backend is often the
thing that was exploited, and "the application can name any file and the server will stream it to an
unauthenticated client" turns one bug into a disclosure primitive.

So `roots` is a separate list from `document_root`, deliberately. `document_root` is where *request
paths* resolve and it is where the application's own sources live; serving from it would make
`X-Sendfile: /srv/app/.env` work, which is exactly what a leaky debug endpoint would name. A root is
a directory an operator has decided is **publishable**.

The path is resolved (symlinks and all) before it is compared, so `root/link-to-etc/passwd` is
refused. A path is inside a root when it is the root or begins with the root **followed by a
separator** — a plain string prefix would treat `/srv/exported` as inside `/srv/export`.

Every failure is a `403` with one fixed message, and the real reason goes to the log. Whether a path
exists, is a directory, is a symlink pointing elsewhere, or is simply not allowed are all the same
answer to whoever asked, and the difference is only useful to somebody probing for shape.

A root that does not exist is **refused at startup** rather than skipped: a skipped root is a feature
that silently never works, and the `403` an operator then sees blames the application for a typo in
the server's configuration.

### Two things it does not do

The header is **stripped from every backend response**, whether or not the feature is on. A path in a
client's address bar is a disclosure, and an application that believed a proxy in front would honour
it would leak the path it meant to keep internal.

## `[[server.routes]]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `path_prefix` | string | absent | Match paths starting with this. |
| `path_suffix` | string | absent | Match paths ending with this. |
| `host` | string | absent | Match this `Host` header. |
| `policy` | string | `"all"` | `"all"`, `"backend"` or `"static"`. |
| `backend` | string | absent | The backend for matched requests. Required unless `policy = "static"` or `redirect` is set. |
| `redirect` | table | absent | Answer the matched requests with a redirect: `{ status = 301, to = "/new{path}" }`. |
| `root` | path | absent | Serve this route's files from an absolute directory instead of the site's `document_root`. See [`root`](#root). |

These routes belong to the unnamed site and are declared as `[[server.routes]]` alongside
the other `[server]` settings. A `[sites.<name>]` table can define its own `routes`; that
list **replaces** the global list rather than extending it.

### `redirect`

| Key | Type | Default | What it does |
|---|---|---|---|
| `status` | integer | **required** | `301`, `302`, `303`, `307` or `308`. |
| `to` | string | **required** | A path, an absolute `http(s)` URL, or one containing a token. |

A redirect answers the request itself: it reaches no backend, so `backend` must be absent
and `policy` must be left at its default. It is answered **before the static layer**, so
it wins over a file that still exists at the old path — which is the whole point of a
migration — and before the request body is read, so a redirected `POST` costs nothing.

#### The three tokens

`to` may contain these, and nothing else. Each is a **verbatim slice of what the client
sent** — never decoded, parsed, or re-encoded.

| Token | Expands to |
|---|---|
| `{path}` | The request's whole path **and query**. |
| `{rest}` | The request's path and query with the route's own `path_prefix` removed. |
| `{query}` | The request's query string, without the `?`. |

```toml
# Move a blog to a new prefix, keeping the rest of every URL.
[[server.routes]]
path_prefix = "/blog"
redirect = { status = 308, to = "/news{rest}" }
```

`/blog/a/b?x=1` becomes `/news/a/b?x=1`. `{rest}` carries its own leading `/`, so the
template does not add another one — `"/news/{rest}"` would produce `/news//a/b`.

`{path}` keeps the prefix, which is why `{rest}` exists: the same route written with
`{path}` would land on `/news/blog/a/b`, preserving the prefix being retired.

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

A backend is one of five types, selected with `kind`. See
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
| `memory_limit_mb` | integer | absent | Recycle a worker whose peak RSS exceeds this. |
| `max_requests` | integer | absent | Recycle a worker after this many requests. |
| `request_timeout_ms` | integer | `30000` | How long one request may take before the slot is replaced. `0` is refused: a request with no deadline holds its slot for ever. |
| `idle_ping_ms` | integer | absent | How often to `PING` an idle worker, or `0`/absent for never. Off by default because it is only correct for a worker that advertises `answers_ping`; nothing is sent until one does. See [a worker whose read has a deadline](02-BACKENDS.md#a-worker-whose-read-has-a-deadline). |
| `working_dir` | path | absent | The working directory for the worker. |
| `env` | table | empty | Extra environment variables for the worker, merged over `[server.env]`. |
| `services` | array of strings | empty | What this backend's workers may call: a namespace (`"kv.cache"`, `"workers"`), a method (`"workers.list"`, `"kv.cache.get"`) or a verb across storages (`"kv.get"`). See [Services](08-SERVICES.md). |
| `grpc_services` | array of strings | empty | The gRPC services this backend may serve. |
| `grpc_serve_any` | boolean | `false` | Serve any gRPC service instead of naming them. Refused beside a non-empty `grpc_services`. |
| `grpc_proto` | array of paths | empty | Read the gRPC services from `.proto` files or directories. Refused beside both `grpc_services` and `grpc_serve_any`; re-read on reload. |
| `measure_wait` | boolean | `false` | Measure how long each request waited for a slot, and report the mean and p50/p99 at shutdown. Off by default: the figures are read once, at exit, and producing them costs a clock read per request — a syscall at ~245 ns where the clocksource is not TSC. Turn it on when tuning `workers`; the report then says `wait not measured` rather than `0 us`, because those are different facts. |
| `checksum` | string | `"required"` | `"required"` or `"optional"`. |
| `transport` | string | platform default | `"pipe"` or `"socket"`. |
| `socket` | string | absent | Where the socket transport listens. |

`workers = 0` starts one worker per logical CPU.

The default transport is `"socket"` on Windows and `"pipe"` on other platforms. This
accounts for platform differences in PHP's stream handling: on Windows, a blocking pipe
read can take about 8 ms to return, compared with about 0.09 ms for a socket. Volucer
logs the selected transport at startup. A mismatched transport can still return
successful responses, but more slowly.

`socket` is a **prefix** and must start with `unix:`. Each worker listens on
`<prefix>.<slot>.sock`. A bare path is relative and can produce an unexpected filename,
so do not copy a socket address from an `external` backend. Volucer rejects `socket` when
`transport = "pipe"` rather than silently ignoring the unused setting.

### `kind = "attach"`

This backend uses the same protocol as `worker`, but connects to a relay that a supervisor
in your own process listens on, instead of starting worker processes.

| Key | Type | Default | What it does |
|---|---|---|---|
| `workers` | integer | **required** | How many connections to hold open. |
| `relay` | string | absent | The relay address. Falls back to `VOLUCER_RELAY_SOCKET`. `unix:/path` where unix sockets exist, `host:port` everywhere — including Windows, where a `unix:` relay is refused at connect and a named pipe is not parsed at all. See [the relay](02-BACKENDS.md#the-relay). |
| `max_requests` | integer | absent | Recycle a slot after this many requests. |
| `request_timeout_ms` | integer | `30000` | How long one request may take before the slot's connection is abandoned and re-dialled. `0` is refused. |
| `command` | string | absent | The command that starts the master. Absent means the master is somebody else's process. |
| `working_dir` | path | absent | Working directory for the started master. Refused without `command`. |
| `env` | table | empty | Environment for the started master. Refused without `command`. |
| `ready_timeout_ms` | integer | `15000` | How long a started master has to answer a handshake. Refused without `command`. `0` is refused. |
| `restart_limit` | integer | absent | Consecutive failed starts tolerated before the master is given up on. Refused without `command`. |
| `restart_backoff_ms` | integer | absent | Delay before restarting the master after a failed start. Refused without `command`. |
| `idle_ping_ms` | integer | absent | How often to `PING` an idle slot, or `0`/absent for never. The same key and the same gate as a `worker` backend's: nothing is sent to a worker that did not advertise `answers_ping`. An attached pool is the case that needs it most, because its children hold the connection for the life of a slot. See [a worker whose read has a deadline](02-BACKENDS.md#a-worker-whose-read-has-a-deadline). |
| `checksum` | string | `"required"` | `"required"` or `"optional"`. |
| `services` | array of strings | empty | What this backend's workers may call: a namespace (`"kv.cache"`, `"workers"`), a method (`"workers.list"`, `"kv.cache.get"`) or a verb across storages (`"kv.get"`). See [Services](08-SERVICES.md). |
| `grpc_services` | array of strings | empty | The gRPC services this backend may serve. |
| `grpc_serve_any` | boolean | `false` | Serve any gRPC service instead of naming them. Refused beside a non-empty `grpc_services`. |
| `grpc_proto` | array of paths | empty | Read the gRPC services from `.proto` files or directories. Refused beside both `grpc_services` and `grpc_serve_any`; re-read on reload. |
| `measure_wait` | boolean | `false` | The same key and the same default as a `worker` backend's `measure_wait`: report slot waiting at shutdown, or pay nothing per request. |

**`command` is what makes this backend deployable — on Unix.** Otherwise an `attach` deployment
cannot roll its own code: a child is a `fork()` of its master, so it inherits the loaded classes
and the OPcache segment, and replacing children replaces the process without changing the code. A
new version therefore needs a *new master*. When `command` is set, Volucer starts the master,
and a sweep starts a **successor** master that publishes the same relay path, re-dials the
pool onto it, and then stops the predecessor. See
[Deploying an attached pool](14-DEPLOYING.md#deploying-an-attached-pool).

That hand-over needs a relay path to `rename()` onto, so it is Unix only. On Windows the two
masters would have to share one `host:port`, and `SO_REUSEADDR` there lets the successor bind it
while every new connection still reaches the predecessor — a successor nothing can dial does not
make a hand-over. Leave `command` unset there and deploy by restarting the master; a sweep then
reports the pool as `unmanaged`, which is the honest answer rather than a roll that cannot work.

Without `command` the master is somebody else's process and a sweep reports the pool as
`unmanaged` — volucer dials and owns nothing about the far side. That is the ordinary shape
for a supervisor under `systemd` or a container entrypoint, and it is not a misconfiguration:
it only means the deploy is that supervisor's to perform.

### `kind = "external"`

Connect to an already-running FastCGI server, such as `php-fpm`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `socket` | string | **required** | The FastCGI address, e.g. `unix:/run/php/php8.3-fpm.sock` or `127.0.0.1:9000`. |
| `max_connections` | integer | absent | How many connections to keep open to the pool. |
| `request_timeout_ms` | integer | `30000` | How long one request may take before Volucer abandons it. `0` is refused. |
| `services` | array of strings | empty | What this backend's application may reach over `[rpc]`, by namespace or by method. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

`request_timeout_ms` matters more here than on the kinds Volucer starts itself. A `worker`
or `spawn_cgi` backend that stops answering is eventually killed by the pool that owns it;
an `external` backend's children belong to `php-fpm`, so Volucer can only abandon the
request. Without a deadline, one that is accepted and never answered would hold its
connection, its `max_connections` place and, on the HTTP front-end, a runtime task for the
life of the server. It bounds a single exchange, not a whole relayed body: for a streamed
response it means "the backend stopped producing", one read at a time.

There is no `workers` setting for `external`: the pool is managed separately. Configure
its size where that server is configured, for example with `pm.max_children` or
`PHP_FCGI_CHILDREN`.

This backend is not PHP-specific. Any FastCGI-speaking WSGI, Rack, or Go server can use
it.

### `kind = "spawn_cgi"`

Use `spawn_cgi` to have Volucer start and supervise FastCGI processes. This includes
`php-cgi` and other FastCGI servers. On Windows, it is the FastCGI option for
per-request state reset.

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
| `request_timeout_ms` | integer | `30000` | How long one request may take before the slot's process is treated as gone. `0` is refused. |
| `env` | table | empty | Extra environment variables for every slot. |
| `services` | array of strings | empty | What this backend's application may reach over `[rpc]`, by namespace or by method. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

Setting `children > 0` enables prefork. For the same concurrency, prefork uses about
4.5× the memory: child processes inherit the listening socket and OPcache segment, so
compiled scripts are shared. `children` counts child processes, not total processes;
`php-cgi` also has a master process. The total is
`workers × (children + 1)`. A value of `children = 1` is normalized to `0`, preserving
the default no-prefork behavior.

Use `command` for a non-PHP server. Volucer replaces `{address}` in each argument with
the address the slot must bind and also sets `VOLUCER_FCGI_ADDRESS` to that value. Startup
fails if the command uses neither, because the pool would have no address to connect to.
`concurrency` sets how many requests **one slot** can handle. The total capacity is
`workers × concurrency`; setting the total as `concurrency` would incorrectly assign that
many connections to every address.

**Volucer runs the command once per slot**, providing a different `{address}` each time.
Any processes the command starts belong to that slot, so their request capacity is
`concurrency`. For example, a Gunicorn command with `--workers 4` needs
`concurrency = 4`. If the server also uses four threads per worker, set
`concurrency = 16`. With `workers = 4` and `concurrency = 4`, Volucer starts four
Gunicorn instances with four workers each: sixteen processes in total, four per address.
`volucer check` reports the total in its `processes:` line.

Do not set both `children` and `concurrency`; Volucer rejects that combination. The old
setting name `capacity` is also rejected, with an error naming its replacement.

**Use `{concurrency}` in the command to keep the worker count in one place.** Without the
placeholder, the command and the configuration repeat the same number, and can disagree:

```toml
[backends.py]
kind = "spawn_cgi"
command = "gunicorn myapp.wsgi --workers {concurrency} --bind {address}"
workers = 4       # four slots: the command is started four times, four addresses
concurrency = 4   # substituted above: each address serves four requests at once
working_dir = "/srv/app"
```

Volucer substitutes the **resolved** concurrency. The default `concurrency = 0` resolves
to `1`, so the program receives the actual per-slot limit rather than a zero that could
mean “start no workers.” `volucer check` prints both the resolved command and total
process count.

`{workers}` is **not** a supported placeholder and is rejected. The command runs once for
each slot, so the worker count controls how many copies Volucer starts; it is not a
setting for an individual process. Other brace expressions are left unchanged, so
arguments such as `--define={a:1}` still work.

You can still write the number directly in the command, for example
`command = "gunicorn myapp.wsgi --workers 4 --bind {address}"` with `concurrency = 4`.
That starts the same processes, but you must keep the two values in sync.

Here, `socket` is also a prefix. It creates Unix sockets on Linux and macOS and **named
pipes** on Windows, which is what `php-cgi -b` binds there. For example,
`\\.\pipe\volucer-cgi` gives slot 0 the pipe `\\.\pipe\volucer-cgi.0`. A `command` slot
receives a `unix:` address and cannot use a named pipe.

### `kind = "upstream"`

Route to an HTTP origin that runs its own HTTP server, such as Node, ASGI, Go, Python,
or Ruby.

| Key | Type | Default | What it does |
|---|---|---|---|
| `origin` | string | **required** | The origin's address. |
| `command` | string | absent | A command to start the origin with. |
| `working_dir` | path | absent | The origin's working directory. |
| `env` | table | empty | Extra environment variables for the origin, merged over `[server.env]`. |
| `protocol` | string | absent | `"h2c"` for HTTP/2 over cleartext, with prior knowledge. |
| `tls` | table | absent | How to reach an HTTPS origin. |
| `restart` | string | `"on_failure"` | `"never"`, `"on_failure"` or `"always"`. |
| `restart_limit` | integer | `3` | How many times to restart the origin. |
| `restart_backoff_ms` | integer | `1000` | The delay between restarts. |
| `ready_timeout_ms` | integer | `30000` | How long to wait for the origin to answer. |
| `request_timeout_ms` | integer | absent — no deadline | How long the origin has to produce a response head. `0` is refused. |
| `stream_idle_timeout_ms` | integer | absent — never | The longest gap allowed between response body frames. `0` is refused. |
| `services` | array of strings | empty | What this origin's application may reach over `[rpc]`, as headers. See [Services](08-SERVICES.md#an-application-that-is-not-a-worker). |

The default, `restart = "on_failure"`, restarts a process that exits with an error. A
process that receives `SIGTERM` and exits successfully is treated as an intentional
shutdown and is not restarted.

`request_timeout_ms` bounds the wait for the response **head**, not the whole exchange, because
the bodies an origin streams — server-sent events, large downloads — legitimately take longer than
any fixed deadline; `stream_idle_timeout_ms` bounds the gap between body frames and is opt-in for
the same reason. See [Backends](02-BACKENDS.md#request-deadlines) for what each one ends.

`[backends.app.upstream.tls]`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `ca` | path | absent | A CA bundle. Public roots are used when absent. |
| `sni` | string | absent | The server name to send. |
| `http2` | boolean | `true` | Whether ALPN may negotiate HTTP/2. `false` offers `http/1.1` alone. |

`http2 = false` disables HTTP/2 negotiation for this TLS hop. WebSocket proxying normally uses a
dedicated connection that offers HTTP/1.1 alongside HTTP/2, so an origin that prefers HTTP/2 needs
no configuration change. An HTTP/2-only origin is unsupported: RFC 8441 extended `CONNECT` is not
implemented toward origins, so the request returns a `502` identifying the failed handshake. See
[Backends](02-BACKENDS.md#backends).

## `[status]`

One listener, and three sets of routes whose presence is decided by the sub-tables the file carries
— the same convention `[server.tls]` follows.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | string | **required** | Where the listener binds. TCP only: `127.0.0.1:2114`. |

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

`collect` may be written as headers or as one inline table. **The inline form is closed in the
text that writes it**: a later `[status.metrics.collect.<name>]` header, or a dotted key inside the
same table, is a parse error ("cannot extend value of type inline table"). Overrides are not
affected — `-o status.metrics.collect.<name>.type=…` is applied after parsing, so it adds an entry
to either spelling.

`allow` — `GET /workers`, `POST /workers/{index}/reset` and `POST /workers/restart`.
Absent means none of the three exists.

| Key | Type | Default | What it does |
|---|---|---|---|
| `allow` | array of strings | absent | The worker-control methods the routes may serve. |

The three names are `"workers.list"` (`GET /workers`), `"workers.reset"`
(`POST /workers/{index}/reset`) and `"workers.restart"` (`POST /workers/restart`). **The list is a
grant, not a switch:**

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["workers.list"]     # read the pool, and nothing that mutates it
```

A deployment that wants to *see* a pool should not have to arm a `POST` to do it, so
`workers.list` alone publishes the list and answers `404` to a reset. Naming others adds them. An
empty `allow` is refused: a key that grants nothing is a line an operator wrote expecting an
endpoint.

`allow` is a key on `[status]` rather than a `[status.workers]` sub-table, because the grant is the
only setting the worker routes have — a table whose whole content is its own `allow` is a level that
says nothing. **One consequence of any key on `[status]`: it has to be written above the first
`[status.*]` header**, or TOML puts it inside that table and the file is refused for an unknown
field. Sibling tables — `[status.health]`, `[status.metrics]` — have no such ordering rule.

**`workers.restart` is the rolling deploy and is not an alias for `workers.reset`.** A reset names
one worker and either replaces it or is refused with `409`; a restart sweeps every slot and replaces
the ones that are not serving a request, answering `200` when the sweep finished and `202` when it
left a busy slot for the next pass. A deploy pipeline wants the sweep and has no business picking a
worker off by index, which is why granting one does not grant the other. See
[Operations](11-OPERATIONS.md#rolling-application-code).

These are the same names a backend's `services` list uses, so one vocabulary describes both
surfaces: `services = ["workers.list"]` gives an application the call and `[status] allow` gives an
operator the route.

**None of these routes authenticates.** What protects them is that they do not exist until the file
grants them, and until then `/workers/{i}/reset` answers `405` — not `403`, because an endpoint that
exists and refuses is an endpoint an attacker can enumerate. Volucer refuses `workers.reset` and
`workers.restart` when `listen` is a wildcard address; `workers.list` alone is legal on any address,
because a list of workers is a fact about the process rather than a lever on it. Bind `[status]` to
loopback or a private interface and expose it only to your orchestrator.

`allow` can be changed in either direction with `SIGHUP`. Removing a method makes its route a `404`
on the next request without restarting the server. Adding a mutation during a reload is subject to
the same wildcard-address refusal as at startup. `[status] listen` cannot be reloaded because its
socket is already bound.

`volucer health` reads the address from `listen`, so you do not need to specify the port again. In a
container, a wildcard listener is common; the health command probes it through loopback. See
[Health checks](11-OPERATIONS.md#health-checks).

## `[telemetry]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `endpoint` | string | **required** | The collector. `/v1/traces` is appended. |
| `service_name` | string | `"volucer"` | The `service.name` resource attribute. |
| `headers` | table | empty | Extra headers, e.g. for a hosted collector. |
| `timeout_ms` | integer | `10000` | Per export request. |
| `batch_size` | integer | `512` | Spans per batch. |
| `interval_ms` | integer | `5000` | How long a partly-filled batch waits. |
| `sample` | string | `"parent_based"` | Which traces are exported: `"parent_based"`, `"always"` or `"ratio"`. See [Sampling](06-OBSERVABILITY.md#sampling). |
| `sample_ratio` | number | absent | The fraction for `sample = "ratio"`, from `2^-56` to `1`. Refused for the other two modes. |

What a backend receives is **not** configured here. `[server].trace_context` decides that,
because it is a fact about the request path rather than about where spans go — see
[Observability](06-OBSERVABILITY.md#trace-context).

`sample` decides what *leaves the process*, which is a different question: a deployment may
propagate a trace to its backend and still decline to export its own span. See
[Sampling](06-OBSERVABILITY.md#sampling).

## `[rpc]`

The call plane for applications that are not workers: a socket a FastCGI or HTTP backend's
application connects to, to reach the `services` its backend names. Absent means no
listener.

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | string | **required** | `unix:/run/volucer/rpc.sock` or `127.0.0.1:6001`. A wildcard address is refused. |
| `max_connections` | integer | absent | Refuse a connection beyond this many. `0` is refused. |
| `idle_timeout_seconds` | integer | `300` | Close a connection this long after its last call. `0` is refused. |
| `call_timeout_seconds` | integer | `10` | A per-call deadline. `0` is refused. |

Unlike `[status]`, this table alone is not enough: at least one backend must
also grant something in its `services`, or the listener would refuse every call. Volucer
refuses either half alone, and names the key the file is missing.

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

The address and a per-backend token reach the application as the CGI parameters
`VOLUCER_RPC` and `VOLUCER_RPC_TOKEN`, and an `upstream` origin receives the same two
values as the headers `X-Volucer-Rpc` and `X-Volucer-Rpc-Token`. A backend that grants
nothing is given neither. See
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
`read_timeout_ms` (default `5000`).

## `[jobs]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `consume` | array of strings | empty | The pipelines this server consumes from. |
| `pipelines` | table of tables | empty | The named pipelines. |
| `pool` | table | absent | The consumer pool. Required when `consume` is not empty. |

Each `[jobs.pipelines.<name>]` uses the same `driver` options as `[kv.<name>]`:
`"memory"` or `"redis"`. Redis pipelines also accept `url`, `pool_size`, and
`read_timeout_ms`.

`[jobs.pool]`:

| Key | Type | Default | What it does |
|---|---|---|---|
| `command` | string | **required** | The command that starts a consumer. |
| `workers` | integer | `0` | How many consumers. `0` means one per logical CPU. |
| `max_jobs` | integer | absent | How many jobs one consumer takes before exiting. |
| `job_lease_seconds` | integer | `300` | How long a reserved job is held before it returns to the queue. |
| `prefetch` | integer | `1` | How many jobs a consumer reserves in advance. |
| `memory_limit_mb` | integer | absent | Recycle a consumer above this RSS. |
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
max_body_bytes = 33554432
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
interval_ms = 1000
key = "ip"
burst = 20

[backends.app]
kind = "worker"
command = "php worker.php"
workers = 8
memory_limit_mb = 256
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
