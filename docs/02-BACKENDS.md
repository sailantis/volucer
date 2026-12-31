# Backends

Backends connect Volucer to the application that handles a request. Choose the backend
that matches how your application runs: as a persistent Volucer worker, a FastCGI service,
an HTTP server, or an interpreter loaded into this process. PHP, Python, Ruby, and other
runtimes can all be served through the appropriate backend.

## The seven kinds

Set `kind` in `[backends.<name>]` to choose one of seven backend types:

| `kind` | What it is | State between requests | Platforms |
|---|---|---|---|
| `worker` | A persistent process volucer starts and supervises, speaking volucer's protocol | The application keeps it, and clears its own request scope | all |
| `attach` | The same, but the processes were started by somebody else | The same | all, over TCP on Windows — see [below](#the-relay) |
| `external` | An already-running FastCGI server (`php-fpm`, or anything else) | Reset by the backend, per request | Linux, macOS |
| `spawn_cgi` | FastCGI processes volucer starts — `php-cgi`, or any command | Reset by the backend, per request | all — **required on Windows** |
| `upstream` | An HTTP origin: Node, Go, Python, Ruby | The origin's own business | all |
| `embedded_language` | An interpreter loaded into the Volucer process itself, through a native module | Reset by the interpreter, per request | all |
| `embedded_prefork` | An NTS interpreter forked into worker processes that each run the front-end themselves | Reset by the interpreter, per request | Unix |

## Choosing one

Start by asking whether your application can reset its request state between requests.

If it can, use `worker`. The application starts once and remains resident, avoiding a
framework boot for every request.

If it cannot, use `external` on Linux or macOS, or `spawn_cgi` on any supported platform.
These backends preserve the per-request reset behavior provided by `php-fpm`; your
application does not need to change.

FastCGI is a protocol, not a PHP-specific feature. Both FastCGI backends can also serve
WSGI, Rack, Go, or other applications that speak FastCGI. Request-state reset is provided
by the application server: PHP's SAPI for `php-cgi` and `php-fpm`, or the relevant
framework for a `spawn_cgi` `command`.

If your application already serves HTTP, use `upstream` to relay requests to it.

If per-request reset is all you need and the transport itself is the cost, `embedded_language`
removes the socket, the pipe and the frame. **Measured, that made no difference: the transport was
not the cost.** On a dedicated host with a separate load generator it answered 37,239 rps against
39,268 for the same origin behind one hop; `attach` lands in the same band, and a static file through
the same front-end runs at ~200k. See [`embedded_language`](#embedded_language).

Backends can be combined in one Volucer instance. Routes select the backend for each
request; for example, the default can use a persistent worker while `/legacy` uses
`php-fpm`:

```toml
[server]
default_backend = "app"

[backends.app]
kind = "worker"
command = "php worker.php"

[backends.fpm]
kind = "external"
socket = "unix:/run/php/php8.3-fpm.sock"

[[server.routes]]
path_prefix = "/legacy"
backend = "fpm"
```

## `worker`

A persistent process that starts your application once and serves multiple requests.

```toml
[backends.app]
kind = "worker"
command = "php worker.php"
workers = 8
```

`command` is split into arguments without invoking a shell. Double quotes group
arguments. A backslash is preserved unless it escapes a quote or another backslash, so
Windows paths do not need doubled backslashes.

Volucer starts each worker, completes the protocol handshake, and keeps it running.
Worker `stderr` is drained on a separate thread so verbose output cannot fill a pipe and
block the process.

Each worker handles one request at a time. The pool can therefore serve up to
`workers` requests concurrently; additional requests wait in the queue. `workers = 0`
starts one worker per logical CPU.

### Uploads and form bodies

A `worker` receives the request body in the `REQUEST` frame's declared length followed by
`BODY` frames, and the PHP SDK parses `application/x-www-form-urlencoded` and
`multipart/form-data` itself — incrementally, spooling each file part to disk as its bytes
arrive. So `$_POST` and `$_FILES` are populated the way a `php-cgi` deployment populates
them, and peak memory is the size of the largest text field rather than the size of the
upload.

**One thing is impossible in this mode, and it is a PHP engine boundary rather than a
missing feature.** `is_uploaded_file()` and `move_uploaded_file()` consult a hash the PHP
SAPI fills while it parses multipart; a worker is not a SAPI, so both return `false` for a
file the worker wrote. FrankenPHP gets real `$_FILES` only because it *is* a SAPI —
RoadRunner has the same limitation. Everything that operates on the temp file's path works,
and the SDK's `Volucer\Uploads::move()` is the equivalent of `move_uploaded_file()` that
behaves the same in both modes. See the PHP SDK's README for the full table.

A `spawn_cgi`, `php-fpm` or `upstream` backend has no such difference: PHP parses the body
inside the request, so `is_uploaded_file()` is true there.

#### A large upload does not cost a large amount of memory

The body is **streamed to the worker** rather than buffered, when the worker says it can read one
whose length it was not told. The SDK advertises `stream_request_body` in its handshake, the server
sends frames as the client produces them, and the only bound on the request is
`server.max_body` — which is a limit on what this server will accept, not a buffer it
allocates. A body that exceeds it is refused with `413` while it is still arriving.

Measured against the built binary with a 256 MiB `Transfer-Encoding: chunked` upload:

| Worker | Server peak growth |
|---|---|
| advertises `stream_request_body` (streamed) | **2.6 MiB** |
| does not (buffered, as before) | **513 MiB** |

The buffered column is not a defect to fix — it is what an SDK that predates the field gets, and it
is byte-for-byte the behaviour every other backend has. What the streamed column buys is that a
deployment no longer has to set `max_body` to the size of its machine to accept a large
upload.

Two consequences worth knowing:

- **A streamed request is never retried.** A buffered body can be sent to a second worker because
  the pool still holds it; a streamed one has been consumed from the client's socket frame by frame.
  A worker that dies mid-upload is replaced and the client gets a `502`, which is the honest answer.
- **A slow upload is not a slow worker.** `request_timeout` starts when the body is complete, not
  when it starts arriving, so a 256 MiB upload over a phone link is not a `504` at the
  thirty-second mark. The client's own connection is what bounds the upload.

A CGI backend cannot be streamed to: `php-cgi` reads `CONTENT_LENGTH` from its environment before
it touches `STDIN`. Those backends keep the buffered path, unchanged.

### A worker whose read has a deadline

A worker reads its channel with whatever timeout its runtime gave it — PHP's
`default_socket_timeout` is **60 seconds** and is captured when the stream is created — and a
deadline that lands on an *idle* connection is indistinguishable from the peer closing it. A worker
that reads it as a close ends itself, so a pool left quiet for longer than that deadline loses
**every slot at once**, on the first request after the gap.

`idle_ping` makes Volucer ping an idle slot inside that window, and it is **off by default**
because it is only correct for a worker that answers a `PING`. A worker that does not understand one
does not ignore it — skipping an unknown frame would misalign its reader, so the correct behaviour is
to exit — so the capability is advertised by the worker (`answers_ping` in its `HELLO_ACK`) rather
than probed. `idle_ping` therefore does nothing until a worker has claimed it, and a `PONG` that
does not arrive switches the keepalive off for the whole pool and says so once, rather than replacing
a worker on every idle period.

The better fix is in the SDK — a worker should ask whether an empty read was a timeout
(`feof()` answers it for free) — and the PHP SDK now does. This key is the defence for a worker that
has not taken that fix, which is the case a third-party runtime presents.

### Recycling

A worker is replaced when any of the following occurs:

- it reaches `max_requests`
- the peak RSS it reports exceeds `memory_limit`
- it asks to be replaced, by answering with `keep_alive = false`
- it crashes, or a request times out

If `max_requests` is omitted, the worker is not recycled based on request count.
Replacement happens in place, so the pool keeps its configured size.

Each wait has a deadline; Volucer enforces it by terminating the worker. Failed worker
requests are not retried. A failure can occur after the application has already processed
the request, so retrying could run the same operation twice.

### Transports

```toml
[backends.app]
kind = "worker"
command = "php worker.php"
transport = "socket"              # the default on Windows
socket = "unix:/run/volucer/worker"   # a PREFIX: worker i listens on ...worker.<i>.sock
```

By default, the protocol uses the worker's `stdin` and `stdout`. This portable transport
needs no port for each worker and avoids exhausting sockets.

`transport = "socket"` sends the same protocol frames over a socket. This option addresses
a measured Windows performance difference: PHP takes about 8 ms to return from a
blocking pipe read, compared with about 0.09 ms for a socket read. Rust takes about
0.010 ms to read the same pipe, indicating that the difference is in PHP's Windows
stream layer. Because the protocol reads once per request, this can affect overall
performance; one route measured a 21× difference.

The default is a socket on Windows and a pipe on other platforms. Volucer selects the
transport that performed better in testing for each platform and logs the choice at
startup. Both transports use the same protocol, so a mismatched choice can still serve
requests, but more slowly.

`socket` is a prefix and must begin with `unix:`. Each worker uses
`<prefix>.<slot>.sock`, allowing Volucer to manage and address each slot independently.
A bare path is interpreted as relative; copying an `external` backend's socket value
without its `unix:` prefix would create a relative path instead of reporting an error.

Volucer rejects `socket` when `transport = "pipe"` and rejects `host:port` values for
this setting. These values would otherwise appear to be accepted without affecting the
worker transport.

### Checksums

`checksum = "optional"` allows the protocol to omit per-frame CRC-32C checks. The default
is `"required"`, preserving the behavior used by every release.

With `"optional"`, Volucer advertises the option in `HELLO` and disables frame checksums
only if the worker agrees in `HELLO_ACK`. Older SDKs omit this field, which is treated
as a refusal, so checksums remain enabled. The handshake is always checksummed in both
directions.

The potential saving is roughly the cost of one page-sized `memcpy` per frame and may be
negligible for requests dominated by application work. Treat this as an option to measure,
not a guaranteed optimization.

## `attach`

`attach` uses the same protocol as `worker`, but connects to processes started by another
supervisor.

```toml
[backends.app]
kind = "attach"
relay = "unix:/run/app/workers.sock"
workers = 16
```

A supervisor starts the application, forks its children, and listens on the relay.
Volucer connects to the relay; it does not start these processes.

### Why it exists

The `worker` backend starts each worker with `exec`. Each process therefore has its own
OPcache segment and performs its own framework boot. With `fork()`, children can share
both; for PHP, forking is the way to share an existing OPcache segment because an
`exec`ed process cannot attach to one.

The fork must happen in a PHP process. PHP cannot pass the listening file descriptor to
another process because `ext/sockets` does not support `SCM_RIGHTS`. As a result, the
process that forks the workers must also own the listening socket.

In this setup, a PHP-side supervisor forks the workers and listens on the relay; Volucer
dials that relay.

### The relay

`relay` is the address Volucer connects to. If omitted, Volucer reads
`VOLUCER_RELAY_SOCKET` from its environment. The supervisor and Volucer can therefore
share the same setting without duplicating it in command-line arguments.

`relay` is a single path, not a list of addresses. Volucer connects to it `workers` times
and uses each connection as a pool slot.

**Two forms, and the platform decides which are usable.** `unix:/path` is the one to use
wherever unix sockets exist, and `host:port` is the one that works everywhere — including
Windows, where a `unix:` relay is refused at connect time because there is no
`AF_UNIX` to dial:

```
backend "app" could not connect to its relay "unix:/run/app/workers.sock": i/o error:
unix sockets are not available on this platform …
```

A named pipe is **not** accepted here. `relay` is parsed as a listener address, so
`\\.\pipe\name` — which `spawn_cgi` does accept, since `php-cgi -b` binds one — is a
configuration error for `attach`, and the worker protocol could not run over one anyway
(it needs the connection as a reader and a writer at once, and a pipe's `OVERLAPPED` state
cannot be duplicated).

Two consequences for a Windows deployment, and the second is the one that catches people:

- the master must listen on `127.0.0.1:<port>` rather than on a socket path, and
- `Volucer\Supervisor` cannot be the master there, because it needs `ext-pcntl`. A
  supervisor on Windows has to be written without `fork` — one child at a time, or threads
  — and its children inherit nothing from its boot, so the OPcache sharing that is the
  reason `attach` exists is not available. Use `kind = "worker"` there unless the
  application's own supervisor already exists for another reason.

If the relay is unavailable, startup fails immediately instead of starting a backend
that cannot accept requests:

```
backend "app" could not connect to its relay "unix:/run/app/workers.sock": …
```

The handshake, per-slot exchange, and recycling behavior are otherwise the same as for
`worker`.

### Deploying with a master hand-over

Workers inherit the master's loaded classes and OPcache state, so restarting a worker does
not load new code. Deploy by starting a successor master, moving the pool to it, and draining
the predecessor. Configure `command` to let volucer manage this process:

```toml
[backends.app]
kind    = "attach"
command = "php /srv/app/supervisor.php"
workers = 16
```

Workers report their master's `boot_id` in the handshake. Sweeps report `replaced` for
slots connected to the successor and `stale` for slots still on the previous master; restart
the master and sweep again for stale slots. Without `command`, the master remains externally
managed and sweeps report the pool as unmanaged. See
[Deploying an attached pool](14-DEPLOYING.md#deploying-an-attached-pool).

`Volucer\Supervisor` publishes the relay with an atomic rename, preserving existing
connections while new ones reach the successor. A master removes the relay on exit only if
it still owns the path, and drains when it detects that a successor has replaced it.

### Serving PHP from an embedded engine, one boot per child

`attach` does not care what the master is, only that it forks a child per accepted connection and
speaks the worker protocol. That means an **embedded PHP engine** can be the master, which is what
`volucer-php-plugin`'s host does in `--serve` mode:

```toml
[backends.app]
kind     = "attach"
workers  = 8
command  = "volucer-php-host --serve"
```

The host boots once, binds the relay, and `fork()`s a child per connection. Compared with
`php supervisor.php` the engine is the same one `embedded_language` uses, so the child keeps a real
SAPI — `is_uploaded_file()`, `$_FILES` and `Content-Type` charset handling all work, which worker mode
cannot offer. Compared with `embedded_language` the request leaves the process and comes back, which
costs the hop; what you get for it is **crash isolation** and **one boot shared by every child**.

#### Why Volucer does not fork itself instead

An obvious question, since the child could inherit the client's socket directly and skip the relay
entirely. The measurement (`volucer-php-plugin`'s `examples/hop_cost.rs`) is that the relay costs
**96 µs of latency per request** on a WSL2 VM, of which 33 µs is that VM's own unix-socket round trip
and 63 µs was framing above it — and that batching the four response frames into one `write` recovered
17% of throughput. So the hop is real, and cheaper framing is worth having.

It still does not justify forking Volucer, for three reasons that are about safety and one about size:

- **Volucer has no safe fork point.** A `volucer-php-host --serve` master is *verified* single-threaded
  at the moment it forks (`/proc/<pid>/task` reports one thread). Volucer at `accept` time is not: it
  holds a runtime with blocking-pool threads, one blocked thread per attached worker, observer and
  watcher threads, and possibly a pool lock. `fork()` there copies locks held by threads the child does
  not have, and nothing in the tree has `pthread_atfork` discipline. That failure mode does not show up
  in a test suite.
- **The child would inherit the whole server**, including `Arc`'d backends with live downstream sockets.
  A forked worker must own one engine and one socket, which means the fork belongs in a process whose
  only job is to serve a connection.
- **The hop is *not* cheap — but the pair this section used to quote was not the pair it described,
  and correcting that changes the conclusion rather than refining it.** It read:

  > this project's `worker` mode (the hop, over a pipe) answers **151,735 rps** against
  > `embedded_language` (no hop) at **155,468 rps — 2.4%**.

  Both figures are real measurements, and **neither is `embedded_language`**. In `394b7e6` 151,735
  was introduced as *ePHPm's* `worker` arm beside *this backend's* `worker` arm at 150,882 — the
  table there says so in as many words. In `b3f3556` 155,468 superseded 154,281 as *this backend's*
  `worker` arm after the lane queue became a lock-free ring. So the sentence compared ePHPm's
  `worker` mode against this project's `worker` **mode**, put a `worker` *backend* label on the
  first figure, and called the remainder the price of the hop. Two separate things were conflated:

  - **`mode = "worker"`** is an `embedded_language` memory model — one boot per lane, no transport.
  - **`kind = "worker"`** is a *backend* — a separate PHP process per slot, reached over a pipe or a
    socket. That is the hop.

  155,468 is the first and 151,735 is ePHPm's equivalent of the first. Neither involves a hop, so
  the "2.4%" is a comparison between two things that both stayed inside one process.

  Re-measured for this page, four arms on the rig, one client VM, medians of three rotated rounds,
  48 slots for the process arms and 8 lanes for `embedded_language`:

  | arm | rps @c=192 | rps @c=384 | p50 @c=384 | p99 @c=384 | total cores |
  |---|---:|---:|---:|---:|---:|
  | ePHPm direct — no front, no hop | 146,831 | 156,731 | 1.91 ms | 4.88 ms | 10.78 |
  | this backend, `kind = "worker"` (pipe) | 82,314 | 88,250 | 3.96 ms | 13.06 ms | 10.30 |
  | this backend, `kind = "attach"` (fork from CLI PHP) | 93,187 | 89,604 | 4.17 ms | 10.83 ms | 9.58 |
  | this backend, `attach` + `--serve --serve-mode per-request` | 54,126 | 54,147 | 6.98 ms | 19.49 ms | 10.61 |
  | this backend, `attach` + `--serve --serve-mode resident` | 91,532 | 90,793 | 4.04 ms | 10.49 ms | 9.54 |
  | this backend, `embedded_language` (no hop) | **157,550** | **159,721** | **1.53 ms** | **3.20 ms** | 9.11 |

  **The hop costs about half the throughput, not 2.4%.** The cleanest isolation of it is the same
  server with and without a transport — `kind = "worker"` against this same backend at
  `embedded_language` — which is **0.536 at `c=192` and 0.576 at `c=384`**. Divided by ePHPm direct
  instead the ratios are 0.563 and 0.566, so "about half" holds on either denominator. Both are close
  to flat across a doubling of concurrency, which is the signature of a fixed per-request cost rather
  than a capacity limit. `embedded_language` is *level with ePHPm* (1.050× / 0.983×), which is the
  claim this section was trying to make and could not support from two numbers that both stayed
  inside one process.

  That the `worker` arm is capped by its transport and not by the application was checked by
  measuring a null entrypoint — no boot, no dispatch, a constant answer — which gave 50,661 rps
  against 47,525 for the real one. **The application is ~6% of that arm's cost; the frame round trip
  is the rest.**

  `attach` lands within 1.5% of `worker` at `c=384` (89,604 against 88,250), which is worth stating
  plainly rather than reading as a win for either: the two differ in boot model *and* in the fact
  that an `attach` child inherits a booted engine and an OPcache segment. **Neither closes the gap to
  `embedded_language`, and that gap is a *per-request* transport cost** — a distinction that only
  became visible once somebody else's server was measured; see
  [the Swoole control](#the-hop-is-per-request-not-per-process-a-control-measured-on-swooles-server)
  below.

#### The closest existing experiment to forking Volucer: `--serve`, and what it actually costs

`--serve` is the design this section keeps being compared with, so it was measured as its own arm:
`kind = "attach"` with the master changed from a plain CLI PHP supervisor to `volucer-php-host
--serve`, which boots an **embedded NTS engine** and forks a child per accepted connection.

**The first measurement of it was 40% below the CLI supervisor it was meant to improve, and the
cause turned out to be where the fork was taken relative to the application boot.** That is the most
useful thing this section produced, so both halves are recorded.

`--serve` has two modes, and they sit on opposite sides of PHP's request lifecycle:

| mode | what a child does | rps @c=384 |
|---|---|---:|
| `per-request` | `php_request_startup()` → script → `php_request_shutdown()` for every HTTP request | 54,147 |
| `resident` | one PHP request per child; the entrypoint loops on `\Volucer\Worker\take_request()` | **90,793** |

For reference in the same cell: `attach` with the CLI supervisor is **89,604** and the embedded
engine's per-request transport ceiling — a null script, no boot, no dispatch — is **90,140**.

So **resident `--serve` is within 1.3% of `attach`**, and it is the smallest process arm as well
(82 MB summed PSS against `attach`'s 111 MB), because its master carries only the embed engine while
its children are COW forks that share the application pages they booted.

**The engine was never the problem.** The two arms speak the same worker protocol to the same front
end, and the null-script ceiling above is within 2.2% of `attach`, so the transport and the engine's
own dispatch cost — 2.41 µs NTS against 2.37 µs ZTS, measured earlier — are not visible in a rate.
What the per-request mode paid was `php_request_startup()`/`_shutdown()` per request, which re-runs
the whole bootstrap — autoload, framework kernel, container — 100,000 times instead of 48.

**The generalisable lesson is the one this section is about.** Prefork's entire value is that the
fork happens *after* the application boot: `attach`'s master boots the application and then forks, so
children inherit a built container, and that is why it is fast. `--serve` inherited the interpreter
and the OPcache segment but not an application boot, because the master that forked had never run
the application script. `resident` fixes it from the other direction — the child boots once, inside
one long-lived request, and loops — and lands in the same place, which is a second, independent
demonstration that the boot placement, not the language or the engine, is what decides this.

**A design that forked Volucer itself would inherit nothing either.** A child forked at `accept`
would have to boot PHP's userland state from scratch, exactly as per-request `--serve` does, unless
the fork were taken *after* an application boot inside Volucer — which is a different and much larger
change than taking the fork at `accept`. That is the strongest argument in this document against the
fork, and it is now measured rather than predicted: the same code, with only the boot placement
changed, moves 68%.

The conclusion this section draws does not change. Forking Volucer would remove the hop, and the hop
is worth about 40% of direct — but the hop is not why `--serve` exists, isolation and a real SAPI are.
What the measurement refutes is the *motive* once offered for `--serve` ("throughput is nearly free"),
not the design: `--serve` is chosen for crash isolation and one shared boot, and a deployment that
cannot afford 40% should be using `embedded_language` rather than either process model. That ordering
— `embedded_language` for speed, `attach` for isolation, `worker` for neither — is unchanged, and is
now measured rather than inferred from two numbers that had no transport in them.

#### What `attach` costs in memory, which is what it is actually for

Every row above was also weighed, because the throughput ordering and the memory ordering are
opposite and only one of them is usually the deciding factor. Summed **PSS** — proportional, so a
page shared between forked children is divided among its sharers rather than counted once per child —
at `c=384`:

| arm | rps | PSS |
|---|---:|---:|
| ePHPm direct | 156,731 | 168 MB |
| `kind = "worker"` (48 PHP processes) | 88,250 | 934 MB |
| `kind = "attach"` (CLI master, 48 forks) | 89,604 | 111 MB |
| `attach` + `--serve --serve-mode per-request` | 54,147 | 81 MB |
| `attach` + `--serve --serve-mode resident` | 90,793 | **82 MB** |
| `embedded_language` (8 lanes, one process) | 159,721 | 66 MB |

`attach` uses **8.4× less memory than `worker`** for comparable throughput: a `worker` slot is a whole
PHP process carrying its own OPcache segment (19 MB each), while an `attach` child is a fork of one
booted heap. Against `embedded_language` it is 1.7× more — 45 MB — which is what crash isolation and a
real SAPI cost when the alternative is loading the interpreter into the server. **`--serve --serve-mode
resident` is the smallest process arm** (82 MB against `attach`'s 111 MB) *and* the same rate, because
its master carries only the embed engine and its children are COW forks that share the application
pages they booted — a shape the CLI supervisor cannot offer, since it must hold the booted application
in the master for its children to inherit it.

RSS would have said the opposite for both forking arms, which is why it is not used here: summing
resident pages over a tree of forks counts the interpreter and the OPcache segment once per child.

#### The hop is per *request*, not per *process*: a control measured on Swoole's server

Every arm above is this project's code, which means this section can show that *these* multi-process
designs are slower but cannot separate "multi-process is slow" from "volucer's transport is slow".
Swoole separates them, because it is a warm multi-process PHP server written by somebody else and
packaged as an extension — `apt install php8.5-swoole`, no PHP build.

Measured as three further arms in the same run, same application, same 59-byte body, same host and
client, `c=384`:

| arm | what the process model is | rps | vs ePHPm | cores | µs/req | PSS |
|---|---|---:|---:|---:|---:|---:|
| `embedded_language` (this backend) | interpreter inside the server | 157,271 | 1.013 | 9.09 | 57.8 | 64 MB |
| Swoole `SWOOLE_PROCESS` | reactors `accept()`, **fd handed to a worker once per connection** | 158,932 | **1.024** | 8.04 | 50.6 | 78 MB |
| ePHPm direct | no front, no hop | 155,236 | 1.000 | 10.78 | 69.4 | 169 MB |
| Swoole `SWOOLE_BASE` | each worker `accept()`s and serves in-process | 151,140 | 0.974 | **4.92** | **32.6** | 78 MB |
| Swoole `BASE` **behind volucer** | `kind = "upstream"` — one volucer hop per request | 110,001 | 0.709 | 9.27 | 84.3 | 122 MB |
| `kind = "attach"` (this backend) | CLI supervisor forks, one transport round trip per request | 90,983 | 0.586 | 9.56 | 105.1 | 108 MB |
| `kind = "worker"` (this backend) | one PHP process per slot, pipe round trip per request | 87,949 | 0.567 | 10.32 | 117.3 | 1,040 MB |

Three things follow, and the second one cost this document a claim.

**A warm multi-process server reaches `embedded_language` without an in-process interpreter.** 48
ordinary forked PHP processes, `apt`-installed extension, 151k. So "the interpreter must live inside
the server process" was never the reason `embedded_language` is fast, and a deployment that wants
process isolation is not forced to accept half the throughput — provided it does not pay a
per-request transport.

**`SWOOLE_PROCESS` is not a per-request hop, and predicting that it would be was wrong.** Before
measuring, the expectation recorded here was 90–110k, on the reasoning that `PROCESS` routes requests
through the master like `worker` does. It measured 142–159k, level with `BASE`. The mechanism was then
established rather than assumed: with a diagnostic entrypoint reporting `getmypid()`, **20 requests on
one kept-alive connection were answered 20 times by the same worker**, in both modes. The master
passes the connection's **file descriptor** to a worker once (`SCM_RIGHTS`) and the worker then serves
that connection directly.

So the variable is not "multi-process". It is **how many times a request crosses a process boundary**:

| shape | boundary crossings per request |
|---|---|
| `embedded_language` | 0 |
| Swoole `BASE` | 0 |
| Swoole `PROCESS` | ~0 (one `SCM_RIGHTS` per *connection*; keep-alive makes that ~1 per 48 requests at 48 slots) |
| `attach`, `worker`, `serve`, `serve-resident` | **1, on the measured path, for every request** |

**The handover is not free, it is just not per-request.** `PROCESS` spends 7.7–8.1 cores where `BASE`
spends 4.7–5.1 for the same rate — about 60% more CPU — because reactor threads and the handover are
real work. `BASE` at 32.6 µs/req is the cheapest arm measured here, below `embedded_language`'s 57.8
and less than half of ePHPm's 69.4. Its rate is capped by the front end's own overhead; its CPU is not.

**And volucer's hop is more expensive than that handover.** `swoole-upstream` pays volucer's
per-request hop on a `BASE` origin: 110k, 0.709 of direct, against the origin's own 151k. That is the
same origin, the same application, the same bytes — and a 27% cut for being proxied. `attach` pays
105.1 µs/req and `worker` 117.3, both far above `PROCESS`'s 50.6. **That is the actionable finding: a
`worker` slot is not a cheap way to get isolation from this project — it is the most expensive
per-request path measured on this rig, in CPU and in memory (1,040 MB, 8.4× `attach`).** A design that
wanted both isolation and throughput would have to hand over a descriptor rather than relay a request,
which is what Swoole does and what `attach` cannot (a PHP process cannot send a descriptor to another
one — `ext/sockets` has no `SCM_RIGHTS`) and what `worker` does not.

What this does **not** say: Swoole is not a candidate backend. A Swoole server owns its listening
socket, so the volucer shape is `kind = "upstream"` — the `swoole-upstream` row — and that pays the hop
like any other origin. The standalone rows are controls. Coroutines were disabled
(`enable_coroutine => false`) so each worker answers one request at a time, matching `worker` and
`attach`; with them on, this table would be measuring a different concurrency model. Full method,
`meta.txt` and the raw TSV are in `volucer-competition/benchmarks/languages/hop/RESULTS-swoole.md`.

**Coroutines were also measured, and they are unsafe for an application of this shape rather than
merely slower.** The benchmark has nothing to yield on, so toggling `SWOOLE_COROUTINE` changes the rate
only as much as the worker count disagrees with the concurrency (161,214 against 145,957 at 48 workers,
`c=384`) — but the real finding is correctness. `AppContext::instance()` is a process-scoped singleton,
`dispatch()` writes the current request into it and `cleanup()` unsets that entry and calls
`resetState()` on every request-scoped service. With one request per worker those cannot interleave; a
coroutine only switches at a yield point, so `GET /text` — no I/O — is safe by accident. Add one
blocking call inside dispatch and requests read each other's container entries: measured at **0 correct
out of 25 returned with a 2 ms yield, the rest fatal**, against 400/400 correct with no yield. That is
the general form of the constraint this document's backend choice sits inside — **a warm container is
process-scoped state, and process-scoped state is only safe while nothing yields inside a request** —
and it is why "runs on a persistent server" and "is safe on a coroutine runtime" are different claims.

#### Socket or pipe for `worker`: the preference this repository recorded does not reproduce

The `worker` backend runs its slot over stdin/stdout (`pipe`) or over a unix socket of the slot's own.
`volucer-competition/scripts/arms.sh` records the socket winning — **45.6 µs of front-end CPU against
a pipe's 56.4 µs**, with `attach`, the awaited reference, at 45.1 µs — and the reasoning is sound: a
pipe has no descriptor a runtime can register, so a pipe slot parks an *exchange thread* on it while a
socket slot is awaited. That measurement was taken at 96 workers on that host.

Re-measured here at 48 workers, `c=384`, two interleaved pairs per transport, the ordering reverses:

| transport | rps | front-end cores | p50 |
|---|---:|---:|---:|
| `pipe` | 82,160 / 82,128 | 5.51 / 5.52 | 4.26 / 4.28 ms |
| `socket` | 75,221 / 75,835 | 4.49 / 4.47 | 4.94 / 4.88 ms |

**The socket does exactly what it promises — about one core less of front-end CPU — and still loses
9% here**, because on this host the exchange thread it saves costs less than the syscall it replaces.
So "prefer the socket" is a statement about a worker count and a host, not a rule: at 96 slots the
thread is a liability, at 48 it is cheaper than the alternative. The honest form of the advice is
**measure both at your own slot count**, which is why the harness parameterises it and prints the
transport beside every number rather than defaulting silently in either direction.

If the hop must go, the answer already exists and is `embedded_language`, which removes it by loading
the interpreter into this process — the `mod_php` trade. `--serve` is the answer for process isolation
*with* a real SAPI. Forking Volucer would take the module's unsafety and add fork's, while keeping the
hop's cost in memory.


Two configuration details that are not optional:

- **`command` carries no `--listen`.** Volucer exports the relay as `VOLUCER_RELAY_SOCKET` and the
  host reads it, so the path is written once, in `backends.app.relay`.
- **Do not pass `--workers`.** The number of children is how many connections the supervisor dials,
  which is `workers` above. The host accepts the flag and prints a note saying so, rather than
  silently disagreeing with the configuration.

Measured, so it can be stated rather than hoped for: a child inherits an enabled OPcache and its
contents, one child serves one connection, `PING` is answered so an idle slot is not retired, and the
forked child's parent is the master. **Memory** is the reason to choose it — Volucer's own figures for
this shape report 89% less resident memory for the same worker count, and re-measured independently
here it is **8.4× less summed PSS than `worker`** (111 MB against 934 MB at 48 slots), because a
`worker` slot carries a whole PHP process and its own OPcache segment while an `attach` child is a
fork of one booted heap. **Throughput is not**: NTS and ZTS measured 2.41 µs against 2.37 µs per
dispatch, so the mode must never be sold on speed.

One thing that is easy to assume and is **not** true of this mode: **a child does not inherit the
master's application objects** unless the master happened to build them. It inherits the process — the
interpreter, the loaded classes, the OPcache segment — and that is why `supervisor.php` boots the
application *before* `Supervisor::serve()`: the boot has to precede the fork to be shared. The
`--serve` host is where that distinction became measurable. Its per-request mode forks from a master
that never ran the application script and answers **54,147 rps**; its `resident` mode boots once
inside each child and answers **90,793**, level with this section's 89,604. Same engine, same
transport, same fork-per-connection shape — the boot placement is the whole difference. See "Why
Volucer does not fork itself instead".

Two things to know before deploying it:

- **Unix only.** There is no `fork()` on Windows, so use `volucer-php-host --listen` per slot there
  (the language-protocol host, one process per worker) or `worker`. That profile is `worker`'s memory
  with a real SAPI.
- **A PHP that loads `grpc` needs `GRPC_ENABLE_FORK_SUPPORT=1` here too**, for the reason the next
  section gives. The host forks after the engine has started, so the module's threads exist.

### A PHP that loads `grpc` must be started with `GRPC_ENABLE_FORK_SUPPORT=1`

This requirement applies to the supervisor process. If it is missed, the pool can stall
after workers are recycled.

When the `grpc` module initializes, it starts executor, resolver, and timer threads. If
the supervisor forks after initialization, the child inherits their locks and can
deadlock during module shutdown on `exit()`. The child does not exit, so `SIGCHLD` is not
delivered and the supervisor cannot reap it. A supervisor with a child limit may
eventually stop accepting workers. In Volucer, this can appear as a slot that stops
responding after several recycles.

In testing, CLI PHP with `grpc` loaded produced nine stuck children after eight recycles;
setting the environment variable prevented the issue. It must be set in the environment
before PHP starts. Using `-d grpc.enable_fork_support=1` or calling `putenv()` from PHP
is too late: the module starts its threads before the script runs.

```ini
# worker.service, or your container's environment
Environment=GRPC_ENABLE_FORK_SUPPORT=1
```

`Volucer\Supervisor::serve()` warns if it detects this configuration, but the warning
does not resolve the issue because the threads exist before PHP code runs.

## `external`

`external` connects to an existing FastCGI server.

```toml
[backends.fpm]
kind = "external"
socket = "unix:/run/php/php8.3-fpm.sock"
```

Use this backend to connect Volucer to an existing `php-fpm` service. PHP's SAPI
continues to reset request state for each request.

This backend is not PHP-specific. It connects over a socket using FastCGI, so it can also
connect to a Gunicorn server with a FastCGI adapter, a FastCGI-speaking `uwsgi`, or a Rack
server behind `flup`. The relevant settings are `socket` and `max_connections`.

Volucer does not manage this server's process pool, so there is no `workers` setting.
Configure pool size on the server side, for example with `pm.max_children` or
`PHP_FCGI_CHILDREN`. Each FastCGI connection handles one request, so concurrency is
limited by the remote pool.

`max_connections` limits how many connections Volucer keeps open to the pool. If omitted,
Volucer opens connections as needed.

`request_timeout` (default `30000`) is the deadline for one request. **This backend needs
it more than the kinds Volucer starts itself, not less.** A `worker` or `spawn_cgi` slot that
stops answering is eventually killed by the pool that owns it; a `php-fpm` child is not
Volucer's to kill, so the deadline is the only thing that ends a request the far side
accepted and never answered — otherwise it holds its connection and its `max_connections`
place for the life of the server. `0` is refused rather than read as "no limit".

`php-fpm` manages worker recycling itself. Its `pm.max_requests` setting serves the same
purpose as `max_requests` on other backends.

### Rolling one: reload, cut over, or unmanaged

The same ladder an `upstream` takes, one rung shorter — because Volucer starts neither server:

| The file says | A roll… |
|---|---|
| `reload` is named | runs it. `php-fpm`'s own hand-over (`SIGUSR2`, or `systemctl reload`) keeps the old master until its children finish, so this is the only rung that both ships new code and loses nothing |
| two sides, no `reload` | **cuts over** — and that is *all* it can do. The successor serves whatever systemd started, so the log says so rather than claiming a deploy |
| one side, no `reload` | reports *unmanaged*, with the sentence saying why |

```toml
# One pool that hands over in place. No pair, one socket, nothing extra running.
[backends.fpm]
kind   = "external"
socket = "unix:/run/php/php8.3-fpm.sock"
reload = "systemctl reload php8.3-fpm"
```

**There is no `{pid}` here.** An `upstream` side can name the process id because Volucer started it;
a FastCGI server is somebody else's, so `{pid}` is refused by name rather than run with a literal
brace. Write the service-level command instead — `systemctl reload php8.3-fpm`, or
`kill -USR2 /run/php/php8.3-fpm.pid`.

### A blue/green pair

Two pools on two sockets, for the one deploy a reload cannot do: **a PHP major-version upgrade**,
because reloading a unit hands over to a new master of the *same binary*.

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

**A pair also buys rollback**, which a reload cannot: once `systemctl reload` has replaced the
generation that worked, there is nothing to go back to. Both sides of a pair keep running, so
`volucer external switch` is one request away from the previous one.

**The flip stops nothing.** Unlike an `upstream` pair, whose retired side is a process Volucer kills,
both fpm pools here belong to systemd. A request already in one finishes there, and a streamed body
is not truncated — so this pair is lossless by construction rather than by a drain that happens to
be fast.

**A pair cannot deploy.** Volucer starts neither server, so a roll's cut-over moves traffic onto
whatever the other pool is already running. Give each side a `reload`, or restart the side with
systemd before the cut-over — see
[Deploying](14-DEPLOYING.md#deploying-an-external-pair).

| Key, per side | Type | Default | What it does |
|---|---|---|---|
| `socket` | string | **required** | This side's address. The two must differ: a pair on one socket is a cut-over from an address to itself, and is refused. |
| `reload` | string | absent | A command that makes *this* pool hand over in place. |

`max_connections` stays on the backend and is **one budget across both sides**, because it states
how many requests the application may be running at once — two pools each holding the number an
operator wrote would double it.

## `spawn_cgi`

`spawn_cgi` starts and supervises FastCGI processes.

Specify exactly one of `binary` or `command`. Use `binary` for `php-cgi`; use `command`
for another program that serves FastCGI.

```toml
[backends.cgi]
kind = "spawn_cgi"
binary = "C:/php-8.3.31/php-cgi.exe"
workers = 8
```

On Windows, `spawn_cgi` is the available backend for per-request reset because `php-fpm`
is not available there. `php-cgi -b` provides PHP SAPI request isolation, including
superglobals, POST bodies, multipart uploads, `$_FILES`, and `is_uploaded_file()`.
Volucer supplies the process management that `php-cgi -b` does not: starting, supervising,
health-checking, and recycling the processes.

The pool starts each process, assigns its address, checks its health, restarts it if it
exits, and recycles it according to `max_requests`.

On Unix, processes run in their own process group. On Windows, they are assigned to a job
object using `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. This ensures the processes are
terminated if Volucer exits.

### Any FastCGI server

```toml
[backends.py]
kind = "spawn_cgi"
command = "gunicorn myapp.wsgi --workers {concurrency} --bind {address}"
workers = 4
concurrency = 4        # substituted above: one slot is one address, and it serves four
working_dir = "/srv/app"
env = { APP_ENV = "production" }
```

`{address}` identifies the address on which a slot must listen. Volucer assigns one
address per slot so it can manage each process independently. It substitutes the slot's
address (for example, `127.0.0.1:19001` or `unix:/run/app/py.0.sock`) into command
arguments and also exports it as `VOLUCER_FCGI_ADDRESS`. A command must use one of these
mechanisms; otherwise, it would listen on a different address and requests would fail
after the startup timeout.

For a `command` slot, Volucer provides the same lifecycle management as for `php-cgi`:
starting, readiness checks by connecting, restarting on exit, recycling according to
`max_requests`, and termination as a process group. Standard output and error are
captured in the log, where application diagnostics can help explain request failures.

Use `concurrency` with `command` and `children` with `binary`; set only one. `children`
controls the `PHP_FCGI_CHILDREN` prefork count for `php-cgi`. For another FastCGI server,
`concurrency` tells Volucer how many requests a single slot can handle at once. Set it
below the server's actual capacity and throughput is unnecessarily limited. This value
is per slot, so the backend's maximum concurrency is `workers × concurrency`.

Volucer runs the command once per slot, supplying a different `{address}` each time.
Processes started by that command serve that slot's address. For example,
`--workers 4` corresponds to `concurrency = 4`; with `workers = 4`, Volucer starts four
Gunicorn instances, for sixteen worker processes total. Threaded servers multiply
concurrency further. `volucer check` reports the process total on its `processes:` line.

Use `{concurrency}` in the command to keep its worker count aligned with the pool setting.
Without it, changing `concurrency` but not the command can leave Volucer holding more
connections than the server can handle; excess requests then wait in the socket backlog.
The placeholder is replaced with the resolved value. For example, `concurrency = 0`
defaults to one, so the command receives `1`, not `0`. `volucer check` displays the
resulting command line.

`{workers}` is not a supported placeholder and is rejected. Each slot is started
independently with its own address, so a slot has no sibling count to pass to the program.
Other brace expressions are left unchanged; for example, `--define={a:1}` is preserved.

You can also write the worker count directly, such as `--workers 4` with
`concurrency = 4`. This works the same way but requires keeping the two values in sync.

The distinction between `binary` and `command` affects three other settings. These
differences come from `php-cgi`, not from the pool:

| | `binary` | `command` |
| --- | --- | --- |
| how the address is given | `-b <address>` | `{address}` and `VOLUCER_FCGI_ADDRESS` |
| concurrency inside a slot | `children` → `PHP_FCGI_CHILDREN` | `concurrency` |
| a unix socket on Windows | a named pipe | TCP only |

A `command` process that exits is reported once and is not retried on another address.
The retry behavior for `php-cgi` exists because it can exit after losing a bind race; that
assumption does not apply to arbitrary commands.

**Two settings are PHP-shaped by default, and a non-PHP deployment sets them explicitly.**
`front_controller` defaults to `index.php` and `script_extensions` to `php`, `php3`,
`phtml` — both server-level, and both meaningful only as a starting point:

```toml
[server]
front_controller = "app.py"        # your entry point (use --front-controller '' for only real files)
script_extensions = ["py"]
```

For a non-PHP application, set these server-level options to match its entry point and
script extensions. Otherwise, `volucer check` may warn that `index.php` is missing, and a
request for `/app.py` may be treated as `PATH_INFO` for the front controller rather than
as a script.

### Prefork

```toml
[backends.cgi]
kind = "spawn_cgi"
binary = "/usr/bin/php-cgi"
workers = 1        # one listening socket
children = 16      # 16 children behind that master, sharing its OPcache
```

Set `children > 0` to enable prefork. This uses about 4.5× the memory for the same
concurrency. Since `php-cgi` handles one request per connection, concurrent requests
from a slot require multiple processes. Forked children inherit the listening socket and
OPcache segment, so compiled scripts can be shared.

`children` counts child processes in addition to the `php-cgi` master. Thus,
`children = 16` starts 17 processes per slot, and the total is
`workers × (children + 1)`. A value of `children = 1` would start two processes while
still serving only one request at a time, so Volucer maps it to `0`, the default.

Volucer manages the slot as a unit: `max_requests` applies to the slot, and shutdown
terminates the entire process group rather than only the master process.

### Sockets

By default, a `spawn_cgi` pool connects to its processes over loopback TCP. The `socket`
setting selects a local socket instead: a Unix socket path on Linux and macOS, or a named
pipe on Windows, which is the mechanism `php-cgi -b` supports there.

The value is a prefix; Volucer appends each slot's index. For example,
`\\.\pipe\volucer-cgi` becomes `\\.\pipe\volucer-cgi.0` for slot 0.

For a `command` slot, Volucer provides the address in `unix:` form (for example,
`unix:/run/app/py.0.sock`) as both the `{address}` substitution and
`VOLUCER_FCGI_ADDRESS`. Named pipes are not supported for `command`; they are specific to
`php-cgi -b` on Windows.

## `upstream`

`upstream` forwards requests to an HTTP server that manages its own request loop, such as
an application built with Node, Go, Python, or Ruby.

```toml
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
```

Unlike the other backend types, `upstream` uses HTTP directly. There is no CGI
environment, FastCGI record, or worker protocol. Request and response bodies are
streamed, and the request path is forwarded as part of the URL.

Volucer parses `origin` at startup, so invalid values are reported before serving
requests:

```text
http://127.0.0.1:3000       TCP, plain text
https://10.0.0.5:8443       TCP, TLS — always verified
unix:/run/node.sock         a unix socket, no network at all
```

Base paths and credentials are rejected because they are not applied. Configure path
prefixes in the route table instead.

### gRPC

gRPC uses HTTP/2 **on the hop to the origin**. For an `https://` origin, TLS negotiates HTTP/2
through ALPN, so no additional protocol setting is needed. A plaintext or `unix:` origin has no
TLS handshake; use h2c (HTTP/2 with prior knowledge) instead.

```toml
[backends.greeter]
kind = "upstream"
origin = "unix:/run/greeter.sock"
protocol = "h2c"
command = '/srv/greeter/greeter --listen /run/greeter.sock'
```

`protocol = "h2c"` is the only supported value; if omitted, Volucer uses HTTP/1.1, which
cannot carry a gRPC call. Volucer rejects this setting with an `https://` origin because TLS
negotiation determines the protocol there.

**That setting, not the client's own version, decides the origin hop.** A gRPC call that arrives
over HTTP/1.1, HTTP/2 or HTTP/3 reaches an h2c or ALPN-`h2` origin as HTTP/2 and an ordinary
origin as HTTP/1.1, so a call to an origin that speaks only HTTP/1.1 is a misconfiguration this
surfaces rather than silently works around.

The **client-facing** hop is independent of that setting and may be HTTP/1.1, HTTP/2 or
HTTP/3. A gRPC call's outcome travels in the response trailer section on every one of them,
so `grpc-status` reaches the client whichever transport it chose. `[server.http3]` is
therefore not a gRPC-specific option; it enables QUIC for all traffic.

Volucer does not parse gRPC messages. It routes by path, forwards the framed bytes, and
passes the application's `grpc-status` in the response trailers. `.proto` files are not
part of the server build, so schema changes require an application deployment, not a
Volucer rebuild.

### Virtual hosts behind an HTTP/2 origin

HTTP/2 origins select virtual hosts using the `:authority` pseudo-header. By default, Volucer
sets it to the origin address, not the hostname requested by the client. This affects `https://`
origins (where ALPN negotiates HTTP/2) and backends configured with `protocol = "h2c"`.

```toml
[backends.shop]
kind = "upstream"
origin = "https://backend.internal:8443"
# Preserve the client's hostname (for example, shop.example.com) in :authority.
preserve_host = true
```

Set `preserve_host = true` only for origins that route by the client's hostname. It changes
`:authority` on HTTP/2 hops and has no effect on HTTP/1.1, where `Host` is already forwarded.
Keep it off for origins that validate their own hostname; they may reject a foreign name with
`421 Misdirected Request`. The `Host` and `X-Forwarded-Host` headers are forwarded in either case.

### Stripping headers a client may not assert

`strip_headers` names request headers no client is allowed to set as far as this backend is
concerned. It is the one decision Volucer cannot make on your behalf:

```toml
[backends.umami]
kind = "upstream"
origin = "http://127.0.0.1:3001"
strip_headers = ["CF-Connecting-IP", "True-Client-IP", "Fastly-Client-IP"]
```

A name like `CF-Connecting-IP` is the truth behind Cloudflare and a fabrication anywhere else,
and nothing in a request says which deployment you are in. Leaving one in place lets a client
choose its own geolocation and evade an IP allow-list; naming it here is a statement that this
origin must never believe it from a client.

Three properties of the list matter:

- **It applies to every backend kind, on both front-ends.** A worker reached through a CGI
  environment sees the same header as `HTTP_CF_CONNECTING_IP`, so a name stripped on one path
  and not the other would be a hole that opens the day a deployment gains the other protocol.
- **It is applied before Volucer writes its own `X-Forwarded-*`**, so naming `X-Forwarded-For`
  yields exactly the resolved address rather than nothing.
- **Names are compared case-insensitively**, and a blank name, a repeat, or one this server must
  send (`Host`, `Content-Type`, `Content-Length`, `Connection`) is refused at startup. A removal
  list that matches nothing fails silently in the dangerous direction, so a typo is an error
  rather than a line that looks like protection.

`[server.proxy].forwarded_for = "replace"` is the other half and answers a different question:
it is about the address Volucer resolved, where `strip_headers` is about a name it cannot resolve
at all.

### A pool of origins

`origins` balances requests across two or more addresses instead of proxying to one:

```toml
[backends.app]
kind = "upstream"
origins = ["http://127.0.0.1:3001", "http://127.0.0.1:3002"]
strategy = "round_robin"                       # or "least_connections"
health = { failure_threshold = 3, cooldown = "10s" }
```

Each member is parsed with the same rules as a single `origin`, and the backend's `tls`,
`protocol`, `preserve_host`, `strip_headers`, deadlines and other hop keys apply to all of them.
Requests are selected per request: round-robin rotates through the healthy members;
least-connections picks the member with the fewest requests waiting for a response head (ties go
to the lowest-numbered member).

**Health is passive.** No probe requests are sent: a 5xx response head, a connect error or a
timeout waiting for the response head counts as a failure, and any other response head resets the
member's streak. After `failure_threshold` consecutive failures the member is ejected for
`cooldown`. Once that has elapsed, one half-open trial request is allowed to reach it (only one at
a time); if it succeeds the member rejoins rotation, if it fails it is ejected again. A 5xx
answer that caused the ejection is still returned to the client that asked for it. When every
member is ejected and no trial is allowed, the request answers `502`.

A pool cannot name a `command`, `reload`, `active` or a blue/green pair — its members are
separate origins volucer does not start or switch between — and it is restart-only on reload like
every backend.

### Supervising the origin

Volucer can also start and supervise the process that serves an upstream. This lets other applications run behind Volucer without implementing another protocol:

```toml
[backends.django]
kind = "upstream"
origin = "unix:/run/app.sock"
command = 'gunicorn myapp.wsgi --bind unix:/run/app.sock --workers 4'
working_dir = '/srv/app'
ready_timeout = "30s"
```

| Key | Default | Purpose |
|---|---|---|
| `command` | absent; the origin is managed externally | Start the origin and let Volucer stop it |
| `working_dir` | Volucer's working directory | Resolve paths such as `manage.py` and `config.ru` |
| `env` | empty | Set application variables such as `DJANGO_SETTINGS_MODULE` or `RAILS_ENV` |
| `restart` | `"on_failure"` | Avoid restarting a process that exited successfully because it was intentionally stopped |
| `restart_limit` | `3` | Limit retries when a command repeatedly fails to start |
| `restart_backoff` | `1000` | Set the delay between restart attempts |
| `ready_timeout` | `30000` | Wait for the origin to accept a connection before Volucer starts serving |
| `idle_timeout` | `90000` | Keep a pooled connection to the origin for this long; `0` dials per request |

Volucer waits for the origin to accept a connection before completing startup. This
prevents requests from being sent to an origin that is still initializing.

If a command cannot be started, Volucer reports the startup error directly rather than
waiting for the readiness timeout. For example, a missing executable is reported by name.

Connections to an origin are pooled by default, because `keep-alive` is part of HTTP and a
per-request TCP handshake throws away work the origin has already done. On a hello-world page
with 12 Fastify origins, pooling was worth **73,476 rps against 18,073** (4.1x), and it also
halved the front-end's own CPU. Set `idle_timeout = "0d"` for an origin that closes its own
connections and is confused by reuse, but do not set it because pooling "seems risky": the
default is what the protocol expects.

`restart_limit` counts consecutive failures rather than lifetime restarts. A successful
run resets the count.

### Rolling one: reload, cut over, or restart

A roll (`SIGUSR2`, `POST /workers/restart`, `volucer workers restart`) takes the **cheapest
mechanism the file allows**, and logs which one it chose:

| The file says | A roll… |
|---|---|
| `reload` is named | runs it. The origin hands over in place, so the overlap is the origin's decision — `gunicorn`'s `SIGHUP` and Puma's `USR2` both keep the old master alive until its requests finish |
| two sides, no `reload` | **cuts over**: restarts the inactive side from the file, waits for it to answer, flips, then stops the old side |
| one side, `command` | restarts it, which loses in-flight requests |
| one side, no `command` | reports *unmanaged* |

**`reload` does not need a pair.** A single `origin` with a `command` may name one, which is the
shape to start with: it is what makes a roll lose nothing, and it costs no second address and no
second process. A pair is what you move to when a deploy must also be *reversible* — a successor
that boots but misbehaves can be flipped away from, where a reload has already replaced the only
generation that worked. Declaring both is a good combination: a pair plus a per-side `reload` gets
in-place hand-over on automated rolls, and `upstream switch` stays available for a manual rollback.

```toml
# One origin that hands over in place. No pair, one port, one process.
[backends.app]
kind   = "upstream"
origin = "http://127.0.0.1:3000"
command = 'gunicorn myapp.wsgi --bind {address}'
reload  = "kill -HUP {pid}"
reload_timeout = "30s"
```

**A successor that cannot boot leaves the active side serving.** Boot, then probe, *then* flip
— the order `spawn_cgi` already uses, and for the same reason: a typo costs nothing but the
attempt, where flipping first would turn it into an outage. Both sides are also started at
startup, so a bad successor command is a startup failure rather than something discovered
mid-deploy.

### Cutting over without a restart

The switch is a route rather than a signal, because `SIGHUP` cannot move a dial target — the
client is built once:

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["upstream.read", "upstream.switch"]
```

```bash
curl -XPOST 'http://127.0.0.1:2114/upstream/switch?target=app'
volucer upstream list; volucer upstream switch app
```

`GET /upstream` reports both sides, which is active, and each side's pid. A `409` means the
cut-over did not happen and is **not** retryable: retrying boots a second successor against a
side already known to be wrong. A `409` is also what a *concurrent* switch gets — one cut-over
per backend at a time, because the decision and the flip are not one atomic step, and two
callers racing would each stop the side the other had just started.

**A switch flips; a roll redeploys.** `POST /upstream/switch` moves traffic to the successor as
it is, which is what a rollback wants. `volucer workers restart` (or `SIGUSR2`) restarts the
inactive side first, so new code actually lands. Use the first when the new side is already
good and the second when code has changed.

**In-flight requests to the retired side are cut, and that is a real limitation rather than a
drain that happens to be fast.** A request already sent to the old origin is inside that
origin's own connection; Volucer cannot count it, so it does not wait. What the flip gives you
is that nothing *new* reaches the old side and that the client it held outlives the flip — a
response not yet started fails and the client retries it, while a body already streaming is
truncated. A deployment where a single lost request is unacceptable uses `reload`, which hands
the overlap to the origin that can actually see its own children.

A switch is undone by a restart: `active` says which side a `volucer serve` comes back on.

### What is different about an upstream

- Request bodies stream without a Volucer size limit. `server.max_body` applies to
  the CGI path, where the request length must be known before `php-cgi` reads the body.
  Configure request limits in the upstream application.
- Response bodies also stream, supporting server-sent events (SSE) and large downloads.- **`request_timeout` bounds the wait for the response head, not the body.** This is the one
  deadline Volucer applies to an origin, and it is deliberately only half of one: an origin that
  accepts the connection and never answers is a wedged process, while a response that takes ten
  minutes is a body being streamed. A whole-exchange deadline would kill SSE and large downloads,
  so the body is not bounded by it. `stream_idle_timeout` is the other half — see below.

  Absent means no deadline, and that is the default: this key arrived after the backend did, so a
  deployment that upgrades keeps waiting exactly as long as it did before. `0` is refused on both
  keys, the same as on the other four backend kinds.
- Upstreams require an HTTP listener. A configuration with an upstream but no
  `server.http` listener is invalid.
- Backends are restart-only during reload. See [Operations](11-OPERATIONS.md).
- **WebSockets: proxy an origin's socket or let the application handle messages.**

  **With an `upstream` backend,** Volucer forwards the upgrade handshake and relays bytes in both
  directions without parsing frames. The origin controls subprotocols, extensions, fragmentation,
  and other upgrade protocols; no application SDK changes are needed.

  **With a `worker` or `attach` backend,** Volucer owns the socket and sends messages to the
  application. Idle connections use no worker slot. See
  [Server-owned WebSockets](#server-owned-websockets).

  For proxied tunnels:

  - Each tunnel holds a listener connection for its lifetime and counts against
    [`max_connections`](11-OPERATIONS.md#scaling-a-single-process), which defaults to 512. Raise
    this limit and the file-descriptor limit for deployments with many sockets.
  - A graceful stop closes tunnels when `shutdown_timeout` expires. Because the connection is
    byte-transparent, Volucer cannot send a WebSocket close frame; clients must reconnect.
  - Volucer prefers an HTTP/1.1 upgrade (a dedicated connection offering `http/1.1` alone) and
    falls back to RFC 8441's extended `CONNECT` over HTTP/2 for an origin that refuses
    `http/1.1` in ALPN or is declared `protocol = "h2c"`. The response to the client follows what
    the client asked for: `101` for an HTTP/1.1 upgrade, `200` for an HTTP/2 extended `CONNECT`.
    Set `[backends.<n>.tls] http2 = false` to disable HTTP/2 negotiation for an HTTPS backend.
  - HTTP/2 clients can use RFC 8441 extended `CONNECT`; the server advertises support and responds
    with `200` for a successful switch. HTTP/3 clients can also use extended `CONNECT`. After the
    handshake, both protocols use the same tunnel handling as HTTP/1.1.
- SSE is supported, and unlike a WebSocket it needs no upgrade at all: it is an ordinary streaming
  response, covered by the same `stream_threshold` and `stream_idle_timeout` rules as any
  other unmeasured body.

### Request deadlines

```toml
[backends.node]
kind = "upstream"
origin = "http://127.0.0.1:3000"
request_timeout = "5s"          # time to the response head
stream_idle_timeout = "30s"     # optional: the longest gap between body chunks
```

| Key | Default | Bounds |
|---|---|---|
| `request_timeout` | absent — no deadline | Connecting and receiving the response **head**. Expiry is a `504`, like the other backends' deadline. |
| `stream_idle_timeout` | absent — never | The gap **between body frames**, re-armed after each one. Expiry truncates the response as an error; it never ends it cleanly, because a clean end would tell the client it had the whole body. |

The two are separate because the failures they describe are separate, and a deployment routinely
wants one without the other. A server-sent-events endpoint needs `stream_idle_timeout` unset and
still benefits from a head deadline; a file-download origin wants both. The idle deadline is
**per gap, not for the body as a whole**: a 1 GB download legitimately takes longer than any number
an operator would name, so what a timeout can honestly mean is "the origin stopped producing".

Volucer does not kill the process for either deadline — it stops waiting and answers. Restarting a
wedged origin is the origin's own supervisor's job, unless you used `command` above.

## Server-owned WebSockets

With a `worker` or `attach` backend, Volucer accepts the handshake, handles RFC 6455 frames, and
forwards connection events and messages to the application. Idle sockets remain in Volucer and use
no worker slot.

### Why it is not a process per connection

As measured in [Benchmarks](12-BENCHMARKS.md), a concurrency slot costs about 21 MiB on `worker` and
1.2–1.7 MiB per forked `attach` child. A process per connection would therefore use tens of gigabytes
for a thousand idle sockets. A server-owned connection instead uses a socket and a small registry
entry; worker slots are used only to handle events and messages.

### Configuring one

```toml
[sites.example.websockets]
path            = "/ws"            # required; matched exactly, leading slash required
backend         = "app"            # required; must be a worker or attach backend
max_connections = 1000             # per site; 0 is refused
outbound_queue  = 32               # frames queued per connection before it is closed
max_frame = "1MiB"
max_message = "4MiB"
idle_ping    = "30s"            # 0 disables the protocol-level ping
subprotocols    = ["chat.v1"]
```

`worker`, `attach`, and the embedded kinds in `mode = "worker"` (`embedded_language`,
`embedded_prefork`) are supported; `spawn_cgi` handles one process per request, `external` uses
php-fpm, `upstream` has no worker protocol, and embedded `per_request` mode keeps no application
alive between events. The path must start with `/` and have no query, `max_connections` must be
positive, and `max_message` must be at least `max_frame`. For a `worker`/`attach` backend the SDK
must advertise the `websocket` capability; negotiation is refused if any worker in the pool lacks
it. For an embedded worker the event arrives as an ordinary request whose `WEBSOCKET_EVENT`,
`WEBSOCKET_CONNECTION`, `WEBSOCKET_BINARY` and `WEBSOCKET_PROTOCOL` server parameters say what it
is, whose body is the payload, and whose response body is sent back as the reply frame. The
embedded worker ABI also carries the event as structured fields (`ws_kind`, `ws_connection`,
`ws_binary`, advertised by the `WEBSOCKET_EVENT` capability), and the PHP shim exposes them as
`$request->websocket()` — `['event' => 'open'|'message'|'close', 'connection' => int, 'binary' =>
bool]`, or `null` on an ordinary request. An embedded PHP worker loops on
`\Volucer\Worker\take_request()` and reads that accessor (or the parameters); the SDK's
`Worker::run()`/`websocket()` handler dispatch belongs to the worker-protocol backends
(`worker`, `attach`).

### What the application is asked

Each event arrives as an ordinary worker `REQUEST` carrying a `websocket` field in its head:

| `kind` | When | Its reply |
| --- | --- | --- |
| `open` | Immediately after the handshake, before any frame is read | Sent to the client as a frame, so a handler can greet |
| `message` | One message arrived; the body *is* the message | Sent to this connection as a frame of the request's own type |
| `close` | The connection ended, for any reason including a drain | Dropped — the socket it would travel on is being closed |

`open` runs before the frame loop, so a greeting cannot arrive behind a message the client sent while
it was being dispatched. A failure in either `open` or `close` is logged and does **not** close the
connection: refusing at `open` would close a socket the client already believes it negotiated, and
`close` has no peer left to tell. A handler that wants the connection gone calls `websocket.close`.

The event's `uri` and `headers` come from the handshake, allowing authentication at `open`. The
connection ID is available as `WEBSOCKET_CONNECTION` in the CGI environment and
`websocket.connection` in the JSON head; it can differ from the connection that sent the message.
The reply's body is the frame — the worker's `Status:` line and header block are stripped, so a
handler's return value is exactly the bytes a client receives.

Messages are not replayed after delivery: if handling fails, Volucer reports the failure and leaves
the connection open. The client decides whether to resend.

### Reaching a socket from application code

The `websocket` namespace is available through worker-channel `CALL`s and `[rpc]` calls, so background
processes can publish without a worker slot:

| Method | Parameters | Answers |
| --- | --- | --- |
| `websocket.send` | `connection`, `data` (base64), `binary` | `delivered`, `closed` |
| `websocket.publish` | `channel`, `data`, `binary`, `except` | `delivered`, `closed` |
| `websocket.close` | `connection`, `code` | `closing` |
| `websocket.join` / `websocket.leave` | `connection`, `channel` | `joined` / `left` |
| `websocket.channelsOf` | `connection` | `channels` |
| `websocket.connections` | `channel` (optional) | `connections` — a count, never a list |
| `websocket.channels` | `site` (optional) | `channels` |

Membership is a server call rather than a field on the handler's object: a connection joins a channel
so that a `publish` from *another* connection's handler — or from a cron script over `[rpc]` — can
reach it, and a field visible only to its own handler could not be.

Grant access with `services = ["websocket"]` or limit it to a verb, such as
`services = ["websocket.publish"]`. Backends without a grant cannot publish and receive no `[rpc]`
address; see [Services](08-SERVICES.md).

`publish` targets a channel, not a site. If multiple sites use the same channel name, the call is
refused rather than choosing one.

### The back-pressure policy, and what it costs

Each connection has a bounded outbound queue (32 frames by default). A slow client is closed with
`1011`, and its ID appears in the publisher's `closed` result. This prevents a client from growing the
queue without limit or stalling a broadcast. Clients needing message history should retrieve it from
the application.

### What Volucer does without the application

Volucer handles protocol pings and pongs without invoking the application. It also completes close
handshakes: graceful shutdown sends `1001`; malformed frames, invalid UTF-8, and oversized messages
send `1002`, `1007`, and `1009`, respectively.

### The one honest limitation

Application code or a background process must initiate each push. Volucer then delivers it from the
connection registry, without a separate application invocation per recipient. One `publish` can reach
many sockets while using no worker slots for delivery.

## Large responses: what each backend does

A 1 GB download does not behave the same way on every backend, and the difference is worth
knowing before choosing one for an application that serves files.

| Backend | Request body | Response body | A 1 GB download |
|---|---|---|---|
| `upstream` | streams | streams | ✅ forwarded as it arrives |
| `spawn_cgi` | buffered | relayed above `stream_threshold` | ✅ 64 KiB records, relayed |
| `external` (php-fpm) | buffered | relayed above `stream_threshold` | ✅ 64 KiB records, relayed |
| `worker` | buffered, but a multipart file part is spooled to disk as it arrives | relayed when the worker streams | ✅ forwarded chunk by chunk |
| `embedded_language` | buffered | buffered | ❌ one allocation for the whole body |
| static files | n/a | streams | ✅ 64 KiB reads, ranges supported |

The two FastCGI kinds **relay** a response larger than
[`server.stream_threshold`](01-CONFIGURATION.md#stream_threshold): the header block is
answered at once and each subsequent FastCGI record is forwarded as it arrives, so the peak memory
is one record rather than a second copy of the response. The body is also **moved rather than
copied** out of the backend's payload, so even a buffered response costs one allocation and not two.

**Worker mode relays too, and the application decides.** A worker that does not know its response's
length sets the `STREAMED` flag on its head instead of declaring one — `StreamedResponse` in the PHP
SDK does this for a generator — and the server answers the head before the body exists and forwards
each frame as it arrives. A worker that declares a length keeps exactly the behaviour it had: the
response is buffered, length-checked and compressible. Which one an answer is belongs to the
application, so one route can stream an export while another returns a page.

**An embedded interpreter buffers both directions**, and that is the ABI rather than a choice: one
call takes one body and returns one body, so a 1 GB download costs a 1 GB allocation inside the module.
Streaming this path would need a second entry point that hands back bytes as they are produced, which is
a later step and must be measured before it is promised.

The request direction is asymmetric, and the asymmetry is worth knowing before sizing a deployment.
An `upstream` origin streams because it is an HTTP server reading its own socket; a CGI backend
cannot, because `CONTENT_LENGTH` has to be known before `php-cgi` will read a byte of `STDIN`; and a
worker is told `body_len` when its `REQUEST` frame arrives. So the whole body is held up to
`server.max_body` (32 MiB by default) on the worker and CGI paths, and a larger upload is
refused with a 413 by the front-end *before* a backend sees it.

A multipart upload is the exception that makes worker mode usable for files: the SDK parses the
frames as they arrive and writes each file part to disk, so a 200 MiB attachment costs 200 MiB of
temporary disk and almost nothing of PHP's memory. What it does not lift is the server's own
`max_body` ceiling, which is a separate piece of work — until then, a deployment that must
accept very large uploads needs `max_body` raised, or an `upstream` origin.

The relay policy is the same one the FastCGI backends obey, so a non-2xx, an `X-Sendfile`
instruction and a measured body are all answered as they always were. `stream_threshold = "0"`
turns relaying off everywhere. A relayed response is never compressed and carries no
`Content-Length` — both need the whole body, which is what does not exist.

## Compression of an origin's answer

`[server.compression]` covers an `upstream` too, and the rule is narrower there than on the CGI
path because the body is not in hand when the decision has to be made.

| The origin answered with | What happens |
|---|---|
| `Content-Length` at or under `stream_threshold` | The body is read, compressed, and sent with `Content-Encoding` and the compressed `Content-Length` |
| `Content-Length` over `stream_threshold` | Passed through untouched — not read at all |
| No `Content-Length` (chunked) | Passed through untouched, whatever the size |
| `Content-Encoding` or `Content-Range` already | Passed through: it is encoded, or it is a window into another representation |
| A non-2xx status, or a type that is already compressed (`image/`, `video/`, `application/grpc`, …) | Passed through, exactly as on the CGI path |

**The chunked row is the one that matters, and it is not a limitation to work around.** An origin's
stream has no length to stop at, so "buffer it and see" would mean reading a server-sent-events feed
or a 1 GB download into memory — the one thing the streaming path exists to prevent. A response
that is not compressed is still a correct response; a response that is buffered is not a response
at all until it ends.

A body whose declared length does not match what arrives is passed through uncompressed rather than
buffered: `HEAD` is the everyday case (its `Content-Length` describes the body a `GET` would have
returned), and an origin that lied about its length is the other.

**This is often not worth enabling.** A Node or Next application compresses its own output by
default, and doing it twice costs CPU for a smaller gain than either alone. Check what the origin
already sends before adding the table — a `Content-Encoding` on the origin's answer is passed
through, so the two never conflict, and they never help each other either.

`X-Sendfile` is still the best answer for a download that is a *file*, on any backend: the static
layer serves it with ranges and validators, and costs 64 KiB whatever the size. Relaying is for a
body the application generates — a CSV export, a log, a media file it streams itself.

## TLS to an upstream origin

HTTPS upstreams are always certificate-verified. There is no `verify = false` option.

```toml
[backends.node]
kind = "upstream"
origin = "https://127.0.0.1:3000"
tls = { ca = "/etc/ssl/internal-ca.pem" }   # absent = the public roots
```

`tls.ca` specifies a PEM bundle; if omitted, Volucer uses the public root certificates.
`tls.sni` overrides the server name sent in the TLS handshake and defaults to the
origin's host.

An origin that requires a client certificate is given one with `tls.certificate` and
`tls.key`:

```toml
[backends.node]
kind = "upstream"
origin = "https://127.0.0.1:3000"
tls = { ca = "/etc/ssl/internal-ca.pem", certificate = "/etc/ssl/client.crt", key = "/etc/ssl/client.key" }
```

The two are a pair: one without the other, an empty path, or a key that does not match the
certificate is refused by `volucer check` or at startup. The same `tls` keys work on
`[server.forward_auth]`.

Disabling certificate verification would encrypt traffic without verifying the server's
identity. If an internal deployment intentionally does not use TLS verification, use an
`http://` origin over a trusted local connection rather than an apparently secure but
unverified TLS connection.

## `embedded_language`

The interpreter runs **inside the Volucer process**, loaded at startup from a native module:
`volucer_php.so` on Linux, `volucer_php.dll` on Windows, `volucer_php.dylib` on macOS. This is
the `mod_php` shape, and it is the only backend here that removes the transport hop — a request
is handed to a shared library through a versioned C ABI and its answer comes back in memory.

```toml
[backends.app]
kind = "embedded_language"
module = "plugins/php-8.5/volucer_php.so"
config = '''
extension_dir=plugins/php-8.5/ext
opcache.enable=1
'''
request_timeout = "30s"
lanes = 16
```

| Key | Meaning |
|---|---|
| `module` | The native module. Absolute, or relative to this configuration file |
| `config` | Module-specific configuration text (for PHP, `key=value` lines), applied **before** the engine starts |
| `config_file` | A file holding the same text, resolved relative to this configuration file |
| `request_timeout` | The budget, handed to the interpreter as its own execution limit. Required, and `0` is refused |
| `lanes` | How many requests may run at once. Absent means one per logical CPU |
| `mode` | `per_request` (default) or `worker`. See [Worker mode](#worker-mode-one-boot-per-lane-instead-of-one-per-request) |
| `entrypoint` | The worker script. Required by `mode = "worker"`, refused otherwise |
| `env` | Environment variables the interpreter sees, merged under `[server] env` |
| `strip_headers` | Request headers this backend must never receive |
| `services` | Call-plane services (`kv.<storage>`, `lock`, `jobs`, `workers.list`) reached over `[rpc]`, like `embedded_prefork`. Requires an `[rpc]` table; `workers.reset` is refused because embedded lanes are not a managed pool |

**`config` is applied at start, and that is the only moment it can be.** `extension_dir`,
`opcache.*` and `error_log` are `PHP_INI_SYSTEM` directives: a module that accepted them later
would be accepting them and ignoring them. Measured ? `ini_set('extension_dir', ?)` returns
`false`, and a `dl()` afterwards fails with `Temporary module name should contain only filename`
because the engine looked where it was started with.

### Why the deadline is the interpreter's

A lane is a thread inside an interpreter and it cannot be cancelled. `pthread_cancel` against one
is a crash, and abandoning it would leave the interpreter's per-thread state allocated with no
thread to own it. So the budget travels *into* the interpreter, where it becomes the engine's own
execution limit and unwinds the request through machinery that already exists ? producing a real
error page rather than a vanished lane.

### One interpreter engine per process, shared by named module

An embedded runtime owns process-global state: its module and allocator registries, SAPI
callbacks, signal and timeout handlers, compile caches, thread-local resources and extension
lookup. Two **engines** in one address space would have to share all of it, and the failure mode is
not a clean error ? it is one engine's extension resolving symbols against the other.

So `Config::validate` still refuses two distinct engines, by name, before anything starts. What it
does allow is several `embedded_language` backends over **one** engine: declare the module once in
`[modules.<name>]` and reference it from each backend:

```toml
[modules.php85]
path = "plugins/php-8.5.13/volucer_php.so"
expect_version = "8.5.13"

[backends.app]
kind = "embedded_language"
module = "php85"
mode = "worker"
entrypoint = "public/worker.php"
lanes = 4
request_timeout = "30s"

[backends.api]
kind = "embedded_language"
module = "php85"
lanes = 8
request_timeout = "30s"
```

Each backend keeps its own lane pool, queue, mode, entrypoint, deadline, services and
`strip_headers`; the engine is started once, and all lanes attach to it. That makes per-site mode
mixing possible: a site routed to `app` gets the resident worker entrypoint while a site routed to
`api` gets a `per_request` lifecycle, with no transport hop between them. `lane_count`, timeout,
`services` and `strip_headers` live on the backend; the module path, ini `config`, `expect_version`
and `expect_module_api` live on `[modules.<name>]` (inline engine keys beside a reference are
refused).

That is a process-level constraint rather than a packaging one: a deployment that needs two
**versions** runs two listeners, or uses `attach`/`worker` for the second. `embedded_prefork` may
also reference a named module, but still runs one prefork backend per deployment.

`dlmopen` on glibc can give two engines separate link maps and it is not the answer ? Linux only,
and it does not make extension loading, signal handlers or native dependencies per-engine.

### Why the engine is built thread-safe, and what NTS-plus-fork actually buys

The lanes are OS threads in this process, so the engine must be ZTS. That invites an obvious
alternative — **use the non-thread-safe build and `fork()` a pool of children**, which is what
`php-fpm` and Apache `mod_php`'s prefork MPM do, and which would let a lane be a process rather
than a thread. It has since been built, in `volucer-php-plugin`'s host (`--serve`), and it is worth
recording what was chosen and why, because the reasoning is not about performance.

**Thread safety is not measurably expensive.** Same source tree, same configure flags, the only
difference `--enable-zts`, running the same application's dispatch 300 times with the JIT on:

| build | best µs per dispatch |
|---|---:|
| NTS (8.5.11, distro) | 2.41 |
| ZTS (8.5.13, same tree and flags as the module) | 2.37 |

Indistinguishable, and the ZTS build is nominally the faster of the two. So there is no throughput
argument for NTS, and the fork mode does not claim one.

**What prefork buys and costs, now measured rather than predicted.**

- *Bought:* crash isolation, since a segfaulting extension takes one child; one engine per process is
  no longer a constraint, so several PHP versions run side by side; a **real SAPI**, so uploads and
  `$_FILES` work; and memory. Volucer's own `attach` figures report **89% less resident memory for the
  same 16 workers**, because a fork shares the interpreter and preloaded code copy-on-write.
- *Cost:* the response has to leave the child to reach the socket, which reintroduces exactly the hop
  this backend exists to remove. That hop is measured in "Why Volucer does not fork itself instead"
  above, and it is **not small**: `kind = "worker"` — the same shape, a process per slot reached over
  a transport — answers **88,250 rps against this kind's 159,721** at `c=384`, so the transport costs
  about 40% of direct while `embedded_language` stays level with ePHPm. (An earlier version of this
  bullet said "13–26%", which came from comparing two `embedded_language` *modes* — a comparison in
  which, by construction, no transport appears.) It also means a transport and a supervisor. And the
  process model itself is not free on top of the transport unless the fork follows the boot: an
  embedded NTS engine forking **before** it has run the application answers **54,147 rps**, and one
  whose children boot and then loop answers **90,793** — see "The closest existing experiment to
  forking Volucer" above.
- *Reused rather than rebuilt:* the transport and the supervisor are `attach`'s. `--serve` speaks the
  **worker protocol** precisely so the existing supervisor dials it, which is why the mode needed no new
  backend kind.

So the answer for `embedded_language` is still **ZTS**, and for a different reason than the original
guess: this backend's value is the removed hop, and a process per lane gives that hop back. A
deployment that wants process isolation and a real SAPI should use `attach` with `--serve`, which is
the configuration `kind = "attach"` already documents — not this kind with a different engine.

Verified rather than assumed, because it was the one thing that could have changed the answer: a forked
child **does** inherit an initialised OPcache and JIT, and `volucer-php-plugin`'s suite now pins it —
including the detail that an embed SAPI needs `opcache.enable_cli=1` or it caches nothing at all.

### What it gives up

**Crash isolation.** An interpreter bailout, an `exit()` and a timeout are all contained and
arrive as a response — that is the ABI's job. A native extension that segfaults takes the listener
with it, exactly as it would with `mod_php`, and recovery is the service manager's. This is the
trade, not a defect, and `volucer check` says so for any deployment that chooses it.

WebSocket endpoints are refused on this kind for a related reason: a lane executes one request and
returns it to the pool, so there is nothing holding a connection's state between frames.

### What the removed hop is worth, measured three times, and the last answer reversed the first two

> **Re-measured since, on the rig this page's main table uses, and the answer is larger than the
> 1.15 / 1.02 / 0.995 below.** Those three numbers come from a 12-core Xeon session where ePHPm alone
> answered 42–45k; on the current rig it answers 155k and the same comparison separates the arms by
> 1.75×. The *ordering* this section establishes held; the *magnitude* did not travel between hosts,
> which is why every table here is read within a run. The current numbers and the mechanism are in
> "The hop is per *request*, not per *process*" above.

**First attempt (12-thread WSL2, throttled laptop) could not separate the arms** — `upstream` and
this backend both sat at 11–15k rps while ePHPm alone answered 20–34k. That was dismissed as a bad
host, which it was, but the reason given for dismissing it was wrong: it is not that the host was
too slow, it is that the **front-end was then the bottleneck on any host**.

**Second attempt (12-core Xeon, dedicated 8-core load generator on a separate machine, rounds
interleaved, warm-up discarded)** measured this backend *slower* than the hop it removes:

| | rps @c=32 | rps @c=64 | rps @c=128 | p50 @c=64 |
|---|---:|---:|---:|---:|
| ePHPm `per_request`, **nothing in front** | 81,412 | 84,060 | 83,448 | 0.72 ms |
| → ePHPm through `upstream` (one hop) | 39,268 | 45,635 | 50,609 | 1.32 ms |
| → **this backend** (no hop) | 37,239 | 37,609 | 37,951 | 1.68 ms |

That was reported here as "deleting the socket made it slower, not faster". **It was wrong, and the
cause was a defect in this backend's dispatch path rather than anything about in-process PHP.**

`Dispatcher::request_relayed_async` — the only dispatch path the HTTP front-end takes — matches on
the backend kind and had **no arm for `embedded_language`**. An embedded request therefore fell
through to `other.request_relayed`, which is *synchronous*: it parked the calling thread on a condvar
until a lane answered. So the front-end asked `answers_asynchronously` (true for this kind), routed
the request into the async branch, and the request then blocked inside it, holding a `tokio` runtime
worker for its whole duration.

**The measurement that exposed it is a shape, not a benchmark.** Vary only `[server] threads` and
leave `lanes` at 6:

| `[server] threads` | 2 | 4 | 8 | 12 |
|---|---:|---:|---:|---:|
| rps, before the fix | 9,258 | 16,024 | 24,744 | 27,501 |
| rps, after the fix | 34,498 | 32,860 | 30,840 | 31,676 |

A backend that answers asynchronously cannot care how many runtime threads exist. Before the fix
throughput was almost exactly proportional to that number; after it, the number stops mattering.
This is worth knowing as a rule: **a backend whose rate tracks the front-end's thread count is
parking a thread it should be yielding**, whatever its own code looks like.

The fix had two halves: give `request_relayed_async` an `embedded_language` arm that awaits, and
replace the `mpsc` reply — which can only be received by parking — with a completion that has both a
blocking `wait` and an awaitable future.

**Third attempt, the same rig, same page, same PHP build, the fix as the only variable.** Interleaved
round by round, same binary lineage:

| | rps @c=32 | rps @c=64 | rps @c=128 | p50 @c=64 |
|---|---:|---:|---:|---:|
| ePHPm `per_request`, **nothing in front** | 42,207 | 45,694 | 45,620 | 1.27 ms |
| → ePHPm through `upstream` (one hop) | 25,656 | 31,344 | 32,954 | 1.93 ms |
| → **this backend** (no hop) | **29,418** | **31,931** | **32,655** | 1.87 ms |

This backend is now **1.15, 1.02 and 0.995** of the hop it removes — ahead of it at c=32, level
after that. The direct A/B of only the embedded arm, three rounds each, all agreeing:

| | c=32 | c=128 | p50 @c=128 |
|---|---:|---:|---:|
| before the fix | 22,403 | 22,782 | 5.52 ms |
| after the fix | 29,611 | 32,765 | 3.74 ms |

**+32% and +44%**, with p50 down 32% and p99 down 34%.

Note the absolute numbers differ between the second and third attempts (ePHPm alone: 83k against
45k). That is a property of the rig across sessions, not of any arm — which is why every table above
is only ever compared *within* one run, and why the A/B that isolates the fix reports a ratio rather
than a rate.

**The module was never the slow part, and that is measured rather than argued.** Called directly from C
on the same host — one engine, one pre-attached thread per lane, no HTTP and no Volucer — it does
**256,045 rps at 3.91 µs per request** across six lanes (72k at one, 126k at two, 237k at four). A
`per_request` PHP request through this ABI costs about four microseconds.

So what was left of the gap was Volucer's per-request work, and the numbers say it was not specific to
this backend — which is exactly why the missing `request_relayed_async` arm was easy to mistake for
"the dispatcher is expensive":

| | rps |
|---|---:|
| Volucer serving a **static file** (no interpreter, no backend, no dispatch) | ~199,800 |
| Volucer → **`attach`** (a different backend, different transport, forked children) | ~36,400 |
| Volucer → **this backend**, before the fix | ~37,600 |
| Volucer → `upstream` to ePHPm, which alone answers 84,000 | ~45,600 |

`attach` and this backend landing within 3% of each other while sharing no code path below the
dispatcher was read as proof that the dispatcher bounded both. **It was not** — `attach` does not go
through `request_relayed_async` at all, so the two numbers agreeing was a coincidence of one
saturated pool and one parked thread pool happening to land in the same range. Once the parked
threads were removed this backend moved to 32.7k at c=128 while the same-day `upstream` arm answered
33.0k: the "36–50k band" was not a ceiling, it was where a saturated pool happened to sit.

**One contribution this backend does make, measured:** a config with `request_timeout` set is
~3% slower than one without, because arming the deadline writes a process-global INI entry under a
mutex (`zend_alter_ini_entry_chars` mutates the shared `ini_directives` hash) plus a
`zend_set_timeout`. 38.5k against 39.1k at c=128. Real, and small.

### Where this backend's own CPU goes

Per-thread `/proc/<pid>/task/*/stat` sampled during a 38k-rps run **before** the dispatch fix, split
into user and system time (CLK_TCK is 100, so one tick is 10 ms):

| | user | system | total |
|---|---:|---:|---:|
| 6 interpreter lanes | 1.16 | 0.59 | 1.75 cores |
| everything else (runtime, dispatcher) | 1.04 | **1.09** | 2.13 cores |

Two things stand out. The interpreter does **0.19 µs of user CPU per request** — that is `per_request`
PHP, including its bootstrap, on this page, so the interpreter is not the cost. And the runtime spent
**more system time than user time**, the signature of threads parking and waking rather than working:
the `tokio-rt-worker` threads sat at 0.28 cores each, half-idle.

That split was the clue that led to the bug. The mechanism was already written down in this crate —
each request `clone()`d the request, parked a runtime thread in `spawn_blocking`, took a
`Mutex<Queue>` to enqueue, `notify_one`d a lane, and the lane sent the answer back over an `mpsc` —
and the fix was the one part of it that was a defect rather than a design choice: the runtime thread
was not being parked by `spawn_blocking` at all, it was blocking directly on the condvar because the
dispatch path never reached this backend's async entry point.

What remains on this path, now that it is correct, is one thread hand-off (the lane) and the response
being rendered into a CGI buffer and re-parsed by `volucer_fcgi::parse_response`. The latter is
deliberate — the parser owns the "a bare `Location` means 302" rule, and duplicating it would be a
second answer to a question that already has one. It has since been measured at **350 ns**, and it
stays: it is a third of the render and 0.03% of the gap this section is about.

**What this means for choosing a backend today:** in `per_request` this backend matches or beats a
local hop to ePHPm, at the cost of crash isolation and one interpreter version per process. The
245,013 rps often quoted beside this feature belongs to ePHPm's **worker** mode with no front-end in
front of it, so compare like with like: `per_request` to `per_request`. This backend has that worker
mode too, and it is measured in the next section.

**What the table says the hop is worth:** removing it bought at most about 15% by throughput (1.15x
at c=32) and nothing at c=128 (0.995x), so deleting the socket was never going to be worth much on
its own. Worker mode is where the larger factor lives — 1.9x to 2.0x over this backend's own
`per_request`, from one configuration line — and that is a difference in *mode*, not in transport.
The `per_request` gap to ePHPm at matched concurrency is a host-side one rather than a transport one,
and it is measured in "What the host spends around the interpreter" below: most of it was the
request's own marshalling, which the ABI never required.

### Configuring this backend to be competitive, and why the defaults are not

Two settings decide most of this backend's throughput, and **both defaults are wrong for it**: a
plain `kind = "embedded_language"` with a `module` and nothing else is about 25% slower than it needs
to be. They are warned about at `volucer check`, and this section is the reasoning behind the
warnings.

**1. OPcache must be on, or every request recompiles from source.**

Measured on a 6-core pin, same page, same module, one variable:

| config | rps @c=32 | rps @c=128 |
|---|---:|---:|
| absent | 36,216 | 37,057 |
| `opcache.enable=1`, `validate_timestamps=0`, `jit=function` | **37,981** | **38,513** |

That is ~5% on the page measured here, but the important number is the profile: `execute_ex` — the
PHP VM's interpreter loop — was the **single largest** entry at 9.40% of samples without OPcache, and
**absent entirely** with it. The script runs as compiled code instead of being interpreted per
request. On a heavier application the gap would be larger, because there is more code to compile.

`validate_timestamps=0` is part of the recommendation rather than a detail: with it on, every request
still `stat`s (and with the JIT, `tsrm_realpath_r` + `__d_lookup_rcu` are ~2.5% of the profile on
their own) the file it is about to serve.

```toml
[backends.app]
kind = "embedded_language"
module = "/opt/volucer/plugins/php-8.5/volucer_php.so"
lanes = 4
request_timeout = "30s"
config = """
opcache.enable=1
opcache.memory_consumption=512
opcache.interned_strings_buffer=32
opcache.max_accelerated_files=20000
opcache.validate_timestamps=0
opcache.jit=function
opcache.jit_buffer_size=64M
"""
```

Leaving it off is legitimate during development, where a changed file must be picked up without a
restart — which is why this is a warning rather than a validation error.

**2. Fewer lanes are faster, on this backend, than "one per core".**

Measured with OPcache enabled on a 6-core pin, same page:

| lanes | rps @c=32 | rps @c=128 |
|---|---:|---:|
| 4 | **35,938** | **38,536** |
| 6 | 31,022 | 35,236 |
| 8 | 30,696 | 34,085 |
| 12 | 30,764 | 33,769 |

Monotonic, and the same shape at both concurrencies. The reason is that a lane is not the only thing
running: the HTTP front-end's own runtime threads share the same cores, and beyond that each lane
carries an interpreter's per-request memory arenas, so more lanes means more allocator pressure
rather than more parallelism. A lane count at or below half the usable cores is the measured
recommendation.

Note what this is *not*: it is not a claim that the machine is oversubscribed in general. ePHPm's own
log for the per-request configuration it beat us with reports **8 PHP threads plus 6 tokio I/O
threads on the same 6 cores** — 14 threads, more oversubscription than the 18 that made the
`[server] threads = 12` default slow here. The relevant difference is that ePHPm's PHP concurrency is
an explicitly configured number, and ours defaults from the machine's core count without knowing how
much of it the front-end will also want.

**What this closed to.** Interleaved, three rounds, same session:

| | ePHPm `per_request` | this backend (4 lanes, OPcache) | ratio |
|---|---:|---:|---:|
| c=32 | 42,947 | 36,991 | 0.86 |
| c=128 | 44,145 | 38,571 | 0.87 |
| p99 @c=32 | 2.56 ms | **1.41 ms** | 0.55 |

From 29.3k to 37.0k at c=32 — a 26% gain — and p99 at c=32 is **45% lower than ePHPm's**. The
remaining ~13% is not a transport hop; it is per-request PHP work plus Volucer's dispatch, and the
profile now has the same shape as ePHPm's, which is the evidence that the difference is volume rather
than a missing mechanism.

### How to measure this without repeating the mistakes

Each rule below cost a wrong answer:

1. **The load generator must be a separate host.** A co-located `wrk` caps out around 70k on a
   12-thread box and every arm then reads the same number. The published grid uses a sibling guest;
   the runs above used one too, with only the command line and its output crossing `ssh`.
2. **Bind the measured server to the LAN address**, and probe it from the same address the generator
   uses. A harness that waits on `127.0.0.1` while the arm listens on `eth0` reports "failed to
   start" for a server whose own log says it is ready.
3. **Pin by physical core.** `0-7` on a 6-core-with-SMT machine is four cores and both hyperthreads
   of each, not eight cores.
4. **Refuse to run when a stray server is alive.** One leaked `volucer` moved every number by ~40%
   and looked like arm variance.
5. **Discard the first round**, and report the median of the rest; round one was 30–60% low.
6. **Give the direct arms their own `BIND`.** An origin *behind* Volucer stays on loopback on purpose
   — routing that hop over the LAN would add a network round trip to the thing under test.
7. **Vary the front-end's thread count before blaming the backend.** If an arm's rate moves with
   `[server] threads` while its own concurrency limit is fixed, the backend is parking a runtime
   thread it should be yielding. That single test — four runs, one variable, no code — is what found
   the 32–44% regression documented above, after three attempts had explained the same symptom as
   "the dispatcher is expensive".
8. **Compare only within one session.** ePHPm alone answered 83k on one day and 45k on another on
   this rig with nothing changed in either binary. A rate quoted across sessions is not a
   comparison; a ratio from an interleaved run is.
9. **Name the binary explicitly.** `~/bench-env.sh` exports `VOLUCER` to a build that predates this
   backend, and the harness honours `${VOLUCER:-...}` over its own default — so a whole three-arm run
   silently measured only the two arms that do not need this kind. The embedded arm "failing to
   start" with `unknown variant 'embedded_language'` in its log was the only sign.
10. **Match the concurrency, and write `N` in the table.** A worker lane and a `php-fpm` thread are
   both one concurrent interpreter, so the arms must run the same count. An earlier version of the
   worker-mode table compared worker arms at 4 against `per_request` arms at 12 and reported the
   ordering as a property of the mode; held equal, `worker` wins in both stacks at every
   concurrency, which is the only ordering the work per request allows.
11. **Read `Requests/sec`, not the request count.** `wrk` prints both on adjacent lines —
   `225,061 requests in 10.02s` beside `Requests/sec: 22452.85` — and they differ by the duration.
   A count in a rate column produced a 225,080 cell whose real rate was ~22k, and it was believed
   for three rounds because it was the only number that contradicted the model. If one cell
   disagrees with the physics of the mode, suspect the cell.

### Where the module comes from

The PHP module is built and shipped by the
[plugin repository](https://github.com/sailantis/volucer-php-plugin),
one package per PHP version and target. Volucer's binary contains no PHP headers, no PHP
libraries and no reference to a PHP version: it loads a module and asks it what it is.

The loader `dlopen` with global visibility, the ABI check, complete symbol resolution and the
safe request/response types is `crates/volucer-module` in this repository. It is
language-neutral by construction: it knows a request, a response and a versioned ABI, and nothing
about PHP. Its own tests run against a fixture module this workspace builds, so they need no
interpreter on any platform.

### A package: what it says, and what it must contain

A plugin package is one directory per version and target, with a `plugin.toml` whose fields are all
facts about a specific build:

```toml
abi = "1.0"                 # the module ABI this package implements
kind = "language"
language = "php"
runtime = "8.5.13"          # exact, not a minor — see below
target = "x86_64-unknown-linux-gnu"
threading = "zts"           # or "nts" — see below

module = "volucer_php.so"   # and/or `host = "volucer-php-host"`
php_api = 20250925
zend_module_api = 20250925

capabilities = ["embedded", "worker", "per_request"]
```

**An artifact follows from a capability, in both directions.** `embedded` obliges a `module`,
`isolated_host` obliges a `host`, and an artifact no capability would select is refused because it is
always a mistake. `Manifest::validate` enforces that plus the things a file cannot:

- A PHP package must declare `php_api` and `zend_module_api`. A version string cannot stand in: two
  8.5 builds with different module APIs share no extensions.
- No path may escape the package. A manifest is untrusted input, and one naming `../host` would be an
  installer executing a file of its choosing.

### `threading`: a fact to compare, not a note to record

`threading = "zts"` or `"nts"` states which engine the package contains, and `verify` compares it
against what the module reports from `vm_identity`. The two are different ABIs, not two settings of
one:

- **A module must be ZTS.** It serves several lanes inside this server's address space, and a
  non-thread-safe engine has one interpreter, one output buffer and one set of SAPI globals for the
  whole process. Lanes would share them, and the symptom is a response that is occasionally another
  request's body — intermittently, under load, never in a single-threaded test.
- **An isolated host may be NTS.** One interpreter on one thread is exactly what NTS means, and it is
  what distributions ship, so it is the build that can load *their* extensions. A host process is
  single-threaded by construction, which makes NTS not merely allowed there but the useful choice.

Absent means "not stated" and is not a finding: a package written before the field existed must keep
verifying, and guessing for it is how a wrong answer gets installed. A package whose claim
contradicts its binary is reported by `verify` as a `ThreadingMismatch` naming both sides.

### The engine must sit beside the module

The module is linked with an rpath of `$ORIGIN` (`@loader_path` on macOS), so the loader looks for the
engine in the module's own directory and nowhere else. A package that puts the engine one level down
works on the machine that built it and fails everywhere else.

Windows needs the flag rather than the rpath, and needed it too. The loader passes
`LOAD_WITH_ALTERED_SEARCH_PATH`, because `LoadLibraryExW(path, NULL, 0)` resolves a DLL's dependencies
against the **process** search order and not the DLL's own directory — so an engine sitting correctly
beside the module was still not found unless the build machine already had PHP on `PATH`. Measured:
the engine loaded from that directory and the module did not, with `ERROR_MOD_NOT_FOUND`; with the
flag the module loads on its own, and this workspace's suite passes with no PHP directory on `PATH`.

### Verifying a package against its binary

A manifest can be internally consistent and still describe a different build. `volucer_module::verify`
**loads the module** and compares what it reports against what the package claims:

| Check | Catches |
|---|---|
| the module opens | a missing transitive dependency, a wrong architecture, a truncated file |
| `runtime` vs `vm_identity` | a package assembled from an SDK other than the one it names |
| `zend_module_api` vs the module's own | extensions compiled for one API, shipped beside another |
| the file is a shared object | a placeholder or a text file with the right name |
| the engine is beside it | the package that only works where it was built |

```text
cargo run -p volucer-module --example verify-package -- /opt/volucer/plugins/php-8.5.13
```

`volucer plugin verify` checks the package's `SUMS` file (every file matches its digest, nothing is
missing and nothing is unlisted) without loading the module. `volucer plugin sums <package-dir>`
writes that file, and `volucer plugin install <package-dir> <root-dir>` verifies a package and
installs it atomically as `<root>/<language>-<runtime>`:

```text
volucer plugin sums    out/php-8.5.14                          # write SUMS
volucer plugin verify  out/php-8.5.14                          # check checksums
volucer plugin install out/php-8.5.14 /opt/volucer/plugins    # verify, then move in
```

The installer refuses a package with a missing, corrupted or unlisted file, refuses a target
directory that already exists rather than overwriting it in place, copies into a sibling staging
directory, verifies the copy and only then renames it into place.

`volucer check` runs the same code for every `embedded_language` backend whose directory contains a
`plugin.toml`, and **fails** rather than warning. Every preflight warning above is a legitimate
intermediate state on the way to a working deployment; a package whose manifest disagrees with its own
binary is a deployment that installs cleanly and breaks a page later. A configuration naming a bare
`.so` with no manifest is left alone — that is a valid install with nothing to cross-check.

### Saying which interpreter you meant

`module` is a **path**, so by itself it accepts any build placed there. Two failures follow from that,
and both are silent until a page is broken:

- A plugin directory replaced by a different PHP version loads cleanly and serves traffic with an
  engine nobody chose, including one left behind by a failed rollback.
- The right engine beside the wrong extensions. `extension_dir` names a directory of shared objects
  compiled against **one** Zend module API; an engine built against another will fail to load them,
  or — for an extension that resolves Zend symbols — load them against the wrong engine.

`expect_version` and `expect_module_api` close both gaps:

```toml
[backends.app]
kind = "embedded_language"
module = "plugins/php-8.5.13/volucer_php.so"
expect_version = "8.5.13"
expect_module_api = 20250925
```

Both are optional, are compared against the module's **own** report from `vm_identity`, and are
checked **before the engine starts** — `load_expecting`, not `load` followed by a check. That
ordering is what makes them useful: one engine per process means a wrong one that started cannot be
replaced without restarting the listener, so a check after `start` would be a check too late.

`expect_version` is an **exact** match, not a prefix. `"8.5"` is refused by `validate`, because it
would accept `8.5.1` and `8.5.13` alike — the two an extension cannot tell apart, and the reason a
package pins the full version. `expect_module_api` is the number that actually decides whether an
extension loads; `php -i` reports it as "Zend Module Api".

A mismatch is a startup failure that names both numbers:

```text
ERROR volucer: backend "app" is misconfigured: plugins/php-8.5.13/volucer_php.so
report version "8.4.2", and the configuration expects "8.5.13"
```

`volucer check` reports which of the two states a deployment is in, because the unarmed one is the
more useful warning: a configuration that pins nothing loads whatever package is at `module`.

### The crash this backend trades away, and the test that pins it

Every other backend here loses a process and keeps serving: a `worker` slot dies and the pool
replaces it, an `attach` child dies and the supervisor restarts it. An `embedded_language` backend
cannot, because the interpreter is inside the listener's address space.

That trade is documented in three places and, until recently, **no test could fail if it stopped
being true** — the plausible failure is not "the crash stopped crashing" but somebody adding a
`catch_unwind` at the ABI boundary, which would make every operator-facing warning false while
leaving the suite green.

`crates/volucer/tests/serve/embedded_crash.rs` therefore spawns `volucer serve` and drives
`/crash.fixture` through the fixture, which calls `process::abort()` where a real module would be
returning from a native extension. It asserts three things in order: that a normal request answers
first (so a server that never started cannot be mistaken for a crash), that no `200` comes back from
the crashing request, and that the process exits **abnormally** — by signal, on Unix. Both halves were
verified by sabotage: disabling the crash in the fixture fails it, and *containing* the crash as a
bailout fails it too, which is the regression the test exists for.


## Worker mode: one boot per lane instead of one per request

Everything above describes the **`per_request`** mode, which is the default: PHP's whole request
lifecycle — `php_request_startup()`, the script, `php_request_shutdown()` — runs for every HTTP
request. That is the `php-fpm` model, and it means an application's bootstrap (autoload, container,
routes) is paid once per request.

`mode = "worker"` inverts control. The entrypoint boots **once per lane**, inside one resident PHP
request, and loops:

```toml
[backends.app]
kind = "embedded_language"
module = "plugins/php-8.5/volucer_php.so"
request_timeout = "30s"
lanes = 4
mode = "worker"
entrypoint = "public/worker.php"
```

```php
<?php
$kernel = new App\Kernel();          // once per lane, never per request
$kernel->bootstrap();

while (($request = \Volucer\Worker\take_request()) !== null) {
    $response = $kernel->handle($request);
    \Volucer\Worker\send_response($response->status, $response->headers, $response->body);
    $kernel->cleanup();              // request-scoped reset is the application's
}
```

`take_request()` blocks until a request is routed to that lane and returns `null` when the lane
should stop. `send_response()` takes a status, a header map and a body; a header value may be a list,
which becomes one header line per element (the PSR-7 shape, so a repeated `Set-Cookie` survives).

### What the envelope carries

The envelope handed to the script exposes the request without copying it:

| Method | Returns |
|---|---|
| `method()` | `"GET"`, `"POST"`, … |
| `path()` | The path, without a query string |
| `uri()` | The whole target, path and query |
| `queryString()` | The raw query string, without the leading `?` |
| `contentType()` | `?string` — `null` and `""` are kept distinct |
| `cookieHeader()` | `?string` — the raw `Cookie` header |
| `body()` | The raw body, the same bytes `php://input` would read |
| `headers()` | `array<string, string>` of request headers |
| `serverVars()` | `array<string, string>` of `$_SERVER` entries |

Parsed query and body are deliberately absent: `parse_str()` and the framework's own body parsing do
them better than a second implementation here would, and an envelope that stashed a parsed copy would
put an allocation per request on the path the mode exists to make cheap.

### What the mode requires of the application

A resident request is not reset for you. `php_request_shutdown()` is what clears the SAPI output,
headers, status, output buffers and the error high-water mark, and this mode never calls it between
requests — so the module performs that reset itself at the top of every iteration. Measured, in
`volucer-php-plugin`'s conformance suite: a `Set-Cookie` from request 1 does not appear on request 2,
a `404` from request 2 does not become request 3's status.

What nothing can reset is **your application's own state**, because that is what you asked to keep.
An object that accumulates request data on a resident instance will leak it into the next request.
That is why `volucer check` prints the scope:

```
app: embedded-language (default)
  per-request reset: no (application-scoped worker)
```

### Why `entrypoint` and `mode` must agree

Both mismatches are refused rather than warned about:

- `mode = "worker"` without `entrypoint` has nothing to boot.
- `entrypoint` with the default `mode` would serve the application one request at a time, with a
  bootstrap each — which *works*, and is exactly the problem worker mode exists to fix.

### Measured

12-core Xeon, load generator on a separate 8-core host, interleaved rounds, the same application and
the same PHP 8.5.13 build in every arm, `wrk` 10s, warm-up discarded:

**Concurrency is held equal across all four arms, and that is what makes the rows comparable.** A
lane and a thread are both "one concurrent interpreter", so `N` is the same number on both sides of
every row; two rounds each, mean reported.

| | N | c=32 | c=128 | p50 @c=128 | cores @c=128 |
|---|---:|---:|---:|---:|---:|
| ePHPm `per_request` | 8 | 43,187 | 44,219 | 2.81 ms | 5.49 |
| ePHPm `worker` | 8 | 90,407 | 105,001 | 1.16 ms | 5.75 |
| Volucer `per_request` | 8 | 29,664 | 33,268 | 3.66 ms | 5.52 |
| **Volucer `worker`** | 8 | 83,673 | **115,717** | **1.02 ms** | 4.86 |
| ePHPm `per_request` | 12 | 42,405 | 45,176 | 2.70 ms | 5.79 |
| ePHPm `worker` | 12 | 88,772 | 109,680 | 1.09 ms | 5.85 |
| Volucer `per_request` | 12 | 29,465 | 33,388 | 3.62 ms | 5.50 |
| **Volucer `worker`** | 12 | 77,013 | 106,701 | 1.09 ms | 5.37 |

**Worker mode is faster than `per_request` in both stacks, at every concurrency measured** — which is
the only ordering that is physically allowed, since a resident worker does strictly less work per
request. ePHPm gains 2.1× and 2.4× from the mode; this backend gains 2.8× and 3.5×.

**Worker to worker, across the whole sweep:** 0.93× and **1.10×** at N=8, 0.87× and 0.97× at N=12 —
ahead at c=128 with N=8, level at N=12, behind at c=32. p50 at c=128 is *better* than ePHPm's
(1.02 ms against 1.16 ms) while using less CPU (4.86 cores against 5.75).

**`per_request` to `per_request`:** 0.69× and 0.75× at N=8, 0.70× and 0.74× at N=12. That is the
real size of the remaining gap — not the 0.31× an earlier version of this table reported, which was
a harness artifact (see the measurement rules below).

### Where the `per_request` gap is, and where it is not

The gap was profiled rather than guessed, and it is **not** the dispatch path this backend was
written to optimise. Three measurements localise it:

**1. At one lane, with one connection, there is no queueing to blame.** `wrk -c1` against a single
lane makes the client the only source of concurrency, so p50 is the full server cost of one request:

| one lane, conc=1 | p50 | CPU per request |
|---|---:|---:|
| this backend `worker` | 217–226 µs | |
| ePHPm `worker` | 203–204 µs | |
| this backend `per_request` | 353–366 µs | 204–220 µs |
| ePHPm `per_request` | 264–286 µs | 163–165 µs |

Two things follow. **Worker mode is at parity even here** (217 against 203 µs), so nothing about the
in-process call or the lane hand-off costs meaningfully more than ePHPm's. And the whole
`per_request` deficit is the **request lifecycle**: 2.2× ePHPm's, a constant ~41 µs of CPU per
request, not a scaling effect.

**2. The lifecycle gap does not scale with the application's bootstrap.** Against a framework page
and a `<?php echo` page, single lane, conc=1:

| | framework page | trivial page |
|---|---:|---:|
| this backend | 329 µs | 296 µs |
| ePHPm | 287 µs | 230 µs |

The 33 µs the framework adds is *less* than ePHPm's 57 µs, so the bootstrap is not where the deficit
lives — and against the trivial page this backend is still 66 µs behind ePHPm, up from 42 µs. If the
bootstrap were the cause the ratio would shrink on the trivial page; it grows.

**3. It is not a hotspot, and it is not the queue.** Profiling at 4 and 12 lanes produced the same
symbol profile to within a point or two, with PHP at 35.8% and 36.1% of samples and no function
moving by more than 0.3%. A growing hotspot would look nothing like that.

The one part of the gap this backend does own is **concurrency scaling**. With connections equal to
lanes — so the hand-off is never under pressure — per-lane throughput falls for both stacks as lanes
rise, because 12 resident interpreters on 6 physical cores contend for one memory bandwidth:

| | 4 lanes, conc=4 | 12 lanes, conc=12 |
|---|---:|---:|
| ePHPm per-lane rps | 3,144 | 2,137 (−32%) |
| this backend per-lane rps | 2,510 | 1,642 (−35%) |
| **ratio** | **0.78×** | **0.76×** |

So roughly a quarter is lost at one lane and at twelve alike — the same defect at both, a flat
per-request cost, which is why fixing lanes does not fix it. Confirmed separately: lanes 4 → 12
moves this backend 36.6k → 33.2k while ePHPm moves 39.2k → 45.1k, so ePHPm converts added
concurrency into throughput and this backend does not.

**Where the 41 µs is, measured with a timer rather than a sampler.** `perf` cannot resolve a 41 µs
constant on this rig, so the shim was temporarily instrumented with `CLOCK_MONOTONIC` around each
phase and a per-window average printed to stderr. One lane, conc=8:

| phase | trivial page | framework page |
|---|---:|---:|
| `php_request_startup()` | 9.6 µs | 9.1 µs |
| the script | 4.6 µs | **53.8 µs** |
| `php_request_shutdown()` | 3.4 µs | 5.0 µs |
| **whole call** | **14.6 µs** | **63.1 µs** |

Both hypotheses this section used to name are **refuted**, and one of them was mine:

- **The allocator is not it.** `USE_ZEND_ALLOC=0` made `per_request` *worse* (252 µs against 204 µs
  of CPU per request at one lane), so the Zend MM is not the constant.
- **The lifecycle is not it either.** Startup and shutdown are ~12–14 µs together and barely move
  between the two pages. `per_request` is not paying a large fixed cost per request; it is paying for
  *the script*, and only where the script is expensive.

**What the timer does show is a real, fixable inefficiency: our script costs 11.5× the trivial page
where ePHPm's costs 4.2×** (53.8 µs against their ~27 µs by the same subtraction). The lifecycle
being cheap is good news — it means the work to optimise is the request environment the application
sees at startup, not the setup/teardown around it.

**Two caveats, stated because this page has been wrong before.** The timer is an average of what runs
on the lane; at conc=8 the *measured* 63 µs against a p50 of ~674 µs means about 90% of a request's
wall time is outside the call — the hand-off and scheduler latency — which the timer cannot see and
which the single-lane CPU figures do cover. And the instrumentation had to be validated before it
could be believed: the first version divided a 200-request window sum by the *cumulative* request
count, so a deliberately slow `usleep(10000)` page read as 2020–3366 µs instead of 10,000. Only after
fixing the divisor did it read 10,099 µs. A probe that is never checked against a known input is how
this section's earlier numbers went wrong.

**What to look at next, in order:** the script phase for the framework page — 53.8 µs against 27 µs
is the whole remaining gap in the call — and the hand-off, which the conc=8 numbers say is the
majority of latency but is *not* what makes `per_request` slower than `worker` (worker has the same
hand-off and is faster). Those are different problems and should not be fixed in one change.

### The script phase, isolated: it is the request environment, not the lifecycle

The phase timer pointed at the script, so the next step was to remove the script from the equation.
Same four arms, same concurrency, once against the framework page and once against a `<?php echo`
page — so the difference between the two columns is exactly what an application's boot costs:

| per-lane rps | framework page | trivial page | cost of the boot |
|---|---:|---:|---:|
| ePHPm `per_request` | 1,955 | 3,181 | 1,226 → **0.31 ms per request** |
| this backend `per_request` | 1,525 | 2,442 | 917 → **0.36 ms per request** |
| ePHPm `worker` | 3,729 | 3,685 | ~0, as designed |
| this backend `worker` | 3,207 | 3,193 | ~0, as designed |

Read the two `per_request` rows together and the conclusion is unavoidable: **both stacks pay about
the same boot per request** (0.31 against 0.36 ms, a 17% difference), and both `worker` rows confirm
the boot is zero when it is moved out of the request.

**So `per_request`'s deficit against ePHPm is not a bootstrapping problem at all.** It is the *same*
deficit as `worker`'s: ~0.88×, present at equal concurrency, with the boot removed from both sides.
The gap is one thing — the cost around the interpreter — and the mode is a second, much larger
variable (2.1× here, and 2.4× for ePHPm) that happens to dominate whenever an application has a boot.

**This also corrects the framing of the `per_request` comparison in the table above.** The 0.69–0.75×
figure was measured when the arms were effectively oversubscribed; at equal concurrency with a real
application the honest number is **0.78×**, and against a trivial page it is a wash at low concurrency
(0.95× at 4 lanes, 0.76–0.77× at 8 and 12). `per_request` scales worse than ePHPm's, which is the
concurrency-scaling defect already described, not a per-request one.

**Refuted along the way, each by measurement rather than argument:** the Zend MM allocator
(`USE_ZEND_ALLOC=0` makes it *worse*, 252 µs against 204 µs of CPU per request); the PHP lifecycle
(startup plus shutdown are 12–14 µs and barely differ between the two pages); and the request
environment (18 `$_SERVER` entries against ePHPm's 20, 417 bytes against 444 — near-identical, so
`$_SERVER` construction is not it either).

**A fourth, and the most tempting: "ePHPm answers before it tears down."** That is true — ePHPm sends the
response on its oneshot and only then calls `php_request_shutdown()`, in php-fpm's
`fastcgi_finish_request()` order. It looks like a free win, and it is not the same comparison:

- **`register_shutdown_function()` callbacks and the output-buffer flush must run before the response is
  captured**, in both stacks and for the same reason: `ob_start(); echo "hi";` otherwise returns an
  empty body, and a page that writes from a shutdown function would lose it. ePHPm's own architecture
  document lists that as step 8 of its request, ahead of capture.
- What ePHPm defers is only `php_request_shutdown()`: destructors, extension `RSHUTDOWN`, INI restore.

Measured, and this is the number that settles it: a page whose *shutdown function* slept one second
reported a **1.000 s p50** through this backend — and would report it through ePHPm too, because that
callback precedes capture in both. The deferrable part is the ~5 µs this page already attributes to
shutdown, so deferring it is a latency win of that size, bought with an ABI capability, a new optional
entry point, and an obligation that the request's buffers outlive the call. Built, measured, and
**reverted** as a poor trade rather than shipped because it sounded right.

### What the host spends around the interpreter

Every instrument so far measured *inside* PHP — the shim's phase timer covers
`php_request_startup`, the script and `php_request_shutdown`, and those sum to about 68 µs of a
request the two stacks differ on by 48 µs of CPU. So the remaining candidate was never in the
interpreter: it is the work this server does to hand a request in and take an answer out.
`crates/volucer-server/tests/embedded_response_cost.rs` measures it, on the release build, with a
twenty-entry environment:

| stage | allocations | time |
|---|---:|---:|
| `Request::clone` into a job | 40 | 1,225 ns |
| `params::pairs` (borrowed) | 1 | 351 ns |
| `RequestView::build` | **95 → 21** | **3,358 → 1,046 ns** |
| `response::render` (10 headers, 12 KB) | — | 1,112 ns |
| of which the CGI re-parse | — | 350 ns (31%) |

The `RequestView` row is the one that moved, and it took two changes rather than one because the first
left half the cost behind. Three shapes were measured for the same twenty-entry request:

| how the environment crosses | allocations | time |
|---|---:|---:|
| a `CString` per name and value, then copied again into pairs | 95 | 3,358 ns |
| one arena per build, built from owned `String`s | 51 | 1,831 ns |
| one arena packed as the entries arrive | 21 | 1,046 ns |

**The re-parse was the documented "first candidate", and it is refuted as the explanation.** It is 350 ns
— a third of `render`, but 0.03% of a 41 µs gap. It stays, because it is what keeps one answer to
"a bare `Location` means 302" rather than two.

**The hand-in was the real cost, and most of it was unnecessary.** The ABI carries an explicit length
beside every name and value — the header says so: *"Not NUL-terminated; `name_len` is authoritative"* —
so a `CString` allocation per name and per value was buying nothing the contract required. Packing each
list into one buffer with a terminator after every part took **95 allocations down to 51 and 3,358 ns
down to 1,831 ns**; the same change is applied to worker mode's `Handoff`, which had the same shape.

The other half was the builder. `server_pairs` held `Vec<(String, String)>`, so every name and value was
copied into an owned `String` and then packed again — two copies of the whole environment. Packing as
the entries arrive took the rest: **51 down to 21, 1,831 ns down to 1,046 ns**. The offsets are `usize`
positions rather than pointers precisely because the arena still moves — into the view, and while the
vector grows — and only `build` turns one into a pointer.

The terminators are kept even though the contract does not require them, and that was checked rather
than assumed: removing them entirely still passes the whole suite, because every consumer reads by
length. They stay because a C reader expects them and because the cost is two `push` calls.

Verified against real PHP 8.5.13 on the rig, not only the fixture: `every_server_entry_reaches_the_
interpreter_intact` asserts a plain entry, a value containing spaces and punctuation, a 300-byte value
and an empty value all arrive as whole lines. It compares **whole lines rather than `contains`**, which
matters — the first version used `contains` and passed even when every reported length was one byte
short. Shortening the lengths by one now fails it with `"VOLUCER_A=shor"`, so it is a regression test
rather than a restatement.

**The end-to-end share is now measured**, on a rig where the generator cannot steal the server's cores —
see the next section. The short version: `per_request` sits at 0.71–0.75× of ePHPm and is flat across
concurrency, and `worker` is at parity (0.87 / 0.93 / 1.015).

**What is left is `Request::clone` into the job, at 40 allocations and 1,225 ns** — now the largest single
stage, and the one this page has not addressed. `EmbeddedPool::request{,_async}` takes `&Request` and
clones it so the job owns one; both callers hold a reference, so removing the copy needs the dispatcher
to hand over ownership rather than a borrow. That is a change to the call path, not to this backend's
internals.

### The end-to-end measurement, with the generator on its own host

Everything above is a microbenchmark, and the honest question about a microbenchmark is whether it shows
up end to end. It does not have to be measured by guessing: put the generator on a **different machine**
and the number means what it says.

That is `192.168.9.138` (server, 12 cores, taskset `0-7`) and `192.168.9.139` (generator, 8 cores,
`wrk -t6` on `taskset 0-5`), **0.26 ms apart on the LAN**. Three interleaved rounds, a discarded warm-up
each, the same application and the same PHP 8.5.13 build in every arm. All four arms at
`lanes`/`concurrency = 8`:

| | c=32 | c=64 | c=128 | p50 @c=128 | p99 @c=128 |
|---|---:|---:|---:|---:|---:|
| ePHPm `per_request` | 46,500 | 51,740 | 51,591 | 2.37 ms | 3.92 ms |
| this backend `per_request` | 33,740 | 36,574 | 38,777 | 3.08 ms | 6.78 ms |
| ePHPm `worker` | 93,300 | 118,183 | 125,256 | 0.95 ms | 1.87 ms |
| **this backend `worker`** | **81,249** | **110,319** | **127,173** | **0.92 ms** | 2.38 ms |

**Two findings, one of which closes a question this page has carried for a long time.**

1. **`worker` is at parity, and at high concurrency slightly ahead.** Ratio 0.87 / 0.93 / **1.015**, and
   p50 is *lower* than ePHPm's at c=128 (0.92 against 0.95 ms). p99 was worse (2.38 against 1.87) at the
   time of that run, which turned out to be thread oversubscription rather than anything this backend
   does — see *The tail in worker mode* below, which removes it and lands **1.40–1.59 ms against
   ePHPm's 1.69–1.92** with throughput ahead on every measure. This is the answer to "would embedding
   PHP ever justify itself" — in the mode that matters, it does, and the earlier parity claim is now
   confirmed on a rig where the generator cannot steal the server's cores.

2. **`per_request` is 0.71–0.75×, and it is flat across concurrency** — 0.726, 0.707, 0.752. Volucer
   gains 38,777/33,740 = **+15%** from c=32 to c=128 while ePHPm gains **+11%** and then *stops*
   (51,740 → 51,591). So this is not a scaling defect in either stack; it is a flat per-request cost, and
   the ~1 µs of hand-in removed above is part of closing it, not all of it.

**Why this table is worth more than the ones before it:** the load generator shared the host in every
earlier run, so `wrk` competed with the server for the same cores and the absolute numbers moved with
that contention. Here `wrk` has six whole cores on another machine, and the repeatability shows it —
across three rounds no arm moved by more than 6%, where the same-host runs scattered by 20% or more.

### A table that was wrong, and how

An earlier version of this section showed ePHPm's `per_request` at **124,103 / 225,080** and beating
its own `worker` at 144,839. Two independent errors produced that, and both are worth recognising
because each is easy to repeat:

1. **The arms ran different concurrency.** The `worker` arms were configured with `concurrency = 4`
   and the `per_request` arms with `concurrency = 12`, because a worker lane and a `php-fpm` thread
   are different things to different configurations. At an *unmatched* N the row ordering says
   nothing but which arm was given more interpreters.
2. **A request count was read as a rate.** `wrk` prints both, and they differ by the run duration:
   `225,061 requests in 10.02s` beside `Requests/sec: 22452.85`. The 225,080 cell is the first
   number; the rate it belonged to was ~22k. No run recorded on this rig produced more than 110k on
   the framework page, in any arm, at any concurrency.

The tell should have been the shape rather than the digits: a worker boots once per lane and pays a
bootstrap once, so a `per_request` arm outrunning a `worker` arm at matched concurrency is not a
surprising result to be explained — it is a contradiction to be investigated.

### The tail in worker mode: it was thread oversubscription

**`worker` in this section is `embedded_language`'s `mode = "worker"` — a memory model, not the
`worker` *backend*.** The distinction is what produced the mislabelled 2.4% above: *this backend*
in these tables is always `embedded_language`, and *ePHPm `worker`* is ePHPm's equivalent resident
mode. No transport appears in this section at all, which is why its numbers are ~150k while the
`worker` **backend** on the same host reaches ~75k.

The end-to-end table above left one honest difference: at c=128 this backend's p50 is *better* than
ePHPm's (0.92 against 0.95 ms) while its **p99 is worse** (2.38 against 1.87). A rate comparison hides
that, so it was investigated on its own. It turned out to be a scheduling problem rather than a cost of
embedding PHP, and the fix is two changes: a lock-free queue, and a thread-count default.

**First, it is stable and it is real.** Rotating which arm runs first across three rounds, both arms on
all 12 cores so neither is starved:

| | rps | p50 | p90 | p99 |
|---|---:|---:|---:|---:|
| ePHPm `worker` | 151,735 | 0.78 ms | 1.14 ms | 1.68–1.75 ms |
| this backend `worker` | 150,882 | **0.77 ms** | 1.19 ms | **1.97–2.02 ms** |
| a static file, no interpreter | 230,481 | 0.48 ms | 0.78 ms | 1.50–1.58 ms |

Equal rate, equal-or-better median, worse tail — and the static arm proves the front-end alone is not
the source, since with no backend at all it reaches 230k at a *lower* p99 than either.

**Second, it is not execution, and it is not lane capacity.** A temporary phase instrument in the request
path (an env-gated histogram, measured and then reverted) split each request into four spans at 8 lanes,
c=128:

| span | p50 | p90 | p99 |
|---|---:|---:|---:|
| queue wait, from submit to a lane taking it | 146 µs | 367 µs | 597 µs |
| execution, lane taking it to answer handed back | 15 µs | 32 µs | 75 µs |
| wake, from answer ready to the caller resuming | 24 µs | 145 µs | 393 µs |
| **total inside the backend** | **166 µs** | **389 µs** | **630 µs** |

**The interpreter is 75 µs at p99.** Nine tenths of the backend's own tail is the two spans on either
side of it — waiting to be picked up, and waiting to be resumed after the answer already exists. Both are
scheduling, and neither is arithmetic that can be optimised away.

Four measurements pin down what it is **not**:

- **Not lane capacity.** 4, 6 and 8 lanes at c=128 gave p99 2.43, 2.33 and 2.34 ms — flat. Adding lanes
  changes throughput (120k → 128k) and barely touches the tail, so requests are not waiting because no
  lane exists.
- **Not runtime thread count, and this one is the interesting result.** 8, 16, 32 and 64 runtime threads
  gave p99 2.33, **2.78**, **2.86**, **2.96 ms** — monotonically *worse*. More threads means more of them
  contending for 12 cores, which confirms the direction of the mechanism even though it does not explain
  the whole gap.
- **Not CPU saturation.** This is the measurement that rules out the obvious explanation, because the
  obvious explanation has the wrong sign: measured through `utime+stime` per completed request, **this
  backend uses 59–60 µs of CPU per request and ePHPm uses 70 µs**. We do 15% *less* work and still have
  the fatter tail, so it is not "we are closer to the ceiling".
- **Not the front-end.** Volucer proxying to the *same* ePHPm as an `upstream` is far worse — 70,215 rps
  at p99 4.0 ms — so Volucer's front-end is not what costs the embedded path its tail. The embedded path
  does better than that through a different code path entirely.

**First hypothesis: the shared queue lock, which was real but was not the tail.** ePHPm has no shared
hot lock in the request path — one thread serves one connection — while this backend kept its jobs behind
a single mutex. The instrument measured that mutex directly: **acquired in 0 µs at p90, but 534 µs at p99
on submission and 356 µs at p99 on a lane taking work**, with 5,390 submissions and 3,369 lane takes
waiting a millisecond or more in one 10 s run. That distribution is a lock *convoy*: a holder
descheduled mid-critical-section, and everyone else waiting a scheduler slice for a mutex that is
otherwise free.

It was replaced with a lock-free bounded ring ([`ring`](../crates/volucer-server/src/embedded/ring.rs),
Vyukov's bounded MPMC queue: producers and consumers reserve positions with one `compare_exchange_weak`
and never hold anything while they work). The result was the first half of the answer and a correction:

| | rps | p50 | p99 |
|---|---:|---:|---:|
| ePHPm `worker` | 151,735 | 0.78 ms | 1.70 ms |
| this backend, mutex queue | 154,281 | 0.735 ms | 2.07 ms |
| this backend, lock-free ring | 155,468 | 0.735 ms | **2.07 ms** |

**+6% throughput, and the tail did not move at all.** So the convoy was real and worth removing on its
own terms — it is why adding *threads* made things worse — but it was not what separated the two stacks'
p99.

**The actual cause: time spent waiting to be scheduled, not work.** A phase split of the ring version
showed where the backend's time went at 8 lanes, c=128: `queue_wait` p50 146 µs → **72 µs** (halved, so
the queue did get faster), `execute` 15 µs, `wake` 24 → 43 µs, total p50 166 → **92 µs**. Every internal
span improved, and the client's p99 did not — because the internal numbers cannot see the scheduler.

Attributing CPU per thread group explains both the curve and why it is not a capacity problem. **CPU per
request is constant at every thread count** — 57.6 µs/request of actual execution at both 7 and 12
threads — so no setting does more or less work. What changes is how long each request waits for a CPU:

| `[server] threads` | rps | on a CPU | **waiting for one** | cores kept busy |
|---:|---:|---:|---:|---:|
| 4 | 119,984 | 90% | 10.0% | 6.97 |
| 6 | 168,546 | 86% | 14.1% | 9.80 |
| **7** | **173,800** | 80% | **20.1%** | **10.13** |
| 8 | 171,406 | 75% | 25.2% | 9.95 |
| 12 | 156,847 | 65% | **34.7%** | 8.14 |

Per completed request that is **14.4 µs of scheduling delay at 7 threads against 30.7 µs at 12**, with the
same 57.6 µs of work.

**This refutes the explanation this page first gave, and the refutation is the useful part.** The claim
was "20 runnable threads on 12 cores, so every hand-off waits for a core". If that were the mechanism,
the process should be *most* efficient when runnable threads ≈ cores — but at **4 threads the process has
exactly 12 runnable threads on 12 cores and is the worst configuration measured** (112k rps), while at 12
threads there are 20 runnable threads and the process uses only **8.1 of 12 cores**, leaving four cores
idle. CPU exhaustion cannot explain leaving capacity unused. What the numbers show is lost *utilisation*:
a request needs a runtime thread and a lane resident at the same time, and a woken thread that has to
wait behind an unrelated runnable thread lengthens the request's own critical path without occupying a
core itself.

Two consequences worth keeping:

- **ePHPm does not face this by construction.** One thread serves one connection end to end, so there is
  no second thread to be woken and no placement to get wrong — which is why it tolerates 31 threads.
- **The curve is a plateau, not a peak.** 6, 7 and 8 threads all land within 6% of each other, and the
  penalty is asymmetric: too few runtime threads starves the front-end (4 threads costs 31%), while too
  many mostly costs tail latency. A default should sit on the plateau, not at its best point.

Sweeping `[server] threads` with the lane count fixed gives the plateau's shape:

| `[server] threads` | 4 lanes: rps | 8 lanes: rps | 12 lanes: rps |
|---|---:|---:|---:|
| 4 | 141,205 | 116,156 | 121,543 |
| 6 | **172,817** | 164,489 | 167,334 |
| 8 | 170,864 | **169,574** | **170,677** |
| 10 | 143,726 | 164,415 | 167,631 |
| 12 | 141,566 | 157,520 | 162,097 |

**The optimum barely moves with the lane count** — 6 to 8 threads whether there are 4 lanes or 12 — so the
lane count is not what sets it, and `cores / 2` sits inside the plateau in every configuration measured.
That is a weaker claim than a fitted formula and it is the one the data supports.

**Confirmed on a second machine with half the cores, which is what made the rule stop looking like a
coincidence.** Everything above is a 12-core host. The obvious objection is that six threads won because
twelve cores happen to suit six, so the rule was tested on a genuine 6-core laptop (a Ryzen 5 7500F
exposed without SMT, six threads, no hyperthreading): if the optimum were absolute it would stay at 6,
and if it were half the cores it would fall to 3.

That laptop throttles, settling about 240 s into load, so it was measured at steady state rather than in
its turbo window: 300 s of load first, then each configuration in rotated order with 20 s of load before
each measurement so the package could not cool and re-boost. Sampled clocks confirm it — the warm-up ran
at **3.97 GHz and 123,977 rps**, every measurement below at **3.0–3.1 GHz**.

| threads | rps (mean of 3) | spread | p99 |
|---:|---:|---:|---:|
| 2 | 100,372 | 4.2% | 1.21 ms |
| **3 (`cores / 2`)** | **118,467** | 1.7% | **1.15 ms** |
| 4 | 116,784 | 1.0% | 1.36 ms |
| 6 (one per core) | 112,070 | 0.5% | 1.48 ms |

**Half the cores wins again, on a different core count and a different CPU**, and the *shape* repeats
exactly: p99 climbs monotonically with thread count (1.15 → 1.36 → 1.48 ms) just as it did at 6, 7 and 8
on the rig (1.27 → 1.28 → 1.53). Two machines is not a law, but it is enough to say the rule is not an
artifact of twelve cores.

**Which also refutes the "just add one" temptation.** On the rig, seven threads bought +2.5% to +2.9% rps
for +7% to +9% p99, and the throughput winner changed from round to round. On the laptop the analogue
(4 rather than 3) costs **+18% p99 for −1.4% rps**. The tail ordering never moves between rounds; the
throughput ordering does. So the default stays at half the cores rather than at the curve's apparent peak,
and the peak is not worth chasing.

**What is still extrapolated.** Two machines establish 6 and 12 cores. The rule is untested above 16 and
below 4, and on a very large host it still predicts a number (32 on 64 cores) that no measurement covers.
Treat it as validated at the sizes measured and as a reasoned default elsewhere; a larger deployment
should set `threads` explicitly, which is what the key is for.

| `[server] threads` | 8 lanes: rps | p99 | 6 lanes: rps | p99 |
|---|---:|---:|---:|---:|
| `cores - lanes` = 4 | 124,682 | 1.76 ms | — | — |
| 6 (`cores / 2`) | 164,976 | **1.44 ms** | 164,727 | **1.39 ms** |
| 7 | **174,182** | 1.45 ms | — | — |
| 8 | 170,695 | 1.64 ms | **169,192** | 1.70 ms |
| 10 | 161,845 | 1.91 ms | 157,056 | 2.05 ms |
| 12 (the old default) | 154,401 | 2.06 ms | 149,724 | 2.19 ms |

**The second refutation is the same shape as the first: subtracting the lanes one for one.** At 8 lanes
that predicts 4 threads, which is the *worst* row in the table — a runtime thread also blocks on socket
I/O and on wake-ups a lane hands it, so replacing it with a CPU-bound lane starves the front-end instead
of relieving it. Both wrong rules are arithmetic; the measured answer is a plateau, which is why the
default is a position inside one rather than a formula.

**So the default changed, in `ServerSettings::threads_for`.** An unset `[server] threads` is now
half the cores instead of `tokio`'s one-per-core. It was introduced for embedded lanes and later extended
to every process — see [the `attach` measurements](11-OPERATIONS.md#half-the-cores-by-default) — because a
backend process is as much an extra runnable thread as a lane is. `TOKIO_WORKER_THREADS` is still honoured,
and an explicit `threads` is never adjusted. Measured with the new default, rotated, three rounds, against
ePHPm in the same run:

| | rps | p50 | p90 | p99 |
|---|---:|---:|---:|---:|
| ePHPm `worker` | 149,425 | 0.79 ms | 1.18 ms | 1.69–1.92 ms |
| this backend, old default (12 threads) | 154,280 | 0.737 ms | 1.20 ms | 2.04–2.18 ms |
| **this backend, new default** | **164,905** | **0.721 ms** | **1.05 ms** | **1.40–1.59 ms** |

**Ahead of ePHPm on all four measures**, where the honest state before this work was better p50 and worse
p99.

**What this cost, and what it did not touch.** Two changes: a lock-free queue in `embedded/ring.rs`, and a
thread-count default. Neither touches the module, the ABI, the interpreter or the lane model. The
interpreter is still 15 µs of `execute` at p50 and 69 µs at p99, which was never the problem.

**Three hypotheses this refuted, each of which looked right:** the queue lock (real, +6% throughput, no
change to p99); subtracting the lane count from the runtime thread count (looks like arithmetic and is
wrong — 4 threads cost 25% of throughput); and, in the previous round of this investigation,
oversubscription *of a pinned CPU set* (relieving it across all 12 cores helped, but a 4-lane run still
showed p99 2.43 ms, which is why the answer had to be a thread-count sweep rather than a CPU-set change).

### When not to use it

- The application was written for `php-fpm` and holds no state between requests. `per_request` is
  correct and needs no code.
- You need crash isolation. Both modes run in the listener's address space; a native extension that
  crashes takes the listener with it, in either.
- You need more than one PHP version in one process. That is one engine per process, which is why
  `worker`/`attach`/`upstream` exist.

### When a lane ends, it is replaced

A lane whose loop ends — an application that drains, an `exit()` between requests, or a bailout — is
**replaced by a fresh lane on the slot it leaves**, and `EmbeddedPool::lanes_lost` records the event as
well, because a restart that nobody can see is its own kind of failure.

Three details make that safe rather than merely convenient:

- **The replacement is a new thread with a new interpreter registration.** A resident request that
  bailed out leaves thread-level state that cannot be repaired, so the dying lane detaches before its
  successor attaches. The successor boots the entrypoint again, which is why its application state is
  new — an operator relying on in-process warm state should know that a lane failure costs one bootstrap.
- **It happens on the dying lane's own thread, before the next request.** A pool that only rebuilt a
  lane when a request found none would put a cold boot on that request's latency; this way the pool is
  whole again first. The test `a_lane_is_replaced_promptly_rather_than_on_the_next_request` asserts the
  successor has registered before the next request is sent.
- **It can never race a drain.** The "replace" flag is cleared under the same lock that sets `closing`,
  and re-checked under that lock before anything is spawned, so a pool being shut down never gains a
  lane that would park on a queue nobody will fill.

`per_request` lanes are not replaced: they loop until the pool closes, so a per-request lane that ends
is a defect this pool cannot repair, and quietly respawning it would hide that behind a loop of fresh
threads.

Two gauges report the consequences, because one cannot be derived from the other:

| metric | meaning |
|---|---|
| `rr_http_embedded_lanes` | lanes the configuration promised |
| `rr_http_embedded_lanes_live` | lanes registered with the interpreter right now |
| `rr_http_embedded_refused_total` | requests the module refused outright |

`lanes_lost` is **cumulative**, so a healthy pool with a flapping lane shows a climbing loss count and
an unchanged live count. That pair is the signal: losses rising *while* live stays at the promised
count is replacement working. Live below the promise means a replacement failed, and the log carries the
module's reason.


`kind = "spawn_fpm"` is rejected because this backend is not implemented. Volucer does
not manage `php-fpm` processes; `php-fpm` already provides pool management, recycling,
multiple pools, and graceful reloads. Use `external` to connect to an existing
`php-fpm` service.

## `embedded_prefork`

The Swoole-BASE shape: an **NTS** interpreter is started once in a PHP-free manager, forked into
worker processes, and each worker serves HTTP through its own inherited interpreter with no
transport between the front-end and PHP. It is the answer to the one thing `embedded_language`
cannot give: an NTS engine and process isolation without reintroducing the hop.

```toml
[backends.app]
kind = "embedded_prefork"
module = "plugins/php-8.5/nts/volucer_php.so"
processes = 8
request_timeout = "30s"
config = '''
opcache.enable=1
opcache.validate_timestamps=0
opcache.jit=tracing
opcache.jit_buffer_size=64M
'''
```

| Key | Meaning |
|---|---|
| `module` | The **non-thread-safe** module. Absolute, or relative to this configuration file |
| `processes` | How many worker processes to fork. Required, and `0` is refused |
| `config` | Module configuration text applied before the engine starts, exactly as for `embedded_language` |
| `config_file` | As for `embedded_language` |
| `request_timeout` | The budget, handed to the interpreter as its own execution limit |
| `mode` | `per_request` (default) or `worker`, as for `embedded_language` |
| `entrypoint` | The worker script. Required by `mode = "worker"`, refused otherwise |
| `env`, `strip_headers` | As for `embedded_language` |
| `expect_version`, `expect_module_api` | Checked against the module before the engine starts |

Every other `embedded_language` key applies unchanged; `lanes` does not exist here (concurrency is
`processes`), and writing it is refused rather than ignored.

### The process tree

```
volucer serve (prefork)
└── supervisor: single-threaded, no PHP, no tokio; binds the listeners once,
                forks the manager, restarts it if it dies, replaces generations on reload
    ├── sidecar: forked before the manager when the deployment configures [status], [rpc],
    │            [kv], [lock], [jobs] consumers or ACME; owns those process-wide services,
    │            the call plane and the ACME engines (no PHP, never serves a request)
    └── manager: single-threaded; loads the NTS module, starts the engine once,
    │            forks `processes` workers, reaps and respawns them
        ├── worker 1: adopts the inherited engine, own current-thread runtime,
        │             inherited listening sockets, serves
        └── worker N
```

- **Two fork levels, on purpose.** The supervisor never loads PHP, so a bad extension or engine
  problem cannot take the thing that restarts it down. The manager is the warm template: it boots
  the engine (and OPcache/JIT, and any preload) once, so a replacement worker is a `fork()` from
  the warm image rather than a fresh PHP boot, and the workers share those pages copy-on-write.
- **The manager never serves.** It opens no request, accepts no connection and creates no runtime
  thread — that is what makes the `fork()` safe.
- **The sidecar owns the process-wide services.** The services a worker cannot carry — a status
  listener, an `[rpc]` call plane over `[kv]`/`[lock]`, `[jobs]` consumers — live in one
  supervisor-forked process, so the single-process `serve` wiring for them runs unchanged and the
  workers keep their single NTS thread. A prefork application reaches the call plane over `[rpc]`:
  the supervisor mints one secret per generation and the worker injects the address and token into
  its request environment. A reload generation replaces the sidecar alongside the manager.
- **ACME lives in the sidecar and is reached over a challenge relay.** The sidecar runs the ACME
  engines (one per table) and binds a challenge-only TLS listener on a private unix socket; each
  worker loads the cached certificates from the shared cache before serving and relays an
  `acme-tls/1` validation handshake to that socket byte for byte. A normal handshake is served
  locally as always, and the sidecar's listener offers nothing but `acme-tls/1`.
- **Each worker adopts the inherited engine** (`vm_adopt_after_fork`) and creates its own
  current-thread tokio runtime, adopting the sockets the supervisor bound. In `per_request` the
  engine is adopted on the worker's main thread and each request executes directly on the runtime
  thread, with no lane handoff. In `worker` the interpreter runs in its own lane thread and is
  woken from the runtime thread per request, so HTTP parsing and response draining overlap PHP
  execution.
- **The engine must be NTS.** A thread-safe module is refused at load, with that reason: a forked
  thread-safe child inherits TSRM's thread table and cannot be adopted. This is also the point —
  NTS extensions are what distribution packages ship.

### Crash isolation and replacement

A worker that dies is reaped by the manager and replaced from the warm image, with a backoff for
repeated failures; the listener never sees the crash. `SIGTERM` to the supervisor drains workers
within `shutdown_timeout` and exits after printing `stopped`. `kill -HUP` (or the roll signal)
loads the configuration, spawns a new manager generation against the same sockets and only then
stops the old one.

### What it does not do yet

`embedded_prefork` refuses, at startup and by name, what the forked worker cannot carry yet: a
FastCGI listener, combining with another backend (including `embedded_language` and mixed
per_request/worker prefork modes), and a second prefork backend. It may resolve its module
path/config/expect settings through `[modules.<name>]`, but stays one backend per deployment — a
shared prefork engine across several worker groups/modes still needs a cross-worker relay. (`[reload]` watchers, `[server.http3]`, `[status]`, `[kv]`/`[lock]`/`[rpc]`, `[jobs]`
consumers and ACME are supported: the supervisor drives the watchers inline so it stays thread-free
for the next fork, each worker binds its own `SO_REUSEPORT` UDP socket for HTTP/3, a **sidecar**
process forked by the supervisor owns `[status]`, the `[rpc]` call plane and `[jobs]` consumers —
a prefork application reaches them over `[rpc]`, with the sidecar minting the token the worker
injects into its request environment — and the same sidecar runs the ACME engines, answering
TLS-ALPN-01 validation handshakes through a private challenge relay that every worker forwards
`acme-tls/1` handshakes to. The issued certificate reaches each worker through the shared ACME
cache.)

**Cache pools are per worker by default, or one shared pool.** With `scope = "worker"` (the default)
`driver = "memory"` and `driver = "disk"` both work: a disk pool gives each worker its own
`worker-<index>` subdirectory so the driver's exclusive directory lock is uncontended, and a shared
cache epoch is dialled per worker after the fork. Each worker has its own cache, so expect at most
`processes` misses on a cold entry, and the status listener's cache routes fan a purge, ban or clear
out to every worker. `[server.cache] scope = "shared"` makes the pool **one** for the deployment, with
either driver: the supervisor creates one shared-memory region before it forks and maps it into every
worker (a memory pool holds the entries in the region, a disk pool holds the index there and one
`xx/yy/<name>.cache` file per variant under `path`, which the supervisor locks and scans to rebuild the
index on startup). A fill in one worker is then a hit in every other, `max_bytes` bounds the
deployment, and an invalidation reaches everyone at once. See `docs/15-HTTP-CACHE.md`.

Unlike `embedded_language`, a crash here costs one worker rather than the listener — which is the
reason to choose this kind over `embedded_language` when extensions are not trustworthy or when
only NTS ones exist.
