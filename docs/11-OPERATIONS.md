# Operations

This guide covers configuration reloads, reverse proxies, service and container deployment,
and release operations.

## Reloading, deploying, and stopping

These operations have different effects:

| Verb                  | Signal               | What it does                                             | Drops a request? |
| --------------------- | -------------------- | -------------------------------------------------------- | ---------------- |
| Reload configuration  | `SIGHUP`             | Re-reads the file and applies the reloadable settings    | No               |
| Roll application code | `SIGUSR2`            | Replaces the worker processes, keeping every address     | No               |
| Stop                  | `SIGTERM` / `SIGINT` | Stops accepting, finishes in-flight requests, then exits | No               |

Signals apply only on Unix. Windows uses console events, Service Control Manager (SCM) control
codes, or the CLI to run the same operations:

| Verb                  | Windows console                 | Windows service                        |
| --------------------- | ------------------------------- | -------------------------------------- |
| Reload configuration  | Not available — restart         | `volucer service control … reload` (`PARAMCHANGE`) |
| Roll application code | `volucer workers restart`, or `POST /workers/restart` | `volucer service control … roll` (control `128`) |
| Inspect the pools      | `volucer workers list`, or `GET /workers` | `volucer workers list` |
| Stop                  | Ctrl-C / Ctrl-Break / console close | `sc stop`, `volucer service control … stop`, or machine shutdown |

On Windows:

- Ctrl-C, Ctrl-Break, and closing the console all invoke the same handler.
- Services have no console; the SCM sends control codes instead. See
  [Running as a Windows service](#running-as-a-windows-service).

The CLI and HTTP roll triggers work on every platform. On Windows, a caller must invoke one;
there is no signal that can trigger a roll.

Volucer ignores `SIGUSR1` with a warning. Although nginx uses it to reopen logs, Volucer
reopens its access log on `SIGHUP`. Explicitly ignoring `SIGUSR1` prevents its default
termination behavior.

**`SIGHUP` reloads configuration, not application code.** It updates settings such as sites,
certificates, rate limits, gRPC grants, and worker-control routes, but does not replace PHP
processes. Use `SIGUSR2` to replace workers with processes running the new code.

### Reloading configuration

On Unix, send `SIGHUP`. Windows has no `SIGHUP` equivalent, so restart the server there.

```sh
kill -HUP $(pidof volucer)      # or: systemctl reload volucer
```

Configuration is replaced as one snapshot. New requests use it; in-flight requests keep
their original snapshot. HTTP and FastCGI front ends share the site configuration.

### Rolling application code

`SIGUSR2` replaces application processes with the code on disk without closing listeners or
dropping in-flight requests:

```sh
kill -USR2 $(pidof volucer)
```

The sweep replaces idle slots and reports slots that are still handling requests:

> A sweep may not complete the roll in one pass. Repeat it until no busy slots are skipped,
> or let those slots be replaced when they next become idle.

All three triggers run the same sweep:

```sh
# 1. The signal, for a systemd unit or a supervisor.
kill -USR2 $(pidof volucer)

# 2. The command, which calls the [status] route. The deployment must grant it:
#      [status] allow = ["workers.restart"]
volucer workers restart --config /etc/volucer/volucer.toml

# 3. The route directly, for a CI step or a supervisor that cannot send signals.
curl -f -XPOST http://127.0.0.1:2114/workers/restart
```

`volucer workers restart` exits non-zero if the accepted sweep is incomplete. Use `--json` for
the per-backend report of replaced, busy, or failed slots.

Target a backend or slot to roll only the required processes:

```sh
volucer workers restart fpm          # one backend
volucer workers restart app.3        # one slot of one backend
volucer workers restart app.*        # every slot of app — the same as `app`
volucer workers restart fpm,app      # two backends
```

Slot numbers are local to each pool, as shown by `GET /workers`. HTTP accepts repeated
`target` parameters, for example `POST /workers/restart?target=app&target=fpm`. Unknown
backends are rejected before sending the request; unknown query parameters return `400`.

To see the numbers a targeted roll and a reset take, ask the same listener:

```sh
volucer workers list --config /etc/volucer/volucer.toml         # backend, slot, pid, idle, served, boot
volucer workers list --wide                                     # adds the global index and the runtime
volucer workers list --json                                     # the route's own bytes, untouched
```

With multiple backends, `--wide` shows both indexes: `workers restart app.3` uses the
pool-local `slot`, while `workers.reset 3` uses the global `index`. The command works in
minimal images without a shell or `jq`. It requires `[status] allow = ["workers.list"]`;
`workers.restart` does not grant list access.

What each backend kind does:

| Backend              | A sweep…                                                                      |
| -------------------- | ----------------------------------------------------------------------------- |
| `worker`             | replaces each idle slot's process, in place                                   |
| `spawn_cgi`          | boots a **successor** on a new address, swaps the dial target, then stops the old master once its requests finish |
| `attach` (supervised) | starts a successor master, re-dials each idle slot onto it, stops the predecessor |
| `attach` (no `command`) | does nothing — the master is somebody else's; reported as *unmanaged*      |
| `external` (`reload` named) | runs that command; php-fpm's own hand-over drains the children |
| `external` (blue/green pair) | **cuts over and nothing else** — Volucer starts neither server, so the successor serves whatever systemd started. Logged as partial, not as a deploy |
| `external` (no `reload`, no pair) | does nothing — the server is somebody else's; reported as *unmanaged* |
| `upstream` (`reload` named) | runs that command; the origin hands over in place, in-flight requests are the origin's to drain |
| `upstream` (blue/green pair) | restarts the inactive side, waits for it to answer, flips the dial target, then stops the old side |
| `upstream` (one side, `command`) | restarts the origin; in-flight requests are lost |
| `upstream` (no `command`) | does nothing — the process is somebody else's; reported as *unmanaged*  |

An `upstream` or `external` backend takes the **cheapest** mechanism the file allows, in that
order, and logs which one ran. An operator with both a `reload` command and a pair gets the
reload; removing `reload` makes the next roll a cut-over.

**`reload` does not require a pair.** A single `origin` with a `command` names it on the backend,
and a pair names it per side; either way it is preferred to a restart, so a deployment can get a
zero-loss roll without a second address or a second process. See
[Deploying an upstream with a reload](14-DEPLOYING.md#deploying-an-upstream-with-a-reload). An
`external` backend states a single `reload` the same way, and needs no pair for it either.

**`spawn_cgi` keeps the slot address available during a roll.** Because `php-cgi` cannot share
a socket, its successor gets a versioned address (for example, `cgi.0.g1.sock`). The old
master drains accepted requests until they finish or `drain_timeout` expires. At most
`overlap_slots` (default **1**) slots are replaced at once. If a successor fails to start, the
current generation keeps serving and the slot is reported as `failed`.

An unsupervised `attach` pool or an `external` backend with neither a `reload` nor a pair is
reported as _unmanaged_. A supervised `attach` pool reports each re-dialed slot as `replaced` or
`stale`. See [Deploying an attached pool](14-DEPLOYING.md#deploying-an-attached-pool).
A supervised `upstream` origin is restarted only when it has neither a `reload` command nor a
pair; `volucer` announces which mechanism it chose and, for a restart, that in-flight requests
will be lost.

### Why only two kinds have a pair, and only one has a reload worth writing

The asymmetry is a decision, not a gap, and this table is the whole of it:

| Kind | `reload` | blue/green pair | What does the job instead |
|---|---|---|---|
| `worker` | never | never | A roll already replaces **only idle slots**, so no request in flight is lost. And `Control::Reload` is honestly a no-op: the code *and* the heap are the thing being replaced, and the SDK says so — *"this worker has no separate bootstrap to re-run"*. A pair would be two pools of resident processes paying the interpreter twice. |
| `attach` | never | never | `Supervisor::start_successor` plus a re-dial: a second master boots, publishes the relay, every slot migrates to it, and the predecessor retires. That **drains**, which a pair cannot, so it is strictly better. |
| `spawn_cgi` | never | **already has one, per slot** | `graceful_swap` boots a successor on a *versioned* address, swaps the dial target and retires the old master once its requests finish or `drain_timeout` expires, bounded by `overlap_slots`. Same idea, done where Volucer owns the process — and it drains. |
| `external` | **yes** | **yes** | `systemctl reload` cannot change the *binary*, so a PHP major-version upgrade needs two pools on two sockets. The pair is also the only rollback available for an fpm pool. |
| `upstream` | **yes** | **yes** | The origin's own hand-over (`SIGHUP`, `USR2`) drains children Volucer cannot see; the pair adds reversibility when a successor boots but misbehaves. |

Two differences worth knowing before choosing:

- **A pair of `external` pools truncates nothing.** Volucer stops neither side, so an in-flight
  request finishes in the pool that accepted it. A pair of `upstream` origins *does* truncate a
  streaming body on the retired side, because that side is a process Volucer started and stopped.
- **A pair of `external` pools cannot deploy.** Restarting a side is systemd's job; a roll that
  cut over without one would report a deploy that did not happen. Give each side a `reload`, or
  restart the side yourself before the cut-over.
### Cutting an `upstream` pair over

A blue/green pair moves traffic without restarting anything, and the lever is a route rather
than a signal — `SIGHUP` cannot do it, because a side is a process and a client and both are
built once:

```bash
# Every pair this deployment has.
curl -XPOST http://127.0.0.1:2114/upstream/switch

# One backend, by name.
curl -XPOST 'http://127.0.0.1:2114/upstream/switch?target=app'

# Or through the client, which also reports both sides first.
volucer upstream list
volucer upstream switch app
```

Both routes need `[status] allow`:

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["upstream.read", "upstream.switch"]
```

`GET /upstream` reports each backend's sides, which one is active, and each side's pid.
`POST /upstream/switch` answers `200` for a cut-over that happened and `409` for one that did
not — a successor that would not answer, a backend that is not a pair, or a **concurrent**
switch on the same backend. **A `409` is not retryable** the way an incomplete sweep's `202` is:
retrying boots a second successor against a side already known to be wrong.

A switch flips traffic to the successor as it is; `volucer workers restart` restarts the
inactive side first and *then* flips, which is what puts new code live. The retired side is
stopped after the flip, so a request already in flight to it is cut: nothing new reaches it, but
a streaming body is truncated. Give the side a `reload` command when that matters — see
[Deploying](14-DEPLOYING.md#deploying-a-bluegreen-upstream).

A switch is **undone by a restart**, deliberately: `active` says which side a `volucer serve`
comes back on, so a deploy that wants the new side after a restart edits `active` too. On bare
metal the cheap way to do that without editing the file is a variable —

```toml
[backends.app]
active = "${UPSTREAM_SIDE:-blue}"
```

— set from the unit's `Environment=` or a drop-in, so the deployment keeps one source of truth.

### Cutting an `external` pair over

The same two verbs on the other kind, with `external.read` / `external.switch` as the grants and
`/external` as the route:

```bash
curl -XPOST http://127.0.0.1:2114/external/switch          # every external pair
volucer external list                                     # both sockets, which is active
volucer external switch fpm                               # one backend, by name
```

`GET /external` reports each backend's two sockets, which is active, and whether each side names a
`reload`. The status codes are the upstream ones — `200` cut over, `409` not, `400` when the target
matched nothing, `404` when the route was never granted — because it is one implementation serving
both paths.

**Nothing is stopped by the flip, and that is the difference from `upstream`.** Both pools belong to
systemd and keep running, so a request already in one finishes there and a streamed body is not
truncated.

**A switch does not deploy.** Volucer starts neither FastCGI server, so the successor serves
whatever systemd started. For a deploy, restart the side first — or give each side a `reload` and let
a roll run it:

```bash
systemctl restart php8.3-fpm@blue     # the new code, on the blue pool
volucer external switch fpm           # then put traffic on it
```

**A `409` carries a reason, and there are two.** The socket you switched to has nothing listening —
the one thing Volucer can check about a process it did not start — or **another cut-over of this
backend is already in progress**. Both leave the active side serving, so the correct response is to
read the reason rather than to retry: a retry while one is in progress is the same question with the
same answer, and a retry against a dead socket boots nothing.

A switch is undone by a restart, on the same rule as `upstream`: `active` says which side a
`volucer serve` comes back on.

### Stopping

On `SIGTERM` or Ctrl-C, Volucer stops accepting connections and lets in-flight requests
finish for up to `[server] shutdown_timeout` (default 30 s). It abandons remaining
requests when the timeout expires and logs their count at `warn`.

Set the supervisor's grace period longer than this timeout to prevent it from sending
`SIGKILL` before the drain completes:

| Supervisor | Setting to check                                              |
| ---------- | ------------------------------------------------------------- |
| systemd    | `TimeoutStopSec` and `KillSignal=SIGTERM`                     |
| Docker     | `docker stop -t <seconds>`, or `stop_grace_period` in Compose |
| Kubernetes | `terminationGracePeriodSeconds`                               |

### What a reload changes

These settings can be reloaded:

- `[server.tls]` and `[sites.*.tls]` certificates and keys
- `[sites.*]` `hosts`, `document_root`, `front_controller`, `script_extensions`,
  `serve_only`, `default_backend` and `routes`
- `[server.static_files]`, including turning the layer on or off
- `[server.error_pages]` and `[sites.*.error_pages]`. A page's _content_ is read per response
  anyway, so only the table itself needs the reload.
- `redirect_to_https`
- A backend's `grpc_services` and `grpc_serve_any` — a widened grant admits the next call,
  on the same connection
- A backend's `grpc_proto`. Volucer rereads the `.proto` files and applies newly declared
  services to subsequent calls. Files are not watched; changes take effect after a reload.
- `[server.rate_limit]`, with every tracked caller's bucket carried across when the `key` and
  `header` are unchanged
- `[status] allow`, in both directions — including the `upstream.read` and `upstream.switch`
  grants, so a cut-over route can be opened or closed without a restart
- `[server.cache]` and `[sites.*.cache]` **policy**: the rules, the bypass tables, the key policy and
  the TTLs. Every reload moves the generation counter, which is part of the cache key, so entries
  stored under the old policy become unreachable rather than wrong

These settings require a restart; Volucer reports them during reload:

| Setting                                                 | Why it cannot be reloaded                                                                                                      |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `http`, `https`, `fastcgi`                              | A bound socket cannot move                                                                                                     |
| Backends, their commands and worker counts              | Those are running processes with live pipes                                                                                    |
| `[server.env]` and a backend's `env`                    | Existing processes retain their environment; replacement workers could otherwise receive different values from running workers |
| `[server.tls]` `min_version`, `alpn`, `client_ca` and `require_client_cert` | They are baked into the `rustls` server config the acceptor holds                                                              |
| `[server.proxy]`                                        | Whose forwarded headers are believed is a statement about this deployment's topology                                           |
| `[server]` `max_connections_per_ip`, `header_read_timeout`, `http2_keepalive_interval`, `http2_keepalive_timeout`, `body_read_timeout`, `send_timeout`, `proxy_protocol` | The per-IP counter lives on the shared listener, each connection's keep-alive, body and send timers are built when it is accepted, and the PROXY header reader is chosen then too |
| `[server.access_log]` and `[sites.<name>.access_log]` path, format, `template`, `request_id_header` | Chosen at startup. **Every log file is reopened on `SIGHUP` regardless**                                                   |
| `[server.cache.pools]` and `[server.cache]` `max_bytes`, `max_object_bytes`, `driver` | The stores are allocated once and own bytes, so replacing one would empty it. **There is no `shards` key**: the count is derived from how many pools exist, evenly (a `scope = "shared"` pool divides 64, a worker pool 16), so it is not something a file can set. The cache **policy** is reloadable — see above |
| `[status]` `listen`                                     | The listener is bound                                                                                                          |
| An `upstream` backend's `origin`, `origins`, `strategy`, `health`, `active` and blue/green side tables | A side is a process and a client, both built once, and `active` states which side a *restart* starts on. A pool's clients and health state are built at startup too. Use `POST /upstream/switch` to move traffic in a running process |
| An `external` backend's `socket`, `active` and blue/green side tables | The same rule: a side is a pool and a client, both built once. Use `POST /external/switch` to move traffic in a running process |

### A reload is whole-or-nothing

If parsing or validation fails, Volucer logs the reason and keeps serving with the previous
configuration. It never applies a partial configuration.

Configuration loading reads files named by `grpc_proto`. An unreadable file or a set of files
that defines no services causes reload to fail.

Files named by `include` are reread on each reload, so edits take effect on the next `SIGHUP`.
A missing file, unreadable directory, or include cycle fails the reload and leaves the previous
configuration active.

The site table and certificate table are applied independently, with sites applied first.
If a certificate cannot be read, valid site changes can still take effect.

When `[server.acme]` is configured, issued certificates are retained across reloads. The
certificate table is rebuilt from configuration, then certificates issued by ACME are
registered again. This allows newly configured PEM files to load while keeping issued
certificates active. If a name is no longer configured, its existing certificate remains
registered. To migrate away from ACME, remove `[server.acme]` and restart the server.

## Reloading on file changes

`[server.reload]` watches source files and runs the configured action when they change. It is
disabled unless configured, and is useful for development.

```toml
[server.reload]
dirs     = ["app", "config", "views"]   # required; relative to the config file's directory
on_change = "roll"                       # default: the same thing as SIGUSR2
```

This watches recursively every second for `.php` changes and rolls the backends used by the
site's routes.

### What a change does

`on_change` selects an existing operation:

| `on_change` | Runs | The same as |
|---|---|---|
| `"roll"` *(default)* | replace idle workers | `SIGUSR2`, `volucer workers restart` |
| `"reload"` | re-read the configuration | `SIGHUP` |
| `"both"` | reload, then roll | a config edit and a code edit in one save |
| `"log"` | nothing; prints what matched | — |

Use `"log"` to confirm that the watcher detects changes without taking action.

`"reload"` rereads configuration for all sites. `"roll"` applies only to the selected site's
backends.

### Per site, and which backends

`[server.reload]` provides defaults for the unnamed site.
`[sites.<name>.reload]` overrides individual keys. By default, a site's roll targets the
backends used by its routes and `default_backend`, leaving unrelated site pools untouched.

```toml
[sites.api.reload]
dirs     = ["apps/api/src"]
backends = ["api"]                # replaces the derived backend set
```

`volucer check` lists each site's target backends. Sites may share a backend; if both watchers
roll it, the later sweep finds its slots already current.

### Options

| Key | Default | What it does |
|---|---|---|
| `dirs` | *(required)* | Directories to watch, relative to the config file |
| `interval` | `1000` | Poll interval; zero is invalid |
| `patterns` | `[".php"]` | File extensions to watch |
| `recursive` | `true` | Include subdirectories |
| `ignore` | *(none)* | Directory names to skip |
| `on_change` | `"roll"` | Action for detected changes |
| `backends` | *(derived)* | `RespawnSelector` targets, e.g. `"app"`, `"app.3"`, `"fpm,app"` |

Missing directories produce a warning but remain watched, so they work if created later.
Unknown `backends` entries cause a startup error listing valid names.

### How changes are detected

The watcher polls `dirs` at each interval and compares file size and modification time. It
does not depend on platform-specific event APIs.

Each matching file requires one `stat` per tick, about 1.3 µs on the hardware in
[Benchmarks](12-BENCHMARKS.md):

```text
   500 files   ≈  0.65 ms/tick     0.07% of a core at a 1 s interval
 2,000 files   ≈  2.6  ms/tick     0.26%
10,000 files   ≈ 13    ms/tick     1.3%
```

Use `ignore` to exclude large directories such as `vendor`. In one measured tree, this reduced
the watched files from 40,000 to 2,000. Windows has lower per-file cost because directory
enumeration provides the metadata.

Polling also works across network filesystems, NFS, macOS Docker bind mounts, and WSL, where
event-driven notifications may be unreliable.

Keep in mind:

- Changes are detected by file size and modification time. An edit preserving both may be
  missed on filesystems with coarse timestamps.
- Changes found in one interval trigger one action, even if many files changed.

### Reloading after a deploy, rather than after a save

`[server.reload]` detects file changes by polling. A deployment hook can trigger a roll
directly instead.

The `post-merge` hook runs after a pull or merge updates the working tree; Git ignores its
exit status. It runs for fast-forward, `--no-rebase`, `--rebase`, and squash pulls, but not
for `git fetch`, pulls with no changes, or `git commit`. Use `post-checkout` for branch
switches (`$3 = 1`; file restores use `$3 = 0`).

Grant the route in the status configuration:

```toml
[status]
listen = "127.0.0.1:2114"
allow  = ["workers.restart"]
```

```sh
# .git/hooks/post-merge (make executable; Git does not install hooks)
#!/bin/sh
curl -fsS -XPOST http://127.0.0.1:2114/workers/restart >/dev/null || true
```

This triggers a roll after a Git deployment without polling at idle.

Before relying on the hook:

- Git does not install hooks. Provision the hook through the image, setup script, or deploy
  pipeline.
- `core.hooksPath` overrides `.git/hooks`. Check with `git config --get core.hooksPath` and
  install the hook in the configured directory.
- The hook runs only for Git operations, not `rsync`, file copies, or image swaps.

For non-Git deployments or repositories without hooks, use `[server.reload]` with
`on_change = "roll"` and suitable `dirs`. Watching `.git` is not a substitute: `logs/HEAD`
changes before `post-merge` runs, so deployment steps in the hook could complete after the
watcher has already rolled the workers.

### OPcache

For `worker` and `attach` backends, replacement processes load the current code at startup.

For `spawn_cgi` and php-fpm, a roll does not guarantee an OPcache flush because processes
share a segment that remains active during the restart. With `opcache.validate_timestamps = 0`,
stale bytecode may persist. In development, keep timestamp validation enabled (the default)
and use a low `opcache.revalidate_freq`.

Volucer cannot re-exec to clear OPcache without dropping its listeners.

## Behind nginx

Volucer can serve HTTP and static files without nginx. If you use nginx, connect it to
Volucer's FastCGI listener:

```toml
[server]
fastcgi = "127.0.0.1:9080"
document_root = "/srv/app/public"
```

A Unix socket can be used instead:

```toml
[server]
fastcgi = "unix:/run/volucer/fcgi.sock"
document_root = "/srv/app/public"
```

Unix sockets have no client address or port. Therefore, `REMOTE_ADDR` is absent on the HTTP
front end, and `redirect_to_https` is unavailable when only a socket listener is configured.
On the FastCGI front end, nginx supplies `REMOTE_ADDR` and Volucer relays it unchanged. See
[Configuration](01-CONFIGURATION.md#unix-socket-listeners). Volucer removes stale socket paths
before binding and removes them on a clean stop.

```nginx
server {
    listen 80;
    server_name example.com;
    root /srv/app/public;
    index index.php;

    location / {
        try_files $uri /index.php$is_args$args;
    }

    location ~ ^/index\.php(/|$) {
        fastcgi_pass 127.0.0.1:9080;
        fastcgi_split_path_info ^(.+\.php)(/.*)$;
        include fastcgi_params;
        fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;
        fastcgi_param PATH_INFO $fastcgi_path_info;
    }
}
```

In nginx, `try_files` treats every argument except the last as a file test. Avoid this
front-controller configuration:

```nginx
location / { try_files /index.php =404; }
location = /index.php { fastcgi_pass ...; }
```

Here, `/index.php` is tested as a file and may be served as static content, exposing the PHP
source. The last `try_files` argument is the fallback. The earlier configuration uses it to
route the script to the FastCGI location.

To have Volucer use the original client address for access logs and rate limiting, configure
nginx's trusted address range and forwarded header:

```toml
[server.proxy]
trusted_subnets = ["127.0.0.1"]
trusted_headers = ["X-Forwarded-For"]
```

### PROXY protocol

A load balancer that speaks the PROXY protocol (HAProxy, nginx with `stream` and
`proxy_protocol on`, AWS NLB, …) sends the client's address before the connection's first byte.
Enable it on Volucer's TCP HTTP listener:

```toml
[server]
http = "127.0.0.1:8080"
proxy_protocol = true

[server.proxy]
trusted_subnets = ["127.0.0.1"]
trusted_headers = ["X-Forwarded-For"]
```

With `proxy_protocol` on, **every** connection must start with a v1 line (`PROXY TCP4 ...\r\n`)
or a v2 binary header; one that does not is closed before any HTTP or TLS byte is read. The
source address becomes the client peer (`REMOTE_ADDR`, access log, `[server.access]`,
`path_access`, rate limits, `max_connections_per_ip`). If the load balancer also adds
`X-Forwarded-For`, keep `[server.proxy]` configured as above: its `trusted_subnets` match the
socket peer (the load balancer), and the forwarded header wins over the PROXY source when it
resolves an address. `volucer check` prints whether the feature is on and warns when it is on
without `[server.proxy]`.

`proxy_protocol` has no meaning on a unix-socket listener, the FastCGI listener, or HTTP/3/QUIC;
it is refused when neither `http` nor `https` is a TCP listener.

## HTTP/3: UDP reachability and MTU

HTTP/3 uses the UDP address in `[server.http3] listen`. Browsers discover it through the
`Alt-Svc` header on TLS responses. Check UDP reachability, path MTU, and the cached `Alt-Svc`
lifetime when diagnosing connection issues.

**UDP must be reachable.** If the port is blocked, TCP still works and browsers fall back
after a delay when QUIC datagrams are dropped.

```bash
# Publish UDP as well as TCP:
docker run -p 443:443/tcp -p 443:443/udp ...

# Check the firewall:
sudo ufw allow 443/tcp
sudo ufw allow 443/udp        # the line that is easy to forget

# Test externally with an HTTP/3-capable client:
curl --http3-only -sI https://example.com
```

If HTTP/3 fails while HTTP/2 succeeds, check UDP reachability.

**Check the path MTU.** A network that drops ICMP "fragmentation needed" messages may allow
the QUIC handshake but stall on larger datagrams. `max_body` is unrelated; this is a
network-path issue. Tunnels or middleboxes that filter ICMP can prevent path MTU discovery.

**`Alt-Svc` is cached.** `alt_svc_max_age` defaults to one day. After removing
`[server.http3]`, returning browsers may keep trying the UDP endpoint until their cached
value expires, then fall back.

`volucer check` prints the `[server.http3]` settings. Shutdown logs include request,
connection, handshake-failure, and oversized-header counts. Unexpected handshake failures
may indicate UDP interference.

## `systemd`

The unit that ships with volucer:

```ini
[Unit]
Description=volucer PHP application server
Documentation=https://github.com/sailantis/volucer
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/volucer serve --config /etc/volucer/volucer.toml
ExecReload=/bin/kill -HUP $MAINPID

KillSignal=SIGTERM
TimeoutStopSec=30

Restart=on-failure
RestartSec=1
User=volucer
Group=volucer
StateDirectory=volucer
WorkingDirectory=/var/lib/volucer

# Allow enough file descriptors for client connections and backend sockets. The default 1024
# may be insufficient; set this above `[server] max_connections`. See
# [Scaling a single process](#scaling-a-single-process).
LimitNOFILE=65536

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/volucer

[Install]
WantedBy=multi-user.target
```

`ExecReload` sends `SIGHUP` to reload configuration. If the new configuration is invalid,
the server continues using the previous one.

`ExecReload` does not deploy application code. Send `SIGUSR2` to roll workers while keeping
the listeners open:

```sh
# Roll the workers with the code that is now on disk. Keeps both listeners open and
# replaces only the slots that are idle, so no request is dropped.
systemctl kill -s SIGUSR2 volucer
```

For a deployment, copy the new code, roll the workers, then reload configuration if needed.

You can also provide configuration through command-line arguments instead of a
configuration file:

```ini
ExecStart=/usr/local/bin/volucer serve \
    --listen 127.0.0.1:8080 \
    -o server.document_root=/srv/public \
    -o server.front_controller=index.php \
    -o backends.app.kind=worker \
    -o "backends.app.command=php /srv/public/worker.php" \
    -o backends.app.workers=0
```

On `SIGHUP`, Volucer reapplies command-line overrides. Without a configuration file, there
are no file changes to read. `ExecStart` changes take effect after a service restart.

On `SIGTERM`, Volucer stops accepting connections, drains in-flight requests, and then exits.
Worker processes stop with the server.

## Running as a Windows service

On Windows, the Service Control Manager (SCM) runs background processes as services and
sends them control codes instead of signals. Volucer hosts itself and can roll its workers
directly, so a wrapper such as WinSW or NSSM is unnecessary.

```powershell
# Run once from an elevated shell; service installation requires administrator privileges.
volucer service install --config C:\volucer\volucer.toml
sc start volucer
```

The deploy verbs are the same three as everywhere else, delivered as SCM control codes:

```powershell
volucer service control volucer roll     # SIGUSR2: replace every idle worker, keeping the port
volucer service control volucer reload   # SIGHUP: re-read the file, reopen the access log
volucer service control volucer stop     # SIGTERM: drain, then report STOPPED
```

| Verb   | SCM control                  | Shell spelling                      |
| ------ | ---------------------------- | ----------------------------------- |
| roll   | user-defined `128`           | `volucer service control … roll` or `sc control volucer 128` |
| reload | `PARAMCHANGE` (6)            | `volucer service control … reload`  |
| stop   | `STOP` (1)                   | `sc stop volucer`                   |

Deploy by copying the new code and running `volucer service control volucer roll`. Repeat if
the command reports busy slots.

### What the SCM delivers, and what it does not

`PRESHUTDOWN` and machine shutdown stop the service. Volucer handles `PRESHUTDOWN` rather than
`SHUTDOWN`; these controls are mutually exclusive, and `PRESHUTDOWN` allows more time to drain.

`PRESHUTDOWN` is reserved for machine shutdown, not deployments. Worker rolls use a separate
custom control code.

### Service stop timeout

`WaitToKillServiceTimeout` defaults to 5000 ms. Volucer reports `STOP_PENDING` with an
advancing checkpoint and wait hint while draining, so the SCM can wait up to **125 seconds**.

If `shutdown_timeout` exceeds 125 seconds, the SCM may stop waiting before the drain
finishes; the service exit code indicates this.

### Logs: a service has no console

Service `stderr` is not shown in a console. Send access logs to a file; diagnostics are
available in the Event Log or through a configured redirect. To diagnose startup failures,
run `volucer check --config <file>` from a console.

### Uninstalling

```powershell
volucer service uninstall
```

A running service is stopped first. Uninstalling requires administrator privileges.

The drain is limited by [`server.shutdown_timeout`](01-CONFIGURATION.md#server), which
defaults to 30 seconds. Remaining requests are abandoned at the deadline and counted in a
`warn` log.

Set the supervisor's stop timeout longer than `shutdown_timeout`. If you increase the
Volucer timeout, increase the supervisor timeout as well to avoid a premature `SIGKILL`.

```toml
[server]
shutdown_timeout = "10s"     # default 30000; 0 means "do not wait at all"
```

Store the ACME cache under the systemd state directory and configure the cache path to match
`StateDirectory`:

```toml
[server.acme]
cache = "/var/lib/volucer/acme-cache"
```

### Secrets and environment

Volucer does not load a `.env` file itself. Use systemd's `EnvironmentFile=`, Docker's
`--env-file`, or Compose's `env_file:` to provide variables. Volucer can expand those
variables in configuration using `${...}`:

```ini
# the unit
Environment=APP_ENV=production
EnvironmentFile=/etc/volucer/secrets.env
```

```toml
# the configuration
[server]
http = "127.0.0.1:${PORT:-8080}"

[backends.app]
kind = "worker"
command = "php worker.php"
workers = ${WORKERS:-0}
```

Variables set directly in the unit take precedence over values from `EnvironmentFile=`.
Expanded values can be passed to applications through `[server.env]` or a backend's `env`
table. `config.describe` displays variable names without their values.

`volucer check` performs the same expansion as `serve` and reports missing variables before
you restart the service.

## Health checks

The `[status]` listener provides separate liveness and readiness probes:

```toml
[status]
listen = "127.0.0.1:2114"
```

```sh
volucer health --url http://127.0.0.1:2114/health   # is the process running?
volucer health --url http://127.0.0.1:2114/ready    # should traffic be sent here?
```

Use `curl -sf` or `volucer health`; the latter also works in minimal containers without curl.
When the listener is configured with `[status.tls]` and/or `[status.basic_auth]`, `volucer health`
reads `https://` and the trust anchor from `[status.tls].certificate` through `--config`
automatically. With `--url`, pass `--ca <PEM>` for a self-signed certificate, and `--user` /
`--password` (or `VOLUCER_STATUS_USER` / `VOLUCER_STATUS_PASSWORD`) when the route is protected.
The same flags work on `volucer workers`, `upstream`, `external` and `cache`.
See [Health checks in the image](#health-checks-in-the-image).

`/health` returns 200 while the process is running, even if its services are not ready. Use
it as a liveness check to decide whether the process should be restarted.

`/ready` returns the configured `unavailable_status` (503 by default) until all
services report ready. Use it to determine whether the instance should receive traffic.

Both endpoints return 404 for other paths. Bind the status listener to loopback or a private
interface and restrict access through the deployment network.

`[status] allow` adds unauthenticated worker-control routes to the listener.
`workers.list` grants read access only. See
[Observability](06-OBSERVABILITY.md#the-worker-control-routes).

## Docker

Use a published image or build one from a source checkout.

### Pulling a published image

Each release publishes musl and glibc images to GitHub Container Registry for
`linux/amd64` and `linux/arm64`:

```sh
docker pull ghcr.io/sailantis/volucer:latest          # musl, scratch-based: the recommended one
docker pull ghcr.io/sailantis/volucer:latest-glibc    # Debian-based, if you need a libc
```

The default `musl` image uses a `scratch` base and has no libc dependency. The glibc image
uses a Debian base and always has a `-glibc` suffix:

| Tag                                           | Image                         |
| --------------------------------------------- | ----------------------------- |
| `0.10.0`, `0.10`, `latest`                    | musl, `scratch` base          |
| `0.10.0-glibc`, `0.10-glibc`, `latest-glibc`  | glibc, `debian:bookworm-slim` |

The `latest` tag changes only for final releases. A pre-release such as `v0.10.0-rc.1`
publishes the `0.10.0` and `0.10` tags without moving `latest`. Pin a version such as `0.10.0`
for deployments that must not change when a new release is published.

After the first release, make the package public so pulls do not require `docker login`.
See [Publishing](#publishing).

### Building it yourself

`packaging/docker/Dockerfile` builds both images. With a cold Cargo cache on 4 vCPUs,
musl builds take about 3m45s and glibc builds about 1m40s:

```sh
docker build -f packaging/docker/Dockerfile --target musl -t volucer .           # the host's architecture
docker build -f packaging/docker/Dockerfile --target glibc -t volucer:glibc .
```

Use `-f` because the Dockerfile is in `packaging/docker/`, and use the repository root as the
build context for `COPY . .`.

`--target musl` selects the Rust target based on `--platform`. For example,
`docker build -f packaging/docker/Dockerfile --platform linux/arm64 --target musl` produces
an `aarch64` binary. If an architecture has no musl target, the build fails rather than
falling back to another architecture.

The two images are 23 MB (`musl`, `scratch`) and 149 MB (`glibc`, `debian:bookworm-slim`).

The binary is built into the image. `.dockerignore` excludes `target/` and `.git/` from the
build context, avoiding unnecessary uploads and image layers.

### Running it

Both images use the same runtime contract. Use a published image for a release build:

```sh
docker run --rm \
    -p 8080:8080 -p 9080:9080 \
    -v "$PWD/volucer.toml:/etc/volucer/volucer.toml:ro" \
    -v "$PWD/public:/srv/public:ro" \
    ghcr.io/sailantis/volucer:latest
```

To run without a configuration file, provide settings on the command line:

```sh
docker run --rm -p 8080:8080 -p 9080:9080 -v "$PWD/public:/srv/public:ro" \
    ghcr.io/sailantis/volucer:latest \
    serve --listen 0.0.0.0:8080 --document-root /srv/public \
        -o server.front_controller=index.php \
        -o backends.app.kind=worker \
        -o "backends.app.command=php /srv/public/worker.php" \
        -o status.listen=0.0.0.0:9080
```

The image's `ENTRYPOINT` is Volucer. Arguments after the image name replace the default
`serve --config /etc/volucer/volucer.toml`; include the `serve` subcommand.

The image's `HEALTHCHECK` normally reads `[status]` from a configuration file. For a
fileless container, configure the check with a URL such as
`HEALTHCHECK CMD ["/volucer", "health", "--url", "http://127.0.0.1:9080/health"]`. See
[Health checks in the image](#health-checks-in-the-image).

Bind both listeners to addresses reachable from outside the container:

```toml
[server]
http = "0.0.0.0:8080"          # not 127.0.0.1: the port has to be reachable from outside
document_root = "/srv/public"

[status]
listen = "0.0.0.0:9080"        # what `docker exec ... health` probes, and what EXPOSE names
```

Listeners bound to `127.0.0.1` are container-local; publishing them with `-p` does not make
them externally reachable.

### Adding PHP to the image

The published images contain Volucer but no PHP runtime. A worker such as
`command = "php worker.php"` needs an application image with PHP.

Use the CI-built and verified recipes:
[`Dockerfile.ubuntu`](../examples/docker/Dockerfile.ubuntu) or
[`Dockerfile.alpine`](../examples/docker/Dockerfile.alpine). The
[`verify.sh`](../examples/docker/verify.sh) test starts each image, waits for its health check,
and serves a request. Treat the Dockerfiles as the source of truth.

Build from the repository root:

```sh
docker build -f examples/docker/Dockerfile.ubuntu -t app .
docker build -f examples/docker/Dockerfile.alpine -t app:alpine .
```

The Ubuntu recipe uses distribution PHP packages and does not include the compiler toolchain
used by the official `php` image for `docker-php-ext-install`.

The official PHP image is about 800 MB, including a ~330 MB compiler toolchain and ~170 MB of
PHP build headers. The Ubuntu PHP 8.5 base image is about 230 MB. Ubuntu 26.04 provides PHP
8.5; Ubuntu 24.04 provides up to 8.3 and requires `packages.sury.org/php` for newer versions.

```dockerfile
# See the CI-verified Dockerfile above for the full recipe. Ubuntu's `php8.5-cli`
# includes `pcntl` (required by `attach`); install `ca-certificates` for TLS and
# `unzip` for Composer. The base image provides `www-data`.
FROM ubuntu:26.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        php8.5-cli php8.5-cgi php8.5-mbstring php8.5-curl \
        php8.5-xml php8.5-sqlite3 php8.5-zip unzip ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=ghcr.io/sailantis/volucer:0.10.0-glibc /usr/local/bin/volucer /usr/local/bin/volucer
COPY --from=composer:2 /usr/bin/composer /usr/bin/composer

WORKDIR /srv/app
COPY examples/docker/app /srv/app
RUN composer install --no-dev --no-interaction --optimize-autoloader \
    && chown -R www-data:www-data /srv/app

USER www-data
EXPOSE 8080 9080
ENV VOLUCER_HEALTH_CONFIG=/etc/volucer/volucer.toml
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/volucer", "health"]

ENTRYPOINT ["/usr/local/bin/volucer"]
CMD ["serve", "--config", "/etc/volucer/volucer.toml"]
```

The binaries are on `PATH` (`/usr/bin/php` and `/usr/bin/php-cgi`), so configuration can
refer to `php` by name:

```toml
[server]
http = "0.0.0.0:8080"
document_root = "/srv/app/public"    # the WORKDIR above, plus the application's own public/
front_controller = "index.php"

# `volucer health` probes this listener; bind to 0.0.0.0 for container access.
[status]
listen = "0.0.0.0:9080"

[backends.app]
kind = "worker"
command = "php worker.php"
working_dir = "/srv/app"
```

Bind both listeners to `0.0.0.0` (see [Running it](#running-it)):

```sh
docker run --rm -p 8080:8080 -p 9080:9080 \
    -v "$PWD/volucer.toml:/etc/volucer/volucer.toml:ro" \
    my-app
```

The app and document root are in the image; mount only the config. Restart the container
after editing it.

Key differences from the official `php` image:

- **`pcntl` is built into `php8.5-cli`**, along with `posix`, `sockets`, and SysV IPC.
  `attach` requires these; the official PHP image needs `docker-php-ext-install pcntl`.
- **OPcache is included.** CLI OPcache is off by default; `spawn_cgi` uses `opcache.enable`,
  which defaults on.
- **Extensions are separate Ubuntu packages.** The recipe installs `mbstring`, `curl`, `xml`,
  `sqlite3`, and `zip`; add `php8.5-mysql`, `php8.5-intl`, `php8.5-bcmath`, or `php8.5-gd`
  as needed. Ubuntu and the official image have different extension sets; compare `php -m`
  rather than assuming either is a superset.
- **CGI is optional.** Install `php8.5-cgi` only for `spawn_cgi`; it adds about 32 MB and
  uses `/etc/php/8.5/cgi/` settings. CLI settings are under `/etc/php/8.5/cli/`.
- The recipe includes `ca-certificates` for TLS and runs as `www-data`. Ensure application
  directories such as Azera's `writable/` are writable by that user.

Ubuntu does not define a `HEALTHCHECK`, so the recipe adds the Volucer check described in
[Health checks in the image](#health-checks-in-the-image).

Ubuntu has no `ENTRYPOINT`, so specify PHP explicitly to run it:

```sh
docker run --rm --entrypoint php my-app -m
docker exec my-app php -m                 # in a running container
```

### Alpine

[`examples/docker/Dockerfile.alpine`](../examples/docker/Dockerfile.alpine) provides the same
verified setup on musl: 98 MB versus 294 MB for Ubuntu. Its PHP packages need a few explicit
steps:

- Alpine installs `/usr/bin/php85`, so the recipe creates `/usr/bin/php` for commands such as
  `php worker.php`.
- Install `php85-pcntl` for `attach`, and `php85-phar`, `php85-zip`, and `unzip` for Composer.
- Install `php85-sockets` and `php85-posix` for the Unix-socket relay used by `attach`.

PHP 8.5 requires Alpine 3.23 (3.22 provides 8.4). The published musl image is the default
Volucer image, so its tag has no `-glibc` suffix. CI verifies the Alpine recipe with the same
[`verify.sh`](../examples/docker/verify.sh) used for Ubuntu; compare installed extensions
rather than assuming Alpine includes Ubuntu's packages.

### Health checks in the image

Both images define a `HEALTHCHECK` that runs the Volucer binary directly:

```dockerfile
HEALTHCHECK CMD ["/usr/local/bin/volucer", "health"]
```

The musl image uses `FROM scratch` and has no shell or curl. The self-contained
`volucer health` command reads the listener from `[status]` and exits successfully only for
2xx responses. Other statuses, including 404, fail the check. Diagnostics appear in Docker's
health log:

```sh
$ docker inspect --format '{{json .State.Health}}' volucer | jq -r '.Log[].Output'
volucer: could not connect to 127.0.0.1:9080: connection refused
```

The command chooses its probe target using these settings, in order of increasing precedence:

| Setting                 | Effect                                                                                                                                             |
| ----------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| the default file        | `volucer.toml`, then `.volucer.toml`, in the working directory |
| `VOLUCER_CONFIG`        | Config file used by `serve` |
| `VOLUCER_HEALTH_CONFIG` | Config file for this probe; defaults to `/etc/volucer/volucer.toml` in the image |
| `VOLUCER_HEALTH_URL`    | URL to probe instead of reading config |
| `VOLUCER_STATUS_USER`   | User name for `[status.basic_auth]` when `--user` is absent |
| `VOLUCER_STATUS_PASSWORD` | Password for `[status.basic_auth]` when `--password` is absent |
| `--url` / `--config`    | Flags that override the environment and default file |

The built-in image check uses `/health`, which reports process liveness. Use `/ready` for a
load balancer or other component that should wait for the worker pool:

```sh
docker exec volucer volucer health --ready
```

### Compose

Use a published image or build from the checkout:

```yaml
services:
  app:
    image: ghcr.io/sailantis/volucer:0.10.0 # or: build: {context: ., target: musl}
    ports:
      - "8080:8080"
      - "9080:9080"
    volumes:
      - ./volucer.toml:/etc/volucer/volucer.toml:ro
      - ./public:/srv/public:ro
    environment:
      APP_ENV: production
    env_file:
      - secrets.env
    restart: unless-stopped
    healthcheck:
      test: ["CMD", "/usr/local/bin/volucer", "health", "--ready"]
      interval: 10s
      timeout: 3s
      retries: 3
      start_period: 20s
```

Compose's `healthcheck:` replaces the image default. Use `/ready` when the check controls
traffic, and set `start_period` long enough for the worker pool to start.

Provide configuration values through environment variables and `${...}` expansion, such as
`http = "0.0.0.0:${PORT:-8080}"`. Use Compose's `env_file:` or Docker's `--env-file`;
Volucer does not load `.env` files.

## The access log and logrotate

On `SIGHUP`, Volucer reopens every access log — the server's and each site's. Configure `logrotate`
to send the signal after rotation (and include each configured site log path in its rules):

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

The log is reopened even if configuration reload fails. For supported formats and details,
see [Observability](06-OBSERVABILITY.md#the-access-log).

## Installing the binary

Use the [install scripts](00-GETTING-STARTED.md#install). Each release provides a
target-specific archive with a `.sha256` checksum, binary, README, license, and systemd unit.

## Sizing the runtime

Volucer creates a Tokio runtime for each async listener. HTTP, HTTPS, and HTTP/3 each have one;
the status listener has two threads. Each `attach` or socket-transport pool has a 2–4-thread
runtime based on its slot count. `TOKIO_WORKER_THREADS` applies to request-facing listeners
and multiplies across them: HTTP and HTTPS with a value of 4 use eight front-end threads.

### Half the cores by default

With no `[server] threads` written, each listener runtime uses **half the cores** (rounded up):
one thread per core oversubscribes a process that also runs backend processes or interpreter lanes
on the same cores, and the cost is scheduler delay rather than work. `TOKIO_WORKER_THREADS` still
overrides that default when the key is absent; a written `threads` is always used as written, and
`0` is refused.

This was measured on a 12-core host with an `attach` backend on the sibling-VM rig (remote `wrk`,
rotated rounds, `/echo`, c=128 and c=256 nearly identical):

| workers | default (12) | threads=4 | threads=6 | threads=8 |
| ------: | -----------: | --------: | --------: | --------: |
|       8 |       48.5k  |  **62.0k** |     55.8k |     51.7k |
|      12 |       58.0k  |  **73.7k** |     71.2k |     65.8k |
|      16 |       67.8k  |     78.0k  |  **84.7k** |     77.1k |
|      24 |       78.0k  |     75.4k  |  **91.6k** |     86.1k |
|      32 |       82.2k  |     75.3k  |  **89.2k** |     87.1k |
|      48 |       85.5k  |     78.1k  |  **89.4k** |     88.9k |
|      64 |       88.6k  |     75.7k  |  **90.1k** |     91.0k |

Six threads (`cores / 2`) is best or within noise of it at every count from 12 to 64 and is
+5–27% over the one-per-core default. Two threads collapses this backend (~45k), and at low
worker counts four threads wins — which is why the rule is a midpoint on a plateau rather than a
tuned value. The same rule was measured first for `embedded_language` lanes: p99 2.06 ms at
twelve threads against 1.44 ms at six, and 154k rps against 165k, confirmed on a 6-core laptop
(3 threads: 118k against 6 threads: 112k). Subtracting workers or lanes one for one was measured
and is wrong at both ends — it starves the front-end.

`TOKIO_WORKER_THREADS` remains a working override and was the only way to size the runtime before
`[server] threads` existed. It is the same setting the table below varied, on an older default:

```bash
TOKIO_WORKER_THREADS=4 volucer serve --config volucer.toml
```

Under `systemd`, put it in the unit:

```ini
[Service]
Environment=TOKIO_WORKER_THREADS=4
ExecStart=/usr/local/bin/volucer serve --config /etc/volucer/volucer.toml
```

This test varied only `TOKIO_WORKER_THREADS` on a 12-core host with an `external` backend and
96 `php-fpm` children:

| concurrency | 12 threads |          4 threads | throughput | front-end CPU |
| ----------: | ---------: | -----------------: | ---------: | ------------: |
|          12 |  28,168 rps |       **30,625 rps** |  **+8.7%** |         −8.7% |
|         100 |  54,229 rps |       **55,740 rps** |      +2.8% |        −10.0% |
|         400 |  62,920 rps |       **64,103 rps** |      +1.9% |        −10.5% |

Four threads matched or exceeded the per-core default and used about 10% less CPU per request. At
concurrency 100, two threads reduced throughput to 38,280 rps.

### The same sweep, on an `upstream` front-end

This test used an `upstream` HTTP origin and a static-file arm on a separate 12-core Windows
host (also against the old per-core default):

| concurrency | arm        | 12 threads |        8 threads |        4 threads |    2 threads |
| ----------: | ---------- | ---------: | ---------------: | ---------------: | -----------: |
|          12 | `upstream` |  22,455 rps · 158 µs | **23,544 · 156** |     23,068 · 134 | 15,252 · 119 |
|         100 | `upstream` |  26,734 rps · 134 µs | **28,109 · 135** |     22,304 · 133 | 13,783 · 129 |
|         400 | `upstream` |  23,058 rps · 165 µs | **24,939 · 147** |     19,702 · 146 | 12,543 · 141 |
|          12 | `static`   |  10,156 rps · 366 µs |     10,344 · 349 |      9,792 · 303 |  7,812 · 231 |
|         100 | `static`   |   9,868 rps · 365 µs |     10,187 · 362 | **10,531 · 298** |  8,050 · 232 |
|         400 | `static`   |  10,023 rps · 357 µs |     10,100 · 362 | **10,397 · 302** |  7,887 · 235 |

Results varied by workload: eight threads performed best for `upstream`, and four for static
files at higher concurrency. Two threads substantially reduced throughput. At concurrency 100,
four threads reduced `upstream` throughput by 17%; static-file CPU savings were 15–18%.

The `external` and `upstream` sweeps used different hosts (12-core Linux and 12-logical-core,
6-physical-core Windows, respectively). Compare workload trends, not absolute throughput.

Choose a setting based on concurrency and backend, and benchmark before deviating from the
default. Measure actual process threads as well as the configured value: runtime counts add
across listeners. Use `ps -o nlwp` or `Get-Process | Select-Object Threads`. On a 12-core host
with only HTTP, the process used 18 threads at the old per-core default and 10 with
`TOKIO_WORKER_THREADS=4`; adding `[status]` raised those counts to 21 and 13.
## The HTTP cache

`[server.cache]` stores cacheable responses in this process's memory or in files on disk
(`driver = "disk"`), so a hit reaches neither a backend nor (for a memory pool) the disk. It is off
unless a deployment writes `enabled = true`; see [The HTTP cache](15-HTTP-CACHE.md) for the policy and
[`[server.cache]`](01-CONFIGURATION.md#servercache) for every key.

Three operational facts matter more than the configuration:

- **Sizing is per pool, and `check` reports it.** For a memory pool `max_bytes` counts body bytes plus a
  metadata estimate, and the map's own overhead is roughly two to three times the counted figure — so
  `"256MiB"` is a process that may hold substantially more heap. For a disk pool it counts stored file
  bytes. `volucer check` prints each pool's bound, its shard count, its disk path and the sites assigned
  to it, and reports a pool no site names as memory or disk space nothing will fill.
- **Invalidation is local to this process unless the epoch is shared.** By default two Volucer processes
  do not share a cache, and a purge on one does not reach the other; behind a load balancer the options are
  a short lifetime, or a purge sent to every process by whatever knows the process list.
  `[server.cache.epoch] driver = "redis"` is the third option and the one to reach for: it makes the
  invalidation counter one key in Redis, so a purge in one instance is seen by the others within
  `refresh` (default `"1s"`, and `"0s"` is refused). **Entries still stay local to each process** — this
  shares the counter, not the cache — so a hit never touches the network. Two consequences worth stating:
  the window is not zero, and a fleet-wide purge over-invalidates, because this process has no record of
  what a peer purged. It needs the `redis` cargo feature, a `url`, and a build without the feature refuses
  `driver = "redis"` by name rather than starting a reader it cannot make.
- **A disk cache directory belongs to one process.** The directory is exclusively locked for the process
  lifetime; a second Volucer process pointed at the same path fails startup. A restart reloads entries in
  the background, with purge/clear/stale records replayed from the journal.
- **A configuration change does not retroactively purge, but it does make old entries unreachable.**
  The reload counter and the matching rule's name are both part of every cache key, so a reload lands
  on a new generation and no request can be answered from an entry stored under the previous one. What
  a reload does *not* do is free those bytes — `max_ttl` is what eventually does — and `[server.cache.pools]`
  is restart-only, because replacing a store would drop every entry in it.

**Invalidation is a real route, not a plan.** `POST /cache/purge` retires one URL in every variant,
`POST /cache/ban` retires by tag or by path prefix, and `POST /cache/clear` empties every pool — all three
on the private status listener, behind the `cache.purge` and `cache.ban` grants. `volucer cache
purge|ban|clear|show` is the same contract from a shell so a deploy script needs no `curl`; `show` is
`GET /cache`, the occupancy and the invalidation generation. A route exists only when
`[status] allow` grants it, and otherwise answers `404`. See [The HTTP
cache](15-HTTP-CACHE.md#purge-and-ban-1) for the bodies and the answers.

Two rails are worth knowing before reaching for them. A `clear` empties everything and turns a warm cache
into a thundering herd at the origin, so it requires `{"confirm": true}` — and so does a `url-prefix` ban of
`""` or `"/"`, because every path starts with those and the two would otherwise be one operation wearing two
names. A purge is also *synchronous*: it has already walked the pools by the time it answers, and the
`generation` in the reply is what correlates it with a later `refused_total{reason="invalidated"}`.

**A deploy can invalidate its own cache, and that is what `on_roll` is for.** A completed roll — `SIGUSR2`, a
`workers restart`, or a `[reload]` watcher set to `roll` — applies `[server.cache.purge] on_roll`: `stale` marks
every entry for revalidation, so the warm cache stays warm at one origin request per URL, or `clear` empties every
pool. Both publish the new generation, so a fleet with a shared epoch hears about it. **A partial sweep never
invalidates**, which is the point rather than an omission: it has not deployed everything, and the sweep that
finishes the roll would invalidate a second time — so the cost would be paid twice and the first payment would buy
nothing. `volucer workers restart --purge-cache[=stale|clear]` asks for the same thing on one deploy without
editing the file, and can only ever *strengthen* the configured mode, never weaken it.

**A burst is collapsed, and the burst is bounded.** Ten simultaneous requests for an uncached page produce
one backend request: the first becomes the fill owner and the other nine wait for it, for at most the
pool's `lock_wait`, then re-check. A wait that expires asks the backend too, because a cache must not be
able to make a site unavailable — so `lock_wait` is the knob between "one backend request" and "no request
ever waits on another", and `"0s"` chooses the second. `volucer_cache_collapse_total` with
`outcome="timeout"` is the reading that says a slow backend is exceeding the wait.

**A stale copy may be served, briefly, and the reason is worth checking before an alert.** An entry past
its lifetime but inside `stale_while_revalidate` is served immediately while one request refreshes it, which
is the intended behaviour of a busy site. An entry served inside `stale_if_error` means the backend returned
`500`/`502`/`503`/`504` or could not be reached at all — the site is serving an older page rather than an
error, and the two are separate series precisely so the second one can be alerted on.


A cache never makes a site unavailable: a storage failure, an expired collapse wait or an entry too
large to hold is an ordinary origin request, and the failure is counted rather than surfaced.

## Scaling a single process

Throughput scales with cores until CPU capacity is exhausted. This test used an `attach`
backend with 96 children on the 12-core reference host, pinning the front end and supervisor
to N cores at concurrency 400:

| cores |  throughput | rps per core | front-end CPU per request |
| ----: | ----------: | -----------: | ------------------------: |
|    12 | 101,022 rps |        8,418 |                   46.9 µs |
|     8 |  80,154 rps |       10,019 |                   47.3 µs |
|     6 |  59,212 rps |        9,869 |                   47.5 µs |
|     4 |  39,114 rps |        9,778 |                   48.0 µs |
|     2 |  19,250 rps |        9,625 |                   49.6 µs |

Per-request cost varied by less than 6%; throughput tracked core count from 2 to 8 cores at
about 10,000 rps per core. At 12 cores, throughput rose by 1.26× for 1.5× the cores because
the host was 96% busy: the front end used 4.67 cores, PHP 4.90, and the load generator 1.93.
The generator shared the measured host, so the 12-core result reflects total host capacity,
not the front end's maximum. The figures indicate about 0.8 cores per 10,000 rps, not a
constant per-core rate at every scale.

At 96 children, increasing concurrency from 100 to 400 raised throughput only from 101.5k to
102.2k rps while CPU use remained 98–100%, indicating CPU saturation rather than lock
contention.

Further tests showed that thread placement, not process count alone, affected throughput. With
12 threads per process on 12 cores, four unpinned processes performed similarly to one; pinning
the four processes to four cores increased throughput:

| layout (one pool, 96 children, c=100)             |        rps |         p50 | front-end CPU/req |
| ------------------------------------------------- | ---------: | ----------: | ----------------: |
| 1 process × 12 threads                            |     53,446 |     1.67 ms |           53.9 µs |
| 4 processes × 12 threads, **pinned to 4 cores**   | **67,807** | **1.24 ms** |       **42.2 µs** |
| 4 processes × 12 threads, **unpinned** (12 cores) |     54,692 |           — |           58.6 µs |

The pinned layout improved throughput by 27%; the unpinned layout did not. At concurrency 100,
one process used 54.1 µs of front-end CPU per request on 12 cores and 47.4 µs on two. This
suggests per-request cost can increase as threads span more cores, while additional cores can
raise the throughput ceiling.

At the time of that measurement this layout required an external load balancer and CPU
affinity (for example, `CPUAffinity=` in systemd); Volucer did not support `SO_REUSEPORT` then.
It now does on Unix TCP listeners: with more than one resolved thread, the HTTP front-end runs
one single-threaded runtime per thread, each with its own `SO_REUSEPORT` socket sharing one
`FrontEnd`, so the pinned four-process layout above is no longer needed to separate threads
across cores. Against nginx in front of the same pool, the 4-process layout measured 68,796 vs.
63,763 rps at concurrency 100 and 76,545 vs. 70,829 at concurrency 200.

If one process on the available host is insufficient, test multiple processes pinned to fewer
cores, then consider adding hosts.

### Interpreter lanes share the cores with the runtime

An `embedded_language` backend runs one thread per lane, and a lane is as CPU-hungry as a runtime
thread. `tokio` cannot see them, so on its own default the process runs more runnable threads than it
has cores.

**What a `[server] threads` setting buys here is scheduler delay, not work.** Measured on the 12-core
reference host with eight lanes, per-request CPU is constant at every thread count (57.6 µs) while the
time each request spends *waiting for a CPU* doubles — 14.4 µs at seven threads, 30.7 µs at twelve — so
throughput tracks how many cores the process keeps busy (10.1 of 12 at seven, 8.1 of 12 at twelve). A
request needs a runtime thread and a lane resident at the same time, which is why a runnable-thread count
that exactly matches the core count is *not* the goal: at four threads there is exactly one thread per
core and it is the worst configuration measured.

**An absent `[server] threads` therefore becomes half the cores — for lanes and for backend
processes alike (see [Half the cores by default](#half-the-cores-by-default) for the latter).** The
optimum is a plateau from six to eight threads and it barely moves with the lane count, so half the
cores is a safe position inside it rather than a tuned value. `wrk` on a separate 8-core machine:

| `[server] threads` | 4 lanes | 8 lanes | 12 lanes |
| ----------------- | ------: | ------: | -------: |
| 4 | 141,205 | 116,156 | 121,543 |
| 6 | **172,817** | 164,489 | 167,334 |
| 8 | 170,864 | **169,574** | **170,677** |
| 10 | 143,726 | 164,415 | 167,631 |
| 12 (the old default) | 141,566 | 157,520 | 162,097 |

Do **not** subtract the lane count one for one. It looks like arithmetic and it starves the front end: a
runtime thread also blocks on socket I/O and on wake-ups a lane hands it, so replacing it with a
CPU-bound lane costs more than the concurrency it adds — at eight lanes, `cores - lanes` means four
threads, the worst row above.

**These figures are from a 12-core host, and the rule was confirmed on a 6-core one.** A genuine 6-core
laptop with no SMT — where one-per-core would predict 6 and half the cores predicts 3 — measured, at
throttled steady state, **118,467 rps at 3 threads against 112,070 at 6**, with p99 1.15 against 1.48 ms.
Half the cores won again, and p99 rose monotonically with thread count on both machines. What is *not*
measured is anything above 16 cores: on a 64-core host the rule predicts 32 threads, which no measurement
covers, so a deployment that large should set `threads` explicitly.

Do **not** add one to chase the peak either. On the rig, seven threads gained 2.5–2.9% rps for 7–9% worse
p99 and the winner moved between rounds; on the laptop, four threads cost 18% p99 for a 1.4% loss. The
tail ordering is stable, the throughput ordering is not, and the tail is what users feel.

Two configuration settings can limit throughput before CPU capacity:

- **`[server] max_connections` (default 512).** Connections above the limit are closed, so
  clients receive a TCP reset rather than backpressure. At concurrency 600, the default limit
  served 78.5k rps versus 101.0k uncapped. Set the limit to cover clients' open connections
  and raise the file-descriptor limit accordingly. The default `ulimit -n` of 1024 may be the
  next limit; use `LimitNOFILE` in systemd or the container runtime's `--ulimit nofile=`.
  Volucer grows its own open-file table to match `max_connections` at startup (and in each
  `embedded_prefork` worker right after the fork), before any threads exist. Linux otherwise
  grows a multi-threaded process's descriptor table from its initial 64 entries inside the next
  `accept4`, waiting out an RCU grace period there — an intermittent 100–300 ms latency spike on
  a freshly started server under load that disappears once the kernel has grown the table.
- **`[server] max_connections_per_ip` (off by default).** When clients are directly addressable,
  this stops one host from taking every `max_connections` slot. Set it at or above the number of
  connections one legitimate client keeps open (a browser opens several per origin, and HTTP/2
  multiplexes over one); leave it off behind a NAT or a load balancer that does not preserve the
  client address, where many users share one peer. The limit applies on HTTP/3 too and counts
  against `max_connections` as well.
- **Client timeouts.** `header_read_timeout` (default 15 s) closes a connection that stalls while
  sending a request head, including an idle keep-alive connection between requests;
  `body_read_timeout` (default 30 s) bounds the gap between request-body chunks;
  `send_timeout` (default 30 s) disconnects a client whose socket accepts no more response bytes.
  All three are per-connection waits rather than per-upload or per-download limits, so slow but
  steady clients are unaffected while a stalled one releases its slot. On HTTP/2,
  `http2_keepalive_interval` and `http2_keepalive_timeout` (60 s and 20 s) send a `PING` to an
  idle connection and close it when the peer does not answer.
- **Child count.** More children increase throughput until the pool is saturated, then add
  memory use and context switching. On this host, throughput rose from 61.1k to 101.7k rps
  with 12 to 96 children; 144 children measured 101.2k. Roughly one child per core captured
  most of the throughput in this test.
- **`[server] threads` (half the cores by default).** With no value written it uses **half the
  cores** of `std::thread::available_parallelism()` — the process's share, not the machine's —
  because a process that also runs backend processes or interpreter lanes oversubscribes them at
  one thread per core; see [Half the cores by default](#half-the-cores-by-default). On Unix TCP
  listeners with more than one resolved thread, the front-end runs **one single-threaded
  `tokio` runtime per thread**, each accepting on its own `SO_REUSEPORT` socket and sharing one
  `FrontEnd`; that keeps a request's client task and its pooled upstream connection task on the
  same thread. Non-Unix platforms, unix-socket listeners and a single thread keep `tokio`'s
  multi-threaded runtime. `TOKIO_WORKER_THREADS` is still honoured when the key is absent, in
  which case `tokio` sizes the multi-threaded runtime itself. A process confined by `taskset`, a
  cgroup CPU quota, or a container `--cpus` still sees the host's total, so write the number it
  may use when that is smaller than the host. Unlike `max_connections`, `0` is refused: a
  runtime with no worker threads cannot answer.

#### WebSocket connection and file-descriptor limits

Each WebSocket holds a `max_connections` slot until it closes. Idle sockets use no worker or
child. File-descriptor use depends on the connection type:

| Form | Fds per connection | What it consumes |
| --- | --- | --- |
| server-owned (`worker`/`attach`) | 1 — the client's | a socket and a registry entry; **no** worker slot |
| proxied (`upstream`) | 2 — client and origin | both sockets and a splice task |

For 10,000 concurrent sockets, set the file-descriptor and connection limits:

```ini
# the unit file
LimitNOFILE=65536          # sockets plus the pool's other connections
```

```toml
[server]
max_connections = 12000    # listener-wide cap

[sites.example.websockets]
path            = "/ws"
backend         = "app"
max_connections = 10000    # site cap, checked at handshake
```

Size the worker pool for concurrent message handlers, not open sockets. Idle server-owned
sockets use no worker slots.

Shutdown logs include `websocket_open`, `websocket_upgrades`, and
`websocket_upgrade_failures` alongside request and TLS totals. A non-zero upgrade-failure
count indicates that an accepted upgrade did not complete.

If one process is insufficient, add hosts or use the pinned multi-process layout described
above.

Each process maintains its own listener limit, connection registry, counters, rate limit, and
access log. Multiple processes on separate ports therefore have separate limits and state;
monitor each process to see the full deployment.

On Linux, check the clock source with
`cat /sys/devices/system/clocksource/clocksource0/current_clocksource`. On the reference host,
`xen` required a syscall for each `clock_gettime()`; switching to vDSO-eligible `tsc` reduced
front-end CPU by 2.7 µs per request and increased throughput by 2.8%. This is a host setting.

On the same host with the current build (`GET /items`, `attach`, 32 workers, concurrency 96),
the clock source was alternated each round:

| clocksource |             throughput |           front-end CPU |
| ----------- | ---------------------: | ----------------------: |
| `xen`       |             37,385 rps |             60.6 µs/req |
| `tsc`       | **38,309 rps (+2.5%)** | **57.8 µs/req (−4.6%)** |

`time.monotonic_ns()` measured 245 ns on `xen` and 104 ns on `tsc`; PHP's `hrtime()` measured
191 ns and 57 ns, respectively. This host-level cost affects Volucer and PHP processes.
`opcache.huge_code_pages` was within measurement noise; a jemalloc allocation accounted for
1.4% of front-end CPU in `perf`.

## Running as a different user

Volucer needs read access to the document root and write access to the ACME cache, but does
not need write access to its binary, configuration, or document root. Grant the same access
to its PHP-CGI and worker processes. The systemd unit's `ProtectSystem=strict` and
`ReadWritePaths` settings follow these requirements.

## Upgrading

1. Review the [changelog](../CHANGELOG.md) for the target version.
2. Install the new binary alongside the current one, or replace the current binary.
3. Run `volucer check --config volucer.toml` with the new binary to verify the configuration.
4. Restart the service.

Configuration is strict: if a setting is no longer supported, `volucer check` reports it and
the server refuses to start.
